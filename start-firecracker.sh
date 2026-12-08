#!/bin/bash
set -euo pipefail

[ -f "out/vmlinux" ] || { echo "Run download-kernel.sh first" >&2; exit -1; }
[ -f "out/rootfs.ext4" ] || { echo "Run build-rootfs.sh first" >&2; exit -1; }


# Copy workspace contents into workspace filesystem image
tar cf out/workspace.tar -C workspace .
truncate -s 1G out/workspace.ext4
mkfs.ext4 -F -d out/workspace.tar out/workspace.ext4

SOCKETDIR=out/firecracker-sockets
rm -rf "${SOCKETDIR}"
mkdir -p "${SOCKETDIR}"
chmod go-rwx "${SOCKETDIR}"

# Start host sync daemon.
out/rust/release/vsock-sync host --uds-path "${SOCKETDIR}/vsock.sock" --port 5000 --sync-dir workspace < /dev/null >> out/vsock-sync-host.log &
SYNC_PID=$!

# Start firecracker
firecracker --api-sock "${SOCKETDIR}/api.sock" --config-file vm_config.json

# Wait for the sync daemon to exit
wait "${SYNC_PID}"

rm -rf "${SOCKETDIR}"

