# engine/dbt-cache Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/engine/dbt-cache.md` for the paired decision history (not yet created; pre-split decisions D23–D25, D29, D31–D37, D39–D40, and the cache/disk parts of D9, D10, D12, D27, D38, and D41 remain in `.agents/decisions/engine/dbt.md`).
>
> Verified: 2026-12-16 (full mapping after split from `engine/dbt`: 15 claims verified independently — 10 confirmed, 4 partial patched, 1 refuted patched)
>
> Maintained: 2026-12-16 (targeted verification only since the full mapping; latest change: lazy 256 KiB blocked `d->table_bloom`, 1 MiB 16-bit `templates.bucket_tags`, lock-free CAS `template_alloc`, and miss prefetches)

## Responsibilities

`engine/dbt-cache` owns `engine/dbt`'s in-memory code cache, lock-free jump table, template store, and persistent `.dbt` image subsystem:

- managing each `DbtSpace`'s 128 MiB W^X double-mapped code cache (`cache` RX + `rw_delta` RW alias), page-aligned allocator (`dbt_zalloc`/`dbt_zfree`/`dbt_release_pages`), dirty-page tracking (`struct written`), icache synchronization (`dbt_sync_range`/`dbt_sync_all`), open-addressed jump table (`struct table`), `page_head` bucket index, block linking/compaction/retirement/flush (`dbt_retire_*`, `dbt_compact_blocks`, `dbt_flush_locked`), content/`ic ivau`/ungroup invalidation (`dbt_invalidate_locked`, `dbt_ungroup`), stale reuse/park/revival (`dbt_recheck`, `dbt_revive`), and `APPINE_PERF_MAP`;
- managing the process-global 512 MiB demand-paged template arena (64 shards, `TEMPLATES_PER_PC = 4`), up to 32 zero-copy `MAP_PRIVATE` mapped `.dbt` template images (`mapped_template_image`, seqlocked `hint_cache[32]`, 128 B `trace_hint_bloom`), and template fetch/store/clear/trim;
- serializing, validating, merging, importing, and prewarming `"APPDBTC1"` v1 persistent disk images (`DbtCacheImage`, `ValidatedDbtCacheImage`, `MappedTemplateImport`, streaming 4-lane XXH64 checksums, capacity-flushed block preservation `flushed_items`/`flushed_slots`/`flushed_page_bloom`, 4-phase cancellable background prewarm).

