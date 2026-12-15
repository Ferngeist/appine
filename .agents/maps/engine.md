# engine Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/engine.md` for the paired decision history (it still holds the decisions on the Tier 1 dynamic binary translator made before it was split out into `engine/dbt`).
>
> Verified: 2026-11-26 (full mapping, 15 claims independently checked across CPU layout, Tier 0 dispatch, atomics, features, native code and fault recovery)
>
> Maintained: 2026-12-16 (targeted verification only since the full mapping; repointed engine/mmu and engine/dbt-cache split references)

## Responsibilities

`engine` executes guest aarch64 user code inside the app process and defines the shared engine
contract on which `engine/dbt` builds. Downloaded code may only run under an interpreter or
translator, so the engine never jumps to guest code directly:

- **Tier 0** (`interp.c`, `simd.c`, `atomic.c`, `native.c`, `cpu.c`) interprets one instruction at
  a time. It handles cold code, single-stepping and hardware breakpoints, executes every instruction
  `engine/dbt` hands back, and is the semantic reference (`engine/dbt` asks it whether an encoding
  is defined).
- The public CPU contract (`include/appine/engine.h`, Rust bindings in `src/lib.rs`): the
  per-thread CPU state, exit reasons, the kick handle and hardware debug slots.
- CPU feature advertisement and ID-register emulation (`features.c`).
- The host fault guard (`guard.c`), which turns a host fault or internal check failure inside
  engine code (both Tier 0 and `engine/dbt`) into an exit.

Root: `core/engine/` except `engine/mmu`'s page table and TLB fill/flush and `engine/dbt` +
`engine/dbt-cache` + `engine/dbt-opt`'s Tier 1 translator and cache (`interp.c`, `simd.c`,
`atomic.c`, `native.c`, `cpu.c`, `features.c`, `guard.c`, `internal.h`, `build.rs`,
`include/appine/engine.h` except its MMU section, `appine_cpu_{new,free,init,tlb_flush}`, and Tier 1
section, `src/lib.rs` except its Page table, Tier 1, `Cpu::{tlb_flush, translate}`, and
`CpuState::set_hw_debug`, `tests/interp.rs`, `tests/guard.rs`) plus `tests/lockstep`.

Outside the module: the Tier 1 dynamic binary translator core, pooling and `DbtSpace`/`Dbt`
bindings (`engine/dbt`); Tier 1 W^X code cache, template store and `"APPDBTC1"` disk cache
(`engine/dbt-cache`); strip-mined fast loops and hot multi-block traces (`engine/dbt-opt`); the
radix page table (`mmu.c`) and the TLB entry layout and Tier 0 TLB fill/flush (`engine/mmu`);
the mm-side code-group and page-table population policy (`kernel/mmu`); the kernel layer decides
which tier runs and what each exit means to the guest (`kernel/process`). Build:
`core/engine/build.rs` compiles the C files with the `cc` crate (`-std=c17`, warnings as errors);
the build fingerprints the ordered C sources and four engine headers for persistent DBT image
compatibility. Non-aarch64 hosts select stubs (no native stubs, no Tier 1, only CPUID advertised).

## Key types

- `struct appine_cpu` / `CpuState` — one per guest thread: X0–X30, SP, PC, NZCV, FPCR, FPSR,
  TPIDR_EL0, exit and fault information, the `pending` kick flag, the bound page table, the
  exclusive monitor (`excl_addr`, `excl_value`, `excl_size`; size 0 means none), Tier 1 scratch,
  `dbt_fp_loaded`, `nwatch` and group slots (`dbt_groups[8]`), `ivau_page`, 4096 data TLB entries
  for 4 KiB pages, 512 instruction TLB entries, and 1024 superpage TLB entries for 2 MiB mappings.
  Each TLB (`tlb`, `itlb`, `stlb`) has a used-entry bitmap (`itlb_used[8]` sits in existing
  alignment padding before `stlb`). The state also holds V0–V31, DIT and 16 slots each for
  breakpoints and watchpoints. Fields before the TLB (`TLB_OFF = 480`) are addressed by
  `engine/dbt` with immediate offsets.
