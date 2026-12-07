# kernel/store Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/store.md` for the paired decision history.
>
> Verified: 2026-12-04 (19 adversarial claims across schema/lock layout, ephemeral tmpfs, transactions/durability, boot cleanup, metadata cache, sharing/pinning, import, and host browse/wrappers: 16 confirmed, 3 partial patched, 0 refuted, 0 external_unverifiable; 1 confirmed bug)
>
> Maintained: 2026-12-07 (targeted verification only since the full mapping; latest change: streaming PAX `.tar.gz` backup export, cancellable import with dir-over-non-dir fix, and backup store validation)

## Responsibilities

`kernel/store` backs the guest rootfs (SQLite namespace + host object files) and in-memory tmpfs
trees (per-connection `EphemeralStore` + lazy host backing dir). It provides persistent and
ephemeral namespace/metadata ops (xattrs, POSIX ACLs, inode flags, birth/access/mod times, detached
staging, `O_TMPFILE`, memfd), whole-file regular-file sharing with CoW unsharing and transactional
`flock` pinning, atomic savepoints with 5 ms deferred commits, ext4-style power-loss ordering with
per-inode durability tracking, lazy background reaping/checkpointing, clean-shutdown fast opens, a
two-generation no-BKL metadata cache, multi-connection DocumentsProvider sharing with change replay,
`tar.gz` rootfs import, and host browse/config APIs.

Root: `core/kernel/src/vfs/store.rs`, `vfs/import.rs`, `vfs/export.rs`, `vfs/browse.rs`, and `lib.rs` wrappers
(`import_rootfs`, `import_rootfs_reader`, `export_rootfs`, `validate_backup_store`, `sync_store`,
`with_store`, `write_file_in`, `read_file_in`, `write_file`, `read_file`, `browse`, `browse_changing`).

Outside: path walks/VFS syscalls (`kernel/vfs`), open files (`kernel/files`), file I/O and fd
rehoming (`kernel/fileio`), mounts (`kernel/mount`), overlayfs (`kernel/overlay`), synthetic
filesystems (`kernel/procfs`), BKL/fast syscalls (`kernel/process`), host mapping tracking
(`kernel/hostmem`), panic containment (`kernel/bug`), and Android setup/provider (`android/setup`,
`android/documents`).

## Key types

- `Store` — `!Sync` SQLite connection (BKL-checked in debug/`borrow-check` builds) owning
  transaction/savepoint state, flush/reap/rollback queues (`doomed`, `replaced`, `created`,
  `tx_created`, `fills`, `inline_pending`), per-inode durability state (`dirty_meta_pending`,
  `meta_commits`, `meta_commits_floor`), sharing/sweep state (`writable_maps`, `changed_backings`,
  `pending_release`, `linkable_tmpfiles`, `sweep_bits`), session-dirty object tracker
  (`dirty_objects`, capped by `dirty_all`), `changed_dirs`, waker, lazy reaper handle,
  `store_id` (`objects/` dev/ino), `EphemeralStore`, lazy 16-byte `ephemeral_id`, and lazy
  `ephemeral_dir`.
