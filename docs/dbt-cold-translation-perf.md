# Tier 1 DBT Cold-Translation Performance Investigation

> **Date**: 2026-12-16
> **Branch / Revision**: `dbt` baseline `f4140be4` (includes Waves 1–9 from `docs/firefox-gui-perf.md`); Wave 1 (P2 + P5-a) landed in `a8cbed52`; Wave 2 (P1) implemented on top of `e2b65f51`
> **Workload**: Alpine 3.24 `aarch64`, Mozilla Firefox `160.0-r0` (`MOZ_ENABLE_WAYLAND=1`, warm profile `/tmp/ff-w5-p2`, empty `.dbt` cache vs. warm `.dbt` cache)
> **Goal**: Measure live Tier 1 DBT translation overhead during cold startup of large binaries (`libxul.so`) and identify Pareto-optimal improvements with zero regression to warm startup, steady-state JIT code quality (`FULL_ANIM`, grouping rate, forward-branch folding, `.dbt` cache density), Tier 0 parity, or RSS bounds.
> **Key references**: `core/engine/src/c/{dbt.c,dbt_translate.c,dbt_group.c,dbt_cache.c,dbt_internal.h,internal.h}`, `core/engine/build.rs`, `docs/firefox-gui-perf.md`, and `.agents/maps/engine/{dbt,dbt-cache,dbt-opt}.md`.

---

## Executive Summary

Launching Firefox 160.0 with an empty `.dbt` disk cache takes **2,013.8 ms** to `PHASE:READY` (`window` at **1,639.8 ms**), compared to **1,236.3 ms** (`window` at **995.6 ms**) with a populated `.dbt` cache on the exact same Firefox profile. That **+777.5 ms (+62.9%)** gap on an Apple Silicon VM translates to roughly **2–4+ seconds** on mobile ARM64 big.LITTLE cores.

Unbiased frame-pointer `perf` profiles confirm that live Tier 1 translation, installation, I-cache synchronization, and dispatch (`dbt_run` excluding translated guest execution) consume **813 ms (47.0%)** of Parent main-thread CPU and **1,364 ms (46.5%)** across all threads during empty-cache startup, versus **75 ms (7.8%)** and **167 ms (8.6%)** with a warm `.dbt` cache.

Two orthogonal Pareto tracks address this gap without degrading generated code:

| Track | Scope | Codegen Impact | Estimated Parent Savings | Share of `+777.5 ms` Gap |
|---|---|---|---:|---:|
| **Phase 1 (P1–P5)** | Single-thread live batching, `scan_block`/`try_inline_leaf_bl` fast paths, `dbt_plan_group` deduplication, decode/analysis fusion, and cold table/template/fault optimizations | Bit-identical (zero quality loss) | **~300–450 ms** | **~39%–58%** |
| **Phase 2** | Demand-driven background frontier pre-translation on idle sibling cores (large immutable ELFs without `.dbt`) | Identical templates; reuses `collect_template_batch` | Additional reduction of residual translation latency | Uses 85%–90% idle sibling cores |

*Note: Figures labeled **measured** come directly from `perf` profiles or `ff-bench-prof` telemetry; figures labeled **simulated** come from replaying startup-ordered block sequences from the freshly generated `libxul.so.dbt`; figures labeled **estimated** are projections derived from those measurements.*

---

## Testbed and Methodology

- **Host**: Colima ARM64 Linux VM (`aarch64`, 8 vCPUs on Apple Silicon), VM-local ext4 (`/ltp`).
- **Build**: Release `ff-bench-prof` at `f4140be4` compiled with frame pointers and debug symbols (`RUSTFLAGS="-C force-frame-pointers=yes -C debuginfo=2"`, `CFLAGS="-fno-omit-frame-pointer -g"`).
- **Profiling protocol**: Wrapped the full benchmark invocation with `perf record -F 999 -e cpu-clock -g --call-graph fp` and **without** `APPINE_PERF_MAP` to avoid observer overhead. Slicing `perf script` timestamps to `[t_first_guest, t_first_guest + ready_ms]` yielded 2,933 startup samples (empty `.dbt`) and 1,939 startup samples (warm `.dbt`).
- **Line-level attribution**: Resolved every sample PC through `nm -n` and `addr2line -a -f -i` to recover exact inlined C functions and source lines.
- **Structural simulation**: Analyzed the freshly persisted `163.97 MiB` `libxul.so.dbt` (`301,832` blocks, `4,971,736` guest instructions) in startup order to measure exact `BL` callee reuse, batch hit/waste rates, memop distributions, and link-table miss rates.

---

## Baseline Measurements (Empty `.dbt` vs. Warm `.dbt`)

### End-to-End Startup Comparison

Both runs used the same warm Firefox profile (`/tmp/ff-w5-p2`). Pass 1 started from an empty `dbt-cache/`; Pass 2 ran immediately after Pass 1 persisted `.dbt` images.

| Metric (Measured) | Empty `.dbt` | Warm `.dbt` | Delta |
|---|---:|---:|---:|
| `window` (first `xdg_toplevel` map) | 1,639.8 ms | 995.6 ms | **+644.2 ms (+64.7%)** |
| `ready` (`PHASE:READY`) | **2,013.8 ms** | **1,236.3 ms** | **+777.5 ms (+62.9%)** |
| Mid-startup code-cache flushes | 0 | 0 | 0 |
| Total installed blocks / shared templates | 599,839 / 118,599 | 135,149 / 75,076 | +464,690 blocks |
| Live-translated blocks (`blocks - shared`) | **481,240** | 60,073 | **+421,167 live blocks** |
| Guest insns / memops / grouped | 9.31M / 3.30M / 54.0% | - | - |
| `exits_chain` / `exits_lookup` | 521,652 / 40,575 | 121,539 / 12,254 | +400,113 / +28,321 |
| `VmRSS` / `RssAnon` | 939.9 / 550.3 MiB | 953.6 / 371.6 MiB | -13.7 / +178.7 MiB |
| Parent main thread (`guest-2`) total CPU | 1,731 ms | 965 ms | +766 ms |
| Parent translated guest execution (`[unknown]`) | 831 ms (48.0%) | 775 ms (80.3%) | +56 ms |
| **Parent live DBT overhead (`dbt_run` excl. JIT)** | **813 ms (47.0%)** | **75 ms (7.8%)** | **+738 ms** |
| **All-threads live DBT overhead** | **1,364 ms (46.5%)** | **167 ms (8.6%)** | **+1,197 ms** |