- `Cpu` — owns one state (pooled: up to 8 spares); `Send`, not `Sync`.
- `Kicker` — raw handle whose only operation, `kick`, sets `pending`; the one thread-safe call.
- `Exit` — `Svc{imm}`, `Undefined{insn}`, `Breakpoint{imm}`, `Fault{addr, access, kind}`, `Kick`,
  `InvalidateCode{addr}`, `HostFault{signal, code, addr, pc}`. `FaultKind`: page, alignment,
  stack alignment, watchpoint, hardware breakpoint. `Access`: read, write, exec.

## Public entry points

- **CPU**: `Cpu::new`, `reset`, `run` (guarded loop until an exit), `step` (one instruction, ignores
  kicks), `exec_insn` (run a given word; tests and lockstep only), `state`/`state_mut`, `kicker`;
  `CpuState::hw_breakpoints_active`, `clear_exclusive`.
- **Process-wide**: `install_fault_guard`, `guest_hwcap`, `guest_hwcap2`, `guest_midr`,
  `fpcr_write_mask`, `layout_matches`.
- **C-internal** (used across engine files and by `engine/dbt`):
  `appine_interp_step`/`appine_interp_exec`, `appine_native_exec`, `appine_simd_dp_decode`,
  `appine_atomic_exec`, `appine_id_register`, `appine_guard_run`/`hold`/`hold_fn`/`drop`/`fail`,
  `appine_map_code`; `appine_guard_selftest` for the unit test.

## Data flow / lifecycle

### Tier selection (decided by the kernel run loop)

- A single-step request takes precedence. The pending extra stop after a stepped syscall consumes
  no instruction. Otherwise the kernel calls `Cpu::step` and handles the resulting exit. In the
  ordinary loop it calls the installed DBT instance when no hardware breakpoint is active and
  `Cpu::run` otherwise.
- `engine/dbt` itself executes any instruction it does not translate by calling Tier 0 for that one
  instruction.

### CPU state and exits

- `Cpu::new` takes a pooled allocation or maps a new one. On supported Tier 1 hosts it appends 4096
  jump-cache slots, a 64-word `used` bitmap and a binding cookie beyond the public CPU struct.
  `dbt_jump_cache` is an address-bound ownership marker. A copied public state runs Tier 0 inside
  the DBT guard and still services flushes and guest code invalidations.
- Hot reset or spare reuse clears only filled jump-cache entries via the `used` bitmap without
  `MADV_DONTNEED` or faulting untouched tail pages; `dbt_trim_spare_cpus` (invoked from
  `trim_dbt_pool`) discards idle spare tails back to demand-zero with `MADV_DONTNEED` and zeroes
  any fragment sharing a host page with the ABI prefix (falling back to zeroing the whole tail if
  discard fails). Initialization clears the prefix before
  the first TLB and the vector registers, resets DIT and both debug slot counts, and binds the
  page table. A flush clears only used entries in both data TLBs and the instruction TLB via their
  `*_used` bitmaps. Changing active watch ranges or types flushes translations. A breakpoint-only
  update keeps them.
- `run` syncs host PSTATE.DIT with the guest's, arms the fault guard, and loops; each iteration
  consumes `pending` (a kick ends the run with `Kick`) and executes one instruction.
- The C exit code is decoded from the state's exit and fault fields; `HostFault` reads the
  thread's last recorded host fault. A zero result means ordinary completion for `step` and
  `exec_insn`. The run loop requires an exit. An unknown code panics.
- The kernel collects `ivau_page` on every exit and turns `Undefined` into `SIGILL`/`ILL_ILLOPC`.

### Tier 0 execution

- Step order: PC alignment (alignment fault), hardware breakpoint (before executing), instruction
  fetch through the ITLB (exec page fault), then decode. During a run, an aligned PC with no
  hardware breakpoints can reuse the last code page's address offset. The run loop still checks
  for a kick before fetching each instruction word from guest memory. Every exit discards the
  offset so the next run observes any intervening TLB flush.
- Decoding is hand-written mask tests and `switch` on encoding fields, dispatching first on bits
  28:25 (data processing immediate, branches and system, data processing register, loads and
  stores, SIMD and FP data processing); everything else is undefined.
- ADD/SUB immediate and shifted or extended register forms compute NZCV only when the S bit is
  set. With S clear, immediate and extended forms can write SP and shifted forms discard a write
  to register 31.
- A failing or undefined instruction leaves PC and registers untouched; only `svc` and `ic ivau`
  exits advance PC.
