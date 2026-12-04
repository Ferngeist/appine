# kernel/dbt-cache Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/dbt-cache.md` for the paired decision history (not yet created; decisions from before the split are D16–D21 in `.agents/decisions/kernel/mmu.md`).
>
> Verified: 2026-12-04 (full mapping after split from kernel/mmu: 15 adversarial claims checked — 13 confirmed, 2 partial patched, 0 refuted, 0 confirmed bugs)

## Responsibilities

`kernel/dbt-cache` manages the per-store persistent on-disk Tier 1 DBT template cache (`<store_dir>/dbt-cache/`, outside the guest namespace and store object recovery): tracking eligible executable sources per `DbtSpace`, orchestrating off-BKL disk reads and lazy LRU `mtime` refreshes, snapshotting grown templates in memory at address-space teardown into a bounded per-store queue without pinning `DbtSpace`, and serializing `flock`-protected merges, atomic publication, stale-temp cleanup, and budget-capped eviction.

Root: `core/kernel/src/dbt_cache.rs` (implementation and unit/integration tests).

Outside the module: `Mm`/`CodeGroup` source-eligibility hooks, `Vma::disk_content` capture/invalidation, `DiskLoads`, and `Mm::drop` teardown (`kernel/mmu`, `kernel/mm`); deferred flush batching in `Unmapped`/`release_unmapped` (`kernel/hostmem`); run-loop `load_disk` orchestration (`kernel/process`); `Machine::start` setup and `Machine::drop` final drain (`kernel/boot`); `Store::dbt_cache_dir` (`kernel/store`); `Executable::ephemeral` tagging for tmpfs and FUSE snapshots (`kernel/exec`, `kernel/vfs`, `kernel/fuse`); binary `.dbt` format, checksum, fingerprint, export, PC merge, and guest-word-verified prewarm (`engine/dbt`).

## Key types

### Public cache types

- `DbtDiskCache` — per-store `Arc`-shared coordinator (`Kernel::dbt_cache`, `Mm::disk_cache`, `DiskLoads::cache`, `Unmapped::disk_cache`) holding `dir: PathBuf`, `read_only: AtomicBool` (latched on `EROFS`/`EACCES`), `tracked: Mutex<HashMap<usize, SpaceState>>` (keyed by `Arc::as_ptr(space) as usize`), `pending: Mutex<PendingQueue>`, and `writer: Mutex<()>`.
- `DiskSource` — source identity wrapping `pub dbt_source: DbtSource` (`start`, `len`, `id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size]`) plus `ctime_ns` and `mtime_ns`. Exposes `group_source` (restoring plain `ctime_ns` in `id[3]` for `CodeGroup::covers`), `same_file`, `strictly_covers`, and internal `name(regs)` (128-bit FNV-1a over `[dev, ino, offset, start, len, ctime_ns, mtime_ns, size, regs as u64]` formatted as `<32 lowercase hex>.dbt`).
- `LoadedImage` — off-BKL read result `{ pub src: DiskSource, image: DbtCacheImage, touch: Option<File>, installed: bool }` flowing from `read_for_load` through BKL `install_loaded` to off-BKL `finish_load`.

### Internal tracking and queue state

- `SpaceState` / `Attempt` — per-`DbtSpace` state (`attempts: HashMap<DiskSource, Attempt>`, `warm: bool`) where `Attempt` records `installed: usize` and `rejected: Option<u64>` (process-local `DefaultHasher` digest of rejected image bytes).
- `PendingQueue` / `PendingImage` — bounded write queue (`items`, `bytes`; caps `MAX_PENDING_IMAGES = 32`, `MAX_PENDING_BYTES = 32 MiB`), active-writer shadow list (`writing`), and 1024-entry persisted-count LRU (`persisted`, `persisted_seq`; cap `MAX_PERSISTED_ENTRIES = 1024`). `PendingImage` carries `{ blocks, name, image, regs, src, rejected, require_base }` with no `Arc<DbtSpace>`.

## Public entry points

- `DbtDiskCache`: `new`, `record_sources`, `read_for_load`, `install_loaded`, `finish_load`, `enqueue_persist`, `flush_pending`.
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

