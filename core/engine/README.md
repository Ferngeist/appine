# appine-engine

## Overview
Cargo crate `appine-engine`: a C17 guest AArch64 execution engine (Tier 0 interpreter, Tier 1 dynamic translation, software MMU and host fault guard) with Rust bindings. The engine gives the kernel layer escape reasons such as syscalls, faults and undefined instructions; the kernel handles them before resuming execution. [build.rs:appine_engine] [include/appine/engine.h:appine_exit]

## Interface
- Crate `appine-engine`, `links = "appine_engine"`, build-dependency `cc`; dependents in this workspace are `core/kernel` and `tests/lockstep` [Cargo.toml:links] [../../Cargo.toml:workspace.dependencies].
- Rust API (`Mmu`, `Cpu`, `Exit`, `Dbt`, `DbtSpace`, process-wide helpers): see [src/README.md](./src/README.md).
- C ABI (`appine_*` functions, `struct appine_cpu`): see [include/README.md](./include/README.md) and [include/appine/README.md](./include/appine/README.md).
- C implementation layering: see [src/c/README.md](./src/c/README.md).
- Build metadata `include=<crate>/include` is available to dependents as `DEP_APPINE_ENGINE_INCLUDE`. [Cargo.toml:links] [build.rs:include]

## Invariants
- The C sources compiled are exactly the nine `src/c/*.c` files listed in `build.rs`; adding a C file requires adding it to `sources` [build.rs:main].
- C is built with `-std=c17`, `-Wall -Wextra` and warnings as errors; a new warning breaks the build [build.rs:main]. `compile_flags.txt` mirrors these flags for clangd only [compile_flags.txt].
- `build.rs` reruns when any listed `.c`, `src/c/emit.h`, `src/c/internal.h` or `include/appine/engine.h` changes; a new header must be added to the rerun list [build.rs:main].
- `struct appine_cpu` (C) and `CpuState` (Rust) must change together; `layout_matches()` and the `layout_matches_c` unit test check it [src/lib.rs:layout_matches] [include/appine/engine.h:appine_cpu_layout_check].
- Native instruction stubs and Tier 1 are compiled only for aarch64 Linux/Android hosts; elsewhere `appine_native_available` is false, `appine_dbt_new` returns NULL and `Dbt::new` returns `None` [src/c/native.c:NATIVE_SUPPORTED] [src/c/dbt.c:DBT_SUPPORTED].

## Side Effects
- Build time: compiles and archives `libappine_engine.a` into Cargo's `OUT_DIR` via `cc` [build.rs:main].
- Runtime side effects (mmap'd code caches, signal handlers, `/tmp/perf-<pid>.map`) are documented in [src/c/README.md](./src/c/README.md).

## Verification
- Run (from `vendor/appine`): `cargo test -p appine-engine`
- Narrow: `cargo test -p appine-engine --lib` (layout check), `cargo test -p appine-engine --test mmu`, `--test interp`, `--test dbt`, `--test guard`.
- Note: `tests/dbt.rs` and `tests/guard.rs` pass trivially on hosts that are not aarch64 Linux; Tier 1 and native-stub behavior needs an aarch64 Linux host [tests/dbt.rs] [tests/guard.rs].
