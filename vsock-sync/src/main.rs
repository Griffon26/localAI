// Synchronization requirements and threat model:
// - The only untrusted input is a peer on the other side of the vsock connection.
// - The peer may send malformed or hostile protocol messages; filesystem operations
//   must remain confined to the configured sync directory and validated relative paths.
// - No protection is required against independent local processes modifying the local
//   filesystem, and peer authentication/encryption are outside this application's scope.
// - Both sync directories are assumed to start in sync. The initial scan establishes a
//   local change-detection baseline; it does not perform an initial transfer.
// - Timestamps are used only as part of a local cached-vs-current file change stamp.
//   They are never sent to or compared with timestamps from the other machine.
// - Only file content and directory existence are synchronized; filesystem metadata
//   (timestamps, permissions, ownership, ACLs, xattrs, etc.) is not synchronized.

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tokio_vsock::{VsockAddr, VsockListener};

mod secure_fs;
use secure_fs::{is_allowed_extension, FileStamp, SyncDirectory, MAX_FILE_SIZE};

const MAGIC_BYTES: &[u8; 4] = b"VSY1";
const OP_UPSERT: u8 = 1;
const OP_DELETE: u8 = 2;
const OP_MKDIR: u8 = 3;
const OP_RMDIR: u8 = 4;
const MAX_PATH_SIZE: usize = 4096;
const HOST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(name = "vsock-sync", about = "Simple bidirectional vsock file sync")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Host connects to a Firecracker vsock UDS and syncs bidirectionally.
    Host {
        /// Firecracker vsock Unix-domain socket (the configured uds_path).
        #[arg(short, long)]
        uds_path: PathBuf,
        #[arg(short, long, default_value_t = 5000)]
        port: u32,
        #[arg(short, long)]
        sync_dir: PathBuf,
    },
    /// Guest listens over vsock and syncs bidirectionally with the host.
    Guest {
        #[arg(short, long, default_value_t = 5000)]
        port: u32,
        #[arg(short, long)]
        sync_dir: PathBuf,
    },
}

#[derive(Default)]
struct SyncCache {
    files: HashMap<String, FileStamp>,
    directories: HashSet<String>,
}

#[derive(Default)]
struct Snapshot {
    files: HashMap<String, FileStamp>,
    directories: HashSet<String>,
}

struct InotifyWatcher {
    fd: AsyncFd<OwnedFd>,
    wd_to_dir: HashMap<i32, PathBuf>,
}

