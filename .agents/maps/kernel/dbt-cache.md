# kernel/dbt-cache Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/dbt-cache.md` for the paired decision history (decisions from before the split are D16–D21 in `.agents/decisions/kernel/mmu.md`).
>
> Verified: 2026-12-04 (full mapping after split from kernel/mmu: 15 adversarial claims checked — 13 confirmed, 2 partial patched, 0 refuted, 0 confirmed bugs)
>
> Maintained: 2026-12-15 (targeted verification only since the full mapping; latest change: off-BKL background prewarming of large mapped .dbt images up to 80 MiB via AsyncTemplateLoad handoff and appine-dbt-prewarm workers with teardown cancellation)

## Responsibilities

`kernel/dbt-cache` manages the per-store persistent on-disk Tier 1 DBT template cache (`<store_dir>/dbt-cache/`, outside the guest namespace and store object recovery): tracking eligible executable sources per `DbtSpace`, orchestrating off-BKL disk reads and lazy LRU `mtime` refreshes, snapshotting grown templates in memory at address-space teardown into a bounded per-store queue without pinning `DbtSpace`, and serializing `flock`-protected merges, atomic publication, stale-temp cleanup, and budget-capped eviction.

Root: `core/kernel/src/dbt_cache.rs` (implementation and unit/integration tests).

Outside the module: `Mm`/`CodeGroup` source-eligibility hooks, `Vma::disk_content` capture/invalidation, `DiskLoads`, and `Mm::drop` teardown (`kernel/mmu`, `kernel/mm`); deferred flush batching in `Unmapped`/`release_unmapped` (`kernel/hostmem`); run-loop `load_disk` orchestration (`kernel/process`); `Machine::start` setup and `Machine::drop` final drain (`kernel/boot`); `Store::dbt_cache_dir` (`kernel/store`); `Executable::ephemeral` tagging for tmpfs and FUSE snapshots (`kernel/exec`, `kernel/vfs`, `kernel/fuse`); binary `.dbt` format, checksum, fingerprint, export, PC merge, and guest-word-verified prewarm (`engine/dbt`).

## Key types

### Public cache types

- `DbtDiskCache` — per-store `Arc`-shared coordinator (`Kernel::dbt_cache`, `Mm::disk_cache`, `DiskLoads::cache`, `Unmapped::disk_cache`) holding `dir: PathBuf`, `read_only: Arc<AtomicBool>` (latched on `EROFS`/`EACCES`), `tracked: Mutex<HashMap<usize, SpaceState>>` (keyed by `Arc::as_ptr(space) as usize`), `pending: Arc<Mutex<PendingQueue>>`, `imported: Arc<Mutex<ImportedTemplates>>`, `writer: Mutex<()>`, and `bg_loads: Mutex<Vec<JoinHandle<()>>>` (pruned on spawn and joined in `wait_background_loads` / `Drop`).
- `DiskSource` — source identity wrapping `pub dbt_source: DbtSource` (`start`, `len`, `id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size]`) plus `ctime_ns` and `mtime_ns`. Exposes `group_source` (restoring plain `ctime_ns` in `id[3]` for `CodeGroup::covers`), `same_file`, `strictly_covers`, and internal `name(regs)` (128-bit FNV-1a over `[dev, ino, offset, start, len, ctime_ns, mtime_ns, size, regs as u64]` formatted as `<32 lowercase hex>.dbt`).
- `LoadedImage` — off-BKL read result `{ pub src: DiskSource, payload: LoadedPayload, touch: Option<File>, installed: bool, bg_prewarm: Option<BgPrewarm> }` flowing from `read_for_load` through BKL `install_loaded` to off-BKL `finish_load`, where `LoadedPayload` is `Prewarm(Result<ValidatedDbtCacheImage, DbtCacheImage>)` (`<= 16 MiB`), `Templates(Result<(usize, u64), DbtCacheImage>)` (cache hit or sync mapped-template import), `TemplatesAsync { handle: Arc<AsyncTemplateLoad>, entries: usize }` (background zero-copy mapped-template import for `> 16 MiB` images), or `TemplatesAborted` (stale generation / OOM without rejection), and `BgPrewarm` is `WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>)` or `Ready(Weak<DbtSpace>)`.

