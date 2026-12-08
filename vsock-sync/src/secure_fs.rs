use anyhow::{anyhow, Context, Result};
use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use uuid::Uuid;

#[cfg(not(target_os = "linux"))]
compile_error!("vsock-sync secure filesystem operations require Linux openat2()");

// Unsafe extensions:
// .rs: unsafe because procedural macros can execute arbitrary code during compilation
pub const ALLOWED_EXTENSIONS: &[&str] = &[
    ".c",
    ".cpp",
    ".h",
    ".hpp",
    ".py", // Only safe if opened as an untrusted project
    ".txt"
];
pub const MAX_FILE_SIZE: usize = 10 * 1024 * 1024; // 10 MB

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub mtime_ns: i128,
    pub size: u64,
}

pub fn is_allowed_extension(rel_path: &Path) -> bool {
    let Some(ext) = rel_path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let with_dot = format!(".{}", ext.to_ascii_lowercase());
    ALLOWED_EXTENSIONS.iter().any(|allowed| *allowed == with_dot)
}

pub struct SyncDirectory {
    fd: OwnedFd,
}

impl SyncDirectory {
    pub fn open(path: &Path) -> Result<Self> {
        // Canonicalization resolves user-supplied aliases; openat2 then refuses
        // symlinks in the resulting path, closing the canonicalize/open race.
        let canonical = fs::canonicalize(path)
            .with_context(|| format!("Failed to canonicalize sync dir: {path:?}"))?;
        let c_path = CString::new(canonical.as_os_str().as_bytes())
            .context("Sync directory path contains NUL")?;
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
        };
        let result = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                c_path.as_ptr(),
                &how,
                size_of::<OpenHow>(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error()).context("Securely opening sync directory failed");
        }
        Ok(Self { fd: unsafe { OwnedFd::from_raw_fd(result as i32) } })
    }

    pub fn resolve_parent(&self, rel_path: &Path, create_dirs: bool) -> Result<(OwnedFd, CString)> {
        validate_relative_path(rel_path)?;

        let mut parts = rel_path.components().map(|c| match c {
            Component::Normal(name) => CString::new(name.as_bytes()).context("Path component contains NUL"),
            _ => unreachable!("validate_relative_path ensures only Normal components"),
        });
        let Some(first) = parts.next() else {
            return Err(anyhow!("Destination filename is missing"));
        };
        let mut prev = first?;
        let mut current = self.fd.try_clone()?;
        for next in parts {
            current = if create_dirs {
                open_or_create_dir(&current, &prev)?
            } else {
                open_existing_dir(&current, &prev)?
            };
            prev = next?;
        }
        Ok((current, prev))
    }

    pub fn stat_rel(&self, rel_path: &Path) -> Result<Option<FileStamp>> {
        let (parent_fd, name) = match self.resolve_parent(rel_path, false) {
            Ok(value) => value,
            Err(err) if is_not_found(&err) => return Ok(None),
            Err(err) => return Err(err).context("Resolving file for stat failed"),
        };
        let mut st = MaybeUninit::<libc::stat>::uninit();
        let rc = unsafe {
            libc::fstatat(parent_fd.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound { return Ok(None); }
            return Err(err).context("fstatat failed");
        }
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG { return Ok(None); }
        let mtime_ns = (st.st_mtime as i128) * 1_000_000_000i128 + st.st_mtime_nsec as i128;
        Ok(Some(FileStamp { mtime_ns, size: st.st_size.max(0) as u64 }))
    }

    pub fn read_file_rel(&self, rel_path: &Path) -> Result<(Vec<u8>, FileStamp)> {
        let (parent_fd, name) = self.resolve_parent(rel_path, false)?;
        let file_fd = safe_openat2(&parent_fd, &name, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0)
            .context("Failed to open file for reading")?;
        let mut st = MaybeUninit::<libc::stat>::uninit();
        let rc = unsafe { libc::fstat(file_fd.as_raw_fd(), st.as_mut_ptr()) };
        if rc < 0 { return Err(io::Error::last_os_error()).context("fstat failed"); }
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG { return Err(anyhow!("Target is not a regular file")); }
        let initial_size = st.st_size.max(0) as usize;
        if initial_size > MAX_FILE_SIZE {
            return Err(anyhow!("File size ({initial_size}) exceeds MAX_FILE_SIZE ({MAX_FILE_SIZE})"));
        }

        // Read at most one byte beyond the limit; never let a concurrently growing
        // file cause read_to_end to allocate without a bound.
        let std_file = fs::File::from(file_fd);
        let mut buf = Vec::with_capacity(initial_size.min(MAX_FILE_SIZE));
        use std::io::Read;
        std_file.take((MAX_FILE_SIZE + 1) as u64).read_to_end(&mut buf)
            .context("Failed reading file")?;
        if buf.len() > MAX_FILE_SIZE {
            return Err(anyhow!("File exceeded MAX_FILE_SIZE while reading"));
        }
        let mtime_ns = (st.st_mtime as i128) * 1_000_000_000i128 + st.st_mtime_nsec as i128;
        let stamp = FileStamp { mtime_ns, size: buf.len() as u64 };
        Ok((buf, stamp))
    }

    pub fn write_and_stat_rel(&self, rel_path: &Path, data: &[u8]) -> Result<FileStamp> {
        if data.len() > MAX_FILE_SIZE { return Err(anyhow!("Payload size exceeds MAX_FILE_SIZE")); }
        let (parent_fd, filename) = self.resolve_parent(rel_path, true)?;
        let (temp_name, temp_fd) = create_temp_file(&parent_fd)?;
        let mut guard = TempFileGuard::new(&parent_fd, temp_name.clone())?;
        let mut std_file = fs::File::from(temp_fd);
        use std::io::Write;
        std_file.write_all(data).context("Failed writing temp file")?;
        std_file.flush()?;
        std_file.sync_all().context("Failed syncing temp file")?;
        drop(std_file);
        commit_file(&parent_fd, &temp_name, &filename)?;
        guard.mark_committed();
        sync_directory(&parent_fd)?;
        self.stat_rel(rel_path)?.ok_or_else(|| anyhow!("Failed to stat file immediately after write"))
    }

    pub fn delete_rel(&self, rel_path: &Path) -> Result<()> {
        let (parent_fd, filename) = match self.resolve_parent(rel_path, false) {
            Ok(value) => value,
            Err(err) if is_not_found(&err) => return Ok(()),
            Err(err) => return Err(err).context("Resolving file for deletion failed"),
        };
        let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), filename.as_ptr(), 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound { return Ok(()); }
            return Err(err).context("unlinkat failed");
        }
        sync_directory(&parent_fd)?;
        Ok(())
    }

    pub fn create_dir_rel(&self, rel_path: &Path) -> Result<()> {
        validate_relative_path(rel_path)?;
        let (parent_fd, name) = self.resolve_parent(rel_path, true)?;
        let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), name.as_ptr(), 0o700) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists { return Err(err).context("mkdirat failed"); }
        }
        // Verify that an existing destination is a real directory, not a symlink/file.
        let _dir = safe_openat2(&parent_fd, &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
            .context("Destination directory is not a safe directory")?;
        sync_directory(&parent_fd)?;
        Ok(())
    }

    pub fn delete_dir_rel(&self, rel_path: &Path) -> Result<()> {
        let (parent_fd, name) = match self.resolve_parent(rel_path, false) {
            Ok(value) => value,
            Err(err) if is_not_found(&err) => return Ok(()),
            Err(err) => return Err(err).context("Resolving directory for deletion failed"),
        };
        let dir_fd = match safe_openat2(&parent_fd, &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0) {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).context("Opening directory for recursive removal failed"),
        };
        remove_directory_contents(&dir_fd)?;
        let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound { return Ok(()); }
            return Err(err).context("Removing directory failed");
        }
        sync_directory(&parent_fd)?;
        Ok(())
    }
}


