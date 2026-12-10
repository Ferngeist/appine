# appine-android

## Overview
This crate builds the `appine` `cdylib` (`libappine.so`). The Kotlin `NativeLibrary` object loads it with `System.loadLibrary("appine")`. The JNI exports support inode store access and a running `Machine`; the spike uses only a subset. The crate compiles without those exports on non-Android targets. [Cargo.toml:cdylib] [src/lib.rs:`#![cfg(target_os = "android")]`] [Porthole `native/kotlin/io/github/mthli/appine/NativeLibrary.kt`:load]

The directory also holds `open-url.c`, a standalone C program that runs inside the guest, not in the app process. It is the guest's `xdg-open` and sends one http/https URL to the host's browser bridge [open-url.c:main].

## Interface
- JNI library: [./src/README.md](./src/README.md) documents the exported `Java_io_github_mthli_appine_<object>_*` functions, their handle and error rules, and the line formats they return.
- Cargo features [Cargo.toml:features]:
  - `test-hooks` forwards to `appine-kernel/test-hooks`. Use it only for test and debug builds. It is not a production behaviour contract.
  - `borrow-check` forwards to `appine-kernel/borrow-check`.
  - Porthole's `buildAppine` task runs `cargo +1.90.0 ndk -t arm64-v8a --platform 30 ... build --locked -p appine-android --profile release --features test-hooks,borrow-check`, with `CARGO_TARGET_DIR=vendor/appine/target/android` [Porthole `native/build.gradle.kts`:buildAppine]; Porthole's shipped app uses `buildPortholeAppine`, the same command without features, with `CARGO_TARGET_DIR=vendor/appine/target/porthole-android`.
- `open-url.c` (the guest `xdg-open` helper) [open-url.c:main]:
  - Usage: `xdg-open URL`, with exactly one argument. Exit code 0 means the bridge replied `OK\n`. Any other result prints `xdg-open: <reason>` to stderr and exits 1 [open-url.c:fail].
  - Config: `/etc/appine/browser` must hold exactly two lines: a decimal port (1-65535), then a 36-character token made of `[0-9a-f-]`. Anything else in the file is rejected [open-url.c:CONFIG_PATH].
  - Wire format: the helper connects over TCP to `127.0.0.1:<port>` and sends `<token>\n<url>\n`, then half-closes the socket. The reply it accepts is `OK\n` or `ERROR <printable ASCII>\n` [open-url.c:main].

## Invariants
- `open-url.c` accepts only URLs that start with `http://` or `https://`, are at most 8192 bytes (`MAX_URL_BYTES`), and contain no bytes `<= 0x20` or equal to `0x7f` [open-url.c:main].
- `open-url.c` reads the config file on every call and never caches it. This keeps long-lived guest shells (tmux, screen) from holding stale bridge state [open-url.c:header comment].
- `open-url.c` uses one 5000 ms deadline, measured on `CLOCK_MONOTONIC`, for connect, send and receive together [open-url.c:wait_fd].
- `open-url.c` echoes an `ERROR` reply only when every byte in it is printable ASCII (0x20-0x7e). Anything else becomes `invalid browser response`, which stops a peer from injecting terminal control codes [open-url.c:main].
- Build wiring: no build script, Gradle task or asset in this repository compiles `open-url.c` or installs it into a rootfs. Its header says it is built as a static Linux executable [open-url.c:header comment]. No source in this repository writes `/etc/appine/browser` or runs the bridge listener. The guest image or host app must provide both.

## Side Effects
- `open-url.c` reads `/etc/appine/browser`, opens one loopback TCP connection and writes to stderr. Nothing else [open-url.c:main].
- For the JNI library's side effects (logcat redirection, store reads and writes, machine lifecycle), see [./src/README.md](./src/README.md).

## Verification
- Run from `vendor/appine`: `cargo check -p appine-android`. On a non-Android host this only checks that the empty crate builds.
- Type-check the real JNI code (needs `cargo-ndk` and an NDK in `ANDROID_NDK_HOME`): `cargo +1.90.0 ndk -t arm64-v8a --platform 30 check --locked -p appine-android --features test-hooks,borrow-check`.
- Check that the APK packages exactly `lib/arm64-v8a/libappine.so` and its exports (run from the repo root, after a debug APK build): `scripts/verify-spike-apk [apk]`.
- Syntax-check the helper from this directory on Linux: `cc -std=c11 -Wall -Wextra -fsyntax-only open-url.c`.