### Internal tracking and queue state

- `SpaceState` / `Attempt` — per-`DbtSpace` state (`attempts: HashMap<DiskSource, Attempt>`, `warm: bool`) where `Attempt` records `installed: usize`, `template_import_gen: Option<u64>` (generation at which a `> 16 MiB` image was template-imported, `None` for eager prewarm/uncached), `rejected: Option<u64>` (process-local `DefaultHasher` digest of rejected image bytes), and `async_import: Option<Arc<AsyncTemplateLoad>>` (resolved non-blockingly in `install_loaded` / `enqueue_persist`).
- `PendingQueue` / `PendingImage` — bounded write queue (`items`, `bytes`; caps `MAX_PENDING_IMAGES = 32`, `MAX_PENDING_BYTES = 256 MiB`), active-writer shadow list (`writing`), and 1024-entry persisted-count LRU (`persisted`, `persisted_seq`; cap `MAX_PERSISTED_ENTRIES = 1024`). `PendingImage` carries `{ blocks, name, image, regs, src, rejected, require_base }` with no `Arc<DbtSpace>`.
- `ImportedTemplates` — per-cache deduplication map `{ generation: u64, sources: HashMap<(DiskSource, DbtRegs), ImportedEntry> }` (`Ready(usize)` or `InFlight { handle: Arc<AsyncTemplateLoad>, entries: usize }`) keyed by `appine_engine::dbt_template_generation()` so large (`> 16 MiB`) `.dbt` images are validated and indexed once per template generation across address spaces, cleared on template generation change, evicted per key on publish (checked via `Arc::ptr_eq` on async completion to prevent stale overwrites).

## Public entry points

- `DbtDiskCache`: `new`, `wait_background_loads`, `record_sources`, `read_for_load`, `install_loaded`, `finish_load`, `enqueue_persist`, `flush_pending`.
- `DiskSource`: `new`, `group_source`, `same_file`, `strictly_covers`.
- `LoadedImage`: public `src` field checked by `kernel/process` (`task::load_disk`) via `Mm::accepts_disk_load`.

## Data flow / lifecycle

### Initialization and source eligibility

- `Machine::start` sets `Kernel::dbt_cache = Some(Arc::new(DbtDiskCache::new(vfs.store().dbt_cache_dir())))` only when a store `vfs` is present and `options.tier == Tier::Dbt`, without touching disk until the first write (`lock_dir`).
- `kernel/mmu` and `kernel/mm` gate eligibility before constructing `DiskSource`:
  - `Mm::map` captures `content::disk_version` (`(ctime_ns, mtime_ns, size)`, ignoring the 2-second racy window; returns `None` for `st_nlink == 0` including memfds/deleted objects or `WRITABLY_SHARED` files) only when `!shared && fill.is_none() && tmpfs.is_none()`, and omits `Vma::disk_content` for `FileSource::Ephemeral` (tmpfs executables via `Store::is_ephemeral`, FUSE program snapshots via `Executable::ephemeral`, and ephemeral `mremap(MREMAP_DONTUNMAP)` refills).
  - `Vma::invalidate_file_version` clears `disk_content` on any file truncation (`file_truncated` / `clip_file_mappings`, including sub-page truncations) and on mapped-file growth (`refresh_file_extent`, both in-place and when splitting a newly mapped tail).
  - `Mm::disk_source` accepts only unmodified (`!written`), non-writable (`!WRITE`), executable `PrivateFile` VMAs with both `file_id` and `disk_content`.
  - When `disk_cache` is enabled and any executable VMA has `disk_content` without racy-window-cleared `content`, `Mm::found_group` returns early so the process keeps a private tag-0 `DbtSpace` able to prewarm and persist on that boot.

### Source registration, carving, and warm-pool filtering

