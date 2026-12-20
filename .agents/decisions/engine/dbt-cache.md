# Tier 1 code cache and templates (engine/dbt-cache) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: engine/dbt-cache"`
>
> Last distilled: 2026-12-20 (HEAD = 3870be97)
>
> Decisions on engine/dbt-cache made before it was split from engine/dbt keep their `engine/dbt` tags and live in `.agents/decisions/engine/dbt.md`: D23–D25, D29, D31–D37, D39–D40, and the cache/disk parts of D9, D10, D12, D27, D38, and D41.

## Active

### D1: Tier 1 code cache, template store, and `"APPDBTC1"` disk images have a dedicated `engine/dbt-cache` module

- **What**: `engine/dbt-cache` owns `core/engine/src/c/dbt_cache.c`, `core/engine/src/c/dbt_disk.c`, cache/table/template/disk/pool declarations in `dbt_internal.h`, cache/template/disk/prewarm FFI and Rust wrappers in `engine.h` and `lib.rs`, and `core/engine/tests/dbt/disk.rs`, with an independently verified map (`18,279 B` / `39.7%`) referencing pre-split decisions in `.agents/decisions/engine/dbt.md`.
- **Why**: The W^X code cache, template arena, zero-copy mapped `.dbt` store, and `"APPDBTC1"` disk-image/prewarm subsystem (~4.9k lines) drove `engine/dbt.md`'s post-condense growth past 100% of one read.
- **Tradeoffs**: Changes spanning block emission (`dbt.c`/`dbt_translate.c`), grouping (`dbt_group.c`), or host cache orchestration (`kernel/dbt-cache`) alongside cache/disk storage now read both `engine/dbt` and `engine/dbt-cache` (or `kernel/dbt-cache`).
- **Watch out**: Keep `dbt_internal.h` ownership boundaries and Rust `DbtSpace` method splits synchronized across `engine/dbt`, `engine/dbt-cache`, and `engine/dbt-opt`.
- **Source**: f4140be4

### D2: Cold table and template misses use L2-resident Bloom filters, lock-free CAS arena allocation, and `2^16`-slot ELF pre-sizing

- **What**: `dbt_cache.c` lazily allocates a 256 KiB 1-word blocked 2-hash `d->table_bloom` at `table->bits >= 14` (reclaimed via `MADV_DONTNEED` on flush, checked in `dbt_table_find_locked` and `dbt_table_lookup` with a write prefetch into `table->slots` inside `dbt_lookup_seq` on Bloom miss), adds a separate 1 MiB demand-paged `uint16_t *bucket_tags` 4-bit Bloom signature for `templates.buckets` with cold-miss write prefetch in `dbt_template_fetch`, converts `template_alloc` to lock-free atomic CAS on `templates.used` (updating `templates.high` at `template_reset`/`dbt_template_trim`), and pre-sizes `d->table` up to `2^16` slots (`49,152` blocks / 1 MiB) for `> 16 MiB` immutable text segments.
- **Why**: Cold misses in `d->table` (up to 16 MiB) and `templates.buckets` (4 MiB), `arena_lock` contention, and early `table_rebuild` doublings caused L2/DRAM miss stalls during cold multi-process translation, whereas packing tags into `templates.buckets[]` or pre-sizing to `2^19` slots regressed startup.
- **Tradeoffs**: Adds 256 KiB per large `DbtSpace` (`table_bloom`) and 1 MiB global demand-paged `bucket_tags` (both reclaimed via `MADV_DONTNEED` on flush/reset/trim), and defers `templates.high` updates until reset or trim.
- **Watch out**: Populate `table_bloom` on every insertion, rebuild, and `table_relink` revival (clearing only on full flush), and publish `bucket_tags` after `buckets[idx]` with release semantics.
- **Source**: a8cbed52

### D3: Shared anonymous template hits set `verified_immutable` to skip redundant `memcmp` in `valid_prep`

