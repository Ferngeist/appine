# kernel/dbt-cache Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/dbt-cache.md` for the paired decision history (decisions from before the split are D16–D21 in `.agents/decisions/kernel/mmu.md`).
>
> Verified: 2026-12-16 (full mapping: 15 claims verified independently — 11 confirmed, 2 partial patched, 2 refuted patched)

## Responsibilities

`kernel/dbt-cache` manages the per-store persistent on-disk Tier 1 DBT template cache (`<store_dir>/dbt-cache/`, outside the guest namespace and store object recovery): tracking eligible executable sources per `DbtSpace`, orchestrating off-BKL disk reads, async mapped-template imports, background prewarming, and 24-hour lazy LRU `mtime` refreshes, snapshotting grown or `!from_disk` delta templates in memory at address-space teardown into a bounded per-store queue without pinning `DbtSpace`, and serializing `flock`-protected merges, atomic publication, stale-temp cleanup, and budget-capped eviction.

Root: `core/kernel/src/dbt_cache.rs` (implementation and 26 unit/integration tests).

Outside the module: `Mm`/`CodeGroup` source-eligibility hooks, `Vma::disk_content` capture/invalidation, `DiskLoads`, and `Mm::drop` teardown (`kernel/mmu`, `kernel/mm`); deferred flush batching in `Unmapped`/`release_unmapped` (`kernel/hostmem`); run-loop `load_disk` orchestration (`kernel/process`); `Machine::start` setup and `Machine::drop` final drain (`kernel/boot`); `Store::dbt_cache_dir` (`kernel/store`); `Executable::ephemeral` tagging for tmpfs and FUSE snapshots (`kernel/exec`, `kernel/vfs`, `kernel/fuse`); binary `.dbt` format, checksum, fingerprint, export, PC merge, and guest-word-verified prewarm (`engine/dbt-cache`, plus `DbtSpace::{reserve_table, cancel_bg_prewarm}` in `engine/dbt`).

## Key types

### Public cache types

- `DbtDiskCache` — per-store `Arc`-shared coordinator (`Kernel::dbt_cache`, `Mm::disk_cache`, `DiskLoads::cache`, `Unmapped::disk_cache`) holding `dir: PathBuf`, `read_only: Arc<AtomicBool>` (latched on `EROFS`/`EACCES`), `tracked: Mutex<HashMap<usize, SpaceState>>` (keyed by `Arc::as_ptr(space) as usize`), `pending: Arc<Mutex<PendingQueue>>`, `imported: Arc<Mutex<ImportedTemplates>>`, `writer: Mutex<()>`, and `bg_loads: Mutex<Vec<JoinHandle<()>>>` (pruned on spawn and joined in `wait_background_loads` / `Drop`).
- `DiskSource` — source identity wrapping `pub dbt_source: DbtSource` (`start`, `len`, `id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size]`) plus `ctime_ns` and `mtime_ns`. Exposes `group_source` (restoring plain `ctime_ns` in `id[3]` for `CodeGroup::covers`), `same_file`, `strictly_covers`, and internal `name(regs)` (128-bit FNV-1a formatted as `<32 lowercase hex>.dbt`).
- `LoadedImage` — off-BKL read result `{ pub src: DiskSource, payload: LoadedPayload, touch: Option<File>, installed: bool, bg_prewarm: Option<BgPrewarm> }` flowing from `read_for_load` through BKL `install_loaded` to off-BKL `finish_load`, where `LoadedPayload` is `Prewarm(Result<ValidatedDbtCacheImage, DbtCacheImage>)` (`<= 16 MiB`), `Templates(Result<(usize, u64), DbtCacheImage>)` (hit or sync mapped import), `TemplatesAsync { handle: Arc<AsyncTemplateLoad>, entries: usize }` (production `> 16 MiB` background zero-copy mapped import), or `TemplatesAborted` (stale generation / OOM without rejection), and `BgPrewarm` is `WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>)` or `Ready(Weak<DbtSpace>)`.

### Internal tracking and queue state

