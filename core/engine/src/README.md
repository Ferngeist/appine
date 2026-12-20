# src (Rust bindings)

## Overview
`lib.rs` is the crate root of `appine-engine`: owning Rust wrappers over the C ABI in `include/appine/engine.h`. The kernel layer drives execution with `Cpu::run` or `Dbt::run` and handles the returned `Exit`. The C implementation is in [./c/README.md](./c/README.md).

## Interface
- Constants: `PAGE_SIZE`, `VA_BITS`, `TLB_ENTRIES`, `ITLB_ENTRIES`, `HW_SLOTS`, `WATCH_LOAD`, `WATCH_STORE`, `prot::{READ, WRITE, EXEC}` [lib.rs:PAGE_SIZE] [lib.rs:prot].
- `CpuState`: `#[repr(C)]` mirror of `struct appine_cpu`; public registers `x`, `sp`, `pc`, `nzcv`, `fpcr`, `fpsr`, `tpidr_el0`, `orig_x0`, `ivau_page`, `v`, `dit`; `set_hw_debug`, `hw_breakpoints_active` [lib.rs:CpuState].
- `Mmu`: one guest address-space page table; `new`, `unsafe map`, `unmap`, `protect`, `move_entries`, `unsafe fill_shared`, `unsafe map_shared`, `protect_shared`, `next_present`, `translate`; errors as `MapError::{InvalidArgument, OutOfMemory}` [lib.rs:Mmu] [lib.rs:map_result].
- `Cpu`: one guest hardware thread; `unsafe new`, `run`, `exec_insn`, `step`, `translate`, `tlb_flush`, `unsafe reset`, `state`, `state_mut`, `kicker` [lib.rs:Cpu]. `Kicker::kick` (unsafe) interrupts it from another thread [lib.rs:Kicker].
- `Exit` reports `Svc`, `Undefined`, `Breakpoint`, `Fault`, `Kick`, `InvalidateCode` or `HostFault`. [lib.rs:Exit] [lib.rs:decode_exit]
- Tier 1: `DbtSpace` (shared per address space, `Arc`; `new`, `trust`, `new_tag`, `retire_outside`, `share`, `set_sources`, `SOURCES`), `Dbt` (per thread; `new`, `with_regs`, `attach`, `run`, `flush`, `recheck`, `invalidate`, `space`, `stats`), `DbtRegs`, `DbtSource`, `DbtStats` [lib.rs:DbtSpace] [lib.rs:Dbt].
- Process-wide: `trim_dbt_pool`, `unmap_written_code`, `written_code_bytes`, `install_fault_guard`, `guest_hwcap`, `guest_hwcap2`, `guest_midr`, `hwcap::*`, `hwcap2::*`, `layout_matches` [lib.rs:install_fault_guard] [lib.rs:layout_matches].

## Invariants
- `CpuState` field order and types must match `struct appine_cpu` exactly; `layout_matches` checks size and selected offsets via `appine_cpu_layout_check` [lib.rs:layout_matches].
- `Cpu` stores a raw pointer to its `Mmu`; the `Mmu` must outlive the `Cpu` (`Cpu::new`, `Cpu::reset` are `unsafe` for this) and `Cpu::tlb_flush` is required after mapping changes [lib.rs:Cpu].
- `Mmu::map`/`map_shared`/`fill_shared` are `unsafe`: host memory must be readable/writable and stay valid while mapped [lib.rs:Mmu::map].
- `Cpu` is `Send` but not `Sync`; `Kicker` is `Send + Sync` and only valid while its `Cpu` is alive [lib.rs:Cpu] [lib.rs:Kicker].
- `CpuState::set_hw_debug` caps each list at `HW_SLOTS` and flushes the TLB when watchpoints change. Hardware breakpoints require the interpreter. [lib.rs:set_hw_debug] [lib.rs:hw_breakpoints_active]
- `Cpu::run` and `Dbt::run` panic on `EXIT_NONE`; `decode_exit` panics on an unknown exit code. [lib.rs:decode_exit] [lib.rs:EXIT_NONE]
- `DbtSpace` calls `appine_dbt_free` on drop. Each attached `Dbt` retains an `Arc<DbtSpace>` and detaches on its own drop. [lib.rs:impl Drop for DbtSpace] [lib.rs:impl Drop for Dbt]
- After `Exit::InvalidateCode`, a set `ivau_page`, or an executable mapping change, call `Dbt::invalidate` or `Dbt::flush` once per `DbtSpace` [lib.rs:Dbt].

## Side Effects
- `Cpu::new` aborts via `handle_alloc_error` on allocation failure; `Mmu::new` panics if `appine_mmu_new` returns null. [lib.rs:handle_alloc_error] [lib.rs:appine_mmu_new]
- `install_fault_guard` installs process-wide signal handlers [lib.rs:install_fault_guard].
- `unmap_written_code` must be called periodically (the kernel layer's timer thread does it once a second) to keep RSS accurate [lib.rs:unmap_written_code].
- `trim_dbt_pool` drops pooled translations (Android `onTrimMemory`) [lib.rs:trim_dbt_pool].

## Verification
- Run (from `vendor/appine`): `cargo test -p appine-engine --lib`
- Broader: `cargo test -p appine-engine`