// Recursively remove entries relative to an already-open directory descriptor.
// Directories are opened without following symlinks; non-directories (including
// symlinks) are unlinked as entries and are never traversed.
fn remove_directory_contents(dir_fd: &OwnedFd) -> Result<()> {
    let duplicate = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 { return Err(io::Error::last_os_error()).context("Duplicating directory fd failed"); }
    let dir_stream = unsafe { libc::fdopendir(duplicate) };
    if dir_stream.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(duplicate); }
        return Err(err).context("fdopendir failed");
    }

    let result = (|| -> Result<()> {
        loop {
            unsafe { *libc::__errno_location() = 0; }
            let entry = unsafe { libc::readdir(dir_stream) };
            if entry.is_null() {
                // A null return means EOF; readdir errors are rare, but preserve them.
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 { return Err(err).context("readdir failed"); }
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name.to_bytes() == b"." || name.to_bytes() == b".." { continue; }
            let name = CString::new(name.to_bytes()).context("Directory entry contains NUL")?;
            let mut st = MaybeUninit::<libc::stat>::uninit();
            let rc = unsafe { libc::fstatat(dir_fd.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound { continue; }
                return Err(err).context("fstatat during recursive removal failed");
            }
            let st = unsafe { st.assume_init() };
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                let child = safe_openat2(dir_fd, &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
                    .context("Opening child directory during recursive removal failed")?;
                remove_directory_contents(&child)?;
                let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound { return Err(err).context("Removing child directory failed"); }
                }
            } else {
                let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound { return Err(err).context("Removing child entry failed"); }
                }
            }
        }
        Ok(())
    })();
    unsafe { libc::closedir(dir_stream); }
    result
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound))
}

