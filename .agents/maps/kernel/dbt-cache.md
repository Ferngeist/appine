# kernel/dbt-cache Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/dbt-cache.md` for the paired decision history (decisions from before the split are D16–D21 in `.agents/decisions/kernel/mmu.md`).
>
> Verified: 2026-12-20 (full refresh: 15 claims independently verified — 12 confirmed, 3 partial patched, 0 refuted)
>
> Maintained: 2026-12-21 (targeted verification only since the full mapping; latest change: finish_live_hot_swap seals startup-block tagging via DbtSpace::seal_startup on live spaces once quiescent persistence settles)

## Responsibilities

`kernel/dbt-cache` manages the per-store persistent on-disk Tier 1 DBT template cache (`<store_dir>/dbt-cache/`, outside the guest namespace and store object recovery): tracking eligible executable sources per `DbtSpace`, orchestrating off-BKL disk reads, async mapped-template imports, background prewarming, and 24-hour lazy LRU `mtime` refreshes, snapshotting grown or `!from_disk` delta templates in memory both at address-space teardown and during live quiescent/pre-trim windows without pinning `DbtSpace`, hot-swapping large live-published `.dbt` images into `templates.mapped[]` to reclaim `templates.arena` (`RssAnon -> RssFile`), and serializing `flock`-protected merges, atomic publication, stale-temp cleanup, and budget-capped eviction.

Root: `core/kernel/src/dbt_cache.rs` (implementation and 34 unit/integration tests).

Outside the module: `Mm`/`CodeGroup` source-eligibility hooks, `Vma::disk_content` capture/invalidation, `DiskLoads`, `Mm::live_disk_persist_snapshot`, and `Mm::drop` teardown (`kernel/mmu`, `kernel/mm`); deferred flush batching in `Unmapped`/`release_unmapped` (`kernel/hostmem`); run-loop `load_disk` orchestration, `Kernel::dbt_quiescent`, and pre-trim `Machine::trim_memory` hook (`kernel/process`); periodic `check_quiescent` polling in `machine::timers` (`kernel/time`); `Machine::start` setup and `Machine::drop` final drain (`kernel/boot`); `Store::dbt_cache_dir` (`kernel/store`); `Executable::ephemeral` tagging for tmpfs and FUSE snapshots (`kernel/exec`, `kernel/vfs`, `kernel/fuse`); binary `.dbt` format, checksum, fingerprint, export, PC merge, anonymous template trim/stats, `from_disk` live marking, and guest-word-verified prewarm (`engine/dbt-cache`, plus `DbtSpace::{reserve_table, cancel_bg_prewarm, seal_startup}` in `engine/dbt`).

## Key types

### Public cache types