- `SpaceState` / `Attempt` — per-`DbtSpace` state (`attempts: HashMap<DiskSource, Attempt>`, `warm: bool`) where `Attempt` records `installed`, `template_import_gen: Option<u64>`, `rejected: Option<u64>` (`DefaultHasher` digest), and `async_import: Option<Arc<AsyncTemplateLoad>>` (resolved non-blockingly via `Attempt::resolve_async`).
- `PendingQueue` / `PendingImage` — bounded write queue (`items`, `bytes`; `MAX_PENDING_IMAGES = 32`, `MAX_PENDING_BYTES = 256 MiB`), active-writer shadow list (`writing`), and 1024-entry persisted-count LRU (`persisted`, `persisted_seq`; cap `MAX_PERSISTED_ENTRIES = 1024`). `PendingImage` carries `{ blocks, name, image, regs, src, rejected, require_base }` with no `Arc<DbtSpace>`.
- `ImportedTemplates` / `AsyncTemplateLoad` — per-cache deduplication map keyed by `dbt_template_generation()` and `(DiskSource, DbtRegs)` (`Ready(usize)` or `InFlight { handle, entries }`), cleared on template generation change and evicted per key on publish (`Arc::ptr_eq`-checked on async completion). `AsyncTemplateLoad` coordinates non-blocking outcome polling and `prewarm: Vec<Weak<DbtSpace>>` under a leaf mutex.

## Public entry points

- `DbtDiskCache`: `new`, `wait_background_loads`, `record_sources`, `read_for_load`, `install_loaded`, `finish_load`, `enqueue_persist`, `flush_pending`.
- `DiskSource`: `new`, `group_source`, `same_file`, `strictly_covers`.
- `LoadedImage`: public `src` field checked by `kernel/process` (`task::load_disk`) via `Mm::accepts_disk_load`.

## Data flow / lifecycle

### Initialization and source eligibility

- `Machine::start` sets `Kernel::dbt_cache = Some(Arc::new(DbtDiskCache::new(vfs.store().dbt_cache_dir())))` only when a store `vfs` is present and `options.tier == Tier::Dbt`, without touching disk until `lock_dir()`.
- `kernel/mmu` and `kernel/mm` gate eligibility before constructing `DiskSource`:
  - `Mm::map` captures `content::disk_version` (`(ctime_ns, mtime_ns, size)`, ignoring the 2-second racy window; `None` for `st_nlink == 0`, racy-tracked inodes, `shared`, `fill.is_some()`, `tmpfs.is_some()`) and omits `Vma::disk_content` for `FileSource::Ephemeral` (and `apply_refill_flags` on ephemeral `mremap`).
  - `Vma::invalidate_file_version` clears `disk_content` on `file_truncated` / `clip_file_mappings` and `refresh_file_extent`.
  - `Mm::disk_source` accepts only `!written`, `!WRITE`, executable `PrivateFile` VMAs with `file_id` and `disk_content`. `Mm::found_group` returns early when any executable VMA has `disk_content` without racy-window-cleared `content`.

### Source registration, carving, and warm-pool filtering

- `Mm::code_space` calls `record_disk_sources(space.block_count() == 0)` on attach, and `Mm::sync_except` calls `record_disk_sources(true)` on `full_exec_check`. In `CodeGroup`s, `Mm::record_disk_sources` filters to `group.covers(&src.group_source())`, `CodeGroup::record_disk_sources` drops wider pre-carve spans via `DiskSource::strictly_covers`, and `members > 1` skips locking `DbtDiskCache` when no RWX `PrivateFile` VMA exists and all covered live sources are in `group.disk_sources`.
- `DbtDiskCache::record_sources(space, live, group_sources, prune, load)` returns empty immediately without locking `tracked` on `live.is_empty() && !prune` (using a no-insert lookup on `live.is_empty() && prune`), inserts `SpaceState { attempts, warm: !load }` if absent, optionally retains attempts with `installed > 0`, `rejected.is_some()`, `async_import.is_some()`, `live` membership, or `group_sources` membership, and returns newly added `live` sources (filtered by `!space.has_source_blocks` when `warm`). `Mm::take_disk_loads` drains `pending_disk_loads` into `DiskLoads`.

### Off-BKL loading, BKL prewarm, and lazy LRU refresh