- `Mm::code_space` calls `record_disk_sources(space.block_count() == 0)` on initial attach, and `Mm::sync_except` calls `record_disk_sources(true)` on `ExecChanges::full` (file/vDSO executable changes, or when an incremental private executable range overlaps `CodeGroup::ranges`, skipping non-conflicting anonymous/shared `PROT_EXEC` toggles). In `CodeGroup`s, `Mm::record_disk_sources` filters live sources to group-covered mappings (`covers(&src.group_source())`, excluding demoted/private ranges), `CodeGroup::record_disk_sources` replaces wider same-file pre-carve spans (`old.strictly_covers(&src)`) once a narrower segment (e.g. carved `.text` after `ld-musl` maps `.data`) appears and skips wider spans thereafter, and multi-member groups (`members > 1`) short-circuit without allocating or locking `DbtDiskCache` when every group-covered live source is already in `group.disk_sources` (demoted entries are pruned from `group.disk_sources` on demotion).
- `DbtDiskCache::record_sources(space, live, group_sources, prune, load)`:
  1. Returns empty if `live.is_empty() && !prune`; if `live.is_empty()` with `prune`, looks up `tracked[key]` without inserting a new `SpaceState`.
  2. Otherwise inserts `SpaceState { attempts, warm: !load }` if absent, latching `warm` once on first non-empty registration.
  3. When `prune && !attempts.is_empty()` (non-grouped or `CodeGroup` with `members <= 1`), retains attempts with `installed > 0`, `rejected.is_some()`, `async_import.is_some()`, membership in `live` (using a temporary `HashSet` when `live.len() > 16`), or membership in `group_sources`; vanished miss attempts are dropped.
  4. When `!load || live.is_empty()`, ensures each `live` source has an `Attempt` entry and returns empty.
  5. When `load`, inserts vacant `live` sources into `attempts` and collects them as `fresh`, drops `tracked`, and if `warm` retains only `!space.has_source_blocks(&src.dbt_source)` (covering live and parked shared blocks so pooled spaces skip disk reads for late-mapped libraries).
- Returned sources accumulate in `Mm::pending_disk_loads` (cleared on leaving a multi-member group in `check_code_group`) and drain via `Mm::take_disk_loads` (`DiskLoads`).

### Off-BKL loading, BKL prewarm, and lazy LRU refresh

