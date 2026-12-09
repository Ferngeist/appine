# hosts

## Overview
Front ends that drive the Appine kernel layer (`appine-kernel`, `../core/kernel`). Both are members of the vendored Cargo workspace [../Cargo.toml:workspace.members]. Neither one contains emulation logic. Each one turns host input (JNI calls or command-line arguments) into kernel calls and turns the results back into host output.

## Subdirectories & Boundaries
- android: [./android/README.md](./android/README.md) - the `appine-android` crate. It builds `libappine.so` (a cdylib), which the Kotlin `NativeLibrary` object loads over JNI. The directory also holds `open-url.c`, a static guest-side `xdg-open` helper that forwards web URLs to a loopback browser bridge.
- cli: [./cli/README.md](./cli/README.md) - the `appine-run` binary. It is the development front end that runs one guest program in the host terminal. Its end-to-end and differential tests also use it.

## Global Invariants
- Both hosts take kernel behaviour from the `appine-kernel` workspace dependency. Neither one reimplements kernel state [android/Cargo.toml:dependencies] [cli/Cargo.toml:dependencies].
- `borrow-check` on either host forwards to the `appine-kernel` feature of the same name [android/Cargo.toml:features.borrow-check] [cli/Cargo.toml:features.borrow-check]. Only the Android host exposes `test-hooks` [android/Cargo.toml:features.test-hooks].

## Global Side Effects
- Both hosts open, create and sync an on-disk inode store through `appine-kernel` [android/src/lib.rs:Java_io_github_mthli_appine_NativeStore_importRootfs] [cli/src/main.rs:main].
