# Vendored Appine

## Overview

GuestPort builds Appine from this Rust workspace. The Android spike packages the `appine-android` JNI library; the workspace also contains a native CLI. See [upstream provenance and local changes](../../UPSTREAM.md).

## Subdirectories & Boundaries

- [Core](./core/README.md) — AArch64 execution, host interfaces, and Linux kernel emulation.
- [Hosts](./hosts/README.md) — Android JNI and the native CLI.
- [Scripts](./scripts/README.md) — build-time acquisition of pinned Alpine inputs.