Root: `core/engine/src/c/dbt_cache.c`, `core/engine/src/c/dbt_disk.c`, the cache/table/template/disk/pool sections and cross-unit declarations of `core/engine/src/c/dbt_internal.h`, the disk-image/template FFI & Rust APIs in `core/engine/include/appine/engine.h` and `core/engine/src/lib.rs` (`DbtCacheImage`, `ValidatedDbtCacheImage`, `MappedTemplateImport`, `MappedTemplateError`, `dbt_cache_fingerprint`, `import_dbt_templates`, `import_dbt_mapped_templates`, `dbt_template_generation`, and `DbtSpace`'s `block_count`, `source_block_count`, `source_block_counts`, `source_persist_counts`, `has_source_blocks`, `export_source`, `export_new_source`, `prewarm_source`, `prewarm_validated_source`, `prewarm_mapped_source`), and `core/engine/tests/dbt/disk.rs`.

Outside the module: block scanning/translation/lowering, inline soft-TLB/refill, grouping, jump-cache/shadow-RS codegen, dispatcher, libc memops, and `DbtSpace` lifecycle/pool/sharing/source/RO/reserve/cancel/trim/written-accounting entry points in `dbt.c` (`engine/dbt`); fast loops and hot multi-block traces (`engine/dbt-opt`); radix page table and TLB/STLB (`engine/mmu`); per-store `.dbt` coordinator (`kernel/dbt-cache`); code groups and source hooks (`kernel/mmu`); pressure trimming (`kernel/oom`).

## Key types

- `struct block` (32 B, `_Static_assert`-checked) — translation record (`pc`, `code`, 1-based bucket `next`, `words` offset, 10-bit `nguest`, 1-bit `startup`/`parked`/`trace`/`fast_loop`/`from_disk`/`ro_folded`, 16-bit `tag`, `first` saving `code[ENTRY_CHECK_WORDS]` when parked or `d->traces` index when `trace`).
- `struct table` / `struct dbt_slot` — open-addressed hash table (`2^12..2^20` slots, `TABLE_LIMIT = 786,432` at 3/4 load) keyed by `pc | (tag << 48)`, golden-ratio hashed on `pc`; tombstones use `JC_EMPTY = 1`.
- `struct flushed_block` (16 B) — capacity-flush shadow entry (`meta` packing `pc`, 11-bit `nguest`, `FAST_LOOP`/`TRACE_HEAD`/`FROM_DISK`/`DEAD`/`STARTUP`, plus `words_hash`) in lazily allocated `flushed_items` (`KEEP_MAX_BLOCKS = 524,288`), indexed by `flushed_slots` (`1 << 20`), `flushed_page_head`/`next` buckets, and 32 KiB 2-hash `flushed_page_bloom`.
- `struct written` & `struct exec_span_view` — 512-word (128 MiB) W^X dirty-page bitmap + atomic `pages` count; cached 2 MiB/4 KiB execution span descriptor (`dbt_exec_span_at`).
- `struct template` (72 B header, `_Static_assert`-checked, incl. `from_disk`, `ro_key`, `ro_flags`) / `templates` — 512 MiB global demand-paged anonymous bump arena (lazily `dbt_zalloc`'d `2^19` `buckets` array + L2-resident 1 MiB `uint16_t` 4-bit Bloom `bucket_tags` array reclaimed via `MADV_DONTNEED`, 64 padded shard locks + one-time-init `arena_lock`, atomic CAS `used`, reset/trim-tracked `high`, `full`, atomic `generation`, max `TEMPLATES_PER_PC = 4`/pc) plus up to `MAX_MAPPED_TEMPLATE_IMAGES = 32` refcounted `struct mapped_template_image *` entries (6-bit tag + 26-bit word offset `slots[]` covering 256 MiB, `[mapped_lo, mapped_hi)` pre-filter, 128 B `trace_hint_bloom[16]` mirrored into seqlock `hint_cache[32]`).
- `DbtCacheImage` / `ValidatedDbtCacheImage` (`struct disk_header` 128 B, `struct dbt_disk_record` 48 B) — opaque `"APPDBTC1"` v1 image backed by `Vec<u8>`, `EngineBuf`, or read-only `MAP_PRIVATE` `MappedBuf` (`appine_dbt_mmap_ro`/`munmap_ro`; header encodes `HEADER_FLAG_RO_*`, 256-bit `APPINE_DBT_BUILD_FP_*` fingerprint, `DbtSource`, counts, 4-lane streaming XXH64 checksum; max `256 MiB`, `KEEP_MAX_BLOCKS = 524,288`).
- `MappedTemplateImport` (`Loaded { entries, generation } | StaleGeneration`) & `MappedTemplateError` (`Invalid(DbtCacheImage) | OutOfMemory`).

## Public entry points

- `DbtCacheImage`: `unsafe from_trusted_storage`, `unsafe from_trusted_file`, `as_bytes`, `entry_count`, `validate`, `merge`.
- `ValidatedDbtCacheImage`: `as_image`, `as_bytes`, `source`, `regs`, `into_inner`.
- Process-wide: `dbt_cache_fingerprint`, `import_dbt_templates`, `import_dbt_mapped_templates`, `dbt_template_generation` (C impl in `dbt_cache.c`; `!DBT_SUPPORTED` stub in `dbt.c`).
- `DbtSpace` cache/disk/prewarm methods (`dbt_disk.c`): `block_count`, `source_block_count`, `source_block_counts`, `source_persist_counts`, `has_source_blocks`, `export_source`, `export_new_source`, `prewarm_source`, `prewarm_validated_source`, `prewarm_mapped_source`.
- Internal C hooks (`dbt_cache.c`, `dbt_disk.c`): `dbt_zalloc`/`zfree`/`release_pages`/`drop_written`, `dbt_sync_range`/`sync_all`/`publish_link`, `dbt_table_new`/`resize`/`insert`/`remove`/`find_locked`/`lookup`, `dbt_compact_blocks`/`flush_locked`/`retire_add`/`retire_flush`/`retire_pc`/`kill_parked`, `dbt_invalidate_locked`/`ungroup`/`recheck`/`revive`, `dbt_link_block`/`link_block_raw`/`relink_word`/`rs_reset`, `dbt_nogroup_key`/`exec_span_at`/`host_page_size`/`perf_map`, `dbt_template_*`, `dbt_mapped_*`, `dbt_flushed_*`, `bg_prewarm_rewind_locked`.

## Data flow / lifecycle

### W^X cache, lock-free table, compaction, retirement and flush

- 128 MiB cache double-mapped via `appine_map_code` (`MAP_SHARED|MAP_ANONYMOUS` + `mremap` RX; RWX fallback). `note_written` tracks host pages via `dbt_host_page_shift()` and increments signed atomic `int32_t pages`, which `appine_dbt_written_bytes` and `dbt_drop_written` clamp to `> 0` to tolerate transient bit/count reorders; `appine_dbt_unmap_written` (`dbt.c`) walks `pool.all` issuing `MADV_DONTNEED` on the writable alias. `APPINE_PERF_MAP` appends `g_<pc>` to `/tmp/perf-<pid>.map`.
- Lock-free table lookups load `code` (`ACQUIRE`) then `pc` (`RELAXED`); `table_publish` swaps `d->table` (`SEQ_CST`) and spins on odd `dbt_lookup_seq` before `munmap`. Starts at `2^12` slots, doubles to `2^20` (`TABLE_LIMIT = 786,432`) at 3/4 load (in-place rebuild if `table_dead * 2 >= table_occupied` or at `2^20`). Once `table->bits >= 14`, `table_rebuild` lazily allocates and publishes a 256 KiB 1-word blocked 2-hash PC Bloom filter `d->table_bloom` (updated in `table_rebuild`, `dbt_table_insert`, and `table_relink`, cleared via `MADV_DONTNEED` in `dbt_flush_locked`): `dbt_table_find_locked` rejects cold `dbt_link_block`/batch/prewarm misses in L2, and `dbt_table_lookup` issues a non-blocking write prefetch on Bloom miss inside `dbt_lookup_seq` so `prepare_block` overlaps the DRAM fetch before `dbt_table_insert`. `dbt_compact_blocks` compacts `blocks[]`/`words[]` at limit if `blocks_dead * 8 >= table_count` (calling `dbt_trace_on_move`).
- `dbt_retire_add`/`dbt_retire_flush` (`<= 32`/batch) emit 16-word forwarding stubs (`R_CHAIN` + `LINK_SHARED` for tag 0), sync, patch `code[0]`, atomically store `code[ENTRY_CHECK_WORDS] = b -8` (plus `code[2 * ENTRY_CHECK_WORDS] = b -16` on `fp_entry` blocks, saving `code[body]` in `b->first` when parking; + `code[loop_off]` for hoisted traces), sync entries, write `JC_EMPTY` tombstones, call `dbt_trace_on_retire`, and bump `retire_gen` (`RELEASE`).
- Across pure capacity flushes (`!DBT_FLUSH_WANTED`), `flush_world` (`dbt.c`) calls `dbt_flushed_save_locked` to preserve up to `KEEP_MAX_BLOCKS = 524,288` clean tag-0 blocks (incl. `trace` heads' `plain_nguest`/`plain_hash`) in `d->flushed_items` (or `dbt_flushed_free_locked` when `DBT_FLUSH_WANTED` is set) before `dbt_flush_locked` clears live tables/buckets, resets `used_words = routine_words` and `bg_prewarm_words = 0`, calls `dbt_trace_flush_locked`, clears `DBT_FLUSH_WANTED`, and bumps `retire_gen`/`generation`. `dbt_link_block` / `dbt_link_block_raw` chain recorded stubs to live entries, self, or `fresh` batch peers, relink single-site cond branches pre-publication, and route backward links via `dbt_trace_trampoline_locked`.

### Invalidation, ungrouping, stale reuse and revival

- `dbt_invalidate_locked` compares saved guest words (both pages if cross-page) when `mmu != NULL`, skipping parked blocks (C allows `mmu == NULL` for unconditional invalidation incl. parked); ranges `>= 256` pages or wrapping scan linearly, smaller scan `page_head` buckets `[first..last]` (+ `first - 1` when `cross_page_blocks > 0`), unlink dead records, and call `dbt_trace_invalidate_locked`.
- On `R_UNGROUP`, `dbt_ungroup(d, pc, site)` records `strikes[64]`; 2nd strike brackets `nogroup[64]` FIFO update with odd/even `inval_seq`, marks up to 3 spanned pages (`p0` and distinct `p_prev`/`p_next`) in `nogroup_bloom[4]` (`256 B` window), versions templates via `dbt_nogroup_key`, retires plain blocks in `page` (+ `page - 1`) + traces via `dbt_trace_ungroup`, and (if `site` is in-cache and unretired) scans `d->blocks` for an enclosing `ro_folded` caller containing an inlined cross-page callee.
- `dbt_recheck` runs single-pass on stale pooled reuse (`exec_span_view` + cached `trusted`/`parkable` indices): unmapped single-page parkable non-trace blocks park; cross-page/trace/mismatches count `bad`; `++bad * 2 > live` abandons and requests a full flush. On first miss on a parked page, `dbt_revive` restores blocks in 32-block batches, reusing original tombstone slots (`table_relink` kills parked duplicates).

### Templates arena and zero-copy mapped `.dbt` store

- `templates` arena caches `(pc, nogroup_key, r, shared, guest words)` (`<= 4`/pc); cross-page templates validate page 1 on fetch (`template_lookup_page1`). `dbt_template_fetch` pre-filters lock-free via 16-bit `bucket_tags[idx]` (issuing a write prefetch for `buckets[idx]` on cold miss); `dbt_template_store` skips `template_find` on tag miss and allocates bump space lock-free via atomic CAS on `templates.used` under the shard lock (taking `arena_lock` only for one-time mapping; `templates.high` is captured in `template_reset`/`dbt_template_trim`). Storing skips if `inval_seq` is odd/changed.
- Up to 32 refcounted `mapped_template_image`s are checked first under `dbt_template_lock_shard(pc)` when `key == 0 && shared && pc in [mapped_lo, mapped_hi)` (`p->from_disk = true`, with lock-free seqlock `dbt_mapped_trace_hint_allows` querying `hint_cache[32]`). `dbt_mapped_stage_locked` copies host code straight from `mapped[]` into `rw(d, code)` for `install_mapped_direct`, skipping `memcmp` while verifying live MMU `PROT_EXEC` via `exec_span_view`.
- `dbt_template_clear(true)` resets the anonymous arena/buckets and bumps `generation` while keeping `mapped[]` (avoiding `munmap` under `appine_guard_run`); `dbt_template_clear(false)` and `dbt_template_trim` detach and `dbt_mapped_release` all `mapped[]` images after unlock (`MADV_DONTNEED` through `high`).

### Persistent `"APPDBTC1"` images, merge and prewarming

- `source_block_counts`/`source_persist_counts` (`(total, new)` excluding `from_disk`) include live tag-0 blocks (plus `b->startup = 1` when `generation == startup_gen` and promoted trace heads) and non-shadowed `flushed_items` (pruned via `flushed_min_page`/`max_page`, `flushed_shared`, 32 KiB `flushed_page_bloom`, and `flushed_page_head` in `dbt_flushed_invalidate_range_locked`, O(1) `flushed_slots`, and freed on explicit flush/`appine_dbt_free`). `has_source_blocks` probes `page_head` and `flushed_page_head` for `<= 256`-page shared sources before linear fallback.
- `export_source`/`export_new_source` read matching clean templates from both anonymous buckets and `mapped[]`, merge per-record `ro_flags` (`(h.flags != 0) == any_ro_folded`, verifying `nwatch` guard at `code[body_off]`), and emit `"APPDBTC1"` iff `>= min_blocks && >= min_host_bytes` (max `256 MiB`, `524,288` blocks, `PREWARM_HEADROOM_WORDS = 4 MiB`). Non-merge `export_source_stream` returns O(1) on `dbt_templates_empty()`, exports `flushed_items` before `blocks`, and locks at most one template shard at a time; `merge` / `DbtCacheImage::merge` writes 4 startup-prioritized tiers (`ITEM_ORIGIN_BOTH` -> primary -> secondary -> non-startup), preserving `merge(img, img) == img` idempotence for already-tiered images.
- `appine_dbt_validate_image` runs L1-fused 64 KiB streaming 4-lane XXH64 without `appine_guard_hold`/`appine_guard_run` (callers guarantee immutable backing); `appine_dbt_import_mapped_templates` indexes `slots[]` + `trace_hint_bloom` + `startup_entries` in a single pass and publishes via `dbt_template_publish_mapped` (`StaleGeneration` if `expected_gen != templates.generation`).
- `prewarm_source`/`prewarm_validated_source` validate/install eagerly (`ro_immutable_satisfies_mode`, guest words under guard, `4 MiB` headroom, single `dbt_sync_range`, `from_disk = 1`).
- `appine_dbt_prewarm_mapped` (`prewarm_mapped_source`, cancellable via `bg_cancel`) retains `mapped_template_image`, clamps to eagerly mapped non-EOF file pages (refusing synthetic vDSO `id[0] == UINT64_MAX`), and executes 4 phases: (1) scans startup records up to remaining cumulative `max_host_bytes / 4 - bg_prewarm_words`, reserves exclusive `d->cache` + `prewarm_next_slot` slice clamped by `BG_PREWARM_HEADROOM_WORDS = 16 MiB`, advances `bg_prewarm_words`, pins `bg_prewarm_active++`; (2) stages/links unlocked (`dbt_link_entry_target_known`, hinted trampolines via `dbt_trace_emit_bg_prewarm_trampoline`); (3) syncs icache in `2 MiB` abortable chunks; (4) relocks to unpin, re-verify `immutable`/`ro_immutable`/`shared`/`ro_pool_stale`, batch-forward live collisions, retire rare memop/ungroup PCs, and publish atomically (`from_disk = 1`, `startup = 1`), rewinding `bg_prewarm_words` + `used_words` via `bg_prewarm_rewind_locked` on abort/trim.

## Dependencies (inbound / outbound)

### Inbound

- `engine/dbt`: `dbt_{zalloc,zfree,release_pages,drop_written,sync_range,publish_link,sync_all,relink_word,table_new,table_resize,table_insert,table_remove,link_block,rs_reset,compact_blocks,flush_locked,retire_flush,kill_parked,retire_add,retire_pc,invalidate_locked,ungroup,recheck,revive,nogroup_key,exec_span_at,host_page_size,mapped_might_contain,mapped_stage_locked,template_fetch,template_clear,template_trim,template_lock_shard,template_unlock_shard,template_store,perf_map}`, `dbt_flushed_*`, `bg_prewarm_rewind_locked` (plus `dbt_sync_range` in `dbt_routines.c`).
- `engine/dbt-opt`: `dbt_trace.c` calls `dbt_mapped_trace_hint_allows`, `dbt_sync_{range,all}`, `dbt_publish_link`, `dbt_relink_word`, `dbt_zalloc`/`zfree`, `dbt_retire_{add,flush}`, `dbt_link_block`, `dbt_table_insert`, `dbt_perf_map`, `dbt_words_hash`, `dbt_exec_span_at`.
- `kernel/dbt-cache`: `DbtCacheImage`, `ValidatedDbtCacheImage`, `import_dbt_{templates,mapped_templates}`, `MappedTemplate*`, `dbt_template_generation`, `DbtSpace::{block_count,source_persist_counts,has_source_blocks,export_source,export_new_source,prewarm_source,prewarm_validated_source,prewarm_mapped_source,source_block_count}`.
- `engine/mmu`: `dbt_host_page_size` (via `cpu.c`).
- `core/engine/tests/dbt/disk.rs`.

### Outbound

- `engine/dbt`: `dbt_{emit_stubs,make_table_room,code_changed,block_has_cond_branch,code_has_fp_entry,insn_is_fp_entry_cbz,link_entry_target,link_entry_target_known,words_hash,advance_inval_seq,flush_pending_relaxed,request_flush,clear_flush_wanted,patch_stub,nogroup_bloom_add,nogroup_bloom_hit,no_prof_bloom_add,source_id_hash,ro_flags_valid,ro_flags_merge,reg_sets}`, `dbt_lock`/`unlock`, `struct appine_dbt`/`xlate`/`prep`/`syncs`, `DbtSpace::{reserve_table,cancel_bg_prewarm}` (C impl in `dbt.c`).
- `engine/dbt-opt`: `dbt_trace_{enabled,block_eligible_locked,trampoline_locked,emit_prewarm_trampoline,emit_bg_prewarm_trampoline,on_retire,on_move,matches,invalidate_locked,flush_locked,ungroup}`, `d->traces`, `RECORD_FLAG_TRACE_HEAD` / `FLUSHED_FLAG_TRACE_HEAD`.
- `engine`: `appine_map_code`/`unmap_code`, `appine_guard_*`, `sync_code_ranges`/`publish_code_lazily`, `APPINE_DBT_BUILD_FP_{LO,HI}`.
- `engine/mmu`: `appine_mmu_lookup_super` (via `dbt_exec_span_at`), `MMU_SUPER_*`, `APPINE_PROT_EXEC`.
- Host: `mmap`/`mremap`/`madvise`/`munmap`, `pthread_mutex`, `APPINE_PERF_MAP`.

## Invariants and gotchas

- `TABLE_LIMIT` is `786,432` (`TABLE_BITS = 20`); `WORDS_LIMIT` is `96 MiB`; `CODE_CACHE_BYTES` is `_Static_assert`-checked `<= 128 MiB`; `struct block` (32 B), `struct template` (72 B), `struct dbt_disk_record` (48 B), cache line 0, and `MAPPED_SLOT_OFF_BITS = 26` (covering `256 MiB` `.dbt` files across `<= 32` images) are `_Static_assert`-pinned.
- `table_relink` must reuse a parked block's original tombstone slot so `dbt_flush_locked` (clearing only `table_used`) never leaks tombstones.
- Guest-word verification during `prewarm_source`/`prewarm_validated_source` (`prewarm_checked`/`verify_guest`) runs under `appine_guard_hold`/`appine_guard_run` so unreadable/shrunk pages fail safely without crashing with `SIGBUS`.
- Template/`"APPDBTC1"` persistence reproduces fresh translations without self-checks: ABI/codegen changes must update `build.rs` + `appine_dbt_cache_fingerprint` (incl. `LINK_FP_LIVE`), and `prewarm_source` must advance `inval_seq` and set `had_peers`.
- Capacity flush preserves `flushed_items` (`KEEP_MAX_BLOCKS = 524,288`) only when `!d->flushed_shared`; `export_source`/`export_new_source` read `flushed_items` only when `flushed_shared` matches and `!from_disk`; `d->ro_pool_stale` and `d->bg_cancel` abort Phase 2/4 `bg_prewarm`; `bg_prewarm_words` is cumulative across Phase 1/2 calls and rewound on abort/tail trim or reset on `dbt_flush_locked`.
- Note: in `dbt_disk.c`'s `prewarm_checked`, `bits++` relies on `table_count + b.n <= TABLE_LIMIT` and `table_occupied - table_dead <= table_count` rather than an explicit `bits < TABLE_BITS` check (unlike `bg_prewarm`).

## Open questions

None.
