# Tier 1 dynamic binary translator (engine/dbt) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: engine/dbt"`
>
> Last distilled: 2026-12-20 (HEAD = 3870be97)
>
> Decisions on engine/dbt made before it was split from engine keep their `engine` tags and live in `.agents/decisions/engine.md`: D6–D10, D13–D16, D18, D23, D25, D27–D29, and the Tier 1 halves of D2, D5, D17, D20, D22 and D24.

## Constraint index (compressed active decisions)

> Full text of D2–D20: `git show 408a94cd4ca8d1c91fe5bcf3b07b1cec5f7253f2:.agents/decisions/engine/dbt.md`
>
> Full text of D21–D30: `git show 89ba8a770027e4ed9a8ee508d3a42604139b5add:.agents/decisions/engine/dbt.md`

- **D2** — `docs/dbt-memop-extensions.md` tracks the Tier 1 memop baseline, prioritized directions and profiling checklist and must be re-verified against `.agents/maps/engine/dbt.md` and `loader.rs` before implementing deferred directions (30e42030)
- **D3** — `emit_routines` provides shared in-cache same-page helpers for `memset`, overlap-safe `memcpy`/`memmove` (`n >= 32`), 8-byte `memcmp` (`n >= 8`) and SWAR `memchr` (`n >= 1`, including `SIZE_MAX`) while `exec_memop` scans up to 64 MiB and verifies read/write access before no-copy shortcuts, requiring `emit_routines < MAX_BLOCK_WORDS` and synchronized 4-bit `TO_*` tags and `X0`–`X9` scratch slots across Default and Go register sets (7438389e, 849bf98a)
- **D4** — `docs/llama-cpp-cpu-perf.md` drives `llama.cpp` CPU optimizations from profiling data (verbatim `YIELD`/grouping, split fast-loop phases, elevated 2 MiB STLB), and assumptions from Apple Silicon Linux VM Qwen2.5-0.5B runs should be re-profiled on larger models and mobile cores (9542b3db, f1142ce8, 3098de19, 681b4572)
- **D5** — Tier 1 emits `YIELD` verbatim, raises `MAX_BLOCK_INSNS` to 256 (32 B bitfield blocks, 4096-word / 96 MiB limits unchanged), widens grouping to 8 slots / 32 members with depth-1 affine aliases, stolen-register bases, matching `M_REG` accesses and aligned SP-led groups, requiring strict register-kill, SP-alignment, 24-bit offset and 32-bit `UXTW` wrap guards across Default and Go register sets (011b7445)
- **D6** — Single-block constant-stride self-loops (including cross-4 KiB-page loops with exact page-1 invalidation) compile NZCV-free strip-mined native fast loops (pre-split `engine/dbt-opt`, <=7 roots, <=16 streams, <=6 pinned stolen GPRs, `nwatch == 0`, `KICK_BUDGET = 12,288`); guard alias, NZCV, bound-overflow, borrowed-register, SP-alignment and page-1 invalidation checks and clear `nogroup_count`/`strikes` on unkept `appine_dbt_free` flushes (49585f4e, 669f3edb, 2ce97315)
- **D7** — Leaving 4 KiB inline hits unchanged, `emit_fill` stops at L2 `PTE_SUPER` to fill `stlb` and batch-prefill up to 8 sequential 4 KiB slots, `emit_fast_loop` probes `stlb` for 2 MiB runways with 34-bit reciprocal division and `MUL` register strides, and `memop_check_range`/`exec_memop` step up to 2 MiB; keep `MUL` overflow, reciprocal rounding, TBI, watchpoint and superpage-demotion edges verified across Default and Go register sets (42d49fc0)
- **D8** — Tier 1 C sources are split into flat sibling `dbt*.{c,h}` translation units using `dbt_`-prefixed cross-unit symbols, `static inline` hot helpers in `dbt_internal.h` and `#ifdef DBT_SUPPORTED` guards on helper units so non-ARM64 host builds stay warning-free (cc72b093, b38371ff)
- **D9** — `patch_stub` patches `LINK_AT_ENTRY` stubs lock-free via CAS while conditional-branch relinks queue up to 29 per thread (`pending_relinks`) and drain under `d->lock` with `dbt_sync_all` after checking `retire_gen` and ownership; never lazily publish conditional patches and bump `retire_gen` under `d->lock` on every rewrite or recycle (849bf98a, 99b74cef, b38371ff)
- **D10** — Retire matching parked blocks on insertion and verify no current table entry exists before reviving a block, keeping fallback statistics on the instance so independent translators cannot race (849bf98a)
- **D11** — Search the 64 grouping strike slots by leader on the cold ungroup path, reusing vacant slots before FIFO eviction and testing alternating leaders against one live instance (9163f493, 9951951a)
- **D12** — Memory pressure detaches free and thread instances under the pool lock, releases them outside it, then trims templates (acquiring template shards in ascending order before the arena lock) and unused code views (567ff786, ab417943)
- **D13** — Tier 1 applies arm64 TBI0 via `emit_untag_pc` at `d->lookup` entry, `dbt_run` entry and `exec_memop` returns (not inline jump-cache probes or `d->rs_miss`), leaving untagged hits at zero overhead while keeping tagged `X30` returns intact and popping shadow-stack entries with `untag_pc(c->x[30])` (6a979929, 8a839900, b38371ff)
- **D14** — `emit_fill` probes `cpu->stlb` (`tag_write` on writes; `tag_read` plus branchless `w_mask` derivation on reads) before walking L0–L2, requiring strict `stlb` tag layout, `w_mask` and superpage demotion/flush ordering (a1fe8a19)
- **D15** — Shared routines skip unchanged `msr fpcr` via NZCV-free `eor`+`cbz`, and `reads_rd` plus `static inline simd_dp_operands` elide write-only stolen `Rd` loads (keeping `emit_operands`/`emit_fast_operands` separate, `t2_group = -1` on `nmap == 3`, and `reads_rd = true` on every DP/SIMD op that reads `Rd`) (d2eb8398, e6ba682e)
- **D16** — Blocks touching FP/SIMD emit a 2-word `d->load_fp` check (`dbt_fp_loaded` + `nwatch` sharing the pre-`tlb` slot at `TLB_OFF = 480`) and `dbt_run` probes `t->jc` before `dbt_table_lookup` when `patch_site == NULL`; every FP op must match `insn_uses_fp` and every exit bypassing `d->exit` must clear `dbt_fp_loaded` (051ce718)
- **D17** — Tier 1 eagerly links inline `R_CHAIN`/`R_CHAIN_FWD` stubs, pre-translates up to 2 multithreaded same-page branch targets, shares `d->ret_miss`, widens `GROUP_SPAN` to 2048 B, inlines common sysregs (`DIT`, ID/CTR, masked `FPSR`) and 64/128-bit `LDXP`/`STXP` (keeping `appine_sync_dit` on Tier 0 steps/exits), and fast-paths ARMv8.0 encodings in `dbt_tier0_base_defined` in exact parity with `interp.c` (d0a0c71c)
- **D18** — Strip-mined fast loops cover 32-bit `M_REG` wrap clamps, backward strides, shifted-`ADD` (`sym_pidx`) pointers, `u_bits`-bounded LUTs, up to 4 early exits, `while`/`ADDS`/`TBZ`/`TBNZ` loops, `ADR`/`ADRP`/single-page `M_LITERAL`s and a 4096-iteration `KICK_BUDGET` cap (pre-split `engine/dbt-opt`); guard side-exit alias equality, `ctrl_idx` `CMP` checks, 32-bit wrap and backward upper-page straddles (b19afd83)
- **D19** — Core DBT units share zero-overhead `static inline` helpers (`emit_msr_if_changed`, plain-indexed `emit_jc_probe`, `dbt_is_ldar_stlr`, `dbt_is_ldapr`, `dbt_is_nogpr_ctrl`) in `dbt_internal.h` without altering emitted instructions or `dbt_loop.c` cross-slice contracts (9cb9d455)
- **D20** — In-cache memop helpers add strictly NZCV/FP-free 2 MiB `stlb` fallbacks capped at 4 KiB (`MEMOP_COPY_SUPER_MAX_SHIFT = 12`) for copies/fills and 64 KiB (`MEMOP_SUPER_MAX_SHIFT = 16`) for comparisons/scans and accelerate `strlen`, `strcmp` and `strncmp` (`TO_COUNT = 14 <= 16`, keeping `MEMOP_COPY_SUPER_MAX_SHIFT` synced with `memmove` overlap and SWAR boundary clamping) (fc34ad74)
- **D21** — Strip-mined fast loops emit live dual-page split LUT bodies (`TBZ #12`, natural alignment, `UXTB`/`UXTH` bounds, 3 borrowed regs), `FL_SENTINEL` loops and forward-only internal skips (pre-split `engine/dbt-opt`) while `dbt_group.c` tracks affine `ADDS`/`SUBS` (`rd < 31`); keep split alignment, sentinel unshifting, header `CMP` snapshotting and stolen-base `LDP` aliasing verified across Default and Go register sets (afe1754c)
- **D22** — Multithreaded block installs unlock `dbt_sync_all()` with acquire/release `inval_seq` and MMU revalidation (retaining the `alone` single-lock fast path) while `appine_cpu_new()` appends a demand-paged `mmap` jump-cache tail with address-bound ownership markers and tail cookies (falling back to guarded Tier 0 for ABI-sized caller CPUs) (3e3e36d4)
- **D23** — `dbt_disk.c` implements the `"APPDBTC1"` serialized clean-template format (128-bit build/runtime fingerprints, XXH64 checksum, `from_trusted_storage`, guarded guest verification, exact `in_shared_range`, single-sync bulk prewarm, monotonic `export_source`, arena-free `merge`); keep host ABI/codegen changes reflected in `build.rs`/`appine_dbt_cache_fingerprint` and preserve `inval_seq`/`had_peers` (b661cf60)
- **D24** — `dbt_disk.c` batches multi-source counts in `source_block_counts` (sorted-disjoint binary search + hint) and scans `d->page_head` buckets in `has_source_blocks` for `<= 256`-page live or parked shared sources; keep `d->page_head` and `tag == 0` invariants synced across insert, compact, invalidate and recheck (2405d40e, 3ee1d569)
- **D25** — Unlocked disk-cache tests in `core/engine/tests/dbt/disk.rs` isolate guest PCs (`0x50_0000`, `CODE + 0x1400`/`0x1500`) to avoid `TEMPLATES_PER_PC = 4` eviction races with `dbt.rs`; new unlocked DBT tests must avoid those addresses or take `lock_pool()` (16281f69)
- **D26** — `dbt_trace.c` records confirmed closed loops (`tb->is_loop`, `BL`/`RET` inlining, `trace_confirm_loop`, rejecting inner `fast_loop`s) compiled through Tier 1's canonical ABI into `d->traces` (`TRACE_MAX = 1024`, retained across pool return, excluded from templates/disk/parking; pre-split `engine/dbt-opt`); keep `d->traces` synced across move, retire, invalidate, `drop_private` and `dbt_recheck` (285505b0, d3192cb7, d5a7dd75)
- **D27** — Runtime trace profiling uses 1024-slot 4-way `d->prof` (`TRACE_TRAMP_MAX = 32,768`, 64 B `NOP`-bypass trampolines at `TRACE_HOT_SHIFT = 12`, `LINK_NO_PROF`, direct `orig_target` past `sites[8]`) and `dbt_disk.c` emits 512-slot prewarm trampolines (pre-split `engine/dbt-opt`; direct-mapped prewarm hashing superseded by `engine/dbt-opt` D2); keep `tramp[0]` CMODX bypass sound under `d->nthreads <= 1` and `d->prof_tramps` non-zero across pooling until flush (285505b0, d3192cb7, d54b3f11, 821f5ae8, 58058865, d5a7dd75)
- **D28** — Closed-loop traces hoist up to `TRACE_HOIST_MAX = 6` loop-invariant base groups into an NZCV-free pre-header (`cpu->dbt_groups[0..5]`, `R_UNGROUP` at `head_pc`, internal kick at `code + loop_off`; pre-split `engine/dbt-opt`; single-window `reg_plan[32]` superseded by `engine/dbt-opt` D2); keep `trace_collect_hoist_cands` write tracking complete and `dbt_retire_flush` patching `code[loop_off]` (23948797)
- **D29** — Warm-pool retention (`POOL_KEEP_MAX_BLOCKS = 262,144`, `POOL_KEEP_WORDS = 64 MiB`) is decoupled from `.dbt` disk-image `KEEP_MAX_BLOCKS` limits so large pooled spaces stay warm while still respecting `POOL_KEEP_WORDS` eviction (58058865)
- **D30** — Tier 1 applies ABI-preserving single-block optimizations (zero-offset refill sink, write-through `tmp_guest[2]`, constant `BR`/`BLR`, LSE `CASAL`, non-exclusive atomic untag drop, `tbnz #0` alignment, `DC ZVA` `in_granule`, `MOVN`/`ORR` immediates, `enc_and_80s` SWAR, constant grouping, `_Alignas(64)` `appine_dbt` + atomic `flush_flags`, widened `dbt_tier0_base_defined`, vectorized XXH64); guard every `tmp_guest[2]` invalidation boundary and `dbt_tier0_base_defined` parity (2c2bd7fe)