- `Mm::code_space` calls `record_disk_sources(space.block_count() == 0)` on initial attach, and `Mm::sync_except` calls `record_disk_sources(true)` on `exec_changed`. In `CodeGroup`s, `CodeGroup::record_disk_sources` registers only group-covered sources (`covers(&src.group_source())`), replaces wider same-file pre-carve spans (`old.strictly_covers(&src)`) once a narrower segment (e.g. carved `.text` after `ld-musl` maps `.data`) appears, and skips wider spans once a narrower segment is registered; multi-member groups (`members > 1`) short-circuit without allocating or locking `DbtDiskCache` when every live source is already in `group.disk_sources`.
- `DbtDiskCache::record_sources(space, live, group_sources, prune, load)`:
  1. Returns empty if `live.is_empty() && !prune`; if `live.is_empty()` with `prune`, looks up `tracked[key]` without inserting a new `SpaceState`.
  2. Otherwise inserts `SpaceState { attempts, warm: !load }` if absent, latching `warm` once on first non-empty registration.
  3. When `prune && !attempts.is_empty()` (non-grouped or `CodeGroup` with `members <= 1`), retains attempts with `installed > 0`, `rejected.is_some()`, membership in `live` (using a temporary `HashSet` when `live.len() > 16`), or membership in `group_sources`; vanished miss attempts are dropped.
  4. When `!load || live.is_empty()`, ensures each `live` source has an `Attempt` entry and returns empty.
  5. When `load`, inserts vacant `live` sources into `attempts` and collects them as `fresh`, drops `tracked`, and if `warm` retains only `!space.has_source_blocks(&src.dbt_source)` (covering live and parked shared blocks so pooled spaces skip disk reads for late-mapped libraries).
- Returned sources accumulate in `Mm::pending_disk_loads` (cleared on leaving a multi-member group in `check_code_group`) and drain via `Mm::take_disk_loads` (`DiskLoads`).

### Off-BKL loading, BKL prewarm, and lazy LRU refresh

- `kernel/process` (`task::load_disk`) runs outside guest mode and off the BKL whenever `take_disk_loads()` returns `Some`: before `Dbt::attach` on initial Tier 1 attach, `space_generation` re-attach (leaving a multi-member `CodeGroup`), and `Flow::Exec`, and after BKL handling on `Flow::Continue` when `dbt.is_some()`:
  1. `read_for_load(sources, regs)` (`debug_assert!(!bkl_held())`) pins `dir` via `open_dir()` (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, requiring `meta.is_dir()` and `trusted_owner_and_mode`: `mode & 0o022 == 0 && uid == geteuid()`). On failure it returns empty. Otherwise it computes `touch_before = (!read_only).then(|| now - 24h)` (`LRU_TOUCH_INTERVAL`) and calls `read_image` per source:
     - Opens `<fnv1a-128>.dbt` with `appine_hal::open_at(dir, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK, 0)` (HAL adds `O_CLOEXEC`).
     - Rejects non-regular files, untrusted owner/mode, sizes outside `128..=MAX_IMAGE_BYTES (32 MiB)`, or short/changed reads (`take(len + 1)` must yield `meta.len()` bytes).
     - Retains `touch = Some(file)` iff `touch_before` is `Some(cutoff)` and `meta.modified() <= cutoff`.
     - Wraps bytes via `unsafe { DbtCacheImage::from_trusted_storage(bytes) }`. Per-file errors are skipped silently.
  2. If any images loaded, `load_disk` takes the BKL and for each `loaded` checks `mm.accepts_disk_load(&pending.space, loaded.src)` (matching `CodeSpace` pointer and live `DiskSource` VMA) before calling `install_loaded`.
  3. `install_loaded(space, mmu, regs, loaded)` calls `space.prewarm_source(mmu, &src.dbt_source, &loaded.image)`, then under `tracked` (and nested `pending`) updates `attempts[src]`:
     - `Ok(n)`: sets `attempt.installed = n`; when `n > 0`, calls `pending.record_persisted((src, regs), n)`.
     - `Err(())`: sets `attempt.rejected = Some(generation(&loaded.image))` and removes `(src, regs)` from `pending.persisted`.
     - Sets `loaded.installed = matches!(result, Ok(n) if n > 0)`. `Ok(0)` neither updates `persisted`, sets `installed`, nor marks rejection.
  4. Off-BKL, `finish_load(images)` (`debug_assert!(!bkl_held())`) returns early if `read_only`; otherwise for each `loaded` with `installed && touch.is_some()` calls `appine_hal::set_times_fd(fd, None, Some(TIME_NOW))` (`[UTIME_OMIT, UTIME_NOW]`), latching `read_only = true` and breaking on `EROFS | EACCES`. Dropping `images` releases buffers and fds off-BKL.

### Teardown export and pending queue admission