- `kernel/process` (`task::load_disk`) runs outside guest mode and off the BKL whenever `take_disk_loads()` returns `Some`: before `Dbt::attach` on initial Tier 1 attach, `space_generation` re-attach (leaving a multi-member `CodeGroup`), and `Flow::Exec`, and after BKL handling on `Flow::Continue` when `dbt.is_some()`:
  1. `read_for_load(sources, regs)` (`debug_assert!(!bkl_held())`) pins `dir` via `open_dir()` (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, requiring `meta.is_dir()` and `trusted_owner_and_mode`: `mode & 0o022 == 0 && uid == geteuid()`). On failure it returns empty. Otherwise it computes `touch_before = (!read_only).then(|| now - 24h)` (`LRU_TOUCH_INTERVAL`) and snapshots `cur_gen = appine_engine::dbt_template_generation()`; per source it first checks `imported` (on `generation == cur_gen` hit, returns `LoadedPayload::Templates(Ok((entries, cur_gen)))` or `TemplatesAsync(handle)` with `touch: None` and zero disk I/O), else calls `read_image`:
     - Opens `<fnv1a-128>.dbt` with `appine_hal::open_at(dir, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK, 0)` (HAL adds `O_CLOEXEC`).
     - Rejects non-regular files, untrusted owner/mode, or sizes outside `128..=MAX_IMAGE_BYTES (256 MiB)`.
     - Maps the file read-only (`PROT_READ`, `MAP_PRIVATE`) via `unsafe { DbtCacheImage::from_trusted_file(fd, len) }` (zero anonymous copy), retaining `touch = Some(file)` iff `touch_before` is `Some(cutoff)` and `meta.modified() <= cutoff`.
     - If `len <= PREWARM_MAX_IMAGE_BYTES (16 MiB)`, validates off-BKL via `image.validate(src.dbt_source, regs)` into `LoadedPayload::Prewarm`. Otherwise records `entries = image.entry_count()`, registers `ImportedEntry::InFlight { handle, entries }` in `imported`, and spawns an `"appine-dbt-load"` background thread running `appine_engine::import_dbt_mapped_templates(image, &src.dbt_source, regs, Some(cur_gen))`, returning `LoadedPayload::TemplatesAsync { handle, entries }` immediately. On `Loaded { entries, generation }`, the worker resolves `handle` via `finish_and_take_prewarm`, promotes `InFlight -> Ready` (if still matching `Arc::ptr_eq`), records `persisted`, runs `space.prewarm_mapped_source(&src.dbt_source, BG_PREWARM_MAX_HOST_BYTES (80 MiB))` for every weak space registered on `handle`, and refreshes `touch` mtime off-BKL; on `StaleGeneration` / `OutOfMemory`, marks `Aborted` and cancels `InFlight`; on `Invalid(raw)`, records `Rejected(generation(&raw))`, cancels `InFlight`, and clears `persisted`. Per-file I/O errors are skipped silently.
  2. If any images loaded, `load_disk` takes the BKL and for each `loaded` checks `mm.accepts_disk_load(&pending.space, loaded.src)` (matching `CodeSpace` pointer, `CodeGroup::covers` when grouped, and live `DiskSource` VMA) before calling `install_loaded`.
  3. `install_loaded(space, mmu, regs, loaded)` attaches `LoadedPayload::TemplatesAsync { handle, entries }` onto `attempt.async_import` (pre-sizing `space.reserve_table((entries / 4).min(196_608))` when `entries >= 16_384`, resolving non-blockingly if already finished, and setting `loaded.bg_prewarm = Some(BgPrewarm::WaitAsync(Arc::downgrade(space), Arc::clone(handle)))` when `entries > 0`), skips `TemplatesAborted`, or dispatches `LoadedPayload::Prewarm(Ok(valid))` to `space.prewarm_validated_source(mmu, valid)`, `LoadedPayload::Templates(Ok((entries, import_gen)))` directly to `(Ok(*entries), Some(*import_gen))` (also calling `space.reserve_table((entries / 4).min(196_608))` when `entries >= 16_384` and setting `loaded.bg_prewarm = Some(BgPrewarm::Ready(Arc::downgrade(space)))` when `entries > 0`), and `Err(_)` directly to `(Err(()), None)`, then under `tracked` (and nested `pending`) updates `attempts[src]`:
     - `Ok(n)`: sets `attempt.installed = n` and `attempt.template_import_gen = (n > 0).then_some(import_gen).flatten()`; when `n > 0`, calls `pending.record_persisted((src, regs), n)`.
     - `Err(())`: clears `attempt.template_import_gen`, sets `attempt.rejected = loaded.rejected_generation()`, and removes `(src, regs)` from `pending.persisted`.
     - Sets `loaded.installed = matches!(result, Ok(n) if n > 0)`. `Ok(0)` neither updates `persisted`, sets `installed`, nor marks rejection.
  4. Off-BKL, `finish_load(images)` (`debug_assert!(!bkl_held())`) dispatches each `loaded.bg_prewarm` (even when `read_only` is true): `WaitAsync` hands off to `handle.enqueue_prewarm(weak_space)` so the `"appine-dbt-load"` worker runs it on completion (spawning `"appine-dbt-prewarm"` tracked in `bg_loads` if the async import already finished), and `Ready` spawns `"appine-dbt-prewarm"` directly. Then, when `!read_only && loaded.installed && touch.is_some()`, calls `appine_hal::set_times_fd(fd, None, Some(TIME_NOW))` (`[UTIME_OMIT, UTIME_NOW]`), latching `read_only = true` on `EROFS | EACCES`. Dropping `images` releases buffers and fds off-BKL.