- `DbtDiskCache` — per-store `Arc`-shared coordinator (`Kernel::dbt_cache`, `Mm::disk_cache`, `DiskLoads::cache`, `Unmapped::disk_cache`) holding `dir: PathBuf`, `Arc`-shared `read_only: Arc<AtomicBool>` (latched on `EROFS`/`EACCES`), `tracked: Arc<Mutex<HashMap<usize, SpaceState>>>` (keyed by `Arc::as_ptr(space) as usize`), `pending: Arc<Mutex<PendingQueue>>`, `imported: Arc<Mutex<ImportedTemplates>>`, `writer: Arc<Mutex<()>>`, `live_persist_active: Arc<AtomicBool>` (cloned into `CacheHandle` for background workers without retaining `Arc<DbtDiskCache>`), and `bg_loads: Mutex<Vec<JoinHandle<()>>>` (pruned on spawn and joined in `wait_background_loads` / `Drop`).
- `LiveSpaceSnapshot` — `{ pub space: Weak<DbtSpace>, pub regs: DbtRegs, pub sources: Vec<DiskSource> }` snapshot collected under BKL without pinning `DbtSpace` for off-BKL quiescent or pre-trim live export.
- `QuiescentTracker` (`Kernel::dbt_quiescent`) — tracks `next: Option<Instant>`, `last_sample`, `handled_stores` (initialized from `dbt_template_stats().1`), and `quiet_since` to detect 4 s (`QUIESCENT_SETTLE_DURATION`) at `< 500 blocks/s` (`QUIESCENT_MAX_RATE_PER_SEC`) after `>= GROWTH_BLOCKS` (256) new anonymous template stores.
- `DiskSource` & `DiskKey` — `DiskSource` wraps `pub dbt_source: DbtSource` (`start`, `len`, `id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size]`) plus `ctime_ns` and `mtime_ns`, exposing `key()` -> `DiskKey { dev, ino, base, ctime_ns, mtime_ns, size }` (with `base = start - offset`), `group_source` (restoring plain `ctime_ns` in `id[3]` for `CodeGroup::covers`), `same_file`, `strictly_covers`, and internal `name(regs)` (delegating to `DiskKey::name(regs)`, 128-bit FNV-1a formatted as `<32 lowercase hex>.dbt` decoupled from per-VMA `start`/`len`/`offset`).
- `LoadedImage` — off-BKL read result `{ pub src: DiskSource, payload: LoadedPayload, touch: Option<File>, installed: bool, bg_prewarm: Option<BgPrewarm> }` flowing from `read_for_load` through BKL `install_loaded` to off-BKL `finish_load`, where `LoadedPayload` is `Prewarm(Result<ValidatedDbtCacheImage, DbtCacheImage>)` (`<= 16 MiB`), `Templates(Result<(usize, u64), DbtCacheImage>)` (hit or sync mapped import), `TemplatesAsync { handle: Arc<AsyncTemplateLoad>, entries: usize }` (production `> 16 MiB` background zero-copy mapped import), or `TemplatesAborted` (stale generation / OOM without rejection), and `BgPrewarm` is `WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>)` or `Ready(Weak<DbtSpace>)`.

### Internal tracking and queue state

- `SpaceState` / `Attempt` — per-`DbtSpace` state (`attempts: HashMap<DiskKey, Attempt>`, `relro_prewarmed: HashSet<DiskKey>`, `warm: bool`) where `Attempt` records `installed`, `template_import_gen: Option<u64>`, `rejected: Option<u64>` (`DefaultHasher` digest), `async_import: Option<Arc<AsyncTemplateLoad>>` (resolved non-blockingly via `Attempt::resolve_async`), and `ranges: Vec<(u64, u64)>` (`covers`/`record_range`) so covered sub-ranges skip redundant probes while disjoint new ranges still load and prewarm.
- `PendingQueue` / `PendingImage` — bounded write queue (`items`, `bytes`; `MAX_PENDING_IMAGES = 32`, `MAX_PENDING_BYTES = 512 MiB` matching `MAX_IMAGE_BYTES = 512 MiB`, allowing the first item unconditionally on an empty queue), active-writer shadow list (`writing`), and 1024-entry persisted-count LRU (`persisted`, `persisted_seq`; cap `MAX_PERSISTED_ENTRIES = 1024`), both keyed by `(DiskKey, DbtRegs)`. `PendingImage` carries `{ blocks, name, image, regs, src, rejected, require_base, live_space: Option<Weak<DbtSpace>> }` with no `Arc<DbtSpace>`.
- `ImportedTemplates` / `AsyncTemplateLoad` — per-cache deduplication map keyed by `dbt_template_generation()` and `(DiskKey, DbtRegs)` (`Ready(usize)` or `InFlight { handle, entries }`), cleared on template generation change and evicted per key on publish (`Arc::ptr_eq`-checked on async completion). `AsyncTemplateLoad` coordinates non-blocking outcome polling (`Pending | Loaded | Rejected | Aborted`) and `prewarm: Vec<(Weak<DbtSpace>, DbtSource)>` under a leaf mutex.

## Public entry points

- `DbtDiskCache`: `new`, `wait_background_loads`, `is_read_only`, `is_live_persist_active`, `record_sources`, `read_for_load`, `install_loaded`, `finish_load`, `prewarm_relro_sources` (`pub(crate)`), `enqueue_persist`, `flush_pending`, `persist_live_spaces_for_trim`, `spawn_live_persist`.
- `DiskSource`: `new`, `group_source`, `same_file`, `strictly_covers`.
- `LoadedImage`: public `src` field checked by `kernel/process` (`task::load_disk`) via `Mm::accepts_disk_load`.
- Live persistence helpers: `LiveSpaceSnapshot`, `QuiescentTracker::new`, `collect_live_disk_spaces`, `check_quiescent`.