### Live DBT CPU Breakdown

Exclusive + callee breakdown of the **813 ms Parent / 1,364 ms All-Threads** live DBT budget during empty-cache startup:

| Stage / Symbol | Parent (ms) | All Threads (ms) | Dominant Sub-Costs (`addr2line` Verified) |
|---|---:|---:|---|
| 1. `dbt_translate_insn` (excl. `dbt_plan_group`) | 166 | 261 | Self `67/101`: `dbt_tier0_base_defined` `26/36`, dispatch `18/31`, `affine_update` `15/21`, `konst_update` `7/11` (`is_flagm` alone `13/19`). Callees: `emit_operands` `25/37`, `translate_branch_sys` `17/25`, `dbt_decode_memop` `12/18`, `emit_memop` `9/16`, `dbt_emit_member` `8/10`, `dbt_dp_operands` `6/8`, `dbt_grp_acquire` `5/14`. |
| 2. `dbt_plan_group` | 129 | 220 | Self `85/138`: `affine_group_scan` `32/45`, `keeps_group_step` `19/35`, `xlate_insn`/`pc` `11/19`, `const_group_scan` `6/12`, `dbt_is_atomic` `5/7`. Callees: `uses_t2` `17/33`, `dbt_dp_operands` `13/22`, `dbt_decode_memop` `10/15`. |
| 3. `sync_written` / `dbt_sync_all` | 123 | 200 | User `88/136`: **79.4%** (`70/107`) stalled on `isb` waiting for `dsb ish` (`internal.h:144`), **15.6%** (`15/22`) at `dsb ishst` (`internal.h:134`), **1.9%** (`3/3`) on `ic ivau`. Kernel `31/56`: first-touch RX page faults on `ic ivau` (`__pi_caches_clean_inval_pou` `20/34`, spinlock `4/8`). |
| 4. `scan_block` (+ `resolve_fwd_branches`, `try_inline_leaf_bl`) | 95 | 155 | `try_inline_leaf_bl` `27/49`, main branch/term loop `26/38`, `dbt_insn_uses_fp` `20/28`, stack zeroing (`targeted[16]` + `cands[1023]`) `8/18`, `resolve_fwd_branches` `6/10`. |
| 5. `dbt_run` dispatch / lookup / locks / RW faults | 79 | 139 | Self dispatch/lookup `40/62`, demand-zero RW faults in `d->cache` `18/33`, lock/table probe overhead. |
| 6. `dbt_template_store` | 53 | 79 | Demand-zero page faults in 512 MiB `templates.arena` `26/38`, `memcpy` `9/12`, `dbt_publish_template` `6/11`, `arena_lock`/self `8/10`. |
| 7. `prepare_block` loop / init / copy | 49 | 87 | Per-instruction translate loop overhead `23/38`, init/resets/`immutable_source_find` `8/14`. |
| 8. `dbt_link_block` | 41–46 | 70–82 | ~80% spent on `dbt_table_find_locked` DRAM misses probing the 16 MiB `d->table`. |
| 9. `dbt_template_fetch` | 23 | 50 | False-positive hash-bucket collisions: 44% of buckets become non-empty after 300k blocks, forcing shard mutex acquisition and DRAM pointer chases into `templates.arena` only to miss. |
| 10. `dbt_table_insert` + `table_rebuild` | 15 | 27 | 8 sequential table doublings ($2^{12} \to 2^{20}$) because `appine_dbt_reserve_table` only runs when loading a `.dbt` disk file. |
| 11. `copy_and_reloc` + `valid_prep` | 11 | 16 | `valid_prep` runs `memcmp` twice under `!alone` even on verified `d->immutable` sources. |
| 12. `dbt_emit_stubs` / `dbt_try_fast_loop` / `dbt_trace_trampoline` | 11 / 8 / 4 | 22 / 13 / 11 | Already well-gated; `dbt_trace_trampoline` is 0.2% of Parent CPU. |

### Cross-Function Inlined Hot Helpers

Aggregating `addr2line` inline frames across all callers highlights helpers whose cost spreads across multiple translation stages:

| Helper | Parent (ms) | All Threads (ms) | Primary Callers |
|---|---:|---:|---|
| `sync_code_ranges` | 88 | 134 | `sync_written` |
| `dbt_table_find_locked` | 31 | 48 | `dbt_link_block`, `dbt_run` |
| `dbt_decode_memop` | 27 | 38 | `dbt_translate_insn`, `dbt_plan_group`, `try_inline_leaf_bl` |
| `dbt_insn_uses_fp` | 25 | 34 | `scan_block` |
| `dbt_tier0_base_defined` | 25 | 34 | `dbt_translate_insn` |
| `dbt_dp_operands` | 18 | 29 | `dbt_plan_group`, `dbt_translate_insn` |
| `stolen_in` | 14 | 26 | `emit_operands`, `uses_t2` |
| `uses_t2` | 12 | 22 | `keeps_group_step` |
| `is_flagm` | 13 | 19 | `translate_insn_body`, `konst_update`, `affine_update` |

### Structural Metrics from `libxul.so.dbt`

Inspecting the freshly generated `163.97 MiB` `libxul.so.dbt` (`301,832` blocks, `4,971,736` guest instructions) provides exact workload parameters:

- **Block geometry**: mean `nguest = 16.5`, mean `nhost = 87.1` (5.29x), mean `nlinks = 3.12`, mean `nrelocs = 7.76`.
- **Feature incidence**: forward-branch folding in `56,622` blocks (18.8%), `.rodata` constant folding in `8,107` blocks (2.7%), fast loops in `3,115` blocks (1.0%).
- **`BL` callee concentration**: **60.2%** of all blocks (`181,555`) end in `BL`, targeting only `25,239` unique callees (mean **7.19 callers per callee**).
- **Memop counts per block**: `0` memops: 60,995; `1`: 41,111; `2`: 43,093; `3–4`: 46,412; `5+`: 110,221. The final memop in each block accounts for `240,837 / 1,758,471` (**13.7%**) of all memops.
- **Cold link-table miss rate**: sequential replay of `dbt_link_block` target lookups yields **75.9% misses** (`714,191` misses vs. `226,581` hits).
- **Multi-core timeline**: throughout the 2,014 ms cold startup, Parent saturates 1 core while the remaining 7 cores average only `0.5–0.7` active cores combined (**85%–90% idle capacity**).

---

## Pareto Optimization Proposals

### Phase 1: Single-Thread, Bit-Identical Codegen (P1–P5)

Every proposal in Phase 1 produces identical translated machine code and `.dbt` caches. Gains apply across all workloads, single-core or multi-core, with no warm-cache or steady-state tradeoff.

#### P1. Live Unconditional Batch Translation and Immutable `valid_prep` Fast Path *(Implemented in Wave 2)*

- **Status**: Implemented and verified on top of Wave 1 (`e2b65f51`) with empirical refinements: strictly unconditional chains including pure folded `if/else` diamonds (`PREP_FOLLOW_UNCOND`, zero-scan precomputed in `prepare_block`, `K = 8`, `16 MiB` headroom), Bloom-filtered `filter_batch_candidates` with hoisted source/memop/shared/parked checks and 64 B `batch_pcs`, and `verified_immutable` enabled for both live immutable blocks and shared anonymous template hits. Live linear fallthrough (both recursive `K = 8` and 1-hop `64 MiB`-capped) was empirically rejected because wasted live translations cost more CPU than saved barriers and triggered mid-startup 128 MiB flushes.

- **Targets**: `sync_written` (`123/200 ms`), `dbt_run` dispatch and locking (`79/139 ms`), `valid_prep` (`11/16 ms`).
- **Locations**: `core/engine/src/c/dbt.c` (`valid_prep` L968, `collect_template_batch` L2650, `dbt_run` L3074), `core/engine/src/c/dbt_cache.c` (`sync_written` L84), `core/engine/src/c/internal.h` (`sync_code_ranges` L115).
- **Problem**: Warm template materialization (`collect_template_batch`) and disk `.dbt` loading (`install_mapped_direct`) amortize locking, linking, and I-cache barriers over multi-block batches. Cold live translation runs strictly 1 block per JIT exit, paying a full `dsb ish` + `ic ivau` + `dsb ish` + `isb` barrier (`79.4%` of `sync_written` user time) on every single translated block. Meanwhile, `valid_prep` runs two `memcmp` passes under `!alone` even for blocks verified from `d->immutable` file mappings.
- **Simulated batching impact** (startup-ordered replay on `libxul.so.dbt`):

| Batch Policy | Target Hit Rate | Batch Cap `K` | Mean Batch Size | Sync / Exit Reduction | Extra (Wasted) Blocks |
|---|---:|---:|---:|---:|---:|
| Unconditional only (`B`, `BL`, ret-pad) | **99.9%** | `K = 4` | 1.48 | **-32.2%** | **0.07%** |
| Unconditional only (`B`, `BL`, ret-pad) | **99.9%** | `K = 8` | 1.54 | **-35.0%** | **0.08%** |
| Unconditional + same-page linear fallthrough | **84.2%** (ft) | `K = 4` | 2.20 | **-52.2%** | 4.97% |
| Unconditional + same-page linear fallthrough | **84.2%** (ft) | `K = 8` | 2.57 | **-58.9%** | 5.53% |

- **Design**:
  1. Add `collect_live_batch` on the live-translation path in `dbt_run` when translating from `d->immutable` sources with sufficient code-cache headroom (for example, `>= 16 MiB` free). After `prepare_block` finishes the demanded PC, follow up to `K = 4..8` untranslated unconditional targets (optionally extending to same-page linear fallthroughs, matching `collect_template_batch`), stage all prepared blocks under one `d->lock`, cross-link intra-batch edges, and issue a single `dbt_sync_all` barrier.
  2. Mark single- and two-page live blocks prepared from `d->immutable` regions as `p->verified_immutable = true` so `valid_prep` skips both redundant `memcmp` calls.
- **Estimated savings**: **~90–140 ms Parent** (**~150–230 ms All Threads**).
- **Constraints and risks**: Gate linear fallthrough behind code-cache headroom so speculative blocks cannot trigger a mid-startup 128 MiB flush. Stop batch expansion immediately at syscalls, traps, indirect branches, or unmapped/non-immutable pages to preserve precise exceptions.

#### P2. `scan_block` and `try_inline_leaf_bl` Fast Paths *(Landed in `a8cbed52`)*

- **Status**: Implemented and verified in `a8cbed52` (standalone P2 4x empty-`.dbt` A/B: `ready` median `2,023.6 -> 1,964.4 ms`, `-59.2 ms`, `4/4` wins; all-threads `scan_block` `150 -> 72 ms`, `-52%`).
- **Targets**: `scan_block` + `try_inline_leaf_bl` (`95/155 ms`).
- **Locations**: `core/engine/src/c/dbt.c` (`resolve_fwd_branches` L178, `try_inline_leaf_bl` L372, `scan_block` L482).
- **Problem**: `try_inline_leaf_bl` runs on 60.2% of blocks, performs an MMU lookup and a full `callee_writes_x30` memop scan even when the callee fails the basic leaf or bloat check immediately, and repeatedly rejects the same non-leaf callees (7.19 callers per callee on average). Inside `scan_block`, every instruction runs multi-branch `dbt_insn_uses_fp` checks and branch/terminator decoding even though ~75% of instructions are ordinary ALU or load/store operations.
- **Simulated `leaf_reject` direct-mapped cache hit rate** (startup-ordered `libxul.so.dbt`):

| Cache Size | Memory Footprint | Non-Leaf `BL` Reject Hit Rate |
|---:|---:|---:|
| 256 entries | 2 KiB | 65.1% |
| 512 entries | 4 KiB | 69.0% |
| **1,024 entries** | **8 KiB** | **72.3%** |
| 2,048 entries | 16 KiB | 75.2% |
| 4,096 entries | 32 KiB | 78.3% |