## Active (full detail)

### D1: Tier 1 dynamic binary translation core has a dedicated module excluding cache/disk and high-level optimizers

- **What**: `engine/dbt` owns the Tier 1 single-block translator core, lowering/folding, inline soft-TLB/grouping, chaining, jump cache/return stack, dispatcher, memops, and pool/code-group lifecycle (`dbt.c`, `dbt_translate.c`, `dbt_group.c`, `dbt_routines.c`, `emit.h`, and `core/engine/tests/dbt{,/guest}.rs`, clearing the local exclusive reservation on kick and SVC exits and preserving it on code-invalidation exits), while the W^X code cache, lock-free jump table, templates, `"APPDBTC1"` disk images, and `tests/dbt/disk.rs` belong to `engine/dbt-cache`, strip-mined fast loops and hot traces to `engine/dbt-opt`, Tier 0/CPU state/fault guard to `engine`, and the soft-MMU to `engine/mmu`.
- **Why**: `engine/dbt.md` grew to 49,312 B (107.0% of one read) across 13 Tier 1 performance commits after its 2026-12-12 in-place condense, requiring splitting `dbt_cache.c`, `dbt_disk.c`, and `tests/dbt/disk.rs` into `engine/dbt-cache` to restore single-read headroom (`26,949 B` / `58.5%`).
- **Tradeoffs**: Pre-split Tier 1 decisions remain in `.agents/decisions/engine.md`, pre-split `engine/dbt-opt` and `engine/dbt-cache` decisions remain here, and shared `dbt_internal.h` declarations plus cache-emission and `dbt_try_fast_loop`/`dbt_trace_*` hook contracts span `engine/dbt`, `engine/dbt-cache`, and `engine/dbt-opt`.
- **Watch out**: High co-change between translation and cache/table code during DBT perf waves means cache-touching translation changes load both `engine/dbt` and `engine/dbt-cache` maps, keep `struct appine_cpu`/TLB/fault-guard contracts synced with `engine` and `engine/mmu`, and track the remaining confirmed source bug in `engine/dbt.md` (`sync_code_ranges` lacking a peer ISB/CMODX protocol for live `dbt_retire_flush`/`dbt_revive` rewrites).
- **Source**: e4d7bbe5, d1fc9715, f89d75eb, 5980ca1d, f4140be4

