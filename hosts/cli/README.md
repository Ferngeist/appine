# appine-run

## Overview
`appine-run` is the development front end. It runs one guest program from the host terminal, either straight from a host path or from an inode store (`--rootfs`), or it imports a rootfs tarball into a new store (`--import`) [Cargo.toml:package] [src/main.rs:main]. The workspace's end-to-end tests, differential tests, LTP runs and survey scripts all drive this binary.

## Interface
- Binary: [./src/README.md](./src/README.md) documents the command line, exit codes and terminal behaviour.
- Cargo features [Cargo.toml:features]:
  - `borrow-check` is enabled by default and forwards to `appine-kernel/borrow-check`. The manifest comment explains why: the differential tests, LTP and the survey all use the release build of `appine-run`.
- Dependencies: `appine-hal` for tty and raw mode, plus signal and SIGWINCH notifiers. `appine-kernel` for `run`, `import_rootfs` and `sync_store` [Cargo.toml:dependencies]. `appine-bench` is a dev-dependency only.

## Invariants
- Arguments are parsed into `appine_kernel::RunOptions`. The CLI never reaches into kernel internals [src/main.rs:main].
- Test-only kernel behaviour (`APPINE_TEST_HOOKS` and similar) is not part of this binary's interface. Guest test programs that need it say so themselves (`tests/guest/*.c`).

## Side Effects
- See [./src/README.md](./src/README.md). In short: it creates or syncs the store, puts the host terminal into raw mode, and installs signal and SIGWINCH notifiers.

## Verification
- Run from `vendor/appine`:
  - Fast host check: `cargo check -p appine-run`.
  - Smoke test on any Linux or macOS host: `cargo run -p appine-run -- --version`.
- End-to-end tests need a Linux aarch64 host. On other hosts the whole files compile to nothing (`#![cfg(all(target_os = "linux", target_arch = "aarch64"))]`):
  - `cargo test --release -p appine-run --test guest_programs` needs `musl-gcc`. Set `APPINE_REQUIRE_MUSL=1` to make its absence a failure.
  - `cargo test --release -p appine-run --test bench_programs`
  - `cargo test --release -p appine-run --test rootfs_programs` needs the rootfs from `scripts/fetch-rootfs` or `APPINE_ROOTFS_TARBALL`. Set `APPINE_NETWORK_TESTS=1` for the network cases.