- On `Mm::drop` (last `CodeGroup` member when `remaining == 0`, passing `group.disk_sources`; or ungrouped `CodeSpace`, passing `self.disk_code_sources()`), `Mm::persist_after_unlock` calls `enqueue_persist(space, regs, final_sources)`:
  1. Removes `tracked[key]` first (before any early return), then returns `false` if `read_only`, `space.block_count() < MIN_PERSIST_BLOCKS (512)`, or `!pending.has_room(1)`.
  2. Under `pending`, deduplicates `final_sources` and computes `known`: `0` if `attempt.rejected.is_some()` (so in-flight jobs cannot suppress repairing a rejected image), else `attempt.installed.max(pending.known_blocks((src, regs)))`, taking the max across `persisted` (updating its LRU sequence), `items`, and `writing`.
  3. Drops `pending`, filters out any source that `strictly_covers` another final source, sums `loaded = sum(attempt.installed)` across the remaining distinct sources, and evaluates growth with `growth_step(known) = max(256, known / 4)`:
     - `require_base = attempt.installed > 0` requires `total >= loaded + step`.
     - `known > 0` requires `total >= known + step` and `threshold = max(512, known + step)`; else `threshold = 512`.
  4. Sorts qualifying candidates by `(start, len)` and counts live blocks in one `space.source_block_counts` pass.
  5. For each candidate with `src_blocks >= threshold` (breaking if `!pending.has_room(1)`):
     - If `require_base`, exports via `space.export_source(&src.dbt_source, None, 1, 0)` (`job_require_base = true`).
     - Else tries standalone `export_source(..., None, 512, 32 KiB)` (`job_require_base = false`); if `None` and `known > 0` (grown pooled space whose prewarmed blocks are absent from the global template arena), falls back to `export_source(..., None, 1, 0)` with `job_require_base = true`.
  6. Under `pending`, unrejected candidates recheck `latest_known = attempt.installed.max(pending.known_blocks((src, regs)))` against `src_blocks >= latest_known + growth_step(latest_known)`. If `pending.has_room(len)` (`items.is_empty()` or `items.len() < 32 && bytes + len <= 32 MiB`), pushes `PendingImage`, adds `len` to `bytes`, and sets `enqueued = true`.
- When `enqueue_persist` returns `true`, `Mm::persist_after_unlock` records `cache` on thread-local `UNMAPPED` (flushed off-BKL at the end of `release_unmapped`, after `Mmu` free, host-memory release, and `UNMAPPING` decrement) or calls `flush_pending()` directly when no `UNMAPPED` batch is active.

### Serialized disk publication, merging, and eviction

- `flush_pending()` (called by `release_unmapped`, direct `persist_after_unlock`, and `Machine::drop` after `kill_all` and before `sync`) acquires `writer`, drains `pending.items` (zeroing `pending.bytes`, copying `(key, blocks)` into `pending.writing`), and runs `write(&job)` per job while `!read_only`.
- `write(&job)` creates `dir` (`0o700`, ignoring `AlreadyExists`), pins/validates it via `open_dir()`, and acquires `libc::flock(dir, LOCK_EX)`:
  1. Reads existing `latest` via `read_image(&dir, name, None)`, treating `InvalidData` and `ENOENT | ELOOP | EACCES` as `None` and propagating other errors.
  2. If `latest` exists and `job.accepts(old)` (`rejected.is_none_or(|bad| generation(old) != bad)`), merges via `old.merge(&job.image, &job.src.dbt_source, job.regs)` (`old` wins on duplicate PCs).
  3. Selects `merged` if present; returns `Ok(false)` (skipping publication and not advancing `persisted`) if `None && job.require_base`; else selects `&job.image` (standalone export replaces missing, rejected, or incompatible files).
  4. Identical bytes (`latest == selected`) skip writing and return `Ok(true)`.
  5. Calls `scan_cache_dir(&dir, None)` to unlink regular `.appine-dbt-*.tmp` files with `st_mtime < now - 60` (ignoring symlinks and unrelated files).
  6. `publish_image` creates `.appine-dbt-<pid>-<seq>.tmp` (`O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW`, `0o600`, retrying `EEXIST`), writes all bytes, and renames atomically via `renameat` without `fsync` (unlinking temp on error). On `ENOSPC`, runs `evict(&dir, name, 0, 0)` and retries once.
  7. `evict(&dir, name, 512 MiB, 1024)` scans regular `.dbt` files (`fstatat(..., AT_SYMLINK_NOFOLLOW)`), exempts `newest` (`name`), and if `bytes > max_bytes || count > max_files`, sorts remaining entries ascending by `(st_mtime, st_mtime_nsec, name, size)` and unlinks oldest until `count <= max_files * 3 / 4 && bytes <= max_bytes * 3 / 4` (384 MiB and 768 files).
