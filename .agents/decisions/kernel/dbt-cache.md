# Persistent DBT template cache (kernel/dbt-cache) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/dbt-cache"`
>
> Last distilled: 2026-12-16 (HEAD = 43a73da4)
>
> Decisions on kernel/dbt-cache made before it was split from kernel/mmu keep their `kernel/mmu` tags and live in `.agents/decisions/kernel/mmu.md`: D16–D21.

## Active

### D1: Persistent Tier 1 DBT template caching has a dedicated `kernel/dbt-cache` module

- **What**: `kernel/dbt-cache` owns `core/kernel/src/dbt_cache.rs` (`DbtDiskCache`, `DiskSource`, `LoadedImage` and its tests) with a full source-verified map, while `mm.rs` disk-source eligibility and `CodeGroup` hooks stay in `kernel/mmu`.
- **Why**: `core/kernel/src/dbt_cache.rs` was added after `kernel/mmu`'s `2026-11-27` full mapping and had never undergone independent adversarial verification.
- **Tradeoffs**: Pre-split disk-cache decisions remain in `.agents/decisions/kernel/mmu.md` (D16–D21), callers in `kernel/mmu`, `kernel/boot`, `kernel/process`, `kernel/hostmem` and `engine/dbt` reference `kernel/dbt-cache` explicitly, and changes spanning `mm.rs` hooks and `dbt_cache.rs` read both maps.
- **Watch out**: Keep `Vma::invalidate_file_version` triggers (file truncation and mapped-file growth) and `task::load_disk` off-BKL invariants aligned across `kernel/mmu`, `kernel/process` and `kernel/dbt-cache`.
- **Source**: f89d75eb

### D2: `.dbt` cache images are validated off-BKL before `prewarm_validated_source` installation

- **What**: `DbtDiskCache::read_for_load` validates loaded `.dbt` bytes off-BKL via `DbtCacheImage::validate` (`appine_dbt_validate_image`), stores `Result<ValidatedDbtCacheImage, DbtCacheImage>` on `LoadedImage`, and installs via `prewarm_validated_source` (`appine_dbt_prewarm_validated`) under the BKL while preserving `attempt.rejected`, `pending.persisted` and 24-hour LRU `mtime` semantics.
- **Why**: Validating `.dbt` headers, fingerprints, XXH64 checksums and record bounds inside BKL-held `prewarm_source` serialized concurrent processes during startup prewarm.
- **Tradeoffs**: Adds a small FFI and Rust wrapper surface (`ValidatedDbtCacheImage`, `appine_dbt_validate_image`, `appine_dbt_prewarm_validated`) whose safety relies on the validated buffer remaining immutable until installation.
- **Watch out**: Any divergence between `appine_dbt_validate_image` and `appine_dbt_prewarm_validated` assumptions (such as new record flags or header constraints) could bypass checks if both paths are not updated together.
- **Source**: 2c2bd7fe

### D3: `flush_pending` locks `dbt-cache/` once per batch and evicts once after all batch publications

- **What**: `DbtDiskCache::flush_pending` acquires `lock_dir()` lazily once per batch, classifies writes with `WriteOutcome`, removes the redundant pre-publish `scan_cache_dir`, and runs `evict_exempt` once after publishing all images in the batch.
- **Why**: Acquiring `flock` and running two full `readdir` + `fstatat` directory scans for every image in a batch wasted host syscalls and lock time.
- **Tradeoffs**: Transient disk usage can briefly exceed the 512 MiB / 1,024-file budget by up to one pending batch (at most 32 images) until end-of-batch eviction completes.
- **Watch out**: Mid-batch `ENOSPC` during publish must keep triggering immediate fallback eviction inside `write`.
- **Source**: 0dbe5b03

### D4: Grouped disk-cache registration and load acceptance exclude demoted `CodeGroup` ranges