- `Meta` — `Arc`-shared state for no-BKL readers and the reaper: `RwLock`-guarded `Cache`,
  `Commits` header, monotonic `mutations` and `obj_mutations` counters (the latter excluding
  atime-only `Fill::Atime` updates), `store_id`, `objects_dir` (`O_PATH`), `Reaper`,
  separate `fs` fd (`syncfs` without retaining `lock`'s `flock`), WAL path, mutex-guarded
  `CachedWal`, `durable` watermark (`commit_id + 1`), and bounded `pending_obj_stats` backfill queue
  (max 4,096) with atomic length mirror.
- `Reader` — read-locked no-BKL view of `Cache` (`Meta::reader`).
- `Cache` / `CacheGen` / `NegDentries` — `FxHasher` two-generation positive cache (`hot`/`cold`,
  65,536 entries each) and negative dentries (`neg_hot`/`neg_cold`, 8,192 each), plus
  rotation-safe `file_caps`, `acl_inos`, `shared_inos`, `last_relatime` slot, and `users_state` epochs.
- `Commits` — 32-byte shared mmap of `lock[0..32]`: commit counter, packed connection state (low 32
  bits active count, high 32 bits open epoch), and uncommitted allocated inode range `(lo, hi)`.
- `EphemeralStore` / `EphemeralInode` / `EphemeralUndo` — in-memory tmpfs forest (`next_ino` from
  `1 << 61`), roots, adopted `O_TMPFILE` set, and field-level undo log.
- `Op` / `Fill` — savepoint RAII rollback guard and post-success cache fill queue (max 64).
- `Reaper` / `Reaping` — background object-reap and WAL-checkpoint coordinator.
- `MappingObject` (`file`, `reconcile`); `Unshare` (`ino`, `from`, `to`, `len`, object pair);
  `Stat` (optional `btime_ns`, `blocks`, decoded ACLs); `DirEntry`; `FileTime` (`Now` | `At(i64)`);
  `mode`; `inode_flags`; `Ino = u64`, `ROOT = 1`; `ImportReport`; `ExportReport`; `BackupDistro`;
  `BackupValidationError`; `browse::Entry`; `browse::Change`
  (`Created`, `Removed`, `Moved`, `Opened`, `Unshared`, `Written`).

## Public entry points

- **Lifecycle**: `Store::create`, `Store::open(dir, volatile)`, `Store::open_short`, `Drop`,
  `guard_with_bkl`, `dbt_cache_dir`.
- **Reads**: `snapshot`, `lookup`, `name_of`, `stat`, `stat_open`, `attrs`, `kind`, `flags`,
  `readlink`, `parent`, `tree_root`, `linked_dir`, `linked_name`, `readdir`, `dentry_count`,
  `has_file_caps`, `fs_stats`, `is_ephemeral`, `ephemeral_id`, `Meta::reader` (`Reader::{lookup,
  kind, attrs, readlink, parent, stat}`).
- **Objects & sharing**: `open_object`, `open_object_readonly`, `open_object_append`, `open_provider_object`,
  `mapping_object`, `truncate`, `truncate_host_object`, `copy_object`, `share`, `try_share`,
  `held`, `unshare`, `open_unshare`, `finish_unshare`, `abandon_unshare`, `make_private`,
  `release`, `release_tmpfile`, `host_opened`, `host_closed`, `host_writing`, sweep helpers
  (`has_sweep_work`, `has_pending_release`, `pending_releases`, `is_linkable_tmpfile`,
  `has_linkable_tmpfiles`, `linkable_tmpfiles`).
- **Changes**: `transaction`, `create_ephemeral_dir`, `create_detached_dir`, `remove_detached_dir`,
  `mkdir`, `create_file`, `create_anonymous`, `create_tmpfile`, `symlink`, `mknod`, `link`,
  `unlink`, `rmdir`, `remove_checked`, `rename`, `is_ancestor`, `set_flags`/`set_flags_open`,
  `set_mode`, `set_owner`, `set_owner_mode`, `remove_privs`, `set_xattr`, `get_xattr`,
  `list_xattr`, `remove_xattr`, `touch_ctime`, `set_mtime`, `set_times`, `set_times_open`,
  `accessed`, `object_modified`.
- **Durability & host API**: `commit`, `commit_due`, `set_waker`, `is_metadata_durable`,
  `Meta::sync_metadata`, `Meta::sync_all`, `take_changed_dirs`; `lib.rs` wrappers (`import_rootfs`,
  `import_rootfs_reader`, `export_rootfs`, `validate_backup_store`, `sync_store`, `with_store`,
  `write_file_in`, `read_file_in`, `write_file`, `read_file`, `browse`, `browse_changing`);
  `import::{import_tar_gz, import_tar_gz_cancellable}`; `export::{export_tar_gz, validate_imported_store}`;
  `browse::{stat, list, open, looks_like_text,
  is_text, search, create, import_file, remove, rename, move_to, open_write, written, dir_path,
  encode_path, decode_path, resolve, document_generations}`.

## Data flow / lifecycle

### On-disk layout and schema

A store directory holds `meta.db` (SQLite WAL), `objects/`, `lock`, and lazily created `dbt-cache/`
(`Store::dbt_cache_dir`, used by `kernel/dbt-cache`, outside guest namespace and object recovery).

- **Tables (`SCHEMA_VERSION = 2`)**: `inodes` (`ino` PK, `mode`, `uid`, `gid`, `nlink`, `rdev`,
  `parent` for dirs, `mtime_ns`, `ctime_ns`, `flags`, nullable `btime_ns`/`atime_ns`, nullable
  cached regular-file `obj_size`/`obj_blocks`, symlink `target`; partial index `inodes_zero_nlink`
  `WHERE nlink = 0`), `dentries` (`WITHOUT ROWID`, PK `(parent, name)`, index `dentries_ino`),
  `xattrs` (`WITHOUT ROWID`, PK `(ino, name)`), `detached_roots` (staging dirs and legacy tmpfs
  roots), `shared` (`ino` PK, `object`, nullable `atime_ns` marking held files; index
  `shared_object`), `document_generations` (`generation` PK, `UNIQUE(parent, name)`).
- **Pragmas & migration**: `synchronous = NORMAL`, `journal_size_limit = 8 MiB`, 10 s busy timeout,
  64-entry statement cache. `ensure_schema` runs after `flock` admission (or under `LOCK_EX` in
  `create`): rejects `user_version > 2` (`EINVAL`), skips DDL if already WAL at version 2, else
  clears the durable mark, enables WAL if needed, and in an `IMMEDIATE` tx runs `SCHEMA`, adds
  missing `atime_ns` (backfilled from `shared.atime_ns`), `btime_ns`, `flags`, `obj_size`, and
  `obj_blocks`, and sets `user_version = 2`. `Store::create` inserts `ROOT` (ino 1, `0755`,
  self-parented) and writes the current boot token with a zero durable mark to `lock[32..84]`.
- **`lock` layout**: `0..32` `Commits` shared mmap; `32..68` (`BOOT_TOKEN_OFFSET`) 36-byte boot
  token (`/proc/sys/kernel/random/boot_id` or process-local `fill_random`); `68..76`
  (`DURABLE_MARK_OFFSET`) LE `u64` clean-shutdown mark (`commits + 1`, or 0); `76..84`
  (`TMP_DIRTY_OFFSET`) LE `u64` non-zero flag when an ephemeral `objects/tmp-*` dir was created.

### Objects, timestamps, and metadata ownership

- Persistent regular-file data lives in `objects/<ino>` (or `objects/<shared.object>`), mode
  `0600`, opened strictly by decimal number relative to `Meta::objects_dir` (`O_PATH`). Non-regular
  inodes store metadata only.
- **Unheld regular files**: size, 512-byte `blocks` (preserving holes), `mtime`, and `ctime` are
  authoritative on the host object, and for clean unshared files may also be cached in SQLite
  `inodes.{obj_size, obj_blocks, mtime_ns, ctime_ns}` (trusted only when `sole_users_state()`
  holds and `atime_ns IS NOT NULL`, with negative SQLite values safely falling back to host
  `stat_at`). Any writable open (`open_object(_, true)`, `open_object_append`, `mapping_object(_,
  true)`, `open_provider_object`, `host_opened`, `set_object_times`) marks the inode in
  `dirty_objects` and clears `obj_size`/`obj_blocks` to `NULL` (committing immediately outside an
  enclosing tx/snapshot when a cached value was cleared); SQLite metadata mutations (`set_mode`,
  `set_owner_mode`, `link`, `remove_link`, `touch_ctime`, `hold`, `settle`) also null
  `obj_size`/`obj_blocks` and chmod unheld objects (`touch_object_ctime`). `store_atime` preserves
  `obj_size`/`obj_blocks` because `atime_ns` lives solely in SQLite. `cache_object_stat` eagerly
  populates clean files at the end of `import_tar_gz` (including deduplicated hardlink targets) and
  `write_file_owned`; long-lived opens (`reaper_enabled`) lazily backfill clean files observed on
  cold `Reader::stat`/`Store::stat` misses via `pending_obj_stats` (flushed in batches of 128 on
  `getdents64`/`Store::stat`, on `commit_due`, and on `Store::drop`; never backfilling
  `dirty_objects` or `Store::open_short`).
- **Held regular files**: size and `blocks` come from the shared object; all timestamps live in
  SQLite, sampling current time via `filesystem_now()` (touching `objects/.` and reading its ctime)
  to stay on the host filesystem clock.
- **Birth time (`btime_ns`)**: initialized at creation to `now_ns()` for dirs/special files and to
  the new object's host `atime` for regular files (persistent and ephemeral). Legacy rows remain
  `NULL` (omitting `STATX_BTIME`). Updates, sharing, and unsharing preserve `btime_ns`.
- **Guest `atime` & `relatime`**: stored in `inodes.atime_ns` (legacy unshared regular files
  backfill from host `atime` on first `object()` open). `accessed()` skips `NOATIME` inodes. Under
  `relatime`, persistent reads check `relatime_is_fresh` (sole user, matching `generation` and
  `users_state`, no host writers, `< 24 h`); on miss, `inode_times` avoids host `fstat` for dirs
  and held files, rechecks in a write `statement` when due (`filesystem_now()` if an open `File` is
  passed, else `now_ns()`), and writes `store_atime(..., structural: false)`. When `creating` is
  false and no `Fill::Row` is pending for `ino`, `store_atime` records `Fill::Atime(ino, time)` so
  `Op::drop` updates `atime_ns`/`data.atime` in place in `Cache`, clears `relatime_fresh` for `ino`,
  and bumps `Meta::mutations` without evicting the cached row or parent pointer (falling back to
  `invalidate_ino` only if `fills` is full or `creating` is true).
- **Flags & ACLs**: `inode_flags` supports `IMMUTABLE`, `APPEND`, `NODUMP`, `NOATIME`; children
  inherit `NODUMP | NOATIME`. `query_row` decodes POSIX ACLs and reconciles access ACL with `mode`
  (`acl::apply_mode`); `get_xattr` re-encodes `system.posix_acl_access` from `Stat::access_acl`.

### Ephemeral tmpfs layer and origin handles

- `create_ephemeral_dir` creates a self-parented root in `EphemeralStore` with inodes starting at
  `EPHEMERAL_INO_BASE` (`1 << 61`, capped `< 1 << 62` with `ENOSPC`; persistent `new_inode` caps
  `< 1 << 61`).
- First ephemeral regular file sets `TMP_DIRTY_OFFSET = 1` and lazily creates one per-connection
  `objects/tmp-<pid>-<seq>/` dir (`ensure_ephemeral_object_dir`); device-only tmpfs mounts (`/dev`)
  create no host dir.
- `is_ephemeral(ino)` matches `ino >= 1 << 61` and adopted persistent `O_TMPFILE`s (`has_adopted`
  fast flag + `ephemeral.adopted`).
- `ephemeral_id()` lazily allocates a 16-byte ID (8 random bytes via `fill_random` or
  `/dev/urandom` + 8-byte atomic sequence) for `kernel/overlay` (`OVL\x02`) to validate ephemeral
  copy-up origins across `Store` lifetimes.
- Last unlink of an ephemeral regular file snapshots its `Stat`, queues `RemovedObject` (unlinked
  on `Op` success), and adds zero-link ephemeral regular files, symlinks, and sockets to
  `pending_release` for `release()` after the kernel's live scan. `remove_detached_dir` purges all
  `EphemeralInode`s with `node.root == dir` (including already-unlinked entries and removed dirs).

### Shared objects, pinning, and unsharing

- `try_share(src, dst)` returns `Ok(false)` (caller copies) if either inode is ephemeral, `dst` is
  a linkable `O_TMPFILE` or unlinked without an object, or a nonblocking exclusive `flock` probe on
  either backing object hits `EWOULDBLOCK` (`share` maps `false` to `EBUSY`). `src == dst` or
  non-regular returns `EINVAL`; `src.nlink == 0` returns `ENOENT`.
- In one `persistent_transaction`, `try_share` moves an unheld `src`'s host times into SQLite and
  `shared` (`hold`), preserves `dst`'s `atime` with `mtime = ctime = filesystem_now()`, drops
  `dst`'s old object (dooming if unused), and marks both held.
- `unshare(ino, keep)` is a no-op for ephemeral/unheld files. If `users_of(object) <= 1`, it
  settles in place (`settle` restores object `atime`/`mtime`, deletes `shared` if `object == ino`
  else clears `shared.atime_ns`) and returns `Ok(None)`. Else it inserts an nlink-0 regular row to
  number a new empty object and returns `Unshare` with `len = keep.map_or(len, |k| k.min(len))`.
  Callers copy via `copy_object` (`SEEK_DATA`/`SEEK_HOLE` + `appine_hal::copy_file`, optionally
  outside BKL) and finish via `finish_unshare` or `abandon_unshare`.
- `finish_unshare` checks in a `persistent_transaction` that `ino` is still held on `from` (`EAGAIN`
  else), settles onto `to`, dooms `from` if unused, and pushes `ino` to `replaced`; on error it
  calls `abandon_unshare` only if `to` was committed or the writer lock is still held.
  `make_private` loops `unshare` → `copy_object` → `finish_unshare` on `EAGAIN`.
- **Pinning**: `mapping_object(ino, writable)` opens ephemeral objects directly (`reconcile =
  false`, or `Ok(None)` if unlinked). For persistent inodes, `pin_mapping` returns `EAGAIN` if
  held, else opens and takes a blocking shared `flock` (serialized against `try_share`). Writable
  pins record `writable_maps` and call `object_modified`.
  - Sole-user fast path (`joined && users_state as u32 == 1 && snapshot_at.is_none()`): reads
    cached `with_row`, takes shared `flock`, rechecks `users_state == users`; `reconcile = false`
    only when `users == Commits::FIRST_USER` and `changed_backings` is `Some` excluding `ino`.
    Otherwise falls back to a write `transaction` reading `query_row` with `reconcile = true`.
  - `open_object(_, true)`, `open_object_append`, and `truncate` call `make_private` first.
    `open_provider_object` unshares if held (`keep = Some(0)` if truncating), opens and
    shared-flocks the object, and clears file capabilities (`remove_privs(ino, true, true)`) in one
    tx.
  - Process-wide `HOST_WRITERS` (`HOST_WRITERS_COUNT` fast atomic) tracks `(store_id, object, path)`
    from `host_opened` to `host_closed`; `host_writing` blocks sharing, and any active writer on
    `store_id` disables `ObjectStat`/`relatime_fresh` caching.

### Namespace operations and unnamed files

- Persistent `new_inode` allocates `max(max(inodes.ino), coalesce(max(shared.ino), 0)) + 1` and
  records `[lo, hi]` in `Commits::fresh()`; leftover objects under reused numbers are truncated.
- `link` rejects dirs (`EPERM`), cross-layer/cross-tmpfs-root (`EXDEV`), existing names (`EEXIST`),
  and `nlink == 0` (`ENOENT`) except the first link of a linkable `O_TMPFILE`. Linking a persistent
  linkable `O_TMPFILE` into an ephemeral dir runs `adopt_tmpfile`: copies xattrs into
  `EphemeralInode`, reserves `(ino, ino)` in `shared`, deletes `inodes`/`xattrs`, marks
  `in_main_objects = true`, and commits before discarding the ephemeral undo log.
- `unlink`/`rmdir` delegate to `remove_checked`, running caller checks inside the removal tx; when
  `!defers()`, it invalidates affected cache entries and reads `query_row` directly in `remove_link`
  to observe concurrent peer commits.
- Last unlink of a persistent unheld regular file sets `nlink = 0` and dooms its object
  (`drop_object`). A deleted held file keeps its `shared` row in `pending_release`
  (`SWEEP_PENDING_RELEASE`) until `release()` once unreferenced (or boot). `rmdir` leaves
  `nlink = 0` rows until boot.
- `create_anonymous` calls `create_tmpfile(..., false, None)`. `create_tmpfile` allocates a
  persistent nlink-0 regular inode with optional default ACL inheritance: non-linkable
  (`O_EXCL`/memfd) unlinks its object immediately and records `writable_maps`; linkable tracks
  `linkable_tmpfiles` (`tmpfile_undo`, `SWEEP_LINKABLE_TMPFILES`) until linked once or
  `release_tmpfile`.
- Errors: `EEXIST`, `ENOTDIR`, `ENOENT`, `EISDIR`, `EBUSY` (`rmdir` of `ROOT`), `ENOTEMPTY`,
  `EINVAL`, `EXDEV`, `ENODATA`, `ENOSPC`; SQLite errors become `EIO`.

### Transactions, savepoints, and deferred commits

- `transaction` sets `lazy_savepoint = true`: pure-tmpfs ops record only `EphemeralUndo` without
  touching SQLite. First persistent access calls `materialize_savepoint()` (`BEGIN IMMEDIATE` +
  `SAVEPOINT op`). `persistent_transaction` takes both eagerly; `statement` omits the savepoint.
  Nested ops join the outer `Op`.
- On `Op` success: `RELEASE op`, `created` moves to `tx_created`, `EphemeralUndo` unlinks
  `RemovedObject`s, and `fills` (max 64) insert into `Cache` if generation matches. Mixed
  persistent+ephemeral ops clear `fills` and commit immediately before dropping the undo log.
- On `Op` error/unwind: `Op::drop` reverts `meta_undo`, undoes `EphemeralUndo`, and rolls back
  the savepoint (truncating `doomed`/`replaced`/`tmpfile_undo`, unlinking `created`), escalating to
  `rollback_pending` if SQLite aborted to autocommit.
- Deferred commits stay open up to `COMMIT_DELAY` (5 ms), waking the timer thread via `waker` when
  `defers()` (`active_users <= 1`). Commits run immediately when overdue, when `!defers()`, or on
  explicit `commit()` — except inside `snapshot`, which commits/rolls back on exit.
- `commit()` skips bumping the shared commit counter when no SQLite changes, doomed objects, or
  replaced files occurred (still checking `ensure_reaper()` and `reap_inline()`). Changed commits
  flush `replaced`, execute `COMMIT`, clear `tx_created`/`tmpfile_undo`/`Commits::fresh()`, bump
  the counter, transfer `dirty_meta_pending` into `meta_commits` (pruning/capping at 65,536),
  update/clear `Cache`, and pass `doomed` to `reap_later`.
- On failed `COMMIT`, `rollback_pending` unlinks `tx_created` (reacquiring `BEGIN IMMEDIATE` and
  checking `object_number_in_use` if SQLite already rolled back; truncating `lock` to
  `BOOT_TOKEN_OFFSET` on cleanup error), rolls back SQLite if active, clears
  `doomed`/`replaced`/cache/`dirty_meta_pending`, sets `changed_backings = None`, advances
  `meta_commits_floor`, and rolls back `tmpfile_undo`.

### Power-loss ordering and per-inode durability

Commits write WAL frames without syncing (`synchronous = NORMAL`). Ordering mimics ext4
(`data=ordered`, `auto_da_alloc`):

- **`fsync`/`fdatasync` & `is_metadata_durable`**: `kernel/fileio` flushes a regular file's object
  outside BKL, then calls `is_metadata_durable(ino, data_only)` when its backing is current.
  Returns `true` for ephemeral inodes; `false` when `!defers()` or a pending dirty entry matches
  `structural || !data_only`; else `meta.durable > needed.max(meta_commits_floor)` (`structural`
  commit for `fdatasync`, all-metadata commit including implicit atime for `fsync`). On `false`,
  caller commits under BKL and runs `Meta::sync_metadata()` outside it. `sync`/`syncfs` commit then
  call `Meta::sync_all()` (`syncfs`).
- **WAL sync (`Meta::sync_metadata`)**: coalesces lock-free when `active_users <= 1 && durable >
  commits.get()`, rechecking under `wal_sync` mutex. `sync_wal` caches `CachedWal { file, dev, ino
  }`, re-stats `meta.db-wal` for replacement, skips `fdatasync` if absent, drops cached fd on
  `sync_data` error, advances `durable` (`fetch_max(target + 1)`), and wakes reaper retries.
- **Rename-over & unshare (`flush_replaced`)**: before `COMMIT` (under BKL), deduplicates
  `replaced` regular files (persistent replacing renames, not exchanges/symlinks, plus
  `finish_unshare`) and runs `sync_file_range(WRITE)` + `fdatasync` per file for `<= 16` files
  (`FLUSH_EACH`) or one `syncfs` above 16; errors log and stop remaining per-file syncs.
- **Post-durability deletion**: doomed objects unlink only after `Meta::sync_metadata()` succeeds.

### Reaper and checkpoints

- Long-lived opens (`Store::open`) register `wal_hook` and spawn `objects-reaper` lazily on first
  queued deletion or checkpoint demand. `Store::open_short` skips the reaper, keeps SQLite
  auto-checkpoint, and reaps inline (`reap_inline`). Thread-spawn failure restores
  `wal_autocheckpoint = 1000` and falls back to `inline_pending`.
- Failed WAL syncs requeue objects with exponential backoff (`50 ms`..`1 s`), woken early by
  external `sync_metadata`/`sync_all`. Shutdown bypasses backoff and exits without unlinking if the
  final sync fails.
- `remove_object` fast-paths `unlink_at` under `mm::try_enter_fast_unlink()` when no
  `WRITABLY_SHARED` host inode is tracked; else pins with `O_PATH | O_NOFOLLOW`, stats `(dev, ino)`,
  unlinks, and calls `mm::forget_writably_shared` before dropping the pin.
- `wal_hook` triggers background `PRAGMA wal_checkpoint(PASSIVE)` (reaper's lazy second connection)
  every 1,000 WAL pages (`CHECKPOINT_PAGES`), and after 100 ms quiet (`CHECKPOINT_QUIET`) while
  `pages >= 1000 && pages > backfilled`. At 10,000 pages (`INLINE_CHECKPOINT_PAGES`), `wal_hook`
  checkpoints inline. Checkpoints run even during reap backoff.

### Opening, locking, and boot cleanup

- `Store::create` takes blocking `LOCK_EX`, checks `meta.db` absent (`EEXIST`), clears the durable
  mark, initializes schema and `ROOT`, then calls `join_and_downgrade()`.
- `Store::open`/`open_short` checks `meta.db` exists (`ENOENT`), connects, and runs `finish_open`:
  tries nonblocking `LOCK_EX`; on `EWOULDBLOCK`, takes blocking `LOCK_SH`. If `active_users() > 0`,
  calls `join()`, waits out any prior deferred tx (`BEGIN IMMEDIATE; COMMIT`) only when the
  pre-join count was `> 0`, runs `ensure_schema`, and returns. On `active_users() == 0`, unlocks,
  yields/backs off (`100 us`..`2 ms`), and retries `LOCK_EX`.
- `Store::open` spawns a best-effort asynchronous `POSIX_FADV_WILLNEED` readahead of `meta.db`
  (when between 64 KiB and 32 MiB; skipped on `Store::open_short`) right after `finish_open`.
- Under `LOCK_EX` (`finish_exclusive_open`):
  1. Resets `Commits` word 1 and runs `ensure_schema()`.
  2. Reads `lock[32..84]`. On absent/mismatched boot token, clears durable mark and runs
     `recover_objects()` (removes `objects/tmp-*` dirs, compares decimal files against live
     regular/shared SQLite objects, syncing WAL before unlinking each dead object). Else if
     `ephemeral_dirty`, runs `remove_ephemeral_dirs()`.
  3. Runs `remove_lost_objects()` over `Commits::fresh()` `(lo..=hi)` and zeroes it.
  4. Computes `clear_cached_stats = !(matched || (n >= 44 && durable_mark == commits + 1))` so an
     unclean reboot clears all persisted `obj_size`/`obj_blocks` while same-boot restarts and clean
     reboots preserve them. Runs a read `snapshot` probing non-empty `volatile` dirs (kernel passes
     `dev/shm`, `run`; host none), `doomed`, `detached_roots`, zero-link inodes outside
     `shared.object`, `shared` rows with missing/`nlink = 0` inodes, and (when `clear_cached_stats`)
     any non-null `obj_size`.
  5. **Clean fast path**: if `!migrated && !cleanup && matched && !lost && n >= 44 && durable_mark
     == commits + 1`, marks `meta.durable`, zeroes `TMP_DIRTY_OFFSET` if set, and calls
     `join_and_downgrade()` with zero SQLite writes and zero WAL sync.
  6. **Cleanup path**: if `cleanup`, one `persistent_transaction` empties `volatile` dirs, removes
     `detached_roots`, runs `remove_orphans()` (deletes dead `shared` rows, collects orphan regular
     and unused shared objects, deletes zero-link non-shared-object rows/xattrs, drains `doomed`),
     truncating `lock` to `BOOT_TOKEN_OFFSET` when `to_unlink` is nonempty; commits; clears
     `pending_release`; calls `Meta::sync_metadata()`; unlinks `to_unlink` under `LOCK_EX`; when a
     boot token is available, writes `(token, commits + 1, 0)` to `lock[32..84]` and clears
     `lock_marked_dirty`; calls `join_and_downgrade()`.
- **`Drop`**: commits, joins reaper (or `reap_inline`), unlinks live ephemeral regular objects and
  removes `ephemeral_dir`, unlinks adopted objects, leaves `Commits`, and if sole user with dirty
  lock or created `ephemeral_dir`, tries nonblocking `LOCK_EX` upgrade (rechecking
  `users_state == users - 1` and boot token) to restore `DURABLE_MARK_OFFSET` (if committed,
  durable, and `inline_pending` empty) and zero `TMP_DIRTY_OFFSET` (if `ephemeral_dir` removed and
  sole epoch or `remove_ephemeral_dirs()` ok), then unlocks `lock`.

### Metadata cache and lock-free reads

- `Cache` rotates `hot` into `cold` at 65,536 positive entries (listings weigh `len + 1`) and
  `neg_hot` into `neg_cold` at 8,192 negative dentries; `file_caps`, `acl_inos`, and `shared_inos`
  survive rotation (invalidated via `touch_file_caps`, `touch_acl_inos`, and `touch_shared_inos` on
  corresponding mutations). `Store::update` drops evicted/cleared tables outside `Meta::lock.write()`.
- `Cache::lookup` (`Store::lookup` and `Reader::lookup`) checks `hot`, `cold`, `neg_hot`,
  `neg_cold`, then binary-searches cached sorted `listings` (`ORDER BY d.name` on `BLOB`, asserted
  sorted in `insert_listing`) for both positive and negative hits.
- Outside write transactions, `with_row` uses `acl_inos`/`shared_inos` to run a single-table
  `query_plain_row` on `inodes` for non-ACL, non-shared inodes and caches symlink `target`
  alongside `(Stat, Data)` in one cache update (`insert_row_with_target`) so subsequent `readlink`
  hits memory. `Store::readdir` similarly pre-populates up to `READDIR_PREFILL_MAX` (8,192) plain
  child rows, symlink targets, and `S_IFDIR` child `parents`/`names` entries in one batch
  (`insert_listing_with_rows`) so follow-up cold `lstat`/`readlinkat`/`getdents64`/`getcwd` calls
  stay on memory hits without re-querying SQLite.
- `ObjectStat` and `relatime_fresh` require `active_users <= 1`, matching `users_state`, no
  `HOST_WRITERS` on `store_id`, and no `writable_maps` mark (`relatime_fresh` also requires
  `atime > mtime && atime > ctime`). Held files cache immutable `(size, blocks)` in `held_sizes`.
- Reads check `cache_generation()`, clearing on commit-counter change; misses inside `snapshot`
  lazily start one read tx (`BEGIN`) and insert only if `may_fill` holds. Writes invalidate
  precisely (`touch_name`, `touch_ino`, `object_modified`, `touch_file_caps`).
- No-BKL threads use `Meta::reader()` (read lock; `None` if stale). `Reader::stat` serves persisted
  `obj_stat` directly when `sole_users_state()` holds, then checks RAM `object_stats`; on a miss,
  `Reader` snapshots `(Stat, Data)`, `generation`, `mutations`, and `obj_mutations` (`Acquire`),
  drops the read lock before `stat_at`, returns `None` (BKL fallback) if `commits` or `mutations`
  (`SeqCst`) moved, and otherwise queues a non-blocking `PendingObjStat` so the next BKL flush
  populates RAM `object_stats` (for dirty-in-session files) or backfills SQLite + in-place
  `Data::obj_stat` (for clean files).

### Sharing the store and change notifications

- `Commits` counts open `Store` connections (multiple may coexist in one process). While
  `active_users > 1`, write deferral, `is_metadata_durable` skips, `sync_metadata` coalescing,
  `ObjectStat`/`relatime_fresh` caching, and sole-user `pin_mapping` are disabled.
- `browse_changing` drops its short-lived `Store` (committing) before calling
  `machine::store_changed`, replaying all recorded `Change`s — including those before a mid-batch
  error — to running kernels on that canonical store path under their BKL as inotify events and fd
  rehomes (`Opened { unshared: true }` / `Unshared`).
- `take_changed_dirs()` enables tracking on first call and drains up to 256 persistent modified dir
  inodes (including rolled-back ops) for `browse::dir_path` mapping (dropping deleted/tmpfs dirs).

### Rootfs import, backup export, and validation

- `import_rootfs` / `import_rootfs_reader` (`bug::host_call`) run `Store::create`, then
  `import_tar_gz` / `import_tar_gz_cancellable` + `vfs::dev::ensure_dev_nodes` in one
  `Store::transaction` (rolling back SQLite and unlinking objects on error or `ECANCELED`).
- `import_tar_gz_cancellable` wraps the reader in a 256 KiB-throttled counting/cancellable reader
  before `GzDecoder`, copies regular files in 64 KiB cancel-checked chunks, preserves `ENOSPC` and
  `ECANCELED`, drains `GzDecoder` to verify the gzip CRC32/ISIZE trailer, strips leading
  `/`/empty/`.`, rejects `..` (`EINVAL`), creates missing parents (`0755`, root), rejects
  directory-over-non-directory collisions (`ENOTDIR`), updates existing dir attributes (deferring
  dir mtimes until last), rejects non-directory collisions (`EEXIST`), resolves hardlinks from
  `ROOT` without following symlinks (retaining target metadata), preserves mode/set-id/owner/
  whole-second mtime, and filters PAX `SCHILY.xattr.*` (`<= 255` B name, no NUL, `<= 65536` B
  value: `security.*` with `FileCaps::valid_xattr`, `trusted.*`, `user.*` on regular/dir, valid
  extended `system.posix_acl_access` on non-symlinks, valid `system.posix_acl_default` on dirs).
  Callers finish with `sync_store` (`syncfs`).
- `export_rootfs` / `export_tar_gz` opens via `Store::open_short`, runs inside one `Store::snapshot`
  using `dentry_count` and read-only `open_object_readonly` (no SQLite writes), and streams a
  gzip-level-3 PAX `.tar.gz` walking reachable persistent `dentries` depth-first (`ORDER BY name`).
  It excludes `/etc/appine/browser` (regular file), `S_IFSOCK` nodes, and children of `/run`,
  `/dev/shm`, `/tmp`, `/var/cache/apk`, and `/var/cache/apt/archives` (preserving empty
  `/var/cache/apt/archives/partial` if present and keeping `/var/cache/appine/` intact), emits
  hardlinks as `EntryType::Link`, serializes CoW `shared` files as ordinary files, encodes long
  paths/linkpaths, large uid/gid/size/mtime, and all store xattrs (`SCHILY.xattr.*`) via PAX
  headers, checks `cancel` mid-stream, and reports progress at most every 50 entries or 256 KiB.
- `validate_backup_store` / `validate_imported_store` detects `BackupDistro::Alpine`
  (`/etc/alpine-release`) or `Debian` (`/etc/debian_version`, else `UnsupportedDistro`), verifies
  `/etc/passwd` resolves (<= 40 symlinks) to a regular file, and resolves `/bin/sh` (plus up to 4
  `#!` interpreter hops) to an executable 64-bit little-endian `EM_AARCH64` ELF (`WrongArchitecture`
  or `InvalidArchive` on mismatch).

### Host browse API and config wrappers

- `browse` resolves paths like `realpath` (max 40 symlinks, `..` at `ROOT` stays put), ignores
  mounts, and shows only dirs and regular files (special files/broken links hidden or `ENOENT`).
  `looks_like_text` sniffs 4,096 B for valid UTF-8 (allowing a cut trailing codepoint on partial
  reads) without NUL. `search` runs case-insensitive BFS capped by `limit` and `budget`, skipping
  symlinked dirs. `encode_path`/`decode_path` `%XX`-escape `%`, control chars, and non-UTF-8 bytes.
- **Write boundary (`top_of`)**: requires absolute, NUL-free `top` resolving to a dir at/below
  `/root`, `/home/<user>`, or a custom home from regular `/etc/passwd` with UID `>= 1000` and a
  non-empty shell outside `{/sbin/nologin, /usr/sbin/nologin, /bin/false, /usr/bin/false,
  /sbin/false}`. `/`, `/home`, and protected top-level trees (`bin`, `sbin`, `usr`, `lib`, `lib64`,
  `etc`, `proc`, `sys`, `dev`, `run`, `boot`, `var`, `tmp`, `opt`, `srv`, `mnt`, `media`,
  `lost+found`) return `EACCES`; missing returns `ENOENT`, non-dir `ENOTDIR`.
- **Mutations**: validate names (non-empty, not `.`/`..`, no `/` or NUL, `<= 255` B) and `top`
  containment inside the tx; `top` itself is protected; guest permissions are skipped and
  setuid/setgid kept. `create`/`import_file` number collisions up to ` (100)` (preserving
  extensions on non-dot files). `remove` atomically removes trees inside-first (unlinking symlinks
  as links) and retires document generations; `rename`/`move_to` refuse overwrites (`EEXIST`) and
  retire source generations when moving.
- `document_generations` snapshots once per batch (all-zero fast path when table is empty), walking
  each path including intermediate symlinks and targets for the max retired generation.
- `import_file` stages in `detached_roots`, commits before `fill`, `sync_all`s the file, verifies
  `top_of(home)` still matches the original inode (`ESTALE` if changed), publishes via
  `rename(noreplace)`, removes staging, commits, and only then records `Created`/`Opened`/`Written`
  (errors clean up staging; crashes leave it for boot).
- `open_write` runs `open_provider_object` in a tx, then outside clips guest mappings via
  `truncate_host_object` if `truncate` (committing first, locking running kernels in registry order
  before `set_len(0)`) and calls `host_opened`; post-commit errors still emit `Change::Unshared`.
  `written` clears `HOST_WRITERS` before revalidating `writable_file`.
- **`lib.rs` wrappers**: `with_store`, `write_file`, `read_file`, `browse`, `browse_changing` use
  `Store::open_short` in `bug::host_call` (panics -> `EIO`). `write_file`/`write_file_in` validate
  absolute, NUL-free, `..`-free paths (`<= 255` B/component) before creating root `0755` parents
  without following symlinks, write with `(uid, gid)`, and commit immediately without WAL sync.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/vfs`, `kernel/files`, `kernel/fileio`, `kernel/mount` (`volatile` boot list),
  `kernel/overlay` (`ephemeral_id`, copy-up sharing), `kernel/process` (`syscall::fast`, BKL),
  `kernel/boot` & `machine` (waker, `commit_due`, `sync`, `trim_memory`, teardown, `RUNNING`
  registry, `take_changed_dirs`, `dbt_cache_dir` for `kernel/dbt-cache`), `kernel/inotify` (`host_change`),
  `kernel/xattr` (`touch_ctime`, xattrs), and host callers (`hosts/android`, `hosts/cli`).

### Outbound

- `rusqlite` (bundled SQLite WAL hook/checkpoints), `appine_hal` (file/dir/time/flock/mmap/sync/
  copy/statvfs/random), `tar`, `flate2`, `vfs::acl`, `vfs::dev::ensure_dev_nodes`,
  `vfs::{write_file_owned, read_file, open_config_file}`, `cred::{FileCaps, XATTR_NAME_CAPS}`,
  `kernel::bkl_holder`, `bug::host_call`, `machine::{store_changed, truncate_host_object}`, and
  `mm::{try_enter_fast_unlink, forget_writably_shared}`.

## Invariants and gotchas

- **Commit counter ordering**: bumped strictly after `COMMIT` succeeds; `Cache` staleness and
  `sync_metadata`/reaper durability depend on this.
- **BKL ownership**: a kernel's `Store` may only be used under its BKL (asserted in
  debug/`borrow-check` builds); no-BKL threads must use `Meta::reader()`.
- **Number-addressed objects**: objects are opened strictly by decimal inode number relative to an
  open directory fd, never by guest path.
- **Exclusive boot cleanup before reuse**: boot cleanup drains `doomed`, clears the boot token in
  the cleanup tx when unlinking, syncs the WAL, and unlinks collected objects under `LOCK_EX` so
  reused numbers cannot race reaper unlinks.
- **Durability mark discipline**: the first persistent write zeroes `DURABLE_MARK_OFFSET`;
  `Store::drop` attempts the nonblocking `LOCK_EX` upgrade only when the sole departing joined user
  has `lock_marked_dirty || created` (so a read-only peer outliving a writer leaves the mark
  cleared), restoring `DURABLE_MARK_OFFSET` only after verifying `users_state == users - 1`,
  matching boot token, `commit.is_ok()`, `durable > commits`, and empty `inline_pending`.
  Missing/stale marks force a WAL sync on next exclusive open.
- **Independent lock descriptors**: `Commits`'s mmap and `Meta::fs` use separate `lock` fds so a
  surviving `Meta` cannot retain `Store::lock`'s `flock`; `Drop` unlocks explicitly, and joining
  before `LOCK_EX` → `LOCK_SH` downgrade plus retrying on zero users prevent bypassing failed
  recovery.
- **Shared-object invariants**: with `>= 2` rows on one object, all are held and none may write in
  place; `shared` never duplicates a plain file, and a plain file's object is never shared. Boot
  keeps zero-link rows referenced by `shared.object`; `new_inode` checks `max(shared.ino)` (also
  reserving adopted `O_TMPFILE`s).
- **Host-mutation invalidation**: non-SQLite host mutations must call `object_modified` (and
  `Meta::note_mutation` beforehand when `Reader::stat` could race) and update `changed_backings`.
- **Deferral & crash degradation**: a leaked `active_users` count disables write deferral and
  `ObjectStat`/`relatime_fresh` caching until the next exclusive open; a failed `COMMIT` loses all
  deferred ops already reported as successful.
- **Unreclaimed ephemeral inodes**: removed ephemeral directories and unlinked ephemeral FIFOs and
  device nodes set `nlink = 0` without queuing `pending_release`, retaining their `EphemeralInode`
  until `remove_detached_dir` or `Store::drop`.
- **Stale listing permissions**: `chmod`/`chown` do not invalidate cached `listings`, so
  `DirEntry::mode` permission bits may be stale (callers inspect only `S_IFMT`).
- **Provider writer leak**: an unreported `open_write` close leaves `HOST_WRITERS` populated,
  blocking sharing on that object and `ObjectStat`/`relatime_fresh` caching on that store until
  process exit.

## Confirmed bugs / technical debt

- **Whole-file sharing:** the first modification to a shared regular file copies its entire kept
  contents rather than copying only modified extents (unlike btrfs/XFS).

## Open questions

- None.

## To verify

- Crash tests (`tests/crash`) cover ext4 hosts only; whether a durable WAL commit implies durable
  `objects/` dentries on f2fs (common on Android) is unverified.