## Data flow / lifecycle

### Initialization and source eligibility

- `Machine::start` sets `Kernel::dbt_cache = Some(Arc::new(DbtDiskCache::new(vfs.store().dbt_cache_dir())))` only when a store `vfs` is present and `options.tier == Tier::Dbt`, without touching disk until `lock_dir()`.
- `kernel/mmu` and `kernel/mm` gate eligibility before constructing `DiskSource`:
  - `Mm::map` captures `content::disk_version` (`(ctime_ns, mtime_ns, size)`, ignoring the 2-second racy window; `None` for `st_nlink == 0`, racy-tracked inodes, `shared`, `fill.is_some()`, `tmpfs.is_some()`) and omits `Vma::disk_content` for `FileSource::Ephemeral` (and `apply_refill_flags` on ephemeral `mremap`).
  - `Vma::invalidate_file_version` clears `disk_content` on `file_truncated` / `clip_file_mappings` and `refresh_file_extent`.
  - `Mm::disk_source` accepts only `!written`, `!WRITE`, executable `PrivateFile` VMAs with `file_id` and `disk_content`. `Mm::found_group` returns early when any executable VMA has `disk_content` without racy-window-cleared `content`.

### Source registration, carving, and warm-pool filtering

- `Mm::code_space` calls `record_disk_sources(space.block_count() == 0)` on attach, and `Mm::sync_except` calls `record_disk_sources(true)` on `full_exec_check`. In `CodeGroup`s, `Mm::record_disk_sources` filters to `group.covers(&src.group_source())`, `CodeGroup::record_disk_sources` drops wider pre-carve spans via `DiskSource::strictly_covers`, and `members > 1` skips locking `DbtDiskCache` when no RWX `PrivateFile` VMA exists and all covered live sources are in `group.disk_sources`.
- `DbtDiskCache::record_sources(space, live, group_sources, prune, load)` returns empty immediately without locking `tracked` on `live.is_empty() && !prune` (using a no-insert `tracked.get_mut` probe on `live.is_empty() && prune`), inserts `SpaceState { attempts, warm: !load }` if absent, optionally retains attempts with `installed > 0`, `rejected.is_some()`, `async_import.is_some()`, `live` membership, or `group_sources` membership; when `!load` it inserts new `live` entries into `attempts` and returns empty immediately, whereas when `load` it collects vacant `live` entries and (if `state.warm`) filters out `!space.has_source_blocks(&src.dbt_source)` outside `tracked`. `Mm::take_disk_loads` drains `pending_disk_loads` into `DiskLoads`.

### Off-BKL loading, BKL prewarm, and lazy LRU refresh