### Teardown export and pending queue admission

- On `Mm::drop` (last `CodeGroup` member when `remaining == 0`, passing `group.disk_sources`; or ungrouped `CodeSpace`, passing `self.disk_code_sources()`), `Mm::persist_after_unlock` calls `enqueue_persist(space, regs, final_sources)`:
  1. Calls `space.cancel_bg_prewarm()` and removes `tracked[key]` first (before any early return), then returns `false` if `read_only`, `space.block_count() < MIN_PERSIST_BLOCKS (512)`, or `!pending.has_room(1)`.
  2. Under `pending`, deduplicates `final_sources`, resolves any finished `attempt.async_import` without blocking, and computes `known`: `0` if `attempt.rejected.is_some()` (so in-flight jobs cannot suppress repairing a rejected image), else `attempt.installed.max(pending.known_blocks((src, regs)))`, taking the max across `persisted` (updating its LRU sequence), `items`, and `writing`.
  3. Drops `pending`, filters out any source that `strictly_covers` another final source, sums `loaded = sum(attempt.installed)` over eagerly prewarmed sources (`template_import_gen.is_none()`), and evaluates growth with `growth_step(known) = max(256, known / 4)` and `template_growth_step(known) = min(growth_step(known), 8192)`:
     - Non-template-imported sources with `require_base = attempt.installed > 0` require `total >= loaded + step`; with `known > 0`, `total >= known + step` and `threshold = max(512, known + step)`; else `threshold = 512`.
     - Template-imported sources with unchanged template generation (`known > 0 && attempt.template_import_gen == Some(cur_gen)`) set `template_new_step = Some(template_growth_step(known))` and allow `total >= min(threshold, step)` so smaller multi-process working sets with `>= step` genuinely uncached blocks still qualify for delta merging.
  4. Sorts qualifying candidates by `(start, len)` and counts `(total, new)` blocks (including capacity-flushed blocks, with `new` excluding `from_disk` blocks) in one `space.source_persist_counts` pass.
  5. For each candidate where `src_blocks >= threshold` or `template_new_step.is_some_and(|s| src_new >= s)` (breaking if `!pending.has_room(1)`), `export_candidate` builds the export:
     - If `grew_new`, exports only newly translated blocks via `space.export_new_source(&src.dbt_source, 1, 0)` (`require_base = true`, `blocks = attempt.installed + src_new`, skipping the final `latest_known` growth recheck).
     - Else if `require_base`, exports via `space.export_source(&src.dbt_source, None, 1, 0)` (`job_require_base = true`).
     - Else tries standalone `export_source(..., None, 512, 32 KiB)` (`job_require_base = false`); if `None` and `known > 0` (grown pooled space whose prewarmed blocks are absent from the global template arena), falls back to `export_source(..., None, 1, 0)` with `job_require_base = true`.
  6. Under `pending`, unrejected non-template-delta candidates recheck `latest_known = attempt.installed.max(pending.known_blocks((src, regs)))` against `src_blocks >= latest_known + growth_step(latest_known)`. If `pending.has_room(len)` (`items.is_empty()` or `items.len() < 32 && bytes + len <= 256 MiB`), pushes `PendingImage`, adds `len` to `bytes`, and sets `enqueued = true`.
- When `enqueue_persist` returns `true`, `Mm::persist_after_unlock` records `cache` on lazy thread-local `UNMAPPED` via `with_deferred` (flushed off-BKL at the end of `release_unmapped`, after `Mmu` free, host-memory release, and `UNMAPPING` decrement) or calls `flush_pending()` directly when BKL deferral is inactive.

### Serialized disk publication, merging, and eviction