- **What**: Grouped `Mm::record_disk_sources` (fast and slow paths) and `Mm::accepts_disk_load` filter candidates to `CodeGroup::covers(&src.group_source())`, and `admit_or_demote` prunes demoted sources from `CodeGroup::disk_sources`.
- **Why**: Registering or loading `.dbt` templates for ranges demoted to per-member private translations wasted off-BKL I/O and defeated the `members > 1` fast path.
- **Tradeoffs**: Demoted `.so` ranges no longer load or persist shared `.dbt` templates while running inside that group.
- **Watch out**: Preserve the `kernel/mmu` D21 invariant that every `CodeGroup::disk_sources` entry is registered in `DbtDiskCache::tracked` before the `members > 1` fast path skips locking.
- **Source**: 38578d5c

### D5: Images above 16 MiB deduplicate per template generation and `persisted` tracks published entry counts

- **What**: `DbtDiskCache` keeps eager `prewarm_validated_source` for images `<= PREWARM_MAX_IMAGE_BYTES (16 MiB)`, deduplicates larger template-imported images across processes in `DbtDiskCache::imported` (`ImportedTemplates`) keyed by `dbt_template_generation()` (cleared on template reset/trim and evicted per key on publish), and records actual `image.entry_count()` in `PendingQueue::persisted` on `Published` and `job.blocks.max(entries)` on `Unchanged` (with its interim 128 MiB caps and synchronous `import_dbt_templates` load path later superseded by D6 and D7).
- **Why**: Capping `.dbt` files at 32 MiB truncated `libxul.so`, eagerly prewarming >16 MiB multi-process images stalled the BKL and overflowed Parent's 128 MiB code cache, and recording live `job.blocks` undercounted merged disk entries.
- **Tradeoffs**: Libraries larger than 16 MiB skip synchronous BKL bulk-chaining in favor of template-backed materialization to eliminate BKL stalls and dead cross-process code-cache bloat.
- **Watch out**: Keep `imported` lock ordering non-nested (`writer -> imported` in `flush_pending`, never nested with `tracked` or `pending`), and ensure every template-clearing path bumps `dbt_template_generation()` so `ImportedTemplates` never serves stale entries.
- **Source**: ca867e02

### D6: Cache caps widen to 256 MiB and multi-process template-imported sources export `!from_disk` deltas

- **What**: `DbtDiskCache` raises `MAX_IMAGE_BYTES` and `MAX_PENDING_BYTES` to `256 MiB`, stores `Attempt::template_import_gen` from `LoadedPayload::Templates`, excludes template-imported sources from the prewarmed `loaded` sum, counts `(total, new)` via `DbtSpace::source_persist_counts`, and triggers `DbtSpace::export_new_source` (`require_base = true`, skipping the final `latest_known` growth recheck) when `min(growth_step(known), 8192)` genuinely uncached blocks accumulate in the same template generation.
- **Why**: Large multi-process libraries like `libxul.so` suffered growth-threshold lockout after `forkserver` persisted ~168k blocks, leaving smaller or disjoint worker sets unable to exceed `known + growth_step(known)` while `loaded` miscounted template-imported entries as prewarmed.
- **Tradeoffs**: A template-arena generation bump falls back to the standard total-block threshold rather than risking false `from_disk` deltas against a cleared arena, and `MAX_PENDING_BYTES = 256 MiB` raises the transient pending-export memory ceiling.
- **Watch out**: Watch for multi-process merge churn if short-lived workers repeatedly translate just over 8,192 distinct blocks.
- **Source**: df62dd86

### D7: Large `.dbt` images map read-only and import asynchronously on demand off the BKL

- **What**: `read_image()` maps `.dbt` files via `DbtCacheImage::from_trusted_file`, and for uncached `> PREWARM_MAX_IMAGE_BYTES (16 MiB)` images registers `ImportedEntry::InFlight(Arc<AsyncTemplateLoad>)`, spawns an on-demand `"appine-dbt-load"` worker running `import_dbt_mapped_templates(..., Some(cur_gen))`, returns `LoadedPayload::TemplatesAsync` immediately, promotes `InFlight -> Ready` (guarded by `Arc::ptr_eq`) with off-BKL `persisted` and 24-hour LRU `mtime` updates, resolves `Attempt::async_import` non-blockingly, and joins `bg_loads` on `wait_background_loads()`/`Drop` while workers capture only `Arc` clones of `imported`, `pending` and `read_only`.
- **Why**: Even zero-copy streaming validation and indexing of a 177 MiB `.dbt` file took tens of milliseconds on Parent's main thread during early startup, whereas `ld-musl` relocations provide ~265 ms of overlap before `libxul.so` executes.
- **Tradeoffs**: Blocks executed before background publication completes fall back to live translation, and transient `StaleGeneration` aborts clear `InFlight` without rejecting the on-disk `.dbt` file so later loads can retry.
- **Watch out**: Monitor overlap margin on slower single-core devices and keep `AsyncTemplateLoad::state` strictly a leaf lock to preserve lock ordering and prevent self-join deadlocks on teardown.
- **Source**: 709bd83d