### D31: Memop, recheck, disk export, probe init and dirty-page tracking drop redundant walks and global locks

- **What**: Tier 1 removes eager `appine_cpu_init(t->probe, NULL)` on `dbt_zalloc` backing, adds single-span fast paths and zero-walk `appine_tlb_fill_from_pte` warming to `exec_memop`, makes `dbt_recheck` single-pass with cached `trusted`/`parkable` indices, shares 2 MiB `exec_span_view` across `block_matches`/`guest_matches` while hoisting `in_shared_range` in `verify_guest`, streams `!merge` `appine_dbt_export_source` under single-shard locks with an O(1) empty-arena exit, and switches `struct written::pages` to clamped signed `int32_t` with cached `dbt_host_page_shift()`.
- **Why**: Those hot maintenance and export paths still paid redundant page-table walks, 64-shard stop-the-world template locking, unnecessary zero-page faults and unsafe unsigned dirty-page accounting.
- **Tradeoffs**: Adds a dedicated `!merge` streaming path in `dbt_disk.c` alongside the existing merge batch exporter.
- **Watch out**: Keep `live == table_count - blocks_dead - nparked` exact across every block-state transition for `dbt_recheck`, and always pre-reserve `MAX_RECORD_BYTES` in `export_source_stream` before locking any template shard.
- **Source**: 0dbe5b03

### D32: Atomic `appine_dbt_unshare` demotes conflicting shared ranges and `APPINE_DBT_SOURCES` widens to 256

- **What**: `dbt.c` exposes `appine_dbt_unshare` (`DbtSpace::unshare` returning `UnshareResult::{Ok, FlushPending, OutOfMemory}` via shared `build_shared_ranges`, `shared_ranges_contains` and `retire_outside_locked`) to atomically shrink `shared_ranges`, advance `inval_seq` and retire outside tag-0 blocks and traces under one `d->lock`, and raises `APPINE_DBT_SOURCES` (`DbtSpace::SOURCES`) from 64 to 256 to match `CodeGroup::MAX_RANGES`.
- **Why**: Shrinking shared `CodeGroup` ranges must prevent new outside tag-0 translations and retire existing ones before conflicting code executes, while large multi-library workloads like Firefox need more than 64 parkable file sources for warm pool reuse.
- **Tradeoffs**: Adds ~16.5 KiB to each `struct appine_dbt` tail for 256 `sources`/`trusted`/`parkable` entries plus one new C/Rust FFI entry point.
- **Watch out**: Callers receiving `UnshareResult::FlushPending` must shoot down their own in-guest threads (`Mm::dirty = true`) so no thread enters conflicting code before `flush_world` clears unretired tag-0 blocks.
- **Source**: 38578d5c

### D33: Large-binary scaling widens the translation table, caps MT pretranslation, and adds cold-block fast paths and lazy template buckets

- **What**: Tier 1 widens `TABLE_BITS` to 20 (`TABLE_LIMIT = 786,432`, fixed 96 MiB `WORDS_LIMIT`), caps `pretranslate_cond_targets()` at `4 MiB` / `8,192` blocks, adds single-pass `scan_block()` fast-loop gating, 256-bit `nogroup_bloom[4]` helpers and a next-insn terminator early-out in `dbt_plan_group()`, lazily allocates `2^19` template buckets reclaimed via `MADV_DONTNEED` alongside monotonic `appine_dbt_template_generation()`, adds `PREWARM_HEADROOM_WORDS = 4 MiB` and `appine_dbt_image_entries()`, and retains `POOL_KEEP_WORDS = 64 MiB` / `POOL_KEEP_MAX_BLOCKS = 262,144` (with its interim 128 MiB `.dbt`, 96 MiB `DISK_MAX_HOST_BYTES`, 256 MiB `TEMPLATE_BYTES`, 393,216 `KEEP_MAX_BLOCKS` caps and anonymous-copy `.dbt` imports later superseded by D34 and D35).
- **Why**: Large multithreaded binaries like Firefox's `libxul.so` hit `TABLE_LIMIT = 393,216` mid-startup flushes, 32 MiB template-arena wipes, +51% speculative MT code-cache bloat and heavy cold-block translation overhead.
- **Tradeoffs**: Reserves demand-paged virtual address space for template storage (reclaimed on OOM trim), stops speculative MT pretranslation past 4 MiB / 8,192 blocks, and keeps warm-pool retention capped at 64 MiB to avoid idle RSS bloat.
- **Watch out**: Keep `scan_block()` synced with any future `dbt_loop.c` self-loop patterns, clear `nogroup_bloom` on every `nogroup_count` reset, and monitor resident template RSS on memory-constrained Android devices between `trim_dbt_pool()` calls.
- **Source**: ca867e02