- After each job, `flush_pending` zeroes `pending.writing[idx].1`, records `pending.record_persisted((src, regs), job.blocks)` only on `Ok(true)` (evicting the lowest-`seq` entry at 1024 entries), and on `EROFS | EACCES` latches `read_only = true` and breaks. Finally it clears `pending.writing`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/boot`: `Machine::start` installs `Kernel::dbt_cache` (`DbtDiskCache::new(vfs.store().dbt_cache_dir())`) for `Tier::Dbt`; `Machine::drop` calls `flush_pending`.
- `kernel/mmu`: `Mm`/`CodeGroup` call `DiskSource::{new, group_source, strictly_covers}`, `DbtDiskCache::{record_sources, enqueue_persist}` (plus direct `flush_pending` fallback), and package `DiskLoads`.
- `kernel/process`: `task::load_disk` invokes `DbtDiskCache::{read_for_load, install_loaded, finish_load}` around BKL `Mm::accepts_disk_load` revalidation.
- `kernel/hostmem`: `release_unmapped` drains `Unmapped::disk_cache` via `flush_pending` off-BKL after releasing host memory and `UNMAPPING`.

### Outbound

- `engine/dbt`: `DbtSpace` (`block_count`, `source_block_counts`, `has_source_blocks`, `export_source`, `prewarm_source`), `DbtCacheImage` (`from_trusted_storage`, `as_bytes`, `merge`), `DbtSource`, `DbtRegs` (plus `source_block_count`, `import_dbt_templates`, `trim_dbt_pool` in tests).
- `kernel/mmu`: `&Mmu` forwarded by `install_loaded` to `DbtSpace::prewarm_source` (and `Mm`/`CodeGroups` in tests).
- `kernel/process`: `crate::kernel::bkl_held()` debug assertions in `read_for_load` and `finish_load`.
- `hal`: `appine_hal::open_at`, `unlink_at`, `set_times_fd`, `TIME_NOW`.
- Host OS (`libc`): `flock`, `renameat`, `fdopendir`/`rewinddir`/`readdir`/`closedir`, `fstatat`, `geteuid`, `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_CREAT | O_EXCL`.

## Invariants and gotchas

- Deferred persistence must never retain an `Arc<DbtSpace>`: exporting bytes in memory lets the last owner return its `DbtSpace` to the engine pool before an awakened parent spawns its next child.
- Lock ordering is strictly `writer -> tracked -> pending` (`tracked -> pending` in `install_loaded`; `writer -> pending` in `flush_pending`). `read_for_load` and `finish_load` must run off-BKL (`debug_assert!(!bkl_held())`); `install_loaded` runs under the BKL only after `Mm::accepts_disk_load`.
- `tracked` keys by `Arc::as_ptr(space) as usize`; every registered space must call `enqueue_persist` on `Mm::drop` before `Arc<DbtSpace>` drops (`tracked.remove(&key)` runs before any early return) to prevent pointer-reuse aliasing and leaks.
- `PendingQueue::persisted` (1024-entry LRU) is in-memory: disk eviction or external deletion leaves its remembered count until it ages out, so a later exit within `growth_step(known)` may skip recreating a missing file.
- Only `Ok(n)` with `n > 0` sets `loaded.installed` and updates `persisted`; `Ok(0)` neither touches `mtime` nor marks rejection. `Err(())` clears `persisted` and records `attempt.rejected` so `enqueue_persist` bypasses `known` (including in-flight jobs) and `write` refuses to merge the bad generation back in.
- Prewarmed blocks do not enter the global template arena, so grown prewarmed/pooled spaces may fall back to a `require_base` delta; `write` drops `require_base` deltas (`Ok(false)`) whenever the on-disk base is missing, rejected, or incompatible.
- `open_dir` and `read_image` reject symlinks (`O_NOFOLLOW`), group/world-writable modes (`mode & 0o022 != 0`), and non-`geteuid()` owners; `scan_cache_dir` uses `AT_SYMLINK_NOFOLLOW`. Only raw OS `EROFS` or `EACCES` on write or `mtime` refresh permanently latches `read_only = true` (`open_dir`'s synthetic `PermissionDenied` on untrusted mode/owner fails only that job without latching `read_only`).
- Lazy LRU `mtime` refresh runs at 24-hour granularity only on validated disk hits (in-memory pooled hits never touch disk `mtime`). Publication omits `fsync`, relying on atomic `renameat` plus engine checksum and guest-word checks for power-loss safety.
- `DiskSource::dbt_source.id[3]` folds `ctime_ns ^ mtime_ns.rotate_left(32)` (unlike `CodeGroup`'s plain `ctime_ns`), so `CodeGroup::covers` requires `DiskSource::group_source()`. Both `CodeGroup::record_disk_sources` and `enqueue_persist` drop `strictly_covers` pre-carve spans.

## Open questions

- None.