impl InotifyWatcher {
    fn new(root: &Path) -> Result<Self> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 { return Err(io::Error::last_os_error()).context("inotify_init1 failed"); }
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let async_fd = unsafe { AsyncFd::register_with_interest(owned, Interest::READABLE)? };
        let mut watcher = Self { fd: async_fd, wd_to_dir: HashMap::new() };
        watcher.add_watch_recursive(root)?;
        Ok(watcher)
    }

    fn add_watch_recursive(&mut self, dir: &Path) -> Result<()> {
        self.add_watch_single(dir)?;
        for entry in fs::read_dir(dir).with_context(|| format!("Failed reading dir {dir:?}"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                // A directory can disappear between read_dir and watch registration.
                if let Err(err) = self.add_watch_recursive(&entry.path()) {
                    if err.chain().any(|e| e.downcast_ref::<io::Error>().is_some_and(|ioe| ioe.kind() == io::ErrorKind::NotFound)) {
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn add_watch_single(&mut self, dir: &Path) -> Result<()> {
        let c_path = CString::new(dir.as_os_str().as_encoded_bytes()).context("Directory path contains NUL")?;
        let mask = (libc::IN_CREATE | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_DELETE
            | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF
            | libc::IN_ONLYDIR) as u32;
        let wd = unsafe { libc::inotify_add_watch(self.fd.get_ref().as_raw_fd(), c_path.as_ptr(), mask) };
        if wd < 0 { return Err(io::Error::last_os_error()).with_context(|| format!("inotify_add_watch failed for {dir:?}")); }
        self.wd_to_dir.insert(wd, dir.to_path_buf());
        Ok(())
    }

    // Returns the decoded events and whether the kernel reported queue overflow.
    async fn next_events(&mut self) -> Result<(Vec<(PathBuf, u32)>, bool, bool)> {
        loop {
            let mut guard = self.fd.readable_mut().await?;
            let mut buf = [0u8; 8192];
            match guard.try_io(|inner| {
                let n = unsafe { libc::read(inner.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
            }) {
                Ok(Ok(0)) => return Err(anyhow!("inotify EOF")),
                Ok(Ok(n)) => {
                    let mut out = Vec::new();
                    let mut overflow = false;
                    let mut rebuild_watches = false;
                    let mut offset = 0usize;
                    let header_size = size_of::<libc::inotify_event>();
                    while offset + header_size <= n {
                        // The kernel byte buffer is not guaranteed to have struct alignment.
                        let ev = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<libc::inotify_event>()) };
                        let name_len = ev.len as usize;
                        if offset + header_size + name_len > n { break; }
                        if (ev.mask & libc::IN_Q_OVERFLOW as u32) != 0 { overflow = true; }
                        if (ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) as u32) != 0 {
                            rebuild_watches = true;
                        }
                        if (ev.mask & libc::IN_IGNORED as u32) != 0 { self.wd_to_dir.remove(&ev.wd); }
                        if let Some(parent_dir) = self.wd_to_dir.get(&ev.wd).cloned() {
                            if name_len > 0 {
                                let name_slice = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(offset + header_size), name_len) };
                                let nul_pos = name_slice.iter().position(|&b| b == 0).unwrap_or(name_len);
                                if nul_pos > 0 {
                                    let name = OsString::from_vec(name_slice[..nul_pos].to_vec());
                                    let full_path = parent_dir.join(name);
                                    if (ev.mask & libc::IN_ISDIR as u32) != 0 {
                                        rebuild_watches = true;
                                    }
                                    out.push((full_path, ev.mask));
                                }
                            }
                        }
                        offset += header_size + name_len;
                    }
                    return Ok((out, overflow, rebuild_watches));
                }
                Ok(Err(e)) => return Err(e).context("inotify read failed"),
                Err(_) => continue,
            }
        }
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    tokio::select! {
        result = run_command(cli.command) => match result {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("Error: {err:#}");
                std::process::ExitCode::FAILURE
            }
        },
        signal = tokio::signal::ctrl_c() => match signal {
            Ok(()) => {
                eprintln!("Interrupted (Ctrl-C)");
                std::process::ExitCode::from(130)
            }
            Err(err) => {
                eprintln!("Error listening for Ctrl-C: {err}");
                std::process::ExitCode::FAILURE
            }
        }
    }
}

async fn run_command(command: Commands) -> Result<()> {
    match command {
        Commands::Host { uds_path, port, sync_dir } => {
            let stream = connect_firecracker_vsock_with_retry(&uds_path, port, HOST_CONNECT_TIMEOUT).await
                .with_context(|| format!("Failed connecting through Firecracker vsock socket {uds_path:?} to guest port {port}"))?;
            println!("Connected to Firecracker guest via {} (port {port})", uds_path.display());
            run_sync_session("HOST", stream, sync_dir).await
        }
        Commands::Guest { port, sync_dir } => {
            let listener = VsockListener::bind(VsockAddr::new(libc::VMADDR_CID_ANY, port))
                .with_context(|| format!("Failed binding vsock port {port}"))?;
            println!("Listening for Firecracker vsock connections on guest port {port}");
            println!("Waiting for connection (Ctrl-C to stop)...");
            let (stream, peer) = listener.accept().await?;
            println!("Accepted vsock connection from {peer:?}");
            run_sync_session("GUEST", stream, sync_dir).await
        }
    }
}

async fn connect_firecracker_vsock_with_retry(
    uds_path: &Path,
    port: u32,
    timeout: Duration,
) -> Result<UnixStream> {
    let deadline = Instant::now() + timeout;
    let retry_delay = Duration::from_secs(1);
    let mut attempt = 0usize;

    loop {
        attempt += 1;
        match connect_firecracker_vsock(uds_path, port).await {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(err).with_context(|| {
                        format!("Exhausted {attempt} connection attempt(s) over {:?}", timeout)
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                println!("Retrying connection to vsock-sync server...");
                sleep(retry_delay.min(remaining)).await;
            }
        }
    }
}

/// Connect to Firecracker's host-side AF_UNIX vsock proxy and request a
/// connection to the guest's AF_VSOCK port.
async fn connect_firecracker_vsock(uds_path: &Path, port: u32) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(uds_path).await
        .with_context(|| format!("Could not connect to Firecracker UDS {}", uds_path.display()))?;

    stream.write_all(format!("CONNECT {port}\n").as_bytes()).await?;
    stream.flush().await?;

    // Read only the Firecracker greeting, one byte at a time, so no bytes from
    // the binary synchronization protocol can be accidentally buffered here.
    let mut response = Vec::with_capacity(32);
    loop {
        let byte = stream.read_u8().await
            .context("Firecracker closed the UDS before acknowledging CONNECT; check that the guest is running and listening on this port")?;
        if byte == b'\n' {
            break;
        }
        if response.len() >= 128 {
            return Err(anyhow!("Firecracker CONNECT response exceeded 128 bytes"));
        }
        response.push(byte);
    }

    let response = String::from_utf8(response).context("Firecracker returned a non-UTF-8 CONNECT response")?;
    let assigned_port = response.strip_prefix("OK ")
        .ok_or_else(|| anyhow!("Firecracker rejected CONNECT request: {response}"))?;
    assigned_port.parse::<u32>()
        .with_context(|| format!("Invalid Firecracker CONNECT acknowledgement: {response:?}"))?;

    Ok(stream)
}

fn enforce_guest_to_host_ext_filter_on_send(role: &str) -> bool {
    role == "GUEST"
}

fn enforce_guest_to_host_ext_filter_on_recv(role: &str) -> bool {
    role == "HOST"
}

async fn run_sync_session<S>(role: &str, stream: S, sync_dir: PathBuf) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let root_canonical = fs::canonicalize(&sync_dir).with_context(|| format!("Failed canonicalizing sync_dir {sync_dir:?}"))?;
    let sync_root = Arc::new(SyncDirectory::open(&root_canonical)?);

    // Establish the assumed-in-sync baseline before installing the watcher. A second
    // reconciliation immediately after watcher installation closes the scan/watch gap.
    let baseline = scan_tree(role, &root_canonical, &sync_root)?;
    let cache = Arc::new(Mutex::new(SyncCache { files: baseline.files, directories: baseline.directories }));

    // Generic Tokio halves let the same protocol operate over guest VsockStream and
    // host UnixStream. Keeping these futures in this task also means Ctrl-C drops both
    // loops instead of leaving detached background tasks behind.
    let (reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(Mutex::new(writer));
    let recv = recv_loop(role, reader, Arc::clone(&sync_root), Arc::clone(&cache));
    let send = send_loop(role, root_canonical, sync_root, cache, writer);
    tokio::pin!(recv);
    tokio::pin!(send);

    tokio::select! {
        result = &mut recv => result?,
        result = &mut send => result?,
    }
    Ok(())
}

fn scan_tree(role: &str, root: &Path, sync_root: &SyncDirectory) -> Result<Snapshot> {
    let filter_ext = enforce_guest_to_host_ext_filter_on_send(role);
    fn visit(
        root: &Path,
        dir: &Path,
        sync_root: &SyncDirectory,
        filter_ext: bool,
        snapshot: &mut Snapshot,
    ) -> Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("Failed scanning directory {dir:?}"))? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?; // Does not follow symlinks.
            let rel = path.strip_prefix(root).context("Scanned path escaped sync root")?;
            let Some(rel_str) = rel.to_str() else {
                eprintln!("WARN: skipping non-UTF8 path {rel:?}");
                continue;
            };
            if file_type.is_dir() {
                snapshot.directories.insert(rel_str.to_owned());
                visit(root, &path, sync_root, filter_ext, snapshot)?;
            } else if file_type.is_file() && (!filter_ext || is_allowed_extension(rel)) {
                if let Some(stamp) = sync_root.stat_rel(rel)? { snapshot.files.insert(rel_str.to_owned(), stamp); }
            }
        }
        Ok(())
    }
    let mut snapshot = Snapshot::default();
    visit(root, root, sync_root, filter_ext, &mut snapshot)?;
    Ok(snapshot)
}

