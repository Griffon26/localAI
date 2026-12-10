# Overview

The goal of this project is to run a local AI coding agent safely, protecting
your system even if the model or harness acts maliciously, without forcing you
to manually inspect every single operation.

It achieves this by running the agent harness inside a Firecracker microVM with:
* No internet or LAN access
* Restricted disk access: _Read-only by default, with write permissions limited
  strictly to a copy of a user-provided workspace directory_
* Filtered workspace directory synchronization: _Syncs all files from the host
  to the guest, while only syncing changes back from the guest to the host for
  allowlisted file extensions (e.g., .cpp, .h, .txt)_

# Prerequisites

- installed packages:
  - curl
  - e2fsprogs (built with libarchive support)
  - podman
  - firecracker
  - rustup
  - llama.cpp
- a tap network interface called tap0 with address 172.16.0.1 and no default gateway
  
# Quickstart

- set up a rust toolchain for your local user:
  - rustup-init
  - rustup toolchain install stable
  - rustup default stable
  - rustup target add x86_64-unknown-linux-musl
- ./select-model.sh
- ./build-vsock-sync.sh
- ./build-rootfs.sh
- ./download-model.sh
- ./download-kernel.sh
- ./llama-server.sh
- ./start-firecracker.sh