### D8: Large template-imported libraries keep the 16 MiB eager threshold and pre-size `d->table` in `install_loaded`

- **What**: `DbtDiskCache` keeps `PREWARM_MAX_IMAGE_BYTES = 16 MiB`, carries `entries` on `ImportedEntry::InFlight` and `LoadedPayload::TemplatesAsync`, and calls `space.reserve_table((entries / 4).min(196_608))` in `install_loaded` via `reserve_table_for_template` whenever `entries >= 16_384`.
- **Why**: Large template-imported libraries triggered repeated `d->table` doublings during startup, while lowering `PREWARM_MAX_IMAGE_BYTES` below 16 MiB empirically regressed warm startup latency, chain exits and `RssFile`.
- **Tradeoffs**: Spaces exceeding 196,608 live blocks still perform the final table doublings on demand to avoid over-allocating 8 MiB tables in smaller `libxul.so` child processes.
- **Watch out**: Processes mapping a `>= 16_384`-entry `.dbt` library without executing it allocate up to 4 MiB of demand-paged virtual `d->table` space.
- **Source**: 4d14fc94

### D9: Background prewarm runs off-BKL with an 80 MiB cumulative per-`DbtSpace` budget enforced in `engine/dbt`

- **What**: `DbtDiskCache` keeps `BG_PREWARM_MAX_HOST_BYTES = 80 << 20` delegating cumulative per-`DbtSpace` enforcement to `DbtSpace::prewarm_mapped_source`, hands off `BgPrewarm::WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>)` to run immediately on `"appine-dbt-load"` upon import completion, spawns `"appine-dbt-prewarm"` (tracked in `bg_loads`) for `BgPrewarm::Ready` or already-finished async imports, dispatches prewarming in `finish_load` even when `read_only` is latched, and calls `space.cancel_bg_prewarm()` at the start of `enqueue_persist`.
- **Why**: Background prewarming must run off the BKL without delaying `mmap`, pinning `DbtSpace` at teardown or duplicating code-cache lock/accounting state in `DbtDiskCache::tracked` when multiple large images target the same space.
- **Tradeoffs**: Spawns a short-lived `"appine-dbt-prewarm"` worker per subsequent space mapping a `> 16 MiB` library (exiting in O(1) when the space's cumulative 80 MiB budget is already spent) and touches up to 80 MiB of code cache per space.
- **Watch out**: Background workers must retain only `Weak<DbtSpace>` and never `Arc<DbtDiskCache>`, `bg_loads` must be joined on `Machine::drop`/`DbtDiskCache::drop`, and `BG_PREWARM_MAX_HOST_BYTES` must stay aligned with `engine/dbt`'s 128 MiB code cache and 16 MiB `BG_PREWARM_HEADROOM_WORDS`.
- **Source**: 809b9d41, 82706a4d

## Superseded

- ~~128 MiB `MAX_IMAGE_BYTES` and `MAX_PENDING_BYTES` caps in **D5** (ca867e02)~~ → replaced by **D6** in df62dd86 (2026-12-15)
- ~~Synchronous `import_dbt_templates` in `read_for_load()` for `> 16 MiB` `.dbt` images in **D5** (ca867e02)~~ → replaced by **D7** in 709bd83d (2026-12-15)
- ~~Per-image `BG_PREWARM_MAX_HOST_BYTES` wording in `809b9d41` Decision 3~~ → replaced by **D9** in 82706a4d (2026-12-15)