### D34: Capacity-flushed blocks are retained with indexed invalidation, `from_disk` delta exports and 256 MiB / 512 MiB limits

- **What**: `flush_world()` retains 16 B `struct flushed_block` keys (`flushed_items`/`flushed_slots`, lazily `dbt_zalloc`'d) on pure capacity flushes alongside lazily allocated `flushed_page_head`/`flushed_page_next` buckets, a 32 KiB 2-hash `flushed_page_bloom`, min/max page bounds and `flushed_shared` range filtering for O(1)/bucket invalidation and `<= 256`-page `has_source_blocks` queries, adds 1-bit `from_disk` with `source_persist_counts`/`export_new_source` and 8-entry probe-gated import deduplication, removes `DISK_MAX_HOST_BYTES`, and raises `APPINE_DBT_DISK_MAX_BYTES` to `256 MiB`, `KEEP_MAX_BLOCKS` to `524,288` and demand-paged `TEMPLATE_BYTES` to `512 MiB`.
- **Why**: Capacity flushes during Firefox shutdown wiped ~180k startup `libxul.so` blocks before disk export, prior caps truncated the `Parent ∪ forkserver` union, and linear scans over ~400k flushed items during disjoint JIT invalidations caused ~400 ms interactive freezes.
- **Tradeoffs**: Capacity-flushed spaces retain ~14–18 MiB of temporary demand-paged metadata until pool return or explicit flush (0 B otherwise), and overlapping `>= INVALIDATE_MAX_PAGES` ranges remain on the linear fallback.
- **Watch out**: Every new invalidation path must prune `d->flushed_*`, revivals in `dbt_flushed_save_locked` crossing a 4 KiB page boundary must update `flushed_max_page`/`flushed_has_cross_page`/`flushed_shared`, `flushed_shared` relies on `d->shared`'s `older` chain staying live, and template eviction before exit safely drops affected flushed records from export.
- **Source**: df62dd86, 8de989ff

### D35: Zero-copy `MAP_PRIVATE` mapped `.dbt` images serve templates directly after single-pass streaming XXH64 import

- **What**: `dbt_disk.c` adds `appine_dbt_mmap_ro`/`appine_dbt_munmap_ro` and `CacheImageBacking::{Owned, Engine, Mapped}` (`DbtCacheImage::from_trusted_file`), indexes read-only mapped `.dbt` files in `templates.mapped[]` with `dbt_zalloc`'d 32-bit offset `slots[]`, conservative `[mapped_lo, mapped_hi)` pre-filtering, mapped-first `dbt_template_fetch` (`from_disk = true`) and dual-store `dbt_disk_find_template*` exports, validates and indexes off-lock in one 64 KiB L1-fused 4-lane `xxh64_stream` pass via `appine_dbt_import_mapped_templates` (publishing under `dbt_template_lock_all()` only on matching `templates.generation`), and unmaps detached images outside locks in `dbt_template_trim()` and `dbt_template_clear(false)` while leaving `mapped[]` untouched in guarded `dbt_template_clear(true)`.
- **Why**: Reading 175–177 MiB `.dbt` files into `Vec<u8>` and copying every record into the anonymous `templates.arena` caused ~170 ms main-thread stalls, double-pass validation and ~180 MiB of permanent `RssAnon` (~355 MiB peak) against Android LMK and `oom::app_memory`.
- **Tradeoffs**: Mapped images occupy file-backed `RssFile` plus a compact anonymous `slots[]` index (~4 MiB for 363k entries) until replaced or trimmed, evicting the oldest slot when `MAX_MAPPED_TEMPLATE_IMAGES` is exceeded.
- **Watch out**: Ensure `dbt_template_clear(true)` never calls `munmap`/`free` while running inside `appine_guard_run`, and monitor mapped-slot churn when workloads concurrently map many large `.dbt` libraries.
- **Source**: 709bd83d

### D36: Mapped templates stage directly in bounded `K=8` chains with immutable `memcmp` elision and branchless routines

- **What**: Tier 1 stages mapped template hits directly into `rw(d, code)` via `install_mapped_direct` (lock-free `immutable_source_contains` pre-filter, canonical `d->lock` -> single `template_lock(pc)` order) with unified `K=8` (`4096`-word cap, 2 MiB headroom) batching along strictly unconditional chains (`!has_cond && nlinks <= 2`) and same-page conditional fallthroughs (`pc + nguest * 4`), elides guest-word `memcmp` on verified immutable sources using atomic `valid[]` taint revocation on `dbt_invalidate_locked`, replaces `routine()` switch relocations with branchless `d->routines[16]`, and uses plain-load `dbt_table_find_locked` under `d->lock`.
- **Why**: Materializing 300k–430k mapped `libxul.so.dbt` templates one block at a time spent 324 ms on Parent's main thread across `sync_written` broadcasts, `memcmp`, `t->scratch`/`prep` double-copying, `LDAR` table probes and routine switches.
- **Tradeoffs**: Same-page fallthrough batching adds ~3.5% materialized blocks on Firefox startup, direct staging holds `d->lock` on mapped hits (filtered off JIT/anonymous misses), and each `appine_dbt_thread` reserves a 16 KiB demand-paged `batch_scratch` plus 8 `prep` slots.
- **Watch out**: Any missed immutable-source revocation on file mutation could serve stale `.dbt` bytes (guarded by trusted `v.content`, atomic `valid[]` tainting and live MMU `PROT_EXEC` checks), and intra-batch backward links must keep routing non-`fast_loop` peers through `dbt_trace_trampoline_locked`.
- **Source**: 1195f1fd

### D37: Mapped template slots pack 6-bit hash tags, batch under one shard lock with `hint_m`, and support `reserve_table`

- **What**: `dbt_disk.c` packs a 6-bit hash tag plus a 26-bit 4-byte-aligned offset into each `uint32_t m->slots[]` entry while raising `MAX_MAPPED_TEMPLATE_IMAGES` from 16 to 32, refactors `dbt_mapped_stage_direct` into single-shard `dbt_mapped_stage_locked` with `hint_m` caching and relaxed `immutable_source_matches_locked()`, exposes `appine_dbt_reserve_table` (`DbtSpace::reserve_table`), and switches locked `verify_guest`/`link_batch` lookups to `dbt_table_find_locked`.
- **Why**: Open-addressed probe collisions in `mapped_lookup_record()` caused random DRAM reads into 211+ MiB mapped `.dbt` files, `install_mapped_direct` re-acquired shard locks and `LDAR` immutable checks per batch peer, `dbt_disk.c` used `LDAR` table probes under `d->lock`, and `d->table` doubled 8 times during large-library startup.
- **Tradeoffs**: Mapped `.dbt` record offsets must stay 4-byte aligned within 256 MiB (compile-time `_Static_assert`-enforced), and one shard lock is held across up to 8 mapped peer lookups.
- **Watch out**: Raising `APPINE_DBT_DISK_MAX_BYTES` beyond 256 MiB will trip the `MAPPED_SLOT_OFF_BITS` `_Static_assert` and require a wider slot entry.
- **Source**: 4d14fc94

### D38: Single-block translation folds bounded in-block forward DAGs and continues straight-line blocks across one code page

- **What**: `scan_block()` and `resolve_fwd_branches()` fold strictly-forward in-block conditional branches (`B.cond`/`CBZ`/`CBNZ`/`TBZ`/`TBNZ`), `if/else` unconditional forward `B` and dead-fallthrough `RET`/`B`/`BR` continuations with `R_CHAIN_FWD` fallbacks on early truncation, `dbt_plan_group()` uses precomputed `dom_end[L]` and exact join-point edge meets to span dominating groups across diamonds without leaking arm-local groups, and `dbt_extend_page1()` lazily continues straight-line blocks across one 4 KiB code page with widened cross-page `dbt_ungroup()`, `dbt_nogroup_*` and `dbt_disk.c::valid_entry()`.
- **Why**: Unfolded forward branches, `if/else` diamonds, early-return guards and 4 KiB page-boundary cuts created 84,044 overlapping duplicate tail blocks (28.4% of `libxul.so`'s code cache) and split hot SWGL loops and memory groups.
- **Tradeoffs**: Adds a per-block scan/fixpoint pass in `scan_block()` and join-state tracking in `dbt_plan_group()` during cold translation, and requires prior-page checks in `dbt_ungroup`/`dbt_nogroup_*` whenever `cross_page_blocks > 0`.
- **Watch out**: Incorrect dominance bounds, join-point `sp_aligned`/alias/delta meets or missing page-1 invalidation/`R_UNGROUP` coverage would silently miscompile or serve stale code.
- **Source**: 828bfe94

### D39: Grouping caches three LRU base registers and immutable `.rodata` loads fold into `.dbt`-persisted constants

- **What**: `dbt_group.c` raises `GROUP_MAX` (32 -> 128), centers `g->anchor` and replaces `t2_group` with 3-register LRU `grp_reg[3]` over `{T2, T1, T0}` (mutually exclusive with `tmp_guest[0..1]`, intersected across folded joins), while `dbt_translate.c`/`dbt_disk.c` add `appine_dbt_set_ro_sources` (`APPINE_DBT_RO_SOURCES = 512`), `try_fold_rodata` (`emit_mov_const` or PC-relative `enc_ldr_lit` against `<= 16` deduplicated trailing literal words with `force_nwatch` entry retry), `HEADER_FLAG_RO_*`/`RECORD_FLAG_RO_FOLDED` `.dbt` persistence validated via `ro_immutable_satisfies_mode`, and surgical `retire_dropped_ro_locked` revocation.
- **Why**: Firefox SWGL shader profiling showed 4.81% of JIT samples spilling/reloading `cpu->dbt_groups[]` across interleaved groups alongside widespread soft-TLB probes on compile-time known immutable `.rodata` loads.
- **Tradeoffs**: Widens `struct template` from 56 B to 72 B (`ro_key`/`ro_flags`, adding ~2–3 MiB trimmed RSS on warm Firefox) and adds a 2-word `nwatch` check at `ro_folded` block entry, net positive after cutting TLB probes and shrinking `dbt-cache` by 19 MiB.
- **Watch out**: Every caller reusing `t->xlate` or `t->prep` must clear `.rodata` state via `dbt_ro_reset`/`dbt_prep_ro_reset` so stale `ro_lits[]` are never patched into later blocks or traces, and `valid_entry` must keep enforcing `(h.flags != 0) == any_ro_folded` and the `nwatch` guard word.
- **Source**: 80b4f0bd

### D40: Large mapped `.dbt` images background-prewarm startup blocks in four unlocked phases under a cumulative per-space budget

- **What**: Tier 1 repurposes 1 bit of `struct block::nguest` (`11 -> 10` bits) as `startup` (`FLUSHED_FLAG_STARTUP`/`RECORD_FLAG_STARTUP`), sorts merged `.dbt` images into 4 deterministic startup-priority tiers using in-memory `ITEM_ORIGIN_*` (keeping `merge(img, img) == img` idempotent), refcounts `templates.mapped[]` (`dbt_mapped_retain`/`dbt_mapped_release`), and runs 4-phase `appine_dbt_prewarm_mapped` (non-EOF clamp, Phase 2 reservation bounded by 16 MiB headroom and cumulative per-space `size_t bg_prewarm_words <= max_host_bytes / 4` while pinning `bg_prewarm_active`, unlocked 2 MiB chunk staging/linking/syncing, and Phase 4 revalidation, batch collision forwarding, individual memop/ungroup retirement, `bg_prewarm_rewind_locked()` rewind on abort/tail trim, and `bg_prewarm_words = 0` reset in `dbt_flush_locked()`).
- **Why**: On-demand mapped-template materialization cost 202 ms on Firefox Parent and 70 ms on Content, while eager prewarm of `> 16 MiB` images or applying `max_host_bytes` independently per library overflowed the 128 MiB code cache and triggered mid-startup flushes.
- **Tradeoffs**: Prewarms upfront with brief Phase 2/4 `d->lock` holds and first-come first-served budget sharing across multiple `> 16 MiB` libraries in the same space, leaving uncollided prewarmed blocks in `d->cache` for smaller child processes.
- **Watch out**: Keep `mapped_template_image` refcounts, collision-forwarding/retirement ordering and `d->bg_prewarm_active` decrements balanced across every abort path, and monitor startup coverage if a smaller `> 16 MiB` library prewarms ahead of the dominant library.
- **Source**: 809b9d41, 82706a4d

### D41: Tier 1 raises block/group limits, elides FP-to-FP checks at `code[0..1]`, inlines budgeted leaf `BL`s and drops dead `ADRP`s

- **What**: Tier 1 raises `MAX_BLOCK_INSNS` to 1023, `MAX_FWD_BRANCHES` to 256, `MAX_FWD_JOINS` to 128 and `GROUP_MAX` to 256 (`BLOCK_BIT_WORDS` bitsets, `xlate.alias_jst`), places `dbt_fp_loaded` at `code[0..1]` on non-memop FP blocks with `LINK_FP_LIVE` (`code+2` backward / `code+4` forward entry skipping, bit-0 runtime stub PC encoding, `emit_exit_stub_call_pad` `fp_live=false`, and cached `item->fp_entry` in `dbt_disk.c:stage()`), inlines same-file immutable `HEADER_FLAG_RO_SELF` leaf `BL`s under a strict bloat budget (`(callee_len <= 8 && mem_cnt <= 1) || fp_cnt >= 16`) with exact `callee_has_nogroup`, `STUB_RET_MISS` `x30` guards when `callee_writes_x30` and `!site_retired`-gated enclosing-`ro_folded`-caller `dbt_ungroup`, and elides dead `ADRP`s via `adrp_is_dead_rodata` in straight-line non-faulting prefixes ending in an unconditional overwrite.
- **Why**: Post-Wave 7/8 Firefox `Renderer` profiling identified artificial 256-insn block splits, repeated `dbt_fp_loaded` checks, hot leaf `BL`/`RET` overhead and dead `ADRP`s before folded `.rodata` loads as the remaining general Tier 1 overhead addressable without hurting warm startup or `.dbt` cache hits.
- **Tradeoffs**: Grows per-thread `struct xlate` (`alias_jst`, `inline_words`, wider bitsets), adds a third entry offset (`code + 4`) across retirement, revival, collision forwarding and `.dbt` validation, and restricts leaf inlining to tiny getters and `>= 16`-FP kernels to keep code-cache growth under ~1 MiB.
- **Watch out**: Any `fp_entry` exit crossing an external Tier 1 exit (such as call return landing pads) must clear `fp_live` to prevent stale FP state, `adrp_is_dead_rodata` must reject every potentially faulting or branching instruction before overwrite, and cross-page inlined callees rely on accurate `ro_immutable` revocation and enclosing-caller `dbt_ungroup` retirement.
- **Source**: 1e4bc467

### D42: Cold block scanning uses single-mask predicates, bounded bitset clears, and an epoch-tagged `leaf_reject` cache

- **What**: `scan_block` and `try_inline_leaf_bl` gate instruction decoding behind single-mask A64 predicates (`dbt_insn_is_branch_or_sys`, `dbt_insn_is_simd_fp`, `dbt_insn_is_load_store`, `dbt_insn_is_fpsr_sys`), lazy-zero `targeted`, clear bitsets to `(len + 63) / 64` words via `block_bits_clear`, reuse the caller's `exec_span_view` via `dbt_exec_span_at`, defer `callee_writes_x30` past eligibility checks, and memoize rejected leaf callees in a demand-zero 8 KiB per-thread `leaf_reject` cache invalidated via 16-bit epoch bump on space, `inval_seq`, or generation changes without caching unmapped or non-exec page misses.
- **Why**: Cold Firefox startup spent ~318 ms in `scan_block`, `try_inline_leaf_bl`, and bitset clearing due to per-instruction multi-mask decoders and repeated scans of ineligible leaf callees across callers.
- **Tradeoffs**: Reserves 8 KiB of demand-zero virtual memory per attached thread (touched only on rejected immutable leaf-BL scans) and adds a second short scan over `inline_words` for `callee_writes_x30` on accepted callees.
- **Watch out**: Never record unmapped or non-exec page failures in `leaf_reject` because demand-paged `fault_in` does not bump `inval_seq` and would break bit-identical codegen.
- **Source**: a8cbed52

### D43: Cold immutable blocks batch strictly unconditional chains and skip redundant `memcmp` via `verified_immutable`

- **What**: `collect_prep_batch` unifies template and live batching (`LIVE_BATCH_HEADROOM_WORDS = 16 MiB`, Bloom-filtered `filter_batch_candidates` with hoisted `batch_filter_ctx`, 64 B stack `batch_pcs`, peer packing into `t->batch_scratch` via `prepare_batch_peer`) strictly along precomputed `PREP_FOLLOW_UNCOND` unconditional chains (including pure folded `if/else` diamonds), while marking shared live blocks inside an untainted `immutable_sources` range `verified_immutable = true` (saving `text_source` and rechecking `find_memop_in(d->memops, pc)` under `d->lock` in `valid_prep`) to elide `memcmp`.
- **Why**: Cold single-block installs previously paid a full `dsb ish`/`isb` barrier in `sync_written` and redundant `memcmp` in `valid_prep` on every immutable block, whereas live linear-fallthrough batching caused mid-startup 128 MiB cache flushes and net slowdowns.
- **Tradeoffs**: Declining live linear-fallthrough batching limits cold `exits_chain` reduction to ~32% to prevent wasted translation CPU and cache flushes, and adds `text_source` and `follow_kind` fields to `struct prep`.
- **Watch out**: `verified_immutable` depends on `taint_immutable_locked`/`set_immutable_sources` advancing `inval_seq` plus `!alone` `exec_pages_valid` checks, and oversized live peers must stop batch expansion before overwriting `t->scratch` slice 1.
- **Source**: 6d037eff

### D44: Group planning and instruction translation use `stolen_mask`, `static inline` decoders, `last_mem_idx` pruning, and fused single-pass lowering

- **What**: Keeping flat sibling C TUs (D8) over a rejected `dbt_unity.c` unity build, Tier 1 adds `uint32_t stolen_mask` (bit 31 `_Static_assert`-clear) to `struct regs`, compacts `struct memop` to `<= 32 B`, moves hot decoders to `static inline` in `dbt_internal.h`, records `x->last_mem_idx` in `scan_block`/`try_inline_leaf_bl` (and `trace_compile`), accelerates `dbt_plan_group` with O(1) `last_mem_idx` early-outs, `dbt_member_fits` stolen-pair fast paths, `need_t2`-gated `uses_t2`, `always_inline` affine helpers, memop-before-atomic decoding, `has_fwd`-guarded `jst` zeroing, a straight-line affine loop, and `noinline` cold helpers, fuses ARMv8.0 whitelist checks (`dbt_tier0_probe` fallback), decode, lowering, and `konst`/`affine` updates in `dbt_translate_insn` with `emit_operands`'s inline verbatim fast path, and adds a straight-line `!has_fwd && !inline_len` loop with hoisted `inline_st` in `prepare_block`.
- **Why**: Cold Tier 1 translation spent 487 ms all-threads / 313 ms Parent across `dbt_plan_group`, `dbt_translate_insn`, `emit_operands`, `prepare_block`, and out-of-line cross-TU decoders due to redundant decode passes, unpruned lookahead, multi-compare `stolen_in`, and per-instruction stack zeroing.
- **Tradeoffs**: Duplicates ARMv8.0 integer memop validity/decode arms between `dbt_translate_insn` and `dbt_decode_memop`/`dbt_tier0_base_defined` and maintains straight-line fast loops alongside the general `has_fwd`/inline/trace loops.
- **Watch out**: Any drift in fused whitelist guards or `konst`/`affine` updates, any new memop overlapping `dbt_is_atomic`, or any uninitialized `x->last_mem_idx` outside `scan_block` would break Tier 0/1 parity or bit-identical codegen.
- **Source**: 5598d893

### D45: `dbt_run` triggers unlocked code-cache prefaulting before locking and `appine_dbt_free` trims or releases all prefault tails

- **What**: `dbt_run` invokes `dbt_prefault_cache_unlocked(d)` when `fetched` before taking `d->lock`, and `appine_dbt_free` trims unused `d->cache` (`MADV_REMOVE`/`MADV_FREE`) and `blocks`/`words`/`table_used` (`trim_prefault_tail`) prefault tails on `keep` while releasing all four prefault watermarks (`release_prefaulted`, `high_words`) on `!keep`.
- **Why**: Running code-cache prefaulting under `d->lock` serialized sibling threads during `madvise` syscalls, and pooling or clearing a `DbtSpace` must not retain prefaulted tail pages past live data.
- **Tradeoffs**: Adds four watermark fields (`prefault_words`, `blocks_prefault`, `words_prefault`, `table_used_prefault`) to `struct appine_dbt` and tail-trim `madvise` calls when returning large spaces to the warm pool.
- **Watch out**: Returning a space to the pool without resetting or trimming all four prefault watermarks would leak resident tail pages or misalign subsequent prefaults after `!keep` reuse.
- **Source**: 51707385

### D46: Demand-driven background frontier pre-translation (Wave 4b) is closed as Pareto-negative

- **What**: The ~1,950-line Wave 4b demand-driven background frontier pre-translation prototype is reverted, its empirical ceiling across 9 profiled variants (`templates.arena`-only and 4-phase direct `d->cache` install) plus the warm-`libxul` oracle comparison are recorded in `docs/dbt-cold-translation-perf.md`, and 2 clippy warnings in `core/engine/tests/dbt.rs` are fixed.
- **Why**: Neither speculative background architecture cleared the `>= 80–100 ms` / `0-flush` / `<= +20–30 MiB RssAnon` empty-`.dbt` Pareto bar due to `dbt_template_fetch`/shared-L2 contention and `d->cache`'s 128 MiB capacity ceiling.
- **Tradeoffs**: Leaves the remaining ~545 ms empty-vs-warm startup gap after Phase 1 (Waves 1–4a) unaddressed by live multi-core speculation in favor of pre-seeded or shared `.dbt` cache distribution.
- **Watch out**: Avoid re-attempting speculative background pre-translation into `templates.arena` or the 128 MiB `d->cache` unless the underlying cache-size or offline-oracle constraints change first.
- **Source**: a60d888f

### D47: Cold-start directions D1, D2, D3, D5, and D8-a are closed as Pareto-negative and D10 is deferred in `docs/dbt-cold-start-directions.md`

- **What**: Without altering `engine/dbt` code, `docs/dbt-cold-start-directions.md` closes D1 (Tier 0.5 + 2-hit promotion + idle-core `.dbt` oracle), D2 (concolic trace-burst super-batching, keeping `K <= 8` `PREP_FOLLOW_UNCOND` static batching), D3 (`TO_CHAIN` assembly self-linker), D5 (NEON `vtbl4_u8` scanner + single-pass `O(N)` grouping; D5-lite micro-cleanups later shipped in D49), and D8-a (`ld-musl` `DbtMemop` intrinsics, plus a correction note in `docs/firefox-gui-perf.md`), and marks D10 (`32 GiB` hardware-sandboxed zero-soft-TLB direct arena) as deferred while retaining its PoC specification.
- **Why**: Falsifiable Firefox 160.0 profiling showed each closed direction fell well short of its complexity or regression bar (e.g., `29.1%` one-shot blocks for D1, `96.5%` immediate `d->table` hits causing `+42.9` to `+54.7 ms` regressions for D2, `< 1 ms` cold / `~2–4 ms` warm for D3, `0.94x–0.97x` NEON slowdown and `~0–8 ms` straight-line `O(N)` for D5, and `~19–22 ms` Parent `dynlink.c` for D8-a), while D10 was deferred to focus on lower-blast-radius work.
- **Tradeoffs**: Keeps eager Tier 1 compilation on one-shot blocks, `mean_K = 1.58` live cold batching, C `dbt_run` `R_CHAIN` patching, standard `ld-musl` translation, and soft-TLB `5.29x` code expansion unchanged.
- **Watch out**: Revisit these closed or deferred directions only if workload profiles or hardware costs shift materially (for instance, `> 65%` one-shot instructions for D1, `mean_K >= 10` cold-miss chains for D2, denser multi-base blocks for D5, or prioritizing the remaining warm-to-native gap for D10).
- **Source**: 80151607, 3a33a3cd, 6c3bb156, 28a29098, e67c9515, 1b1eb80e

### D48: Tier 1 runtime, routine emission, and `R_CHAIN` patching adapt to the 256 MiB dual-arena cache and center island

- **What**: `dbt_routines.c`, `emit.h`, and `dbt.c` emit routines at `ROUTINE_BASE_WORDS` (`126 MiB`), add `enc_adrp`, route `install_mapped_direct`/`install_batch`/`dbt_run` through `dbt_cache_alloc_words` and `dbt_sync_cache_span`, keep lock-free `R_CHAIN` patching when `dbt_in_b_range` holds while taking `d->lock` + `dbt_branch_target_locked` only on cross-half links, and reclaim Arena A, veneers, and Arena B separately in `appine_dbt_free` while preserving center-island routines.
- **Why**: Expanding the W^X code cache to 256 MiB broke single contiguous `[routine_words, cache_words)` assumptions in routine placement, block installation, runtime `R_CHAIN` patching, and pool reclamation.
- **Tradeoffs**: Adds a `dbt_in_b_range` check on unlocked `R_CHAIN` patching and expands `struct syncs` by 4 slots for split Arena A/B sync spans.
- **Watch out**: Any `dbt_sync_add` span computed across an Arena A->B spill must go through `dbt_sync_cache_span` so icache syncs never cover the center island.
- **Source**: 8d81f738

### D49: Tier 1 emits 1-word `R_CHAIN` sites backed by `d->exit_cold` (`TO_EXIT_COLD`) and adds D5-lite translator fast paths

- **What**: Tier 1 emits 1-word `enc_b(0)` sites for 48-bit `R_CHAIN`/`R_CHAIN_FWD` (zero `TO_EXIT` relocs), adds `enc_ldrsw_x` and 6-word `d->exit_cold` (`TO_EXIT_COLD` slot 14, `TO_COUNT = 15 <= 16`, never serialized in `.dbt`) reconstructing `T1 = cold + rel` without touching NZCV, verifies `LINK_AT_ENTRY` CAS targets lie in `dbt_in_cold_stub_zone` via acquire loads of `cold_{a,b}_words`, and ships D5-lite bit-identical translator fast paths (`resolve_fwd_branches` early-out, `last_const_gen` + `memop_kill_konst` gating `plan_const_group`, join-free `has_fwd` affine scan via `block_bits_any_in_range`, and `always_inline` `update_memop_aliases`).
- **Why**: Moving unresolved `R_CHAIN` tails into downward-growing cold zones needed a compact hot patch site, an NZCV-safe distant-site exit routine, and race-free `LINK_AT_ENTRY` CAS validation while harvesting low-risk cold-translation savings identified in D5.
- **Tradeoffs**: Consumes routine relocation slot 14 (`TO_EXIT_COLD`) and adds `last_const_gen` tracking in `scan_block` (conservatively set to `block_len` on leaf-`BL` inlining).
- **Watch out**: `dbt_patch_stub` relies on release/acquire ordering on `cold_{a,b}_words` so concurrent `LINK_AT_ENTRY` patchers observe freshly allocated cold stubs without overwriting a concurrent retirement `b -8`.
- **Source**: 3e4d903f

## Superseded

- ~~Initial unprofiled execution order in `docs/llama-cpp-cpu-perf.md` (9542b3db)~~ → replaced by **D4** in f1142ce8 (2026-11-22)
- ~~64-instruction block cap, 4-slot/16-member non-stolen immediate-only grouping and NOP-dropped `YIELD` in `engine` D10 (round 27)~~ → replaced by **D5** in 011b7445 (2026-11-22, cross-module predecessor in `.agents/decisions/engine.md`)
- ~~Keeping 2 MiB superpages deferred to Step 3 behind Phase 2B in 3098de19~~ → replaced by **D4** in 681b4572 (2026-11-23)
- ~~Per-link synchronous conditional-branch relinking under `d->lock` (849bf98a, 99b74cef)~~ → replaced by **D9** in b38371ff (2026-11-27)
- ~~Inline `emit_untag_pc` on `BR`/`BLR`/`RET` jump-cache probes and `d->rs_miss` (6a979929)~~ → replaced by **D13** in b38371ff (2026-11-27)
- ~~XOR-folded `t->jc` indexing (`pc ^ (pc >> 12)`) in d0a0c71c~~ → reverted to plain `ubfx` indexing by untagged revert a332f651 (2026-11-27; no `MODULE:` block, reflected in **D19** via `emit_jc_probe` in 9cb9d455)
- ~~Monotonic 256-slot profiling, 64-hit unclosed trace acceptance, `fast_loop_bloom` and full trace retirement on pool return (285505b0)~~ → replaced by **D26** and **D27** in d3192cb7 (2026-12-03)
- ~~Runtime `TRACE_HOT_SHIFT = 8` (256-hit) threshold and skipping conditional-branch relinking to profiling trampolines (d3192cb7, d54b3f11)~~ → replaced by **D27** in 58058865 (2026-12-03)
- ~~13-word `b +4` profiling trampolines, indirect-only `trace_confirm_indirect` and unconstrained 512-slot prewarm trampoline sharing (285505b0, d3192cb7, d54b3f11)~~ → replaced by **D26** and **D27** in d5a7dd75 (2026-12-03)
- ~~D1 ownership of strip-mined fast loops and hot traces in `engine/dbt` (e4d7bbe5, d1fc9715)~~ → replaced by **D1** and `engine/dbt-opt` **D1** in f89d75eb (2026-12-04)
- ~~128 MiB `.dbt`, 96 MiB `DISK_MAX_HOST_BYTES`, 256 MiB `TEMPLATE_BYTES` and 393,216 `KEEP_MAX_BLOCKS` caps in **D33** (ca867e02)~~ → replaced by **D34** in df62dd86 (2026-12-15)
- ~~Always copying imported `.dbt` records into the anonymous `templates.arena` from `Vec<u8>` `DbtCacheImage` buffers (**D33**/**D34**, ca867e02, df62dd86)~~ → replaced by **D35** in 709bd83d (2026-12-15)
- ~~Linear `dbt_flushed_invalidate_range_locked` scan and linear `appine_dbt_source_has_blocks` flushed fallback (df62dd86)~~ → replaced by **D34** in 8de989ff (2026-12-15)
- ~~Per-image `max_host_bytes` interpretation in `appine_dbt_prewarm_mapped` (809b9d41)~~ → replaced by **D40** in 82706a4d (2026-12-15)
- ~~D1 ownership of the W^X code cache, lock-free jump table, templates, `"APPDBTC1"` disk images, and `tests/dbt/disk.rs` in `engine/dbt` (f89d75eb, 5980ca1d)~~ → replaced by **D1** and `engine/dbt-cache` **D1** in f4140be4 (2026-12-16)
- ~~Unconditional lock-free `R_CHAIN` stub patching in **D9** (849bf98a, 99b74cef, b38371ff)~~ → refined by **D48** in 8d81f738 and **D49** in 3e4d903f (2026-12-19..20, implicit refinement)
- ~~Deferred D5-lite bit-identical translator fast paths in **D47** (28a29098)~~ → implemented by **D49** in 3e4d903f (2026-12-20, implicit refinement)
- ~~Inline 5-word `R_CHAIN`/`R_CHAIN_FWD` stubs using `exit_stub` (`T1 - 4`) in **D17** (d0a0c71c)~~ → replaced by **D49** in 3e4d903f (2026-12-20, implicit supersession)