- **What**: After `template_find_fetch` succeeds in `dbt_template_fetch`, `dbt_cache.c` checks `shared && immutable_source_find_range_mode(imm, pc, (uint64_t)t->nguest * 4, false, NULL) != NULL` and passes the result to `template_copy_to_prep` so `valid_prep` elides redundant guest-word `memcmp`.
- **Why**: Multi-process cold startup fetches ~100k+ shared blocks from the anonymous `templates.arena` into child spaces and previously repeated `memcmp` in `valid_prep` (twice in `!alone` mode) even after `template_find_fetch` had already verified guest bytes against an untainted immutable mapping.
- **Tradeoffs**: Adds one lock-free `immutable_source_find_range_mode` lookup on shared anonymous template hits to eliminate 1–2 `memcmp` passes under `d->lock`.
- **Watch out**: Preserve acquire loads of `inval_seq` and `immutable` in `prepare_block` before `dbt_template_fetch` and release invalidation of `imm->valid` + `inval_seq` in `taint_immutable_locked`.
- **Source**: 6d037eff

### D4: Cold cache, table, and template allocations prefault in chunks with `MADV_POPULATE_*` and cached pre-5.14 `EINVAL` fallback

- **What**: `dbt_cache.c` adds `dbt_populate_range` (caching `EINVAL` in `_Atomic bool dbt_populate_unsupported`), `dbt_populate_chunked` (512 KiB chunks in non-empty `table_rebuild` at `TABLE_BYTES >= 256 KiB`), `dbt_prefault_window`/`dbt_prefault_linear` (128 KiB `MADV_POPULATE_WRITE` past 256 KiB on `d->words`, `d->blocks`, `d->table_used`), `template_prefault_arena` (returning early when `dbt_populate_unsupported` is set, otherwise 128 KiB `MADV_POPULATE_WRITE` past 512 KiB via CAS on `templates.prefault` under a shard lock, captured into `templates.high` on `template_reset` and zeroed on `dbt_template_trim`), and unlocked `dbt_prefault_cache_unlocked` (128 KiB RW `MADV_POPULATE_WRITE` + `note_written` + RX `MADV_POPULATE_READ` past 512 KiB with 32 KiB lookahead via CAS on `d->prefault_words`), alongside cleaning up redundant `PAGE_SIZE as u64` casts in `tests/dbt/disk.rs`.
- **Why**: Cold Tier 1 translation incurred ~192k minor page faults across `templates.arena`, W^X `d->cache`, `table_rebuild`, and linear arrays (while `MADV_HUGEPAGE` and locked RX-only prefaulting regressed startup), and `template_prefault_arena` needed the same upfront `dbt_populate_unsupported` guard as the other prefault helpers on Linux `< 5.14` kernels.
- **Tradeoffs**: Prefaults up to 128 KiB ahead of active write cursors on large spaces/arenas past their 256–512 KiB thresholds, adds one relaxed atomic check on cold 128 KiB arena boundaries, and relies on Linux `>= 5.14` for `MADV_POPULATE_*` gains while safely no-oping on older kernels.
- **Watch out**: Always call `note_written` immediately after RW `MADV_POPULATE_WRITE` on `d->cache` so `written_code_bytes()` stays accurate for `oom::app_memory()`, and keep `templates.prefault` reset across `template_reset` and `dbt_template_trim` so trims never leak prefaulted tail pages.
- **Source**: 51707385, a60d888f

### D5: Live `.dbt` hot-swap trims only the anonymous template arena, tracks per-shard store counters, and marks verified live blocks `from_disk`

- **What**: `dbt_cache.c` and `dbt_disk.c` add `appine_dbt_trim_anon_templates()` (sharing `template_release_anon_locked` with `dbt_template_trim()` while keeping `templates.mapped[]` and `templates.generation` intact), per-shard 64 B-aligned `_Atomic uint64_t stores` counters exposed via `appine_dbt_template_stats()`, and `appine_dbt_mark_source_from_disk()` retaining the active `mapped_template_image` and probing `dbt_mapped_lookup_record` under `d->lock` for live blocks (including trace heads) and `flushed_items`.
- **Why**: Reclaiming anonymous `templates.arena` RSS during live `RssAnon -> RssFile` hot-swap required leaving zero-copy mapped `.dbt` images attached, measuring template creation without hot-path contention, and marking only persisted live blocks `from_disk = 1`.
- **Tradeoffs**: Adds 3 C/Rust FFI functions and an O(N) hash-probe pass over a space's block table after large live publications, while smaller non-mapped sources continue relying on total-block growth thresholds.
- **Watch out**: Because `trim_anon_templates()` leaves `templates.generation` unchanged, callers detecting anonymous-only arena resets rather than mapped-image availability must inspect `dbt_template_stats()`.
- **Source**: 21881b15

### D6: The W^X code cache expands to 256 MiB across two arenas with a center-anchored `[126 MiB, 128 MiB)` routine and veneer island