async fn send_loop<W>(
    role: &str,
    root_dir: PathBuf,
    sync_root: Arc<SyncDirectory>,
    cache: Arc<Mutex<SyncCache>>,
    writer: Arc<Mutex<W>>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut watcher = InotifyWatcher::new(&root_dir)?;
    // Detect changes made between the baseline scan and watcher installation.
    reconcile_local(role, &root_dir, &sync_root, &cache, &writer).await?;
    loop {
        let (events, overflow, rebuild_watches) = watcher.next_events().await?;
        if overflow {
            eprintln!("[{role}] WARN: inotify queue overflow; rebuilding watches and reconciling the complete sync tree");
        }
        if rebuild_watches || overflow {
            // Rebuilding from the current tree avoids stale watch descriptors after
            // directory moves/deletions and closes races for newly added directories.
            watcher = InotifyWatcher::new(&root_dir)?;
        }
        if overflow || rebuild_watches || !events.is_empty() {
            reconcile_local(role, &root_dir, &sync_root, &cache, &writer).await?;
        }
    }
}

async fn reconcile_local<W>(
    role: &str,
    root_dir: &Path,
    sync_root: &SyncDirectory,
    cache: &Arc<Mutex<SyncCache>>,
    writer: &Arc<Mutex<W>>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let filter_ext = enforce_guest_to_host_ext_filter_on_send(role);
    let snapshot = scan_tree(role, root_dir, sync_root)?;
    let (cached_files, cached_dirs) = {
        let guard = cache.lock().await;
        (guard.files.clone(), guard.directories.clone())
    };

    // Remove files that disappeared or became directories before creating directories.
    let mut deleted_files: Vec<String> = cached_files.keys()
        .filter(|path| !snapshot.files.contains_key(*path))
        .cloned().collect();
    deleted_files.sort();
    for path in deleted_files {
        if filter_ext && !is_allowed_extension(Path::new(&path)) {
            continue;
        }
        let mut w = writer.lock().await;
        write_path_frame(&mut *w, OP_DELETE, &path).await?;
        drop(w);
        cache.lock().await.files.remove(&path);
    }

    // Remove obsolete directories deepest-first, after their tracked files/directories.
    let mut deleted_dirs: Vec<String> = cached_dirs.iter()
        .filter(|path| !snapshot.directories.contains(*path))
        .cloned().collect();
    deleted_dirs.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
    for path in deleted_dirs {
        let mut w = writer.lock().await;
        write_path_frame(&mut *w, OP_RMDIR, &path).await?;
        drop(w);
        cache.lock().await.directories.remove(&path);
    }

    // Create directories shallowest-first so nested directory creation is deterministic.
    let mut new_dirs: Vec<String> = snapshot.directories.iter()
        .filter(|path| !cached_dirs.contains(*path))
        .cloned().collect();
    new_dirs.sort_by_key(|path| path.matches('/').count());
    for path in new_dirs {
        let mut w = writer.lock().await;
        write_path_frame(&mut *w, OP_MKDIR, &path).await?;
        drop(w);
        cache.lock().await.directories.insert(path);
    }

    let mut files: Vec<(String, FileStamp)> = snapshot.files.into_iter().collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, scanned_stamp) in files {
        if filter_ext && !is_allowed_extension(Path::new(&path)) {
            continue;
        }
        if cached_files.get(&path).copied() == Some(scanned_stamp) { continue; }
        let rel_path = Path::new(&path);
        match sync_root.read_file_rel(rel_path) {
            Ok((bytes, actual_stamp)) => {
                let mut w = writer.lock().await;
                write_upsert_frame(&mut *w, &path, &bytes).await?;
                drop(w);
                // Record what was actually sent. If the file changed during transmission,
                // the next inotify-triggered scan will observe a different local stamp.
                cache.lock().await.files.insert(path, actual_stamp);
            }
            Err(err) => eprintln!("[{role}] WARN: skipping file {path:?}: {err:#}"),
        }
    }
    Ok(())
}

