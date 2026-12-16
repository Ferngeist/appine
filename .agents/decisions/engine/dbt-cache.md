# Tier 1 code cache and templates (engine/dbt-cache) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: engine/dbt-cache"`
>
> Last distilled: 2026-12-17 (HEAD = a60d888f)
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

## Superseded

- ~~`template_prefault_arena` advancing `templates.prefault` via CAS before `dbt_populate_range` checked `dbt_populate_unsupported` (51707385)~~ → refined by **D4** in a60d888f (2026-12-16, implicit refinement)