- Data addresses have the top byte ignored (TBI). Instruction addresses follow Linux 6.12's TBI0
  configuration (`TCR_EL1.TBI0 = 1`, `TBID0 = 0`): `untag_pc` clears bits 63:56 of
  TTBR0 targets (bit 55 == 0) on register branches (`BR`, `BLR`, `RET`) and on entry to guest
  execution (`run`, `step`, modeling `ERET` -> `BranchAddr`), while preserving bits 63:56 when
  bit 55 == 1. Alignment checks, hardware breakpoint matching, instruction fetch and PC-relative
  operations all observe the untagged TTBR0 PC.
- Memory accesses check every page touched before copying anything, so faults cause no
  partial writes or register writeback. SP-based accesses require 16-byte SP alignment, and every access checks watchpoints.
- Ordinary single-register integer loads and stores use fixed-width copies on same-page data TLB hits
  when the thread has no watchpoints. Misses, cross-page accesses and watched threads use the
  shared memory helpers.
- System registers: NZCV, FPCR (writes masked to AHP, DN, FZ, RMode and, with FP16, FZ16), FPSR
  (cumulative flags only) and TPIDR_EL0 are read-write; TPIDRRO_EL0 reads 0; DCZID_EL0 reads 4
  (64-byte blocks); CTR_EL0 reads `0x8444c004` (DIC = IDC = 0, so guests must issue `ic ivau`);
  CNTVCT and CNTFRQ read the host, and so does CNTVCTSS (no `isb`) when ECV is offered; DIT is
  feature-gated; the ID space comes from the feature set; anything else is undefined.
- HINT space (NOP, YIELD, `PACIASP`/`AUTIASP`, BTI) is a no-op; non-hint PAC (PACGA, one-source
  PAC, BRAA/BLRAA/RETAA) and HLT are undefined. DMB and DSB are full fences; ISB is a no-op.
- `dc zva` zeroes 64 bytes and needs write permission; other DC operations and `ic ivau` only check
  read permission; `ic ivau` always exits with `InvalidateCode` in Tier 0. PRFM touches nothing.

### Native stubs and FP state

- SIMD and FP data processing, CRC32 and the LSE atomics run as cached host "native stubs": C
  decides whether the encoding is whitelisted, translates the address and moves registers, and a
  generated stub executes the same instruction on the host with general-register fields remapped to
  host temporaries (address fields replaced by a translated host pointer).
- The stub cache is one process-global 2 MiB code region and a 4096-slot table. Allocation first
  tries separate writable and executable aliases, then one RWX mapping. Insertion flushes the
  cache at half table occupancy or when the largest stub would exceed the remaining space. A
  reader holds the lock during execution. A writer rechecks a miss before generating a stub.
- Vector ADD/SUB and the three-register bitwise instructions use caller-saved V0–V2 for their
  operands. BSL, BIT and BIF also load the old destination. Each writes back the full destination
  vector, including the cleared upper half for 64-bit forms.
- The other SIMD/FP stubs save host d8–d15 and FPCR, load guest FPCR, FPSR, NZCV and V0–V31,
  execute one instruction, write V, FPSR and NZCV back, and restore the host FPCR.
- SIMD and FP loads and stores are implemented in C through the soft-MMU, checking every page first.
  Multiple-structure LD1/ST1 copy one 8- or 16-byte register at a time after checking the whole
  range for page faults and watchpoints. Interleaved LD2–LD4/ST2–ST4 copy one element at a time.
- A native-dispatched opcode is undefined when the stub cache is unavailable. The FP and
  SIMD feature bits also require working native stubs. Memory transfers use the C helpers.

### Exclusives and atomics (Tier 0)

- LDXR records address, size and the loaded value; STXR succeeds only if address and size match
  and a compare-and-swap against the recorded value succeeds on the host address (ABA allowed).
  STXR, STXP and CLREX clear the local monitor. SVC, FAULT, KICK, UNDEF and BRK clear it on exit
  in both tiers, including faults the kernel resolves by retrying the same PC. Natural alignment is required.
- 16-byte pairs use host `ldaxp`/`stlxp`; LDAR/STLR are C acquire/release accesses; LDAPR
  and LDAPUR are implemented as acquire; LSE and CAS/CASP run as native stubs on the translated
  host pointer. (`engine/dbt` implements the same compare-and-swap semantics inline for Tier 1.)

### CPU features and ID registers