async fn recv_loop<R>(
    role: &str,
    mut reader: R,
    sync_root: Arc<SyncDirectory>,
    cache: Arc<Mutex<SyncCache>>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    let filter_ext = enforce_guest_to_host_ext_filter_on_recv(role);
    loop {
        let mut magic = [0u8; 4];
        reader.read_exact(&mut magic).await?;
        if &magic != MAGIC_BYTES { return Err(anyhow!("Invalid protocol magic")); }
        let op = reader.read_u8().await?;
        if !matches!(op, OP_UPSERT | OP_DELETE | OP_MKDIR | OP_RMDIR) {
            return Err(anyhow!("Unknown protocol opcode: {op}"));
        }
        let path_len = reader.read_u16().await? as usize;
        if path_len == 0 || path_len > MAX_PATH_SIZE { return Err(anyhow!("Invalid path length: {path_len}")); }
        let mut path_buf = vec![0u8; path_len];
        reader.read_exact(&mut path_buf).await?;
        let rel_str = String::from_utf8(path_buf).context("Remote path is not valid UTF-8")?;
        let rel_path = Path::new(&rel_str);

        match op {
            OP_UPSERT => {
                let payload_len = reader.read_u32().await? as usize;
                if payload_len > MAX_FILE_SIZE { return Err(anyhow!("Payload exceeds MAX_FILE_SIZE: {payload_len}")); }
                let mut payload = vec![0u8; payload_len];
                reader.read_exact(&mut payload).await?;
                if filter_ext && !is_allowed_extension(rel_path) {
                    eprintln!("[{role}] WARN: ignoring disallowed extension for {rel_str:?}");
                    continue;
                }
                match sync_root.write_and_stat_rel(rel_path, &payload) {
                    Ok(written_stamp) => { cache.lock().await.files.insert(rel_str, written_stamp); }
                    Err(err) => eprintln!("[{role}] WARN: failed writing {rel_str:?}: {err:#}"),
                }
            }
            OP_DELETE => {
                if filter_ext && !is_allowed_extension(rel_path) {
                    eprintln!("[{role}] WARN: ignoring disallowed DELETE for {rel_str:?}");
                    continue;
                }
                match sync_root.delete_rel(rel_path) {
                    Ok(()) => { cache.lock().await.files.remove(&rel_str); }
                    Err(err) => eprintln!("[{role}] WARN: failed deleting {rel_str:?}: {err:#}"),
                }
            }
            OP_MKDIR => {
                match sync_root.create_dir_rel(rel_path) {
                    Ok(()) => insert_directory_and_ancestors(&mut cache.lock().await.directories, &rel_str),
                    Err(err) => eprintln!("[{role}] WARN: failed creating directory {rel_str:?}: {err:#}"),
                }
            }
            OP_RMDIR => {
                match sync_root.delete_dir_rel(rel_path) {
                    Ok(()) => {
                        let mut guard = cache.lock().await;
                        guard.directories.retain(|p| p != &rel_str && !p.starts_with(&(rel_str.clone() + "/")));
                        guard.files.retain(|p, _| p != &rel_str && !p.starts_with(&(rel_str.clone() + "/")));
                    }
                    Err(err) => eprintln!("[{role}] WARN: failed removing directory {rel_str:?}: {err:#}"),
                }
            }
            other => return Err(anyhow!("Unknown protocol opcode: {other}")),
        }
    }
}