- `flush_pending()` (called by `release_unmapped`, direct `persist_after_unlock`, and `Machine::drop` after `kill_all` and before `sync`) acquires `writer`, drains `pending.items` (zeroing `pending.bytes`, copying `(key, blocks)` into `pending.writing`), lazily acquires `lock_dir()` once for the batch (creating `dir` `0o700`, pinning/validating via `open_dir()`, and taking `libc::flock(dir, LOCK_EX)`), and runs `write(locked, &job) -> io::Result<WriteOutcome>` (`Skipped` | `Unchanged(entries)` | `Published(entries)`) per job while `!read_only`:
  1. Reads existing `latest` via `read_image(dir, name, None)`, treating `InvalidData` and `ENOENT | ELOOP | EACCES` as `None` and propagating other errors.
  2. If `latest` exists and `job.accepts(old)` (`rejected.is_none_or(|bad| generation(old) != bad)`), merges via `old.merge(&job.image, &job.src.dbt_source, job.regs)` (`old` wins on duplicate PCs).
  3. Selects `merged` if present; returns `Ok(Skipped)` (skipping publication and not advancing `persisted`) if `None && job.require_base`; else selects `&job.image` (standalone export replaces missing, rejected, or incompatible files).
  4. Computes `entries = image.entry_count()`; identical bytes (`latest == selected`) skip writing and return `Ok(Unchanged(entries))`.
  5. `publish_image` creates `.appine-dbt-<pid>-<seq>.tmp` (`O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW`, `0o600`, retrying `EEXIST`), writes all bytes, and renames atomically via `renameat` without `fsync` (unlinking temp on error). On `ENOSPC`, runs `evict(dir, name, 0, 0)` (which also unlinks stale `.tmp` files via `scan_cache_dir`) and retries once, returning `Ok(Published(entries))`.