- **Design**:
  1. In `try_inline_leaf_bl`: defer `callee_writes_x30()` until *after* the callee passes both leaf and bloat-budget checks (eliminates >98% of `callee_writes_x30` + `dbt_decode_memop` calls); reuse the caller's `exec_span_view` instead of calling `appine_mmu_translate`; add a per-thread 8 KiB (1,024-entry, `inval_seq`-tagged) direct-mapped `leaf_reject` cache to reject 72.3% of repeated non-leaf callees in O(1).
  2. In `scan_block`:
     - Replace `dbt_insn_uses_fp` with the exact ARM64 encoding identity `(insn & 0x0c000000u) == 0x0c000000u` (covers all SIMD/FP data-processing and SIMD/FP load/store instructions in one mask-compare), handling `MRS`/`MSR FPSR`/`FPCR` only inside the system-instruction arm (`top == 0xa/0xb`).
     - Gate all branch, terminator, and system checks behind a single `if (UNLIKELY((insn & 0x1c000000u) == 0x14000000u))` test so 75% of instructions skip the entire branch classifier in 2 host instructions.
     - Move `block_bit_test(targeted, i + 1)` inside the `B`/`RET`/`BR` arms only; lazy-zero `targeted[16]` on the first forward branch; zero only `(block_len + 63) / 64` words of `x->grouped_bits`.
- **Estimated savings**: **~60–75 ms Parent** (**~100–125 ms All Threads**).
- **Constraints and risks**: Very low risk; verify bit-identical machine code against the existing scanner across the full test suite and Firefox block corpus.

#### P3. Eliminate `dbt_plan_group` Redundancy and `stolen_in` / `uses_t2` Overhead

- **Targets**: `dbt_plan_group` (`129/220 ms`) and `stolen_in` (`14/26 ms`).
- **Locations**: `core/engine/src/c/dbt_group.c` (`uses_t2` L81, `keeps_group_step` L102, `update_memop_aliases` L378, `dbt_plan_group` L555), `core/engine/src/c/dbt_internal.h` (`stolen_in` L1708).
- **Problem**: `stolen_in` performs 5 struct loads and 6 comparisons on every call across `emit_operands` and `uses_t2`. `keeps_group_step` calls `uses_t2` (`17/33 ms`) unconditionally, even when `clobbered` is already `true` or `o->n < 3` (where 3 temporary registers cannot be required). Long multi-memop blocks re-scan and re-decode the same trailing instructions (`dbt_dp_operands` `13/22 ms`, `dbt_decode_memop` `10/15 ms`) for every ungrouped lead memop, including the final memop of every block (`13.7%` of all memops), which can never form a 2+ member group.
- **Design**:
  1. Precompute `uint32_t stolen_mask` in `struct regs` so `stolen_in(regs, r)` reduces to `(regs->stolen_mask >> r) & 1u`.
  2. Pass `bool need_t2` (`!clobbered`) into `keeps_group_step` and skip `uses_t2` unless `need_t2 && o->n >= 3` (~95% call elimination); inline the remaining 3-operand check via bitmask popcount.
  3. Record `last_mem_idx` during `scan_block` so `dbt_translate_insn` skips `dbt_plan_group` in O(1) for blocks with `<= 1` memop and for the final memop (`i >= last_mem_idx`) of every block.
  4. Inside `dbt_plan_group`, bail out before zeroing `alias_jst` or starting the scan whenever `update_memop_aliases(lead)` leaves `alias_mask == 0` (for example, `ldr x0, [x0, #off]` overwriting its own base register with no active aliases).
  5. Optional follow-on inside P3: cache a compact 1-byte per-instruction tag during `scan_block` (or memoize decoded `memop` entries for multi-memop blocks) to remove quadratic $O(N \cdot M)$ re-decoding in long blocks (`33–1023` instructions).
- **Estimated savings**: **~60–90 ms Parent** (**~100–150 ms All Threads**).
- **Constraints and risks**: Pure refactoring; bit-identical output verifiable block-by-block.

#### P4. Fuse `dbt_tier0_base_defined`, Decode, `konst_update`, and `affine_update` + Cross-TU Inlining

- **Targets**: `dbt_translate_insn` (`166/261 ms`).
- **Locations**: `core/engine/src/c/dbt_translate.c` (`emit_operands` L128, `is_flagm` L1411, `konst_update` L1862, `affine_update` L2025, `dbt_translate_insn` L2147, `translate_insn_body` L2155), `core/engine/src/c/dbt_internal.h` (`dbt_tier0_base_defined` L2351), `core/engine/build.rs`.
- **Problem**: Every translated instruction undergoes four separate decode passes: `dbt_tier0_base_defined` (`25/34 ms`), `translate_insn_body`, `konst_update`, and `affine_update`. `is_flagm` runs three times per instruction (`13/19 ms` alone). Because `dbt.c`, `dbt_translate.c`, `dbt_group.c`, and `dbt_cache.c` compile as separate C translation units in `core/engine/build.rs`, hot decoders (`dbt_decode_memop` `38 ms`, `dbt_dp_operands` `29 ms`) and `dbt_translate_insn` incur cross-TU call overhead and register spills on every instruction.
- **Design**:
  1. Fuse `konst_update` and `affine_update` directly into `translate_insn_body`, reusing the already-decoded `rd`, `memop`, and immediates. This removes two redundant decode passes and all out-of-band `is_flagm` checks; uncommon instructions fall through to a shared `clear_rd` helper.
  2. Fold common ARMv8.0 encodings (`ADD/SUB imm`, `ADR/ADRP`, `MOVZ/MOVK`, `B/BL/B.cond/CBZ/TBZ/RET`, `LDR/STR/LDP/STP`) into `translate_insn_body`'s primary `FIELD(insn, 28, 25)` switch, calling the full `dbt_tier0_base_defined` whitelist only on rare/extended opcodes.
  3. Build the core DBT C files as a single unity unit (or enable ThinLTO / move hot inline decoders to `dbt_internal.h`) in `core/engine/build.rs`.