fn validate_relative_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || path.is_absolute() { return Err(anyhow!("Empty or absolute path is not allowed")); }
    let mut count = 0usize;
    for component in path.components() {
        match component {
            Component::Normal(name) if !name.is_empty() && !name.as_bytes().contains(&0) => count += 1,
            _ => return Err(anyhow!("Invalid path component: {component:?}")),
        }
    }
    if count == 0 { return Err(anyhow!("Filename is missing")); }
    Ok(())
}

fn safe_openat2(dirfd: &OwnedFd, path: &CString, flags: i32, mode: u32) -> io::Result<OwnedFd> {
    let how = OpenHow {
        flags: flags as u64,
        mode: mode as u64,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
    };
    let result = unsafe { libc::syscall(libc::SYS_openat2, dirfd.as_raw_fd(), path.as_ptr(), &how, size_of::<OpenHow>()) };
    if result < 0 { return Err(io::Error::last_os_error()); }
    Ok(unsafe { OwnedFd::from_raw_fd(result as i32) })
}

fn open_existing_dir(parent: &OwnedFd, name: &CString) -> Result<OwnedFd> {
    safe_openat2(parent, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
        .context("Could not open existing directory")
}

fn open_or_create_dir(parent: &OwnedFd, name: &CString) -> Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    match safe_openat2(parent, name, flags, 0) {
        Ok(fd) => Ok(fd),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
            if rc < 0 {
                let mkdir_error = io::Error::last_os_error();
                if mkdir_error.kind() != io::ErrorKind::AlreadyExists { return Err(mkdir_error).context("mkdirat failed"); }
            }
            safe_openat2(parent, name, flags, 0).context("Could not open newly created directory")
        }
        Err(e) => Err(e).context("Could not open destination directory"),
    }
}

pub struct TempFileGuard { parent_fd: OwnedFd, name: CString, committed: bool }
impl TempFileGuard {
    pub fn new(parent_fd: &OwnedFd, name: CString) -> Result<Self> {
        Ok(Self { parent_fd: parent_fd.try_clone()?, name, committed: false })
    }
    pub fn mark_committed(&mut self) { self.committed = true; }
}
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.committed { unsafe { libc::unlinkat(self.parent_fd.as_raw_fd(), self.name.as_ptr(), 0); } }
    }
}

pub fn create_temp_file(parent: &OwnedFd) -> Result<(CString, OwnedFd)> {
    for _ in 0..8 {
        let name = CString::new(format!(".sync-{}.tmp", Uuid::new_v4()))?;
        match safe_openat2(parent, &name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600) {
            Ok(fd) => return Ok((name, fd)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("Failed to create temporary file"),
        }
    }
    Err(anyhow!("Could not allocate a unique temporary filename"))
}

pub fn commit_file(parent: &OwnedFd, temp: &CString, destination: &CString) -> Result<()> {
    let rc = unsafe { libc::renameat(parent.as_raw_fd(), temp.as_ptr(), parent.as_raw_fd(), destination.as_ptr()) };
    if rc < 0 { return Err(io::Error::last_os_error()).context("renameat failed"); }
    Ok(())
}

pub fn sync_directory(fd: &OwnedFd) -> Result<()> {
    let duplicate = fd.try_clone()?;
    let directory = std::fs::File::from(duplicate);
    directory.sync_all().context("Failed to sync destination directory")
}