- After each job, `flush_pending` zeroes `pending.writing[idx].1`, records `pending.record_persisted((src, regs), entries)` on `Ok(Published(entries))` (evicting `(src, regs)` from `imported` after dropping `pending`) and `job.blocks.max(entries)` on `Ok(Unchanged(entries))` (evicting the lowest-`seq` entry at 1024 entries), tracks published names in a `HashSet`, and on `EROFS | EACCES` (from `lock_dir` or `write`) latches `read_only = true` and breaks. After the loop, if any job returned `Published`, it runs `evict_exempt(locked, |n| published.contains(n), 512 MiB, 1024)` once for the batch — `scan_cache_dir` unlinks regular `.appine-dbt-*.tmp` files with `st_mtime < now - 60` and stats regular `.dbt` files (`fstatat(..., AT_SYMLINK_NOFOLLOW)`), exempts every name published in the batch, and if `bytes > max_bytes || count > max_files`, sorts remaining entries ascending by `(st_mtime, st_mtime_nsec, name, size)` and unlinks oldest until `count <= max_files * 3 / 4 && bytes <= max_bytes * 3 / 4` (384 MiB and 768 files). Finally it clears `pending.writing`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/boot`: `Machine::start` installs `Kernel::dbt_cache` (`DbtDiskCache::new(vfs.store().dbt_cache_dir())`) for `Tier::Dbt`; `Machine::drop` calls `wait_background_loads` and `flush_pending`.
- `kernel/mmu`: `Mm`/`CodeGroup` call `DiskSource::{new, group_source, strictly_covers}`, `DbtDiskCache::{record_sources, enqueue_persist}` (plus direct `flush_pending` fallback), and package `DiskLoads`.
- `kernel/process`: `task::load_disk` invokes `DbtDiskCache::{read_for_load, install_loaded, finish_load}` around BKL `Mm::accepts_disk_load` revalidation.
- `kernel/hostmem`: `release_unmapped` drains `Unmapped::disk_cache` via `flush_pending` off-BKL after releasing host memory and `UNMAPPING`.

### Outbound

- `engine/dbt`: `DbtSpace` (`block_count`, `source_persist_counts`, `has_source_blocks`, `export_source`, `export_new_source`, `prewarm_source`, `prewarm_validated_source`, `prewarm_mapped_source`, `cancel_bg_prewarm`, `reserve_table`), `DbtCacheImage` (`from_trusted_storage`, `from_trusted_file`, `as_bytes`, `entry_count`, `validate`, `merge`), `ValidatedDbtCacheImage`, `import_dbt_mapped_templates` (`MappedTemplateImport`, `MappedTemplateError`), `dbt_template_generation`, `DbtSource`, `DbtRegs` (plus `import_dbt_templates`, `source_block_count`, `trim_dbt_pool` in tests).
- `kernel/mmu`: `&Mmu` forwarded by `install_loaded` to `DbtSpace::prewarm_validated_source` (and `Mm`/`CodeGroups` in tests).
- `kernel/process`: `crate::kernel::bkl_held()` debug assertions in `read_for_load` and `finish_load`.
- `hal`: `appine_hal::open_at`, `unlink_at`, `set_times_fd`, `TIME_NOW`.
- Host OS (`libc`): `flock`, `renameat`, `fdopendir`/`rewinddir`/`readdir`/`closedir`, `fstatat`, `geteuid`, `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_CREAT | O_EXCL`.

## Invariants and gotchas

- Deferred persistence must never retain an `Arc<DbtSpace>`: exporting bytes in memory lets the last owner return its `DbtSpace` to the engine pool before an awakened parent spawns its next child.
- Lock ordering is strictly `writer -> tracked -> pending` (`tracked -> pending` in `install_loaded`; `writer -> pending` and `writer -> imported` non-nested in `flush_pending`; `imported` is never nested with `tracked` or `pending`; `AsyncTemplateLoad::state` is a leaf lock). Background workers capture only `Arc` clones of `imported`, `pending`, and `read_only` (never `Arc<DbtDiskCache>`), so `Drop for DbtDiskCache` and `Machine::drop` join `bg_loads` without self-join risk. `read_for_load` and `finish_load` must run off-BKL (`debug_assert!(!bkl_held())`); `install_loaded` runs under the BKL only after `Mm::accepts_disk_load`.
- `tracked` keys by `Arc::as_ptr(space) as usize`; every registered space must call `enqueue_persist` on `Mm::drop` before `Arc<DbtSpace>` drops (`tracked.remove(&key)` runs before any early return) to prevent pointer-reuse aliasing and leaks.
- `PendingQueue::persisted` (1024-entry LRU) is in-memory: disk eviction or external deletion leaves its remembered count until it ages out, so a later exit within `growth_step(known)` may skip recreating a missing file.
- Only `Ok(n)` with `n > 0` sets `loaded.installed` and updates `persisted`; `Ok(0)` neither touches `mtime` nor marks rejection. `Err(())` clears `persisted` and records `attempt.rejected` so `enqueue_persist` bypasses `known` (including in-flight jobs) and `write` refuses to merge the bad generation back in.
- Prewarmed blocks do not enter the global template arena, so grown prewarmed/pooled spaces may fall back to a `require_base` delta; `write` drops `require_base` deltas (`Ok(Skipped)`) whenever the on-disk base is missing, rejected, or incompatible.
- `open_dir` and `read_image` reject symlinks (`O_NOFOLLOW`), group/world-writable modes (`mode & 0o022 != 0`), and non-`geteuid()` owners; `scan_cache_dir` uses `AT_SYMLINK_NOFOLLOW`. Only raw OS `EROFS` or `EACCES` on write or `mtime` refresh permanently latches `read_only = true` (`open_dir`'s synthetic `PermissionDenied` on untrusted mode/owner fails only that job without latching `read_only`).
- Lazy LRU `mtime` refresh runs at 24-hour granularity only on validated disk hits (in-memory pooled hits never touch disk `mtime`). Publication omits `fsync`, relying on atomic `renameat` plus engine checksum and guest-word checks for power-loss safety.
- `DiskSource::dbt_source.id[3]` folds `ctime_ns ^ mtime_ns.rotate_left(32)` (unlike `CodeGroup`'s plain `ctime_ns`), so `CodeGroup::covers` requires `DiskSource::group_source()`. Both `CodeGroup::record_disk_sources` and `enqueue_persist` drop `strictly_covers` pre-carve spans.

## Open questions

- None.