- `task::load_disk` runs off-BKL whenever `take_disk_loads()` returns `Some`:
  1. `read_for_load(sources, regs)` (`debug_assert!(!bkl_held())`) validates `dir` (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, `mode & 0o022 == 0 && uid == geteuid()`). Checks `imported` at `cur_gen = dbt_template_generation()` (`Templates(Ok)` or `TemplatesAsync` with `touch: None`), else opens `<fnv1a-128>.dbt` (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, owner/mode/regular, `160..=512 MiB`, `DISK_HEADER_BYTES = 160`), maps via `DbtCacheImage::from_trusted_file`, and retains `touch = Some(file)` iff `!read_only && mtime <= now - 24h`. Images `<= 16 MiB` (`PREWARM_MAX_IMAGE_BYTES`) validate off-BKL into `Prewarm`; larger misses register `ImportedEntry::InFlight` and spawn `"appine-dbt-load"` running `import_dbt_mapped_templates(..., Some(cur_gen))`, returning `TemplatesAsync { handle, entries }`. On `Loaded`, the worker runs `space.prewarm_mapped_source(&waiter_src, BG_PREWARM_MAX_HOST_BYTES [80 MiB])` on each queued `(Weak<DbtSpace>, DbtSource)` pair (recording `dkey` in `SpaceState::relro_prewarmed` when `Ok(n > 0)`), promotes `InFlight -> Ready`, records `persisted`, and refreshes `touch` mtime (`set_times_fd`); `StaleGeneration`/`OutOfMemory` -> `Aborted`; `Invalid(raw)` -> `Rejected(digest)`.
  2. Under BKL, for each `loaded` passing `mm.accepts_disk_load(&pending.space, loaded.src)`, `install_loaded` attaches `TemplatesAsync` to `attempt.async_import`, pre-sizes `space.reserve_table((entries / 4).min(196_608))` for `entries >= 16_384`, resolves via `attempt.resolve_async()`, and queues `BgPrewarm::WaitAsync` when `entries > 0` (`loaded.installed = false`), skips `TemplatesAborted`, or dispatches `Prewarm`/`Templates`/`Err`, updating `attempts[src]` and `pending.persisted` (`Ok(n > 0)` sets `installed = true` and records `persisted`; `Ok(0)` sets neither).
  3. Off-BKL, `finish_load` (`debug_assert!(!bkl_held())`) dispatches `BgPrewarm` (`WaitAsync` enqueues on `AsyncTemplateLoad` or spawns `"appine-dbt-prewarm"` if already `Loaded { entries > 0 }`; `Ready` spawns `"appine-dbt-prewarm"` directly, even when `read_only`) and refreshes `touch` mtime (`TIME_NOW`, latching `read_only = true` on `EROFS | EACCES`) when `!read_only && loaded.installed && loaded.touch.is_some()`.
  4. When `Mm::sync_ro_sources` publishes a newly read-only `GNU_RELRO` segment after an earlier mapped prewarm deferred, `prewarm_relro_sources` spawns `"appine-dbt-prewarm"` at most once per `(DbtSpace, DiskKey)` (deduplicated via `SpaceState::relro_prewarmed`) for already-`Ready` (`entries > 0`) images while skipping `InFlight` loads.

### Teardown export, merging, publication, and eviction

