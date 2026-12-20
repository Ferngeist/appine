# appine-run source (`main.rs`)

## Overview
`main.rs` is a single-file binary. It parses the command line by hand into `appine_kernel::RunOptions`, optionally puts the host terminal into raw mode, runs one guest with `appine_kernel::run` (or imports a rootfs with `import_rootfs`), and maps the outcome to a shell-style exit code [main.rs:main].

## Interface
- Usage text [main.rs:USAGE]:
  - `appine-run [options] [--] <program> [args...]`
  - `appine-run --rootfs <dir> --import <rootfs.tar.gz>`
- How options are parsed [main.rs:main]:
  - Options are read until the first argument that does not start with `-`, or until `--`.
  - Value options accept both `--opt value` and `--opt=value`.
  - Flag options given a value (for example `--pty=0`) are a usage error.
- Options [main.rs:USAGE] [main.rs:main]:
  - `--tier 0|1` selects the interpreter or the Dbt; Tier 1 needs an aarch64 Linux host.
  - `--rootfs <dir>`, `--import <tar.gz>`.
  - `--env NAME=VALUE` may repeat. The guest environment holds only these variables.
  - `--pty` and `--no-pty`.
  - `--memory-limit <n>` takes `K`/`M`/`G` suffixes or `none`, parsed by `parse_size` [main.rs:parse_size].
  - `--low-port-offset <n>`, `--always-map-low-ports`, `--init`, `--stats`, `--version`, `-h`/`--help`.
- Exit codes [main.rs:main]:
  - Normal exit: the guest's own exit code. Killed by a signal: `128 + signal`.
  - 127 when the program is missing (`Io` NotFound or `Exec(ENOENT)`). 126 for any other `RunError`. 1 for `RunError::Rootfs` or a failed `--import`. 2 for usage errors [main.rs:usage_error].
- `--stats` prints Tier 1 `DbtStats` to stderr, but only when the run produced them [main.rs:print_stats].
- `--version` prints the AGPL notice (`NOTICE`) [main.rs:NOTICE].

## Invariants
- `--import` requires `--rootfs` and fails with `EEXIST` ("the inode store already exists") if the store is already there. A successful import is followed by `sync_store` before reporting success [main.rs:main].
- Without `--rootfs`, `<program>` is a host path and the guest has no filesystem. With `--rootfs`, it is a guest path in the store, and dynamic binaries load through the store's `ld-musl` [main.rs:module docs].
- PTY mode is used when `--pty` is given, or by default when both fd 0 and fd 1 are ttys. Raw mode is entered only on a real tty, and a failure to enter it is reported without aborting [main.rs:main].
- The raw-mode guard is dropped before any error or exit message is printed, so the host terminal is restored first [main.rs:main].
- `--memory-limit` values that overflow `u64` are a usage error. `none` maps to `u64::MAX` [main.rs:parse_size].

## Side Effects
- Store: `--import` creates the inode store directory and syncs it. Runs with `--rootfs` read and write the store through the kernel [main.rs:main].
- Terminal: may switch fd 0 to raw mode (`appine_hal::RawMode`) and install a SIGWINCH notifier for window size [main.rs:main].
- Signals: installs `appine_hal::stop_notifier`. The first SIGINT, SIGTERM or SIGHUP is forwarded to the guest. A second one, a second or more later, ends every guest process. In both cases the program syncs and restores the terminal before exiting [main.rs:module docs].
- Output: the CLI uses stderr for diagnostics and stats, and stdout for `--help` and `--version`. The guest program can also produce output. [main.rs:main] [main.rs:usage_error] [main.rs:print_stats]

## Verification
- Run from `vendor/appine`: `cargo check -p appine-run`, then `cargo run -p appine-run -- --help`.
- End-to-end tests live in `../tests/*.rs` and need a Linux aarch64 host: `cargo test --release -p appine-run --test guest_programs`.