- `task::load_disk` runs off-BKL whenever `take_disk_loads()` returns `Some`:
  1. `read_for_load(sources, regs)` (`debug_assert!(!bkl_held())`) validates `dir` (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, `mode & 0o022 == 0 && uid == geteuid()`). Checks `imported` at `cur_gen = dbt_template_generation()` (`Templates(Ok)` or `TemplatesAsync` with `touch: None`), else opens `<fnv1a-128>.dbt` (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, owner/mode/regular, `128..=256 MiB`), maps via `DbtCacheImage::from_trusted_file`, and retains `touch = Some(file)` iff `!read_only && mtime <= now - 24h`. Images `<= 16 MiB` (`PREWARM_MAX_IMAGE_BYTES`) validate off-BKL into `Prewarm`; larger production images register `ImportedEntry::InFlight` and spawn `"appine-dbt-load"` running `import_dbt_mapped_templates(..., Some(cur_gen))`, returning `TemplatesAsync { handle, entries }`. On `Loaded`, the worker runs `space.prewarm_mapped_source(&src.dbt_source, BG_PREWARM_MAX_HOST_BYTES [80 MiB])` on queued weak spaces, promotes `InFlight -> Ready`, records `persisted`, and refreshes `touch` mtime (`set_times_fd`); `StaleGeneration`/`OutOfMemory` -> `Aborted`; `Invalid(raw)` -> `Rejected(digest)`.
  2. Under BKL, for each `loaded` passing `mm.accepts_disk_load(&pending.space, loaded.src)`, `install_loaded` attaches `TemplatesAsync` to `attempt.async_import`, pre-sizes `space.reserve_table((entries / 4).min(196_608))` for `entries >= 16_384`, and queues `BgPrewarm::WaitAsync` (`loaded.installed = false`), skips `TemplatesAborted`, or dispatches `Prewarm`/`Templates`/`Err`, updating `attempts[src]` and `pending.persisted` (`Ok(n > 0)` sets `installed` and `persisted`; `Ok(0)` sets neither).
  3. Off-BKL, `finish_load` (`debug_assert!(!bkl_held())`) dispatches `BgPrewarm` (`WaitAsync` enqueues on `AsyncTemplateLoad` or spawns `"appine-dbt-prewarm"` if finished; `Ready` spawns `"appine-dbt-prewarm"` directly, even when `read_only`) and refreshes `touch` mtime (`TIME_NOW`, latching `read_only = true` on `EROFS | EACCES`).

### Teardown export, merging, publication, and eviction