- Guest features = host features ∩ Tier 0's implemented set ∩ the whitelist, computed once.
  CPUID is always advertised. The implemented set (FP, ASIMD, AES, PMULL, SHA1/2/3/512, CRC32,
  ATOMICS, ASIMDDP, LRCPC, ILRCPC, FPHP/ASIMDHP, JSCVT, ASIMDRDM, FCMA, ASIMDFHM, and in HWCAP2 I8MM,
  BF16, FRINT) is intersected with the host's and offered only if the host has FP and ASIMD and
  native stubs work. FlagM, FlagM2, SB, DCPOP, DCPODP, DIT and ECV (HWCAP2, the self-synchronized
  counter `CNTVCTSS_EL0`, which the host's vDSO reads instead of `CNTVCT_EL0` on hosts that have
  it; guests run that code, `kernel/vdso`) are offered from host support regardless of that gate.
- Dependencies: SHA3 and SHA512 only together and with SHA2; FPHP and ASIMDHP together; FHM needs
  FPHP; LRCPC2 needs LRCPC; FlagM2 needs FlagM; DCPODP needs DCPOP. Not implemented: LSE2, SM3/SM4,
  SVE/SME, PAC (PACA/PACG), BTI, MTE.
- Adding a SIMD/FP extension only needs whitelisting its encodings: Tier 0 executes them through
  native stubs and `engine/dbt` copies them.
- The same set feeds `AT_HWCAP`/`AT_HWCAP2`, `/proc/cpuinfo` and `mrs` of the ID registers
  (op0=3, op1=0, CRn=0, matching Linux 6.12 `is_emulated`/`emulate_id_reg`): CRm=0 allows only
  MIDR (op2=0, synthetic generic ARMv8 value `0x000f0000`, never host `MIDR_EL1`), MPIDR (op2=5, bit 31 only) and REVIDR (op2=6,
  reads 0) with all other CRm=0 encodings undefined; CRm=1 is undefined; CRm=2–7 expose PFR0
  (AArch64-only EL0/EL1 plus FP, AdvSIMD, DIT) and ISAR0/ISAR1 from the set and read 0 otherwise;
  CRm=8–15 is undefined.
- DIT is kept in the CPU state; the host thread's DIT follows the guest's at each entry.

### Host fault guard