- **Estimated savings**: **~55–85 ms Parent** (**~90–140 ms All Threads**).
- **Constraints and risks**: Preserve exact Tier 0/Tier 1 whitelist parity and `konst`/`affine` invalidation semantics (especially for `SP`/`XZR` and writeback memops). Validate with existing 32-bit opcode parity tests and full block-output comparison.

#### P5. Cold Table, Template Store/Fetch, and Page-Fault Optimizations *(P5-a landed in `a8cbed52`; P5-b pending)*

- **Status**: P5-a (items 1–3 below) implemented and verified in `a8cbed52` with three `perf`-driven refinements: 1-word blocked 256 KiB `d->table_bloom` (single cache line per query/insert) + write prefetch inside `dbt_lookup_seq` on Bloom miss, separate L2-resident 1 MiB `templates.bucket_tags` (4-bit Bloom signature) + write prefetch on cold miss, and ELF pre-sizing capped at `2^16` slots (`1 MiB` / `49,152` blocks; `2^19` regressed L2 locality and page faults). P5-b (item 4, THP/prefault evaluation) remains pending for Wave 4.
- **Targets**: `dbt_template_store` (`53/79 ms`), `dbt_link_block` (`41–46/70–82 ms`), `dbt_template_fetch` (`23/50 ms`), `table_rebuild` (`15/27 ms`), and kernel page faults (`104/208 ms` total across `templates.arena`, `sync_written` RX pages, and `d->cache` RW pages).
- **Locations**: `core/engine/src/c/dbt_cache.c` (`dbt_link_block` L257, `table_rebuild` L306, `dbt_table_insert` L329, `dbt_template_fetch` L1795, `template_alloc` L1858, `dbt_publish_template` L2176, `dbt_template_store` L2194), `core/engine/src/c/dbt.c` (`appine_dbt_reserve_table` L3535).
- **Design**:
  1. **L2-resident PC Bloom filter for `d->table` (128–256 KiB)**: With 75.9% of `dbt_link_block` target probes missing during cold startup, a 2-hash Bloom filter (`~7%` false-positive rate at 300k blocks, cleared on flush) rejects ~93% of misses in L2 cache instead of chasing random 16 MiB `d->table` DRAM lines. Also accelerates cold misses in `dbt_run`.
  2. **16-bit bucket tag filter on `templates.buckets` + lock-free `template_alloc` + fused store**:
     - Maintain `uint16_t bucket_tags[1 << 19]` (1 MiB demand-paged, OR'd with a 16-bit PC hash on publish, cleared on arena reset). `dbt_template_fetch` checks `bucket_tags[idx]` before acquiring a shard mutex or walking `templates.arena`, rejecting >99.9% of cold hash-bucket collisions.
     - Replace `templates.arena_lock` mutex (`481k` acquisitions) in `template_alloc` with an atomic CAS on `templates.used` (callers already hold a shard lock that excludes `dbt_template_lock_all`).
     - In `dbt_template_store`, skip `template_find` whenever the bucket is empty or misses `bucket_tags`.
  3. **ELF-size-based `d->table` pre-sizing on cold start**: When mapping a large `PROT_EXEC` ELF text segment (`> 16 MiB`, e.g., `libxul.so`) with no `.dbt` cache, call `appine_dbt_reserve_table` with a capped estimate (e.g., `text_bytes / 300`, capped at `2^19` slots) to eliminate 6–8 mid-startup `table_rebuild` doublings.
  4. **Page-fault amortization (evaluate with strict RSS gate)**: Benchmark `MADV_HUGEPAGE` on 2 MiB chunks of `templates.arena` (`26/38 ms` demand-zero faults) and chunked `MADV_POPULATE_READ` on newly written RX code-cache regions (`31/56 ms` first-touch RX faults inside `sync_written`'s `ic ivau`). Keep only sub-changes that preserve Android `RssAnon` budgets.
- **Estimated savings**: **~60–90 ms Parent** (**~100–150 ms All Threads**).
- **Constraints and risks**: Keep Bloom filter and `bucket_tags` memory ordering consistent with shard locks and flush resets; verify `RssAnon` and `POST_TRIM VmRSS` on both Linux and Android before adopting THP/prefault hints.

#### Combined Phase 1 Projection

Because P1–P5 target largely disjoint stages (barrier/dispatch, scanning, group planning, instruction decode/emit, and table/template/fault overhead), combining all five proposals is **estimated to save ~300–450 ms on Parent** (`2,014 ms -> ~1.55–1.70 s` on Colima ARM64, closing **~39%–58%** of the empty-`.dbt` gap, or roughly **1.5–2.5 seconds** on mobile ARM64 hardware) with bit-identical generated code.

---

### Phase 2: Multi-Core Architectural Lever (Demand-Driven Frontier Pre-Translation)

- **Rationale**: Even after Phase 1, live translation remains a substantial fraction of empty-cache startup while 85%–90% of sibling cores sit idle.
- **Trigger scope**: Only activate for large immutable ELF mappings (`> 8–16 MiB` `.text`) when no `.dbt` disk cache exists.
- **Mechanism**:
  1. During live translation/batch installation, the main thread pushes newly discovered untranslated high-confidence frontier targets (`BL` callees, return pads, unconditional `B` targets, which empirically hit at **99.9%**, and optionally linear fallthroughs at **84.2%**) into a bounded lock-free ring buffer (e.g., 2,048 entries; drop on full).
  2. 1–2 background worker threads translate directly from immutable `Arc<HostRegion>` (`FileMap` backing, touching neither guest `Mmu` nor `shootdown_users`) and publish into `templates.arena` using P5's lock-free allocator.
  3. Milliseconds later, when the main thread reaches those PCs, it hits `templates.arena` and installs them via the existing `collect_template_batch` fast path.
- **Engineering constraints**:
  - Snapshot `ro_immutable` mappings so `.rodata` constant folding stays consistent with foreground translation, and avoid contention on `d->lock`, `d->shared`, and `d->memops`.
  - Add mobile big.LITTLE backpressure: bound queue depth, pause workers when main-thread miss rate drops below threshold or memory pressure rises, and shut workers down once startup settles.
- **Sequencing**: Higher implementation and lifecycle complexity than Phase 1. Re-profile empty-cache startup after Phase 1 lands to confirm the remaining translation budget justifies Phase 2.

---

## Evaluated and Ruled-Out (Anti-Pareto) Directions

The following candidates were tested against empirical measurements and rejected as non-Pareto:

1. **Fast "unoptimized" Tier 1 mode (disabling memop grouping or forward-branch folding on cold start)**:
   - *Why rejected*: Grouping eliminates **54.0%** of memory checks (`1.78M / 3.30M`), and Wave 5b in `docs/firefox-gui-perf.md` proved forward-branch folding cuts guest startup execution by `-179 ms` while cutting code bloat by `-28.4%` (preventing 4/5 mid-startup 128 MiB flushes). Dropping these passes saves ~130–160 ms of translation at the cost of ~250–400 ms slower execution, mid-startup flushes, and degraded persisted `.dbt` caches.
2. **Speculative pre-translation of taken conditional branch targets**:
   - *Why rejected*: Replay of `libxul.so.dbt` in startup order shows only a **34.9%** hit rate (`146k` hits vs. `273k` wasted blocks). This confirms Wave 3 #7's budget caps (`4 MiB` / `8,192` blocks) and restricts Pareto-safe batching/prefetching to unconditional targets (`99.9%`) and bounded linear fallthroughs (`84.2%`).
3. **Blind linear AOT sweep of the full 105 MiB `libxul.so` `.text` section on cold start**:
   - *Why rejected*: Firefox startup touches only ~20% of `.text`. Blind linear translation wastes ~80% CPU/battery and overflows the 512 MiB `templates.arena`.
4. **Disabling trace-profiling trampolines during cold start**:
   - *Why rejected*: `dbt_trace_trampoline` measured only **4 ms Parent (0.2%) / 11 ms All Threads** during empty-cache startup. Disabling it saves negligible time while forfeiting first-run hot-trace promotion.
5. **Eliminating `goto retry_prepare` on `.rodata`-folded blocks**:
   - *Why rejected as a headline item*: Only **2.7%** of blocks (`8,107 / 301,832`) fold `.rodata`, capping the total potential gain at ~10–14 ms. Worth keeping only as a minor cleanup if `prepare_block` is touched anyway.

---

## Recommended Implementation Roadmap

| Wave | Status | Proposals | Parent Gain (Est. / Measured) | Risk & Scope |
|---|---|---|---|---|
| **Wave 1** | **Landed (`a8cbed52`)** | **P2** (`scan_block` / `try_inline_leaf_bl` fast paths) + **P5-a** (`d->table` Bloom filter, ELF pre-sizing, `templates.buckets` 16-bit tags, lock-free `template_alloc`) | Est. ~110–150 ms; **measured `-70.0 ms` `window`, `-90.2 ms` med / `-111.1 ms` mean `ready` (`6/6` wins)** | Localized changes, bit-identical codegen, lowest risk |
| **Wave 2** | **Implemented** | **P1** (`collect_prep_batch` live unconditional + pure-diamond batching + `verified_immutable` `valid_prep` bypass) | Est. ~90–140 ms (incl. fallthrough); **measured `-8.0 ms` med / `-12.3 ms` mean `window`, `-22.2 ms` med / `-16.3 ms` mean `ready` (`5/6` wins; `-21` to `-42 ms` across 16 alternating pairs), `exits_chain -31.7%`** | Reuses `install_batch` and `dbt_sync_all`; zero flushes, zero block bloat, bit-identical codegen |
| **Wave 3** | Pending | **P3** (`stolen_mask`, `uses_t2` pruning, `dbt_plan_group` early-outs) + **P4** (`konst`/`affine`/`tier0` decode fusion + C unity/inlining) | Est. ~100–160 ms | Requires Tier 0/1 opcode parity checks and block-level byte-equivalence verification |
| **Wave 4** | Pending | **P5-b** (THP / RX prefault evaluation under RSS gate) + **Phase 2** (demand-driven background frontier pre-translation, gated on post-Wave-3 re-profile) | Further cuts residual live translation | Requires multi-core backpressure and Android RSS/power validation |

---

## Wave 1 Results (`a8cbed52`: P2 + P5-a)

### End-to-End A/B and Verification

Alternating uninstrumented A/B runs on VM-local ext4 (`/ltp`, Firefox `160.0-r0`, warm profile `/tmp/ff-w5-p2`):

| Scenario | Baseline (`f4140be4`) | Wave 1 (`a8cbed52`) | Delta |
|---|---:|---:|---:|
| **Empty `.dbt` `window`** (6x alternating) | med `1,657.4 ms` (mean `1,662.1 ms`) | med **`1,587.5 ms`** (mean **`1,588.7 ms`**) | **-70.0 ms med / -73.4 ms mean (`6/6` wins)** |
| **Empty `.dbt` `ready`** (6x alternating) | med `2,045.5 ms` (mean `2,066.5 ms`) | med **`1,955.4 ms`** (mean **`1,955.4 ms`**) | **-90.2 ms med / -111.1 ms mean (`6/6` wins)** |
| **Standalone P2 empty `.dbt` `ready`** (4x alternating) | med `2,023.6 ms` | med **`1,964.4 ms`** | **-59.2 ms (`4/4` wins)** |
| **Warm `.dbt` `window` / `ready`** (4x separate-cache alternating) | `1,015.1 ms` / `1,240.7 ms` (mean `1,252.4`) | **`1,011.2 ms`** / `1,245.3 ms` (mean **`1,245.5`**) | Zero regression (`0/4` flushes, `POST_TRIM` `38.7–41.2 MiB`) |
| **Interactive** (2x alternating) | `SMALL 59.9`, `FULL 29.75`, `SCROLL 59.8 fps` | `SMALL 59.9`, `FULL 29.78`, `SCROLL 59.75 fps` | Zero regression |
| **`appine-bench` Tier 1 geomean** | `~1.39–1.41x` | **`1.41x`** (`sha256 1.07x`, `crc32 1.01x`) | Zero regression |

- **Bit-identical codegen**: Comparing all 49 `.dbt` images generated by baseline vs. Wave 1 confirmed **417,372 / 417,372 common blocks byte-identical (0 diffs)** after masking ASLR-relative `t->scratch` offsets at relocation sites.
- **Correctness**: `appine-engine` (219 tests, incl. new `leaf_reject_cache_invalidation_and_unmapped_page_safety` and `table_bloom_elf_reserve_park_revive_and_lockfree_templates`), `appine-kernel dbt_cache` (26 tests), and `appine-lockstep --iterations 1000000` (50M+ iterations, 0 diffs) all passed.

### Unbiased `perf` Profile After Wave 1 (Empty `.dbt`, All Threads)

Targeted symbols dropped by **-165 ms (-39.6%)** across all threads while startup `RssAnon` dropped from `560.9 MiB` to `541.8 MiB`:

| Symbol (All Threads Self CPU) | Baseline (ms) | Wave 1 (ms) | Delta |
|---|---:|---:|---:|
| `scan_block` | 150 | **72** | **-78 ms (-52%)** |
| `dbt_link_block` | 75 | **34** | **-41 ms (-55%)** |
| `dbt_template_fetch` | 58 | **15** | **-43 ms (-74%)** |
| `dbt_run` | 65 | **55** | **-10 ms (-15%)** |
| `el0_da` (page faults) | 43 | **35** | **-8 ms (-19%)** |
| **Combined targeted symbols** | **417** | **252** | **-165 ms (-39.6%)** |

Remaining top non-JIT hotspots after Wave 1 (all threads self CPU): `dbt_plan_group` (`167 ms`), `sync_written` (`155 ms`) + `__pi_caches_clean_inval_pou` (`40 ms`), `dbt_translate_insn` (`110 ms`), `prepare_block` (`76 ms`), `scan_block` (`72 ms`), `dbt_run` (`55 ms`), `dbt_decode_memop` (`41 ms`) — confirming Wave 2 (P1) and Wave 3 (P3+P4) as the dominant remaining levers.

### Empirical Refinements and Rejected Sub-Variants in Wave 1

1. **ELF pre-sizing capped at `2^16` slots (`1 MiB`), not `2^19` (`8 MiB`)**: Pre-sizing `d->table` directly to `2^19` slots regressed `dbt_table_insert` by `+21 ms` and `el0_da` by `+16 ms` by evicting early inserts from L2 and spraying demand-zero page faults across smaller child processes. Capping at `2^16` (`49,152` blocks) immediately activates `d->table_bloom` (`>= 2^14`), skips 4 early doublings, and preserves L2 locality.
2. **Separate 1 MiB `templates.bucket_tags` outperformed pointer-tag packing by `40 ms`**: Packing the 16-bit Bloom tag into the unused top 16 bits of the 4 MiB `templates.buckets[]` pointer array saved 1 MiB of demand-paged memory but caused L2 misses (`dbt_template_fetch` `15 -> 35 ms`, `dbt_template_store` `11 -> 31 ms`, `+40 ms` regression). Keeping `bucket_tags` as a compact L2-resident 1 MiB array reclaimed via `MADV_DONTNEED` on reset/trim proved strictly faster.
3. **Cold-miss write prefetches are required alongside Bloom/tag filters**: Skipping `d->table` on a `table_bloom` miss without prefetching merely deferred the DRAM miss into `dbt_table_insert` under `d->lock` (`9 -> 30–40 ms`). Issuing `__builtin_prefetch(&table->slots[...], 1, 1)` inside `dbt_lookup_seq` (and `&buckets[idx]` on `bucket_tags` cold miss) overlaps the DRAM fetch with `prepare_block`.
4. **Never cache unmapped/non-exec page misses in `leaf_reject`**: Demand-paged `fault_in` maps pages without bumping `d->inval_seq`, so caching `!cur` rejections in `try_inline_leaf_bl` would break bit-identical codegen after the callee page faults in.

---

## Wave 2 Results (P1: Live Batching + `verified_immutable`)

### End-to-End A/B and Verification

Alternating uninstrumented A/B runs on VM-local ext4 (`/ltp`, Firefox `160.0-r0`, warm profile `/tmp/ff-w5-p2`), comparing Wave 1 (`e2b65f51`) vs. Wave 2 (P1):

| Scenario | Wave 1 (`e2b65f51`) | Wave 2 (P1) | Delta |
|---|---:|---:|---:|
| **Empty `.dbt` `window`** (6x alternating) | med `1,573.1 ms` (mean `1,578.4 ms`) | med **`1,565.1 ms`** (mean **`1,566.1 ms`**) | **-8.0 ms med / -12.3 ms mean (`5/6` wins)** |
| **Empty `.dbt` `ready`** (6x alternating) | med `1,955.4 ms` (mean `1,952.4 ms`) | med **`1,933.2 ms`** (mean **`1,936.1 ms`**) | **-22.2 ms med / -16.3 ms mean (`5/6` wins)** |
| **Empty `.dbt` `exits_chain` / `traces` / `flushes`** | `~505.7k` / `48–53` / `0/6` | **`~345.2k`** / **`63–69`** / **`0/6`** | **`-160.5k` (`-31.7%`) chain exits, +32% traces, 0 bloat** |
| **Warm `.dbt` `window` / `ready`** (4x separate-cache alternating) | `1,018.6 ms` / `1,247.1 ms` (mean `1,252.3`) | `1,019.1 ms` / `1,255.9 ms` (mean `1,254.0`) | Zero regression (`0/4` flushes, `exits_chain -5.2%`, `POST_TRIM` `38.0–39.7 MiB`) |
| **Interactive** (2x alternating) | `SMALL 60.15`, `FULL 29.10`, `SCROLL 59.75 fps` | `SMALL 60.15`, `FULL 29.08`, `SCROLL 59.60 fps` | Zero regression |
| **`appine-bench` Tier 1 geomean** | `1.41x` | **`1.41x`** (`sha256 1.07x`, `crc32 1.02x`) | Zero regression |

*(Across all 16 empty-`.dbt` alternating pairs collected during Wave 2 evaluation — 6x `v2` + 4x `v2` + 6x `final` — P1 won `14/16` pairs by `-21` to `-42 ms` median `ready` with `0/16` flushes and zero block-count bloat, bringing cumulative empty-`.dbt` startup from `2,045.5 ms` down to `~1,933 ms`.)*

- **Bit-identical codegen**: Comparing all 35 common `.dbt` images generated by Wave 1 vs. Wave 2 confirmed **384,654 / 384,654 common blocks byte-identical (0 diffs)** after masking ASLR-relative routine branch offsets at relocation sites.
- **Correctness**: `appine-engine` (220 tests, incl. new `live_batch_translation_and_verified_immutable_safety` covering pure folded diamonds, `B`/`BL` batching with 0 chain exits, folded early-terminator non-speculation, precise unmapped faults, non-immutable boundaries, cross-page invalidation, oversized `> 4096`-word batch chains, anonymous template `verified_immutable` reuse/revocation, and 4-thread `!alone` flush/invalidate races across Default and Go register sets), `appine-kernel dbt_cache` (26 tests), and `appine-lockstep --iterations 1000000` (50M+ iterations, 0 diffs) all passed.

### Unbiased `perf` Profile After Wave 2 (Empty `.dbt`, Startup Window)

Startup-sliced (`[t_first_guest, t_first_guest + ready_ms]`, `flushes = 0` on both, `575.7k` vs `575.5k` blocks):

| Symbol (Self CPU) | Wave 1 All / Parent (ms) | Wave 2 All / Parent (ms) | Delta All / Parent (ms) |
|---|---:|---:|---:|
| `sync_written` | 147 / 84 | **106 / 65** | **-41 / -19 (-28% / -23%)** |
| `valid_prep` | 24 / 17 | **12 / 6** | **-12 / -11 (-50% / -65%)** |
| `memcmp` | 22 / 11 | **8 / 2** | **-14 / -9 (-64% / -82%)** |
| `dbt_run` | 43 / 23 | **40 / 18** | **-3 / -5 (-7% / -22%)** |
| `filter_batch_candidates` (new) | 0 / 0 | 19 / 13 | +19 / +13 |
| **Combined targeted user symbols** | **236 / 135** | **185 / 104** | **-51 / -31 (-21.6% / -23.0%)** |

Remaining top non-JIT hotspots after Wave 2 (all threads self CPU): `dbt_plan_group` (`126 ms`), `sync_written` (`106 ms`), `dbt_translate_insn` (`97 ms`), `prepare_block` (`69 ms`), `scan_block` (`45 ms`), `el0_da` (`41 ms`), `__pi_caches_clean_inval_pou` (`41 ms`), `dbt_run` (`40 ms`), `dbt_decode_memop` (`36 ms`) — confirming Wave 3 (P3+P4) and Wave 4 (P5-b RX/THP faults + Phase 2) as the dominant remaining levers.

### Empirical Refinements and Rejected Sub-Variants in Wave 2

1. **Live linear fallthrough (`ft1` recursive `K=8` and `v3` 1-hop `64 MiB`-capped) rejected as anti-Pareto**: Unlike template materialization (where a wasted block costs only `memcpy`), live-translating wasted fallthrough blocks (`~15.8%` miss per hop, compounding to `~70%` waste at depth 7) costs 2–3x more CPU than the single saved barrier and pushes Parent's ~120 MiB cold code cache over the 128 MiB cliff (`ft1`: `4/4` runs hit `flushes=1`, `+74k–110k` blocks, `+10 MiB` `.dbt`, `+20–40 ms` regression; `v3`: `1/4` runs hit `flushes=1`, `+14k` blocks, slower than `v2`). Restricting live batching (`collect_prep_batch(..., false)`) to strictly unconditional chains (including pure folded `if/else` diamonds with `!has_early_term` and zero stub links) achieves `-31.7%` `exits_chain` with `0/16` flushes and zero block bloat.
2. **`perf annotate`-driven removal of 48 ms batch-filter/follow overhead**: Initial `ft0` added `35 ms` in `filter_batch_candidates` (per-candidate binary searches in `immutable_source_contains`, `find_memop`, `in_shared` plus 10 KiB striding across `t->prep[0..7].pc`) and `13 ms` in `prep_follow_targets` (re-scanning `p->words` in `dbt_block_has_cond_branch`). Precomputing `follow_kind` (`PREP_FOLLOW_UNCOND`) in 1 cycle inside `prepare_block`, caching the validated `text_source` range `[hint_lo, hint_hi)` and `[m->ops[0].pc, m->ops[n-1].pc]` memop bounds, hoisting `shared`/`bloom`/`nparked`, and checking a 64 B stack `batch_pcs[]` cut `prep_follow_targets` to `0 ms` and `filter_batch_candidates` by `-57%`.
3. **Why live batching saved ~22–42 ms rather than the ~90–140 ms upper projection**: The upper projection assumed recursive linear fallthrough (`-59%` syncs) and proportional scaling of kernel RX page faults (`__pi_caches_clean_inval_pou`). In practice, first-touch RX faults occur once per newly written 4 KiB page regardless of batching (addressed by Wave 4 P5-b), and only unconditional chains (~32% sync/exit reduction) are flush-safe for live translation.

### Verification Criteria (Per Wave)

1. **Correctness**: Full `engine` unit tests, Tier 0/Tier 1 opcode parity tests, and `appine-lockstep` pass with zero regressions. Waves 1 and 3 must produce byte-identical translated blocks on the existing corpus.
2. **Performance**: Controlled alternating A/B runs of `ff-bench-prof` on VM-local ext4 covering both empty `.dbt` startup (`window`, `ready`, `flushes`, `VmRSS`/`RssAnon`) and warm `.dbt` startup + `INTERACTIVE` (`FULL_ANIM`, `SMALL_ANIM`, `SCROLL`), plus unbiased `perf` re-profiling after each wave.
3. **General workloads**: `appine-bench` geomean and process-spawn microbenchmarks show zero regression (and ideally measurable improvement on cold-compile/cold-script workloads).
