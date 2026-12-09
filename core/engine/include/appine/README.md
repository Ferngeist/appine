# appine (public C header)

## Overview
`engine.h` is the engine's single public C contract. It defines the guest CPU state struct shared with Rust and Tier 1 generated code, the exit protocol between the engine and the kernel layer, the soft-MMU page-table API, the host fault guard, guest feature (HWCAP) reporting and the Tier 1 DBT API. Implementations live in [../../src/c/README.md](../../src/c/README.md); the Rust mirror lives in [../../src/README.md](../../src/README.md).

## Interface
- Constants: `APPINE_PAGE_SIZE` (4K), `APPINE_VA_BITS` (48), `APPINE_TLB_ENTRIES` (4096), `APPINE_ITLB_ENTRIES` (512), `APPINE_HW_SLOTS` (16), `APPINE_PROT_*` (Linux `PROT_*` values) [engine.h:APPINE_PAGE_SHIFT].
- Exit protocol: `enum appine_exit` (`NONE`, `SVC`, `UNDEF`, `BRK`, `FAULT`, `KICK`, `CODE`, `HOST_FAULT`) with `enum appine_fault_kind` and `enum appine_access` describing faults [engine.h:appine_exit].
- CPU: `struct appine_cpu`, `appine_cpu_new/free/init`, `appine_cpu_tlb_flush`, `appine_cpu_run`, `appine_cpu_exec_insn` (lockstep tests), `appine_cpu_step` (ptrace single-step), `appine_cpu_kick`, `appine_cpu_layout_check` [engine.h:appine_cpu].
- Soft-MMU: `appine_mmu_new/free/map/fill/unmap/protect/move/next_present/translate`, returning `APPINE_OK`, `APPINE_EINVAL` or `APPINE_ENOMEM` [engine.h:appine_mmu_map].
- Guest features: `appine_guest_hwcap`, `appine_guest_hwcap2`, `appine_guest_midr`, `APPINE_HWCAP_*`, `APPINE_HWCAP2_*` (Linux `HWCAP_*` values) [engine.h:appine_guest_hwcap].
- Host fault guard: `appine_fault_guard_install`, `appine_host_fault_last`, `struct appine_host_fault` [engine.h:appine_fault_guard_install].
- Tier 1 DBT: `appine_dbt_new/free/trim`, `appine_dbt_attach/detach`, `appine_dbt_run`, `appine_dbt_flush/recheck/invalidate`, `appine_dbt_set_sources/trust/retire_outside/share/new_tag`, `appine_dbt_unmap_written`, `appine_dbt_written_bytes`, `appine_dbt_get_stats`, `enum appine_dbt_regs`, `struct appine_dbt_source` (`APPINE_DBT_SOURCES` = 64) [engine.h:appine_dbt_new].

## Invariants
- `struct appine_cpu` layout is ABI shared with `CpuState` in `src/lib.rs` and with Tier 1 generated code (ldr/str immediate offsets before `tlb`, `ldp` range for `tlb`); change C and Rust together and keep `appine_cpu_layout_check` passing [engine.h:appine_cpu] [engine.h:appine_cpu_layout_check].
- A CPU is run by one thread at a time; `appine_cpu_kick` can interrupt it from another thread. Several CPUs may walk one MMU concurrently; the caller serializes mutations. [engine.h:appine_cpu_kick]
- After unmapping or lowering permissions, flush the TLB on every CPU sharing the MMU before freeing the host mapping. Also flush after hardware watchpoint ranges change. [engine.h:appine_cpu_tlb_flush] [engine.h:nwatch]
- Mapped host memory remains caller-owned and must stay valid. `gva`, `host` and `len` must be 4 KiB-aligned; the guest range must fit within its 48-bit address space. [engine.h:appine_mmu_map] [engine.h:APPINE_EINVAL]
- On `APPINE_EXIT_FAULT` the faulting instruction had no side effects and pc points at it; on `SVC` and `CODE` pc already points at the next instruction [engine.h:appine_exit].
- After `APPINE_EXIT_HOST_FAULT`, guest state is untrusted and the guest process should be ended; the Tier 1 instance is poisoned [engine.h:APPINE_EXIT_HOST_FAULT].
- Tier 1 handles some `ic ivau` invalidations in place. After a `CODE` exit, an exit leaving `ivau_page` set, or an executable mapping removal or permission change, the caller invalidates or flushes once per address space. [engine.h:appine_dbt_run] [engine.h:appine_dbt_invalidate] [engine.h:appine_dbt_flush]
- `appine_dbt_free` only after every thread has detached; callers guarantee sources with equal `id` have equal content [engine.h:appine_dbt_free] [engine.h:appine_dbt_source].
- Guest-visible features are host support ∩ Tier 0 implementation ∩ whitelist [engine.h:appine_guest_hwcap].
- `appine_dbt_new` returns NULL when the host is not aarch64 Linux [engine.h:appine_dbt_new].

## Side Effects
- `appine_cpu_new` allocates the cpu with `mmap` (TLB is >100 KB) [engine.h:appine_cpu_new].
- `appine_fault_guard_install` installs process-wide SIGSEGV, SIGBUS and SIGILL handlers; unguarded faults write a line to stderr and chain to the previous handler [engine.h:appine_fault_guard_install].
- `appine_dbt_unmap_written` unmaps written pages of every instance's writable code-cache view; the kernel layer calls it periodically [engine.h:appine_dbt_unmap_written].

## Verification
- Run (from `vendor/appine`): `cargo test -p appine-engine --lib` (layout check), then `cargo test -p appine-engine`.