fn insert_directory_and_ancestors(directories: &mut HashSet<String>, path: &str) {
    let mut current = PathBuf::new();
    for component in Path::new(path).components() {
        current.push(component.as_os_str());
        if let Some(value) = current.to_str() { directories.insert(value.to_owned()); }
    }
}

async fn write_path_frame<W: AsyncWriteExt + Unpin>(writer: &mut W, op: u8, rel_path: &str) -> Result<()> {
    let path_bytes = rel_path.as_bytes();
    if path_bytes.is_empty() || path_bytes.len() > MAX_PATH_SIZE { return Err(anyhow!("Path length is invalid: {}", path_bytes.len())); }
    let path_len = u16::try_from(path_bytes.len()).context("Path too long")?;
    writer.write_all(MAGIC_BYTES).await?;
    writer.write_u8(op).await?;
    writer.write_u16(path_len).await?;
    writer.write_all(path_bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_upsert_frame<W: AsyncWriteExt + Unpin>(writer: &mut W, rel_path: &str, data: &[u8]) -> Result<()> {
    if data.len() > MAX_FILE_SIZE { return Err(anyhow!("Payload exceeds MAX_FILE_SIZE")); }
    let path_bytes = rel_path.as_bytes();
    if path_bytes.is_empty() || path_bytes.len() > MAX_PATH_SIZE { return Err(anyhow!("Path length is invalid: {}", path_bytes.len())); }
    let path_len = u16::try_from(path_bytes.len()).context("Path too long")?;
    let data_len = u32::try_from(data.len()).context("Payload too large")?;
    writer.write_all(MAGIC_BYTES).await?;
    writer.write_u8(OP_UPSERT).await?;
    writer.write_u16(path_len).await?;
    writer.write_all(path_bytes).await?;
    writer.write_u32(data_len).await?;
    writer.write_all(data).await?;
    writer.flush().await?;
    Ok(())
}