- **What**: `dbt_cache.c` expands `CODE_CACHE_BYTES` to `256 MiB` (`252 MiB` block capacity) with a center-anchored `[126 MiB, 128 MiB)` island (`< 16 KiB` shared routines + `~2 MiB` 3-word NZCV-free `adrp T0; add T0; br T0` veneers deduplicated in lazily `dbt_zalloc`'d `d->veneer_map` and `dbt_sync_range`'d before publication), fills Arena A `[0, 126 MiB)` before spilling to Arena B `[128 MiB, 254 MiB)`, emits untracked Phase-1-synced retirement veneers, and adds dual-arena prefault, prewarm, flush, and reclaim helpers.
- **Why**: Large workloads such as Firefox (`115.5 MiB` `libxul.so` startup, `168.1 MiB` total corpus) overflowed the 128 MiB ARM64 `B imm26` monolithic cache ceiling and triggered repeated capacity flushes.
- **Tradeoffs**: Doubles per-`DbtSpace` virtual W^X reservation (`256 -> 512 MiB` VA, `0 B` extra physical RSS until Arena B is used), doubles `struct written::bits` (`4 -> 8 KiB`), and adds one indirect `br T0` hop on cross-half calls (0% for `<= 126 MiB` workloads).
- **Watch out**: Exhausting the 173,397-entry veneer island leaves new cross-half `R_CHAIN` stubs unlinked or triggers a flush on collision/retirement, and every allocator touching `d->cache` must use the dual-arena cursor helpers so Arena A never writes into `[126 MiB, 128 MiB)`.
- **Source**: 8d81f738

### D7: Two-ended Arena A and Arena B grow downward cold `R_CHAIN` stub zones with `.dbt` placeholder validation

- **What**: `dbt_cache.c` and `dbt_disk.c` grow 5-word cold `R_CHAIN` stubs downward (`cold_a_words` below `ARENA_A_END_WORDS`, `cold_b_words` below `ARENA_B_END_WORDS`) inside each arena so hot sites reach their stubs via direct `B imm26` without veneers, guard batch linking with `d->cold_reserve`, clamp cold zones in prefaulting/trimming/reclamation, add Phase 1 exact unresolved counting / Phase 2 fallback / Phase 3 downward emission / Phase 4 cold rewind to `appine_dbt_prewarm_mapped`, and require `enc_b(0)` placeholders plus `branch < stub && stub - branch < LINK_NO_PROF_DELTA` in `.dbt` records (invalidating pre-D4-b images via `dbt_cache_fingerprint`/`valid_entry`).
- **Why**: Inline 5-word `R_CHAIN`/`R_CHAIN_FWD` stubs wasted ~14.4% of Tier 1 code cache and `.dbt` disk images on permanently bypassed 4-word tails once linked.
- **Tradeoffs**: Adds per-arena cold cursors, low-water marks (`low_cold_{a,b}_words`), and worst-case cold reservation checks before batch staging, and invalidates older pre-D4-b `.dbt` cache files.
- **Watch out**: Every 48-bit `R_CHAIN` `enc_b(0)` placeholder must be patched to a target, veneer, or cold stub before execution (including self-links, veneer exhaustion, or skipped prewarm links), and `dbt_cold_note_start_locked`/`reclaim_cold_region` must keep Arena A and B bounds disjoint from `[126 MiB, 128 MiB)`.
- **Source**: 3e4d903f

### D8: Background prewarm checks per-PC trace rejection, recounts exact cold stubs unlocked, and emits best-effort unhinted trampolines

- **What**: `dbt_disk.c` replaces global `!d->reject_dirty` gating in `appine_dbt_prewarm_mapped` with per-PC `dbt_trace_is_rejected_locked` on hinted items, clamps Phase 1 via `bg_prewarm_est_avail_words`, runs up to 2 unlocked `bg_prewarm_trim_unlocked` exact unresolved-link recount passes preserving hinted trampoline headroom (falling back to worst-case `plan.links * COLD_STUB_WORDS` only under sustained concurrent allocation), and emits best-effort unhinted `link_bg_batch` trampolines strictly from leftover `rem_words` when `!has_trace_hints`.
- **Why**: `appine_dbt_prewarm_mapped` previously disabled all trampolines on global `d->reject_dirty`, starved `tramp_slots` under budget trims, skipped unhinted trampolines for `!has_trace_hints` mapped images, and fell back immediately to worst-case `kept_links * COLD_STUB_WORDS` whenever Phase 2 filtered any live block.
- **Tradeoffs**: Adds a brief unlock/relock cycle (~3–5 ms off-lock) when Phase 2 filters live blocks or headroom shrinks, relying on Phase 4's existing collision forwarding and memop/nogroup checks for concurrent mutations.
- **Watch out**: Sustained foreground compilation across both recount passes still falls back to worst-case cold reservation, so Phase 2 relock revalidation must stay synchronized with Phase 4 invariants (`generation`, `immutable`, `shared`, `ro_immutable`).
- **Source**: c5092c20, a8f91710

