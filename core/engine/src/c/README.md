# src/c (C engine implementation)

## Overview
C17 implementation of the public header `include/appine/engine.h`, compiled by `build.rs` into `libappine_engine`. Two execution tiers share one guest CPU struct and soft-MMU: Tier 0 is a whitelist interpreter that delegates SIMD&FP, CRC32 and LSE computation to cached native instruction stubs; Tier 1 is a same-ISA pass-through dynamic binary translator for aarch64 Linux hosts that rewrites memory accesses into an inline TLB fast path and falls back to Tier 0 per instruction. Both run under a host fault guard. The engine never calls back into the Rust kernel layer.

## Interface
Exported (public, declared in `appine/engine.h`):
- `cpu.c`: cpu lifecycle, software TLB, Tier 0 main loop — `appine_cpu_new/free/init/tlb_flush/run/exec_insn/step/kick/layout_check` [cpu.c:appine_cpu_run].
- `mmu.c`: 4-level radix page table over a 48-bit space — `appine_mmu_*` [mmu.c:appine_mmu_map].
- `features.c`: guest feature set — `appine_guest_hwcap/hwcap2/midr` [features.c:appine_guest_hwcap].
- `guard.c`: host fault guard — `appine_fault_guard_install`, `appine_host_fault_last` [guard.c:appine_fault_guard_install].
- `dbt.c`: Tier 1 — all `appine_dbt_*`; on non-aarch64-Linux hosts the same symbols are no-op stubs and `appine_dbt_new` returns NULL [dbt.c:DBT_SUPPORTED].

Engine-internal (declared in `internal.h`, not part of the public ABI):
- `interp.c`: `appine_interp_exec`, integer/branch/system decoding [interp.c:appine_interp_exec]; `cpu.c`: `appine_interp_step`, `appine_tlb_fill`, `appine_sync_dit` [internal.h:appine_interp_step].
- `simd.c`: `appine_simd_dp_decode` (whitelist decision only), `appine_simd_ldst` (SIMD loads/stores in C) [simd.c:appine_simd_dp_decode].
- `atomic.c`: `appine_atomic_exec` (exclusives via CAS, LSE via native stubs) [atomic.c:appine_atomic_exec].
- `native.c`: `appine_native_exec`, `appine_native_available`, `appine_map_code`/`appine_unmap_code` (W^X double mapping) [native.c:appine_map_code].
- `features.c`: `appine_has`, `appine_has2`, `appine_id_register` [features.c:appine_has].
- `guard.c`: `appine_guard_run`, `appine_guard_hold`, `appine_guard_hold_fn`, `appine_guard_drop`, `appine_guard_fail` [internal.h:appine_guard_run]; `appine_guard_selftest` is test-only, declared ad hoc by `src/lib.rs` tests [guard.c:appine_guard_selftest].
- `mmu.c`: `appine_mmu_lookup_pte` [mmu.c:appine_mmu_lookup_pte].
- `internal.h`: inline soft-MMU fast path (`tlb_lookup`, `mem_read`, `mem_write`, `raise_fault`, `watch_hit`) and icache sync helpers (`sync_code`, `sync_icache`) [internal.h:mem_read] [internal.h:sync_code].
- `emit.h`: header-only host aarch64 instruction encoders (`enc_*`), included only by `dbt.c` and `native.c` [emit.h:enc_ldr_x].

Layering (observed from includes and cross-file calls): every `.c` includes `internal.h`, which includes `appine/engine.h`. `cpu.c` → `interp.c` → {`simd.c`, `atomic.c`} → `native.c`; `dbt.c` → {`interp.c` fallback, `simd.c`, `cpu.c` TLB fill, `native.c` code mapping}; `cpu.c` and `dbt.c` run through `guard.c`; `features.c` is consulted by the decoders, `cpu.c` and `dbt.c`; `cpu.c` → `mmu.c` on TLB miss [internal.h:appine_interp_exec] [internal.h:appine_guard_run].

## Invariants
- Whitelist principle: any encoding Tier 0 does not implement exits as `APPINE_EXIT_UNDEF`; optional extensions are accepted only if in the guest feature set (`appine_has`) [interp.c:file comment] [features.c:IMPLEMENTED].
- Tier 0 execution functions return `APPINE_EXIT_NONE` to continue; on error pc is unchanged and no register is written back [interp.c:file comment]. SIMD memory accesses check every page before touching memory, so a failure has no side effects [simd.c:file comment].
- Exclusive monitor is emulated with CAS against the recorded value (ABA allowed); LDXR/STXR are never passed to the host [atomic.c:file comment].
- Page-table entries are read/written atomically (release on link, acquire on walk); intermediate tables are not freed before the mmu is destroyed; only the kernel layer modifies, serialized by its BKL [mmu.c:file comment].
- While the guard is armed (`appine_guard_run`), engine code must not call malloc (except perf map writing) or call the kernel layer, and every lock taken must be registered with `appine_guard_hold`/`appine_guard_hold_fn`; more than four nested held locks are not released after a fault [guard.c:file comment] [internal.h:appine_guard_hold]. Internal check failures call `appine_guard_fail`, which becomes a SIGABRT host fault under an armed guard, otherwise `abort()` [guard.c:appine_guard_fail].
- Tier 1 register convention: host X28 = `struct appine_cpu *`, host X26 = guest SP, host X18 is never touched (Android shadow call stack), guest X16/X17/X18/X26–X28 (default set) live in the cpu struct; guest NZCV, V0–V31, FPCR, FPSR are the host's [dbt.c:file comment].
- Tier 1 code must only use `struct appine_cpu` offsets reachable by ldr/str/ldp immediates; see the header layout comments [../../include/appine/engine.h:appine_cpu].
- Code written through the writable alias must be published with `sync_code`/`sync_icache`; `__builtin___clear_cache` is intentionally not used (no compiler-rt in the Android link) [internal.h:sync_code].
- Native stub cache: lookup and execution under the read lock, generation and full flush under the write lock [native.c:file comment].

## Side Effects
- `appine_cpu_new` mmaps cpus and keeps up to 8 freed cpus in a spare pool behind a mutex [cpu.c:SPARE_CPUS].
- `appine_map_code` creates executable memory: a shared anonymous RW mapping duplicated RX with `mremap`, falling back to a private RWX mapping [native.c:appine_map_code]. Used by the native stub cache and Tier 1 code caches [dbt.c:appine_map_code].
- `appine_fault_guard_install` replaces SIGSEGV/SIGBUS/SIGILL handlers (`SA_ONSTACK`), writes one-line reports to fd 2 for unguarded faults, and chains to previous handlers or the default action [guard.c:appine_fault_guard_install].
- `appine_sync_dit` sets the host thread's PSTATE.DIT on aarch64 [cpu.c:appine_sync_dit].
- With `APPINE_PERF_MAP` set, Tier 1 appends translated-block symbols to `/tmp/perf-<pid>.map` [dbt.c:perf_map].
- Tier 1 keeps a process-wide pool of translation instances across `appine_dbt_free` [dbt.c:appine_dbt_free].

## Verification
- Run (from `vendor/appine`): `cargo test -p appine-engine --test interp` (Tier 0), `--test mmu` (mmu.c), `--test dbt` (dbt.c), `--test guard` (guard.c).
- Tier 1, native stubs and the guard tests are meaningful only on an aarch64 Linux host; elsewhere they pass trivially.