- `install_fault_guard` installs SIGSEGV, SIGBUS and SIGILL handlers (chained after ART's); the
  machine installs it only when kernel bugs are contained (release builds by default, or
  `APPINE_ON_BUG`). During a guarded run, a host fault with `si_code > 0` long-jumps back: the host
  FPCR is restored, `dbt_fp_loaded` is cleared and an odd `dbt_lookup_seq` is advanced by 1
  (release store) on the thread's active CPU, registered locks are
  released newest first (the outer four of those held;
  deeper ones are counted so drops still pair), the signal is unblocked, and the run returns
  `HostFault`. The locks taken during a run are registered: the native-stub lock, plus `engine/dbt`'s
  instance lock and `engine/dbt-cache`'s template and perf-map locks. Other faults are reported to stderr and passed to the
  previous handler. Normal-context guard lookups cache the per-thread `struct guard *` in
  `_Thread_local` (cleared and freed by the `pthread_key_t` destructor on thread exit), while
  `handler()` reads `pthread_getspecific` directly so signals on unrelated threads in `dlopen`'d
  shared libraries never trigger lazy dynamic-TLS allocation. If the per-thread guard cannot be
  allocated, the run proceeds unguarded.
- Guarded code must not allocate or call back into the kernel layer (`engine/dbt-cache`'s opt-in
  `APPINE_PERF_MAP` is the one documented exception).
- Guest state is not reconstructed from the host context; after a host fault while executing guest code the kernel kills the
  guest process (`kernel/bug`), `engine/dbt` poisons the Tier 1 instance, and `engine/dbt-cache` clears the template
  arena. Disk prewarm (`engine/dbt-cache`) checks `appine_guard_armed()` before reading guest code. A host fault while
  verifying those bytes releases the instance lock and rejects the image.
- Internal overflow checks (native stub length and `engine/dbt` + `engine/dbt-opt` translation/stub checks) call
  `appine_guard_fail`: under an armed guard the run ends as after a host fault, recorded as
  `SIGABRT` with the caller's address; with no guard armed (debug builds, unguarded calls) it
  aborts as before. The checks run during stub generation and translation, where only registered
  locks are held.

## Dependencies (inbound / outbound)

### Inbound

- `engine/dbt`: `struct appine_cpu` layout, `appine_interp_step`/`exec`, `appine_simd_dp_decode`,
  `appine_map_code` and the fault guard (`appine_guard_run`/`hold`/`hold_fn`/`drop`/`fail`).
- `engine/dbt-cache`: `appine_map_code`/`unmap_code`, `appine_guard_*`,
  `sync_code_ranges`/`publish_code_lazily`, `APPINE_DBT_BUILD_FP_{LO,HI}`.
- `engine/dbt-opt`: `struct appine_cpu` fields (`dbt_groups[8]`, `dbt_rs`, `dbt_site`,
  `dbt_fp_loaded`, `nwatch`, `ivau_page`), `appine_interp_step`, `appine_simd_dp_decode`,
  `appine_guard_fail`, and `build.rs` source fingerprinting.
- `kernel/process`: task run loop (`Cpu::run`/`step`, exit handling, `ivau_page`, kicks).
- `kernel/mmu`: `Kicker`; `engine/mmu`: `Cpu::tlb_flush`, `Cpu` TLB/STLB/ITLB lifecycle; `kernel/exec` (`AT_HWCAP`); `kernel/signal` and
  `kernel/ptrace` (FP registers, `fpcr_write_mask`, kicks, `CpuState` register/debug layout; `CpuState::set_hw_debug` lives in `engine/mmu`); `kernel/procfs`
  (`/proc/cpuinfo`, MIDR); `kernel/boot` (`install_fault_guard`).
- Tests: `core/engine/tests/interp.rs`, `guard.rs` and `tests/lockstep` (random instruction
  sequences compared between hardware, Tier 0 and Tier 1; the whitelist check against `llvm-mc`,
  which runs only on Linux aarch64 and is skipped without `llvm-mc`).

### Outbound

- `engine/mmu`: `tlb_lookup`, `mem_read`, `mem_write`, `appine_tlb_fill`, `appine_mmu_translate`,
  the TLB/STLB entry layout and `tlb_used`.
- Host: `getauxval`, `mrs fpcr`/`cntvct_el0`/`cntvctss_el0`/`cntfrq_el0`, `msr dit`,
  `mmap`/`mremap`/`madvise`, pthreads (locks, once, TLS), `sigaction`/`sigsetjmp`/`siglongjmp`,
  instruction-cache maintenance.

## Invariants and gotchas

- Both tiers must agree on every instruction: Tier 0 defines the accepted encoding set and SIMD
  whitelist decoder that `engine/dbt` relies on. Encodings outside the whitelist are undefined in
  both tiers.
- Fields before the TLB in `struct appine_cpu` must stay within immediate reach of `engine/dbt`'s
  loads. The first data TLB is 16-byte aligned and the superpage TLB is 4096-byte aligned.
  The `layout_matches` unit test checks the C/Rust state size and nine offsets, including the
  superpage TLB. Other fields have indirect coverage.
- A watched 4 KiB page has no cached write translation. A load watchpoint also suppresses the
  cached read translation. Any active watchpoint prevents new superpage data TLB entries.
  Instruction fetch remains cacheable. Tier 0 checks hardware breakpoints.
- `Kicker::kick` is the only operation allowed from other threads; it is safe only while the `Cpu`
  is alive. The kernel guarantees this by kicking only under the BKL, only tasks it still lists or
  registered users of an address space, and by removing a thread from both before its `Cpu` is
  freed; `Cpu::reset` (execve) zeroes `pending`, and the kernel re-kicks afterwards if the task was
  interrupted. `engine/dbt`'s own flush kick may race a reset harmlessly.
- The engine models ERET by clearing `excl_size` on architectural exception and interrupt exits.
  Signal delivery, `rt_sigreturn` (including invalid frames), single-step traps and ptrace stops
  also clear it. Ordinary instruction completion and code invalidation alone preserve the reservation.
- Atomic instructions act directly on host memory reached through the page table, so threads and
  processes sharing a page get correct atomicity for free.
- The `llvm-mc` whitelist check follows LLVM on should-be-one fields: exclusives and LDAR/STLR
  ignore them, CAS/CASP require Rt2 all ones.

## Open questions

None.