### D9: Speculative ELF background pre-compilation (D6) is closed as Pareto-negative and portable `.dbt.zst` bundles (D9-b) are deferred

- **What**: `docs/dbt-cold-start-directions.md` closes Direction D6 (speculative ELF-driven background pre-compilation into `templates.arena` or `d->cache`) based on empirical refutation and marks Direction D9-b (content-verified portable `.dbt.zst` bundles) as deferred while retaining its anti-spoofing, cross-SoC portability, and `zstd -9` constraints.
- **Why**: Empirically refuted background pre-compilation should not be re-added to `templates.arena` or `d->cache`, and portable `.dbt.zst` bundle sealing/distribution is deferred until prioritized.
- **Tradeoffs**: Leaves empty-`.dbt` Day-1 cold startup without pre-seeded `.dbt.zst` bundles or speculative background pre-compilation.
- **Watch out**: Remaining empty-`.dbt` cold-start improvements depend on D8-c or later revisiting D9-b/D10 (D2 was subsequently closed in `1b1eb80e`).
- **Source**: e67c9515

### D10: Linux `.dbt` export and merge buffers use anonymous `mmap`/`mremap`/`munmap` via `appine_dbt_buf_free(buf, len)`

- **What**: `dbt_disk.c`, `engine.h`, and `lib.rs` replace `malloc`/`realloc` in `export_source_stream` and `write_image` on Linux with anonymous `mmap` and zero-copy `mremap(MREMAP_MAYMOVE)` (`2x` up to `16 MiB`, `+16 MiB` steps above `16 MiB`), trim unused trailing pages via `munmap` on export completion, pass `len` to `appine_dbt_buf_free(buf, len)` for immediate `munmap` on `EngineBuf::drop`, and retain `malloc`/`realloc`/`free` on non-Linux hosts.
- **Why**: Exporting and merging `155–166 MiB` `.dbt` images via `realloc` (`128 -> 256 MiB` doubling) and `malloc` caused transient double-buffer copy spikes and `32–50+ MiB` of retained `[anon:libc_malloc]` RSS in Android's Scudo allocator.
- **Tradeoffs**: Adds `len` to the internal `appine_dbt_buf_free` FFI signature and one `mmap`/`munmap` pair per exported or merged image on Linux while preserving a contiguous `DbtCacheImage::as_bytes()` slice.
- **Watch out**: Every buffer handed to `EngineBuf` on Linux must come from `disk_buf_alloc`/`disk_buf_trim_tail` (or equivalent page-aligned anonymous `mmap`) so `disk_page_align(len)` matches on `munmap`.
- **Source**: 92309386

## Superseded

- ~~`template_prefault_arena` advancing `templates.prefault` via CAS before `dbt_populate_range` checked `dbt_populate_unsupported` (51707385)~~ → refined by **D4** in a60d888f (2026-12-16, implicit refinement)
- ~~Inline 5-word `R_CHAIN` stubs inside `.dbt` records in `engine/dbt` D23/D41 (b661cf60, 1e4bc467)~~ → replaced by **D7** in 3e4d903f (2026-12-20, implicit cross-module refinement in `.agents/decisions/engine/dbt.md`)
- ~~Leaving `link_bg_batch` unhinted trampoline gaps and Phase 2 `need_slot_rebuild` worst-case cold-stub over-reservation unfixed (c5092c20)~~ → replaced by **D8** in a8f91710 (2026-12-20)
- ~~`malloc`/`realloc` backing for Linux `.dbt` export and merge buffers in `engine/dbt` D23/D31 (b661cf60, 0dbe5b03)~~ → replaced by **D10** in 92309386 (2026-12-20, implicit cross-module refinement in `.agents/decisions/engine/dbt.md`)