- On `Mm::drop` (last `CodeGroup` member or ungrouped `CodeSpace`), `Mm::persist_after_unlock` calls `enqueue_persist`: cancels `space.cancel_bg_prewarm()`, removes `tracked[key]` first, checks `!read_only`, `space.block_count() >= 512`, and `pending.has_room(1)`, resolves finished `attempt.async_import`, groups same-`DiskKey` sources via `normalize_key_ranges`, computes `known` (`0` if `rejected`), excludes `template_import_gen.is_some()` from `loaded`, queries `(counts, new_counts) = space.source_persist_counts`, exports candidates via `PersistCandidate::export` (single-range fast stream path, or per-range export + `merge` across disjoint same-`DiskKey` segments so unmapped holes never capture foreign `.so` blocks; `export_new_source` with `min(growth_step(known), 8192)` when `grew_new` in the same `dbt_template_generation()`, `export_source(..., 1, 0)` directly when `attempt.installed > 0` (`require_base = true`), else standalone `export_source(..., 512, 32 KiB)` falling back to `require_base = true` when `known > 0`), rechecks `latest_known` via `superseded_by` (bypassed when `rejected.is_some()` or `grew_new`), and queues `PendingImage` (`<= 32` items, `<= 512 MiB`).
- When `enqueue_persist` returns `true`, `Mm::persist_after_unlock` defers `cache` onto `UNMAPPED` (flushed off-BKL at the end of `release_unmapped`) or calls `flush_pending()` directly.
- `flush_pending` (also called on `Machine::drop` after `kill_all` and `wait_background_loads`) takes `writer`, drains `pending.items` into `pending.writing`, acquires `lock_dir()` (`0o700`, `flock(LOCK_EX)`) lazily once per batch, merges against valid non-rejected on-disk `latest` via `old.merge` (dropping `require_base` jobs if missing/rejected/incompatible -> `Skipped`), skips identical bytes (`Unchanged`), writes `.appine-dbt-<pid>-<seq>.tmp` (`O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW`, `0o600`) and replaces via `renameat` without `fsync` (evicting to `0` on `ENOSPC` and retrying once), updates `persisted` and evicts published keys from `imported`, and whenever `!batch.published.is_empty()` runs `evict_exempt` once (`1 GiB` / `1024` files -> `768 MiB` / `768` files, exempting batch-published names and unlinking stale `.tmp` files `> 60 s` old).
- **Live quiescent & pre-trim persistence + `MAP_PRIVATE` hot-swap**:
  - `Machine::trim_memory` collects `collect_live_disk_spaces` under BKL and runs `persist_live_spaces_for_trim` off-BKL (`hot_swap = None`) **before** calling `trim_dbt_pool()`. `persist_live_spaces` acquires `writer` once (serializing pre-trim drains behind any in-flight quiescent drain), drains any already-queued teardown `pending.items` into a shared `FlushBatch`, sorts live spaces by descending `block_count()` (upgrading one `Weak<DbtSpace>` at a time), and streams each eligible source one at a time (rechecking `latest_known` before exporting so smaller sibling spaces sharing a just-published library skip redundant exports/merges, publishing via `flush_one_job`, and immediately dropping `job.image` before exporting the next source) under a single lazy `dir` `flock` and end-of-batch `evict_exempt`, without removing `tracked[key]` or cancelling bg prewarm.
  - `machine::timers` calls `check_quiescent`: while `>= GROWTH_BLOCKS` (256) new anonymous template stores accumulate since `handled_stores`, polls every 1 s (`QUIESCENT_POLL_INTERVAL`) even if guest threads sleep; once the global store rate stays `< 500 blocks/s` for 4 s (`QUIESCENT_SETTLE_DURATION`), spawns a single `"appine-dbt-persist"` worker (`live_persist_active`, tracked in `bg_loads`, capturing `CacheHandle`). Once idle with `< GROWTH_BLOCKS` pending, stops via `shared.stop_checks`.
  - In hot-swap mode (`HotSwapOptions::PRODUCTION`: `mapped_min_bytes = 16 MiB`, `trim_anon_min_bytes = 4 MiB`), `flush_one_job` opens/mmaps `> mapped_min_bytes` `Published` images—and `Unchanged` images not already in `imported` for the current `dbt_template_generation()`—while holding `flock`; after releasing `flock`, `finish_live_hot_swap` imports them zero-copy into `templates.mapped[]` (`import_dbt_mapped_templates`) and `ImportedTemplates::Ready`, upgrades `live_space` (plus any sibling live spaces in `spaces` mapping a source in `mapped_ok`) outside `tracked` to update `Attempt` (`rejected = None`, `installed`, `template_import_gen`), call `space.mark_source_from_disk`, and close startup-block tagging via `space.seal_startup()` on both upgraded and extra live spaces, and calls `trim_anon_templates()` to reclaim `templates.arena` (`RssAnon -> RssFile`) whenever `(had_published || !mapped_ok.is_empty()) && (!mapped_ok.is_empty() || anon_before >= 4 MiB || anon_now >= 4 MiB) && stores_now - stores_before < 512`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/boot`: `Machine::start` installs `Kernel::dbt_cache`; `Machine::drop` calls `wait_background_loads` and `flush_pending`.
- `kernel/mmu`: `Mm`/`CodeGroup` construct `DiskSource`, call `DbtDiskCache::{record_sources, prewarm_relro_sources, enqueue_persist, flush_pending}`, provide `Mm::live_disk_persist_snapshot`, and package `DiskLoads`.
- `kernel/process`: `task::load_disk` invokes `DbtDiskCache::{read_for_load, install_loaded, finish_load}` around `Mm::accepts_disk_load`; `Machine::trim_memory` calls `collect_live_disk_spaces` and `persist_live_spaces_for_trim`; `Kernel` owns `dbt_quiescent: QuiescentTracker`.
- `kernel/time`: `machine::timers` polls `check_quiescent`.
- `kernel/hostmem`: `release_unmapped` drains `Unmapped::disk_cache` via `flush_pending` off-BKL.

### Outbound

- `engine/dbt-cache`: `DbtCacheImage`, `ValidatedDbtCacheImage`, `import_dbt_mapped_templates` (`MappedTemplateImport`, `MappedTemplateError`), `dbt_template_generation`, `dbt_template_stats`, `trim_anon_templates`, `DbtSpace::{block_count, source_persist_counts, has_source_blocks, mark_source_from_disk, export_source, export_new_source, prewarm_source, prewarm_validated_source, prewarm_mapped_source}` (plus test-only `import_dbt_templates`, `source_block_count`).
- `engine/dbt`: `DbtSpace::{reserve_table, cancel_bg_prewarm, seal_startup}`, `DbtSource`, `DbtRegs` (plus test-only `trim_dbt_pool`, `Dbt`, `appine_dbt_force_capacity_flush_for_test`).
- `engine/mmu`: `&Mmu` forwarded by `install_loaded` to `DbtSpace::prewarm_validated_source`.
- `kernel/process`: `crate::kernel::bkl_held()` debug assertions in `read_for_load_with_options` and `finish_load`.
- `hal`: `appine_hal::{open_at, unlink_at, set_times_fd, TIME_NOW}`.
- Host OS (`libc`): `flock`, `renameat`, `fdopendir`/`rewinddir`/`readdir`/`closedir`, `fstatat`, `geteuid`, `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_CREAT | O_EXCL | AT_SYMLINK_NOFOLLOW`.

## Invariants and gotchas

- Deferred persistence never retains `Arc<DbtSpace>`: exporting bytes in memory lets the last owner return `DbtSpace` to the engine pool immediately.
- Lock ordering is strictly `writer -> tracked -> pending` (`tracked -> pending` in `install_loaded`; `writer -> pending`, `writer -> imported`, and `writer -> tracked` non-nested in `persist_live_spaces`/`flush_pending`; `imported` never nests with `tracked` or `pending`; `AsyncTemplateLoad::state` is a leaf lock; `Weak<DbtSpace>` upgrades and `mark_source_from_disk` run outside `tracked`). Background workers capture only `CacheHandle` / `Arc` clones of inner fields (and `Weak<DbtSpace>`), never `Arc<DbtDiskCache>`, avoiding self-join deadlocks on `Drop`/`Machine::drop`.
- `read_for_load` and `finish_load` must run off-BKL (`debug_assert!(!bkl_held())`); `install_loaded` runs under the BKL only after `Mm::accepts_disk_load`.
- `tracked` keys by `Arc::as_ptr(space) as usize`; `enqueue_persist` removes `&key` before any early return to prevent pointer-reuse aliasing.
- `PendingQueue::persisted` (1024-entry LRU) is in-memory: disk eviction or external deletion leaves its remembered count until it ages out.
- Only `Ok(n > 0)` sets `loaded.installed` and updates `persisted`; `TemplatesAsync` sets `loaded.installed = false` on the BKL thread because `"appine-dbt-load"` updates `persisted` and `mtime`. `Err(())` clears `persisted` and sets `attempt.rejected` so `enqueue_persist` bypasses `known` and `write` refuses to merge the bad generation back in.
- `BG_PREWARM_MAX_HOST_BYTES = 80 MiB` is passed to `DbtSpace::prewarm_mapped_source`, which tracks cumulative prewarm bytes per `DbtSpace` (reset on flush).
- `open_dir` and `read_image` reject symlinks (`O_NOFOLLOW`), group/world-writable modes (`mode & 0o022 != 0`), and non-`geteuid()` owners (`open_dir` returns `PermissionDenied`, `read_image` returns `InvalidData`; neither latches `read_only`); `scan_cache_dir` uses `AT_SYMLINK_NOFOLLOW`. Only raw OS `EROFS`/`EACCES` on write or `mtime` refresh latches `read_only = true`.
- `DiskSource::dbt_source.id[3]` folds `ctime_ns ^ mtime_ns.rotate_left(32)`, so `CodeGroup::covers` requires `DiskSource::group_source()`. Both `CodeGroup::record_disk_sources` and `enqueue_persist` drop `strictly_covers` pre-carve spans.

## Open questions

None.
