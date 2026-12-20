# Appine core

## Overview

The guest execution stack separates CPU execution, the kernel's host-facing interfaces, and Linux process and filesystem emulation. Android and the native CLI embed this stack; neither host is implemented here.

## Subdirectories & Boundaries

- [Engine](./engine/README.md) — AArch64 execution engine and its Rust/C boundary.
- [HAL](./hal/README.md) — host interfaces used by the guest kernel.
- [Kernel](./kernel/README.md) — guest process, syscall, and filesystem support.
