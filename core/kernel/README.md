# appine-kernel

## Overview
The `appine-kernel` crate is the Linux user-space ABI (aarch64, asm-generic numbering) implemented inside the host process. Guest threads run on host threads through `appine-engine` and enter this crate for syscalls and exceptions. Host services come from `appine-hal`. The root filesystem is an inode store: SQLite metadata plus host object files. [Cargo.toml:package.description] [src/lib.rs:crate docs]

Hosts (the Android app and the `appine-run` CLI) depend on the crate's library API only. Guest-facing behaviour is reached through the syscall dispatcher.

## Interface
- Crate root and host API: [src/README.md](./src/README.md). This covers `Machine`, `run`, and the store helpers `import_rootfs`, `sync_store`, `read_file`, `write_file`, `browse`, and `browse_changing`. [src/lib.rs:pub use machine::{Machine, MachineOptions, SHUTDOWN_TIMEOUT, Stdio, run}]
- Cargo features:
  - `test-hooks` compiles the test syscall and bug-simulation hooks into release builds. Debug builds always include them. [Cargo.toml:features.test-hooks] [src/syscall/mod.rs:dispatch]
  - `borrow-check` makes release builds assert that no kernel `RefCell` is borrowed when the BKL is released. Debug builds always check this. [Cargo.toml:features.borrow-check] [src/cell.rs:module docs]
- Dependencies: `appine-engine`, `appine-hal`, `libc`, `rusqlite` (the store database), `flate2`, and `tar` (rootfs import). [Cargo.toml:dependencies]

## Invariants
- The crate inherits version, edition, the `rust-version` floor, license, and publish settings from the workspace. Do not pin them locally. [Cargo.toml:package]
- The test syscall is available only under `debug_assertions` or `test-hooks`. The Porthole debug APK enables the feature explicitly when building the native release profile. [src/syscall/mod.rs:test-hooks] [Porthole `native/build.gradle.kts`:buildAppine]

## Side Effects
- Builds link SQLite through `rusqlite`; the Appine workspace enables the `bundled` feature. [Cargo.toml:rusqlite.workspace] [vendor/appine/Cargo.toml:bundled]
- Runtime effects (host threads, store files, host sockets, stderr logs) are described under [src/README.md](./src/README.md).

## Verification
- From `vendor/appine`, run `cargo test -p appine-kernel`.
- Feature builds: `cargo check -p appine-kernel --features test-hooks,borrow-check`.