- On `Mm::drop` (last `CodeGroup` member or ungrouped `CodeSpace`), `Mm::persist_after_unlock` calls `enqueue_persist`: cancels `space.cancel_bg_prewarm()`, removes `tracked[key]` first, checks `!read_only`, `space.block_count() >= 512`, and `pending.has_room(1)`, resolves finished `attempt.async_import`, computes `known` (`0` if `rejected`), drops `strictly_covers` spans, excludes `template_import_gen.is_some()` from `loaded`, queries `(counts, new_counts) = space.source_persist_counts`, exports candidates (`export_new_source` with `min(growth_step(known), 8192)` when `grew_new`, `export_source(..., 1, 0)` directly when `attempt.installed > 0` (`require_base = true`), else standalone `export_source(..., 512, 32 KiB)` falling back to `require_base = true` when `known > 0`), rechecks `latest_known` for non-delta unrejected candidates, and queues `PendingImage` (`<= 32` items, `<= 256 MiB`).
- When `enqueue_persist` returns `true`, `Mm::persist_after_unlock` defers `cache` onto `UNMAPPED` (flushed off-BKL at the end of `release_unmapped`) or calls `flush_pending()` directly.
- `flush_pending` (also called on `Machine::drop` after `kill_all` and `wait_background_loads`) takes `writer`, drains `pending.items` into `pending.writing`, acquires `lock_dir()` (`0o700`, `flock(LOCK_EX)`) once per batch, merges against valid non-rejected on-disk `latest` via `old.merge` (dropping `require_base` jobs if missing/rejected/incompatible -> `Skipped`), skips identical bytes (`Unchanged`), writes `.appine-dbt-<pid>-<seq>.tmp` (`O_CREAT | O_EXCL | O_NOFOLLOW`, `0o600`) and replaces via `renameat` without `fsync` (evicting to `0` on `ENOSPC` and retrying once), updates `persisted` and evicts published keys from `imported`, and whenever at least one image was published runs `evict_exempt` once (`512 MiB` / `1024` files -> `384 MiB` / `768` files, exempting batch-published names and unlinking stale `.tmp` files `> 60 s` old).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/boot`: `Machine::start` installs `Kernel::dbt_cache`; `Machine::drop` calls `wait_background_loads` and `flush_pending`.
- `kernel/mmu`: `Mm`/`CodeGroup` construct `DiskSource`, call `DbtDiskCache::{record_sources, enqueue_persist, flush_pending}`, and package `DiskLoads`.
- `kernel/process`: `task::load_disk` invokes `DbtDiskCache::{read_for_load, install_loaded, finish_load}` around `Mm::accepts_disk_load`.
- `kernel/hostmem`: `release_unmapped` drains `Unmapped::disk_cache` via `flush_pending` off-BKL.

### Outbound

- `engine/dbt-cache`: `DbtCacheImage`, `ValidatedDbtCacheImage`, `import_dbt_mapped_templates` (`MappedTemplateImport`, `MappedTemplateError`), `dbt_template_generation`, `DbtSpace::{block_count, source_persist_counts, has_source_blocks, export_source, export_new_source, prewarm_source, prewarm_validated_source, prewarm_mapped_source}` (plus test-only `import_dbt_templates`, `source_block_count`).
- `engine/dbt`: `DbtSpace::{reserve_table, cancel_bg_prewarm}`, `DbtSource`, `DbtRegs` (plus test-only `trim_dbt_pool`, `Dbt`, `appine_dbt_force_capacity_flush_for_test`).
- `engine/mmu`: `&Mmu` forwarded by `install_loaded` to `DbtSpace::prewarm_validated_source`.
- `kernel/process`: `crate::kernel::bkl_held()` debug assertions in `read_for_load_with_options` and `finish_load`.
- `hal`: `appine_hal::{open_at, unlink_at, set_times_fd, TIME_NOW}`.
- Host OS (`libc`): `flock`, `renameat`, `fdopendir`/`rewinddir`/`readdir`/`closedir`, `fstatat`, `geteuid`, `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_CREAT | O_EXCL | AT_SYMLINK_NOFOLLOW`.

## Invariants and gotchas

- Deferred persistence never retains `Arc<DbtSpace>`: exporting bytes in memory lets the last owner return `DbtSpace` to the engine pool immediately.
- Lock ordering is strictly `writer -> tracked -> pending` (`tracked -> pending` in `install_loaded`; `writer -> pending` and `writer -> imported` non-nested in `flush_pending`; `imported` never nests with `tracked` or `pending`; `AsyncTemplateLoad::state` is a leaf lock). Background workers capture only `Arc` clones of `imported`, `pending`, `read_only` (and `Weak<DbtSpace>`), never `Arc<DbtDiskCache>`, avoiding self-join deadlocks on `Drop`/`Machine::drop`.
- `read_for_load` and `finish_load` must run off-BKL (`debug_assert!(!bkl_held())`); `install_loaded` runs under the BKL only after `Mm::accepts_disk_load`.
- `tracked` keys by `Arc::as_ptr(space) as usize`; `enqueue_persist` removes `&key` before any early return to prevent pointer-reuse aliasing.
- `PendingQueue::persisted` (1024-entry LRU) is in-memory: disk eviction or external deletion leaves its remembered count until it ages out.
- Only `Ok(n > 0)` sets `loaded.installed` and updates `persisted`; `TemplatesAsync` sets `loaded.installed = false` on the BKL thread because `"appine-dbt-load"` updates `persisted` and `mtime`. `Err(())` clears `persisted` and sets `attempt.rejected` so `enqueue_persist` bypasses `known` and `write` refuses to merge the bad generation back in.
- `BG_PREWARM_MAX_HOST_BYTES = 80 MiB` is passed to `DbtSpace::prewarm_mapped_source`, which tracks cumulative prewarm bytes per `DbtSpace` (reset on flush).
- `open_dir` and `read_image` reject symlinks (`O_NOFOLLOW`), group/world-writable modes (`mode & 0o022 != 0`), and non-`geteuid()` owners (`open_dir` returns `PermissionDenied`, `read_image` returns `InvalidData`; neither latches `read_only`); `scan_cache_dir` uses `AT_SYMLINK_NOFOLLOW`. Only raw OS `EROFS`/`EACCES` on write or `mtime` refresh latches `read_only = true`.
- `DiskSource::dbt_source.id[3]` folds `ctime_ns ^ mtime_ns.rotate_left(32)`, so `CodeGroup::covers` requires `DiskSource::group_source()`. Both `CodeGroup::record_disk_sources` and `enqueue_persist` drop `strictly_covers` pre-carve spans.

## Open questions

None.
