# hal

## Overview
Cargo crate `appine-hal` (depends only on `libc`): the host abstraction layer that keeps host system differences out of the kernel layer. Production host is Android (bionic), development host is Linux (glibc); there is a single implementation and other hosts fail to compile [src/lib.rs:compile_error]. Consumers in this workspace are `core/kernel` and `hosts/cli` [Cargo.toml] [../../Cargo.toml:workspace.dependencies]. It does not depend on `appine-engine`; the two crates are independent leaves under the kernel layer.

## Subdirectories & Boundaries
- src: [./src/README.md](./src/README.md) - host memory, files, statistics, waiting primitives, threads/clocks, terminal helpers (`lib.rs`) and host sockets/interfaces/routes/DNS (`net.rs`), all returning host errnos.
