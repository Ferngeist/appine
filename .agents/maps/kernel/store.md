# kernel/store Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/store.md` for the paired decision history.
>
> Verified: 2026-11-26 (namespace and cache, object sharing and lifetimes, transaction and recovery ordering, import and provider authorization checked against the store and its callers)
>
> Maintained: 2026-12-03 (targeted verification only since the full mapping; latest change: `Cache::lookup` binary-searches cached sorted `readdir` listings for positive and negative hits)

## Responsibilities

`kernel/store` backs the guest root filesystem. It keeps persistent names and metadata in SQLite,
tmpfs names and metadata in a per-connection in-memory tree, and regular-file data in host objects.
It provides:

- namespace and metadata operations (lookup, stat, create, link, unlink, rename, xattrs, times,
  tmpfs trees, memfd-style anonymous files);
- regular files sharing one object until one of them is changed (the whole-file reflink behind
  FICLONE, copy_file_range and overlay copy-up);
- atomic operations, deferred commits, and power-loss ordering that mimics ext4;
- an in-memory metadata cache readable without the BKL;
- sharing one store between the kernel and host-side callers (the app's DocumentsProvider);
- importing a rootfs tarball, and a path-based browse API for the host.

Root: `core/kernel/src/vfs/store.rs`, `vfs/import.rs`, `vfs/browse.rs`, and the host wrappers in
`core/kernel/src/lib.rs` (`import_rootfs`, `sync_store`, `with_store`, `write_file_in`,
`read_file_in`, `browse`, `browse_changing`, `write_file`, `read_file`).

Outside the module: path resolution, the no-BKL resolver and namespace and metadata syscalls
(`kernel/vfs`), opening host objects/memfds (`kernel/files`), file I/O and moving open files to an unshared object (`kernel/fileio`), mounts
(`kernel/mount`),
synthetic filesystems (`kernel/procfs`), the BKL and fast path (`kernel/process`), the Android
provider and rootfs installation UI (`android`).

## Key types

- `Store` — one SQLite connection with transaction state: pending deferred transaction, `writing`
  flag, `doomed` objects to delete after commit, `replaced` files to flush before commit, `created`
  objects to unlink on savepoint rollback, the waker, the read-snapshot state, the owning kernel
  id, changed directories, cached `store_id` (`objects/` dev/ino), `writable_maps` (inodes
  excluded from `relatime` caching because they may be mutated via writable shared mappings),
  `changed_backings` (inodes whose backing or held state changed on this connection, cleared to
  `None` on commit rollback or size cap to force mapping reconciliation),
  `pending_release` (deleted held files and eligible zero-link ephemeral inodes awaiting a liveness check),
  and linkable tmpfile state with its transaction undo log. Each connection owns an
  `EphemeralStore` and a 16-byte `ephemeral_id` for overlay copy-up origins.
- `MappingObject` — selected host `File` and `reconcile` flag returned by `mapping_object`.
- `Meta` — state shared with readers and the reaper thread: the cache behind an `RwLock`, the
  commit counter, the monotonic `mutations` counter (guarding unlocked `Reader::stat` misses
  against uncommitted deferred-transaction writes), the reaper queue, the WAL path and durability
  watermark.
- `Stat` includes the store inode’s access and default ACLs; `DirEntry`, `FileTime` (`Now` or `At(ns)`), the `mode` constants; `Ino = u64`, `ROOT = 1`.
- `Commits` — 32 bytes of the `lock` file mapped shared: commit counter, packed connection state
  (active open connections in the low 32 bits, monotonic open epoch in the high 32 bits), and the
  range of inode numbers allocated by uncommitted transactions.
- `Cache` — two-generation (`hot`/`cold`, 65,536 entries each) positive tables and independently
  capped (`neg_hot`/`neg_cold`, 8,192 entries each) negative dentries, database rows with where each
  regular file's data and times are (`Data`: object number, held timestamp and guest atime),
  unheld regular-file host metadata (`ObjectStat`: size, blocks, atime/mtime/ctime), immutable
  held regular-file `(size, blocks)` (`held_sizes`), symlink targets, `..` parents, names (for
  getcwd), directory listings, the set of inodes with file capabilities, and `relatime_fresh`
  (plus a 1-entry `last_relatime` fast slot) caching inodes whose guest atime is strictly newer
  than mtime and ctime for the current connection state.
- `Unshare` — a held file's private copy in the making: the shared object open for reading, the
  new one open for writing, the length to copy, and both numbers.
- `Fill` — an entry created by an operation, inserted into the cache only if the operation
  succeeds (at most 64 per operation).
- `Op` — savepoint guard; rolls back, discards fills, truncates `replaced`, and unlinks `created`
  objects on failure or unwinding.
- `Reader` — a read-locked view of the cache for threads without the BKL.
- `Reaper` — the background thread that deletes objects and checkpoints the WAL.
- `ImportReport`; `browse::Change` (created, removed, moved, opened, written), `browse::Entry`.

## Public entry points

- **Lifecycle**: `Store::create(dir)` (new store, `EEXIST` if one exists), `Store::open(dir,
  volatile)`, `Store::open_short(dir)` (short-lived host open with no volatile dirs and no
  background reaper thread), `Drop` (final commit, reaper join or inline reap), `guard_with_bkl`.
- **Reads**: `lookup`, `name_of`, `stat`, `stat_open`, `attrs`, `kind`, `readlink`, `parent`,
  `tree_root`, `readdir`, xattr reads, `has_file_caps`, `fs_stats`; `snapshot` (one read transaction);
  `Meta::reader` (no-BKL).
- **Objects**: `open_object`, `open_object_append`, `truncate` (each makes a held file private
  first when it writes), `copy_object` (data with holes).
- **Shared objects**: `share`, `held`, `unshare` with `finish_unshare` or `abandon_unshare` (the
  copy in between is the caller's, so the kernel can release the BKL), `make_private` (all three
  in one, the BKL held), `release`.
- **Changes**: `mkdir`, `create_file`, `create_anonymous`, `create_tmpfile`, `release_tmpfile`, `symlink`, `mknod`, `link`, `unlink`,
  `rmdir`, `remove_checked`, `rename` (no-replace, exchange), `create_detached_dir`/`remove_detached_dir`,
  `set_mode`, `set_owner`, `set_owner_mode`, `set_flags`/`set_flags_open`, `remove_privs`, xattr writes, `set_mtime`,
  `set_times`, `set_times_open`, `accessed`, `object_modified`; `transaction`.
- **Durability**: `commit`, `commit_due`, `set_waker`, `Meta::sync_metadata`, `Meta::sync_all`.
- **Host-facing**: `import_rootfs`, `sync_store`, `with_store`, `write_file_in` (commits metadata
  immediately without WAL sync to isolate batched steps), `read_file_in`, `write_file`,
  `read_file`, `browse` (stat, list, open, text sniffing, search), `browse_changing` (create,
  import a file, remove, rename, move, open for writing, written), `take_changed_dirs`.

## Data flow / lifecycle

### On-disk layout and schema

- A store directory holds `meta.db` (SQLite, WAL mode), `objects/`, `lock`, and (lazily created on first persisted Tier 1 cache write, outside the guest namespace and object recovery) `dbt-cache/` (`Store::dbt_cache_dir`).
- Tables: `inodes` (mode, owner, nlink, `..` parent for directories, rdev, mtime/ctime/atime,
  inode flags migrated on open, symlink targets), `dentries` (indexed on `ino` via `dentries_ino`), `xattrs`, `detached_roots` (legacy tmpfs roots and file-import staging directories),
  `shared` (regular files whose data is not plainly their own object: the object's number and a saved timestamp marking it held),
  and `document_generations` (retired document names with a unique parent/name index).
  Schema version 1 includes indexes on `shared.object` and zero-link inodes (`inodes_zero_nlink`).
  After lock admission, `ensure_schema` skips DDL for current WAL stores, migrates older schemas in
  an immediate transaction and rejects newer versions.
- Pragmas: `journal_mode = WAL`, `synchronous = NORMAL`, `journal_size_limit = 8 MB`, a 10 s busy
  timeout, a statement cache.
- `Store::create` writes the root directory (0755, its own parent).

### Objects and metadata ownership

- Each persistent regular file's data is `objects/<ino>` (mode 0600), or the object `shared` names for it,
  always opened by number relative to an `O_PATH` directory fd, never by path. Directories,
  symlinks, device nodes, FIFOs and sockets need only metadata, held in SQLite for persistent trees and in memory for tmpfs.
- Unshared regular files take size, mtime, ctime and the allocated block count (`Stat::blocks`, so
  holes take no storage) from the host object; a metadata change to a
  regular file chmods the object back to 0600 so the host bumps its ctime (one clock per file); the
  database ctime column is reported only while the file is held. Time changes use
  the host's `utimensat` for a persistent object by number. Empty-path fd changes and ephemeral
  regular-file changes use an open descriptor.
- Persistent inode birth time lives in nullable `inodes.btime_ns`. Creation records the inode clock for
  directories and special files, and the initial object atime for regular files. The migration
  adds the column under an immediate transaction. Existing rows retain NULL and omit
  `STATX_BTIME`. SQL reads and creation fills carry the same optional value through the cache.
  Metadata changes, object sharing and replacement preserve each inode's birth time.
- For persistent inodes, guest atime lives in `inodes.atime_ns`. On older stores, unshared objects retain their host atime
  until first opened. The upgrade copies held times from `shared`. Other inodes start from row mtime.
  Regular-file creation and subsequent access use the backing filesystem clock. An access
  updates only guest atime. Under `relatime`, once an inode's atime is verified strictly newer than
  both mtime and ctime, warm reads skip SQLite and host `fstat` while within the 24-hour window;
  directories and held regular files also skip host `fstat` on a miss because their timestamps live
  in SQLite. Other inode types keep all three timestamps in the database.
  Symlinks report the target length as size and mode 0777.
- Reads and writes go straight to the host fd (`pread`/`pwrite`); copies between two regular files
  use the host's `sendfile`.

### Shared objects

- `try_share` asks callers to copy when either inode is ephemeral or the destination is a linkable
  tmpfile. `share` reports `EBUSY` when sharing is unavailable.
- `share(src, dst)` makes `dst` use `src`'s object, in one operation: a source not yet held moves
  its mtime and ctime into its row and initializes the held record with its guest atime; the
  destination keeps its access time, its modification and change times become now, and its old
  object is doomed when no row uses it. Both rows are then held. A deleted source is `ENOENT` (its
  object may already be queued for the reaper). The caller guarantees nothing writes the source's
  object in place and nothing maps the destination.
- A held file reports its own times from the database and its size and blocks from the shared object.
  For a current timestamp the store touches the host `objects/` directory and reads its ctime. This
  keeps regular files on the filesystem clock through copy-up and leaves other sharers' times intact.
- `unshare(ino, keep)` before a held file changes: when no other row uses its object, the file
  settles in place (the object's atime and mtime set from the database, the row deleted when the
  object is its own number, else its held marker cleared) and nothing is returned; otherwise an
  inode row with no links is inserted only to number a new empty object, returned with the length
  to copy (all, or what a truncation keeps). `finish_unshare` then points the row at the new object,
  settles its times, dooms the old object if unused and queues the file in `replaced`, so its data
  is flushed before the commit that records it; it is `EAGAIN` (the copy removed) when the row no
  longer uses the object it was copied from. `make_private` loops over the three with the copy done
  in place.
- `open_object` for writing, `open_object_append` and `truncate` call `make_private` first, so host
  callers (the browse API, `write_file`) never write a shared object. When a Files app open
  unshares the file, its change replay (also on failure after publication) refreshes the file's open
  descriptions to its current object. An ephemeral mapping opens its object directly with
  `reconcile` clear, or uses the retained fd after unlink. Persistent private and shared store mmaps
  pin their backing descriptor with a flock.
  When this connection is the sole joined user outside a snapshot, `mapping_object` reads cached metadata
  and acquires that flock without a SQLite write transaction, re-checking `Commits`'s connection state
  afterward; otherwise it falls back to a store write transaction (`query_row`) serialized with
  `try_share`, which probes both objects in that transaction and falls back to a byte copy when a pin
  exists. For a persistent inode, `MappingObject::reconcile` is cleared only on the sole-first-user fast path when
  `changed_backings` is intact and excludes the inode. Provider write
  opens also pin their descriptor. Provider truncation clips live guest mappings before shrink.
- Objects the provider handed out for writing are recorded process-wide (`HOST_WRITERS`: the
  store's identity, the object, the path it was opened by) from `open_write` until `written`
  reports the close by the same path, whatever became of the file; `host_writing` tells the kernel
  not to share such an object with another file, as the provider's writes would reach both. A
  close that is never reported keeps its object out of sharing (only copies are made).

### Namespace operations

- Every operation is atomic. Hardlinks are several dentries for one inode (directories cannot be
  linked, `EPERM`). A zero-link inode gives `ENOENT` except for the first link of an
  `O_TMPFILE` created without `O_EXCL`. Its object survives until that link or its final reference.
  Rolling back the operation or commit also restores linkability.
- Errors: `EEXIST` (name taken, no-replace rename, `XATTR_CREATE`), `ENOTDIR`, `ENOENT` (missing name,
  creating inside a deleted directory), `EISDIR` (unlink of a directory), `EBUSY` (rmdir of root),
  `ENOTEMPTY`, `EINVAL` (moving a directory under itself), `ENODATA` (missing xattr); SQLite errors
  become `EIO`. Cross-device checks belong to the syscall layer.
- SQLite allocates persistent inode numbers above the highest inode row or reserved number in
  `shared`. A leftover object under a reused number is truncated and reused.
- Removing a persistent regular file's last link leaves the row with nlink 0 and queues the object for deletion
  after commit when no other row uses it (open host fds keep working); `unlink` and `rmdir` delegate
  to `remove_checked`, which runs caller permission and mount checks inside the removal write
  transaction on the same dentry, invalidating affected cache entries and reading SQLite directly in
  `remove_link` when another connection is open so peer commits racing the commit-counter bump are
  observed; a held file instead keeps
  its row in `shared` and records its inode in `pending_release` until `release` (called by the
  kernel on unlink/rename when already closed, on post-syscall/thread-exit/`execve` sweeps once
  its last open fd, mapping or executable reference closes, and before `make_private`) or the next
  boot, so remaining sharers settle in place on their next write instead of copying. rmdir likewise
  leaves an nlink-0 row. Rows stay until
  the next boot cleanup, so numbers are not reused while the store runs; after boot, numbers above
  the highest surviving row (and numbers of rolled-back inserts) are reused.
- `create_ephemeral_dir` gives each tmpfs a self-parented root in the connection's in-memory
  namespace. Its allocator starts at `1 << 61` on every Store open. A linkable tmpfile adopted
  into tmpfs keeps its original object and SQLite-assigned number. `is_ephemeral` recognizes
  both kinds. Overlay origin handles identify this namespace with a random prefix and a
  process-wide sequence number, allocated on first use. File-import staging directories and
  legacy tmpfs roots use the persistent `detached_roots` table. New tmpfs regular files allocate
  backing in a private `objects/tmp-<pid>-<seq>/` directory on demand. Drop cleans it up, and a
  lock-file flag identifies interrupted runs for exclusive-open cleanup.
- Last unlink queues ephemeral regular files, symlinks and sockets for `release` after the kernel's
  live-inode scan. `remove_detached_dir` purges every remaining inode with that tmpfs root,
  including entries whose former parents are already gone.
- `create_anonymous` (memfd) creates an nlink-0 row owned by the given ids (`memfd_create` passes
  the caller's fsuid and fsgid) and an object that is unlinked at once, so only the returned fd
  holds the data.

### Transactions and deferred commits

- `transaction` records tmpfs changes in an undo log. Its first persistent access materializes a
  SQLite savepoint under `BEGIN IMMEDIATE`. Persistent operations can take the writer immediately,
  single statements can omit the savepoint, and nested operations join the outer one.
- The transaction is committed at most 5 ms later: at the end of an operation if it is overdue, or by
  the timer thread through `commit_due` (signalled via the waker). It is committed immediately when
  another connection is open (`users > 1`), and by guest fsync/sync, `Machine::sync`, `trim_memory`,
  and machine/store teardown.
- A failed `COMMIT` rolls back the pending SQL transaction and clears the cache. If SQLite already
  rolled back, cleanup reacquires the writer and checks each created object number for reuse. A
  cleanup error invalidates the boot token for recovery.
- After a changed transaction commits, the uncommitted-inode range is cleared, the commit counter bumped, and
  doomed objects handed to the reaper.

### Power-loss ordering

- Commits write WAL frames without syncing; the WAL and objects reach disk independently. Three
  orderings mimic ext4 (`data=ordered`, `auto_da_alloc`):
  - `fsync` and `fdatasync` flush a regular file's host object outside the BKL. For its current
    backing, `is_metadata_durable` can skip commit and WAL sync for an ephemeral inode or a sole
    connection with proven durability. `fdatasync` checks structural changes, `fsync` includes
    implicit atime, and both cover foreign or discarded history. Other cases commit under the BKL
    and sync the WAL outside it. Direct tmpfs directories and host fds return success immediately.
    `sync`/`syncfs` commit,
    then `syncfs` the host filesystem; synchronous writes (`O_SYNC`/`O_DSYNC` files, `pwritev2`
    with `RWF_SYNC`/`RWF_DSYNC`) sync the object only;
    `Machine::sync` and `trim_memory` only commit (protection against being killed, not against
    power loss).
  - A regular file renamed over an existing name (not exchanges, not symlinks) has its data
    flushed before the commit containing the rename (`sync_file_range` + `fdatasync` per file, or
    one `syncfs` beyond 16 files), done inside the commit with the BKL held; errors are only logged
    and the first `fdatasync` error skips the remaining files.
  - The background reaper and inline fallback delete doomed objects only after the commit that
    made them unused is durable. `Meta::sync_metadata` coalesces redundant flushes only with at most
    one active connection. Its mutex protects the cached WAL fd, revalidated by host device and
    inode before syncing. If syncing still fails at teardown, the objects and
    their nlink-0 rows survive for boot cleanup.
  - A held file's private copy is flushed before the commit that points it there, through the same
    `replaced` list as a rename-over.
- New regular files' objects exist immediately; the `lock` header records the uncommitted inode
  range so the next exclusive open can delete objects without rows. On a different host boot
  (or when the boot token is absent), recovery compares the numbered objects with the database,
  including shared-object references. It syncs the WAL before deleting unused objects and
  records the boot token after the scan. If the host hides its boot ID, each process uses its
  own token. The original 32-byte shared header stays at the front of the lock file.

### Reaper and checkpoints

- Long-lived store connections start their reaper on the first queued deletion or checkpoint demand and join it on drop;
  short-lived host connections (`Store::open_short`, used by `with_store`, `write_file`,
  `read_file`, `browse` and `browse_changing`) skip spawning a reaper thread, rely on SQLite's
  auto-checkpoint and reap any doomed objects inline after WAL sync.
  A failed WAL sync leaves the objects queued. The retry delay doubles from 50 ms to 1 s.
  A successful external `Meta::sync_metadata` or `Meta::sync_all` wakes a pending retry immediately.
  On shutdown the reaper bypasses the delay and exits if the final sync fails. When unlinking an
  object it takes `kernel/hostmem`'s `try_enter_fast_unlink` guard to unlink directly when no
  `WRITABLY_SHARED` host inode is tracked; otherwise it pins the host inode with `O_PATH` across
  `unlink_at` and clears any `kernel/hostmem` `WRITABLY_SHARED` tracking after a successful unlink.
- Checkpoints continue during backoff. The reaper lazily opens a separate connection for PASSIVE
  checkpoints when the WAL grows 1000 pages since the last request, or after 100 ms without commits
  if at least 1000 pages remain in the WAL and some frames still need backfilling. At 10,000 pages
  the committing thread checkpoints in place. If the reaper thread could not start, SQLite keeps
  its auto-checkpoint and the store retries `inline_pending` deletions on later commits and at
  shutdown.

### Opening and boot cleanup

- Creation takes a blocking exclusive `flock` on `lock` before checking for `meta.db` or opening
  the database, then inserts the root inode. An opener first tries a nonblocking exclusive lock.
  On success it resets `users`, reconciles objects when the boot token is missing or different,
  then removes objects in the recorded uncommitted range that have no row.
- A snapshot probes for work. When needed, one transaction empties the volatile directories (the kernel passes `/dev/shm` and `/run`,
  host-side openers pass none), removes detached trees, drops deleted files' `shared` rows and
  deletes zero-link inode rows whose numbers no surviving share uses. It collects the regular
  orphans' and unused shared objects' numbers and drains `doomed` into the same set. For a
  settled file using another inode's old object, only `doomed` may still name that object.
- When the set is nonempty, cleanup clears the boot token inside the transaction, before even an
  overdue commit can run. Exclusive open syncs metadata before unlinking. It can skip both the write
  transaction and WAL sync when schema and boot token match, no lost objects or cleanup work were
  found, and the lock file records the current durable generation plus one.
  If `meta.db-wal` is absent, the durability watermark advances without a host `fdatasync`.
  Cleanup then unlinks any collected objects under the exclusive lock and restores the token it
  cleared. An interrupted cleanup forces reconciliation even on the same boot. An idle open with
  a matching token skips the `objects/` scan when the tmpfs dirty flag is clear.
- The creator or exclusive opener calls `join()` before downgrading to a shared lock. A contending
  opener waits for a shared lock and checks `users`. With active users it joins and waits for any
  existing user's deferred transaction (`BEGIN IMMEDIATE; COMMIT`). With zero users it unlocks,
  yields or briefly backs off, and retries exclusive acquisition. Only a joined connection
  decrements `users` on drop.

### Metadata cache

- Caches dentries (two positive `hot`/`cold` generations of 65,536 entries and two negative
  `neg_hot`/`neg_cold` generations of 8,192 entries), database rows (with the `shared` row joined
  in and decoded POSIX ACLs), unheld regular-file host metadata (`ObjectStat`) and immutable held
  regular-file `(size, blocks)` (`held_sizes`), symlink targets, `..` parents, names, directory
  listings, the file-capability set, and `relatime_fresh` (with a 1-entry `last_relatime` fast
  slot). Other xattr values and emptiness checks are not cached.
- `ObjectStat` and `relatime_fresh` share the same invalidation discipline: active only when no
  other connection is open (`active_users <= 1`), no Files app writer is open on this store
  (`HOST_WRITERS`), and the inode has no `writable_maps` mark (`relatime_fresh` additionally
  requires `atime > mtime && atime > ctime`). Writable mapping opens, memfds, and exclusive tmpfiles
  set that mark. Inode mutations (`touch_ino`), direct host-object modifications (`object_modified`
  from writes, truncates, fallocate, copies, `write_file_owned`, and mtime-only `set_times`),
  foreign commits, or any other connection joining the store (via the open epoch packed into word 1
  of `lock`) invalidate cached entries.
- Reads hit the cache first (`hot` then `cold`); `Cache::lookup` (used by both `Store::lookup` and
  no-BKL `Reader::lookup`) also falls back to binary-searching cached sorted `listings` for
  positive and negative dentry hits without duplicating directory entries (valid because every
  dentry mutation invalidates `listings` via `touch_name`). On a miss the database is queried and
  the result inserted only if the commit counter did not move. Inside a `snapshot` all misses share
  one lazily started read transaction (path walks and the following stat).
- Writes invalidate the affected entries as they happen (names and listings of the directory; the
  row, `ObjectStat`/`held_sizes`, target and parent of the inode); entries created by a successful
  operation are inserted afterwards (fills are discarded on rollback). Generation rotation swaps
  `hot` into `cold` at 65,536 positive entries (and `neg_hot` into `neg_cold` at 8,192 negative
  entries), returning evicted/cleared tables from `Store::update` to drop after releasing
  `Meta::lock.write()`.
- The cache is labelled with the commit count it matches. A commit by this connection advances the
  label; any other change of the shared counter (another connection's commit) clears everything,
  checked lazily on each query, reader and commit. A failed commit clears it too.
- Only the BKL-holding thread mutates the cache, under the write lock. Threads without the BKL use
  `Meta::reader` (read lock), which exposes `attrs` and refuses when the counter moved; the no-BKL
  resolver falls back to the BKL path on any miss. On a regular-file `Reader::stat` miss, the
  reader drops `Meta::lock.read()` before calling host `fstatat` and bails (`None`) if either
  `Meta::commits` or `Meta::mutations` moved (preventing torn stats against concurrent deferred
  transactions).

### Sharing the store

- Connections, not processes, are counted in `users`. The kernel and the app's DocumentsProvider run
  in the same process; each host call (`browse`, `browse_changing`, `write_file`, `read_file`) opens
  its own connection. An Android import opens this connection for local publication after staging provider data. While multiple
  connections are open, every operation commits immediately. A count leaked by a crash can only persist while another process holds the shared lock (e.g. several
  `appine-run` processes on one store), so on Android the next open is exclusive and resets it.
- Changes recorded by `browse_changing`, including changes completed before an error, are replayed
  to running kernels of the same store in this process
  (found in the machine's registry), under their BKL, as inotify events. Directories the guest
  changes are recorded (up to 256 per poll, starting from the first poll) and handed to the
  provider through `Machine::take_changed_dirs`, which maps them to paths (deleted and tmpfs
  directories drop out).

### Import

- `import_rootfs` creates a new store and imports a gzip-compressed tar together with the device
  and mount-point skeleton (`/proc`, `/sys`, `/run`, `/dev`) in one `Store::transaction` (so a
  failure in either rolls back the whole import and unlinks created objects): paths are normalised
  (`..` is `EINVAL`), missing parents created as 0755 root, directories' attributes applied (also
  onto an existing non-directory of that name) and their mtimes set last; files, symlinks,
  hardlinks (to earlier entries, retaining their metadata), device nodes and FIFOs are created with their mode bits (setuid
  included), numeric owner and whole-second mtime; a non-directory entry whose name already exists
  aborts with `EEXIST`; PAX `SCHILY.xattr.*` extended attributes in supported namespaces
  (`security.*` including validated v2/v3 `security.capability`, `trusted.*`, `user.*` on regular
  files and directories, and validated POSIX ACLs under `system.*`) are preserved, while
  unsupported/invalid xattrs and other PAX metadata are skipped. Whiteout names follow their tar entry type. Afterwards the host
  calls `sync_store` (host `syncfs`). The Android caller imports into
  a temporary store directory that is discarded before a retry.

### Browse API

- Paths resolve like `realpath` inside the guest tree (links followed, at most 40). Only directories
  and regular files are visible; mounts are not.
- Reads accept any guest path. Text sniffing reads the first 4 KB. The Android caller limits each batch to
  1000 files and caps search at 50,000 entries.
- Provider writes require an absolute, NUL-free `top`. The kernel resolves symlinks and accepts
  directories at or below `/root` or `/home/<user>`. A regular `/etc/passwd` can also authorize
  a directory at or below a resolved, absolute home for UID 1000 or higher. Empty shells,
  `/sbin/nologin`, `/usr/sbin/nologin`, and `false` under `/bin`, `/usr/bin` or `/sbin` do
  not qualify. The filesystem root, `/home` itself, and trees under `bin`, `sbin`, `usr`, `lib`,
  `lib64`, `etc`, `proc`, `sys`, `dev`, `run`, `boot`, `var`, `tmp`, `opt`, `srv`, `mnt`,
  `media` and `lost+found` are denied even if an account names them. Denial is `EACCES`.
  A missing path returns `ENOENT` and a non-directory returns `ENOTDIR`.
- Create, import, remove, rename, move and writable open check the real target or its parent
  against the authorized top within the mutation transaction. Removal and moves preserve the
  top itself. Create numbers name collisions and moves refuse to overwrite an existing entry.
  Tree removal is atomic. Provider writes skip guest permission checks and
  preserve setuid/setgid. A writable open clears file capabilities in the transaction that pins
  the object, before truncation or fd handoff. Subsequent host writes use the returned description directly.
- Removing or moving a source entry retires its document IDs atomically with the namespace change.
  `document_generations` reads one SQLite snapshot per batch, looking up the newest retired
  (parent inode, name) along the resolved path, including symlinks and their targets.
- `import_file` creates a file in a detached directory and commits before calling its writer.
  The store stays open during the copy and holds no SQLite writer lock. After syncing the object,
  it checks that the account's home still resolves to the original directory, renames the file
  there without replacement (numbering collisions as in `create`), and retires the staging
  directory in one transaction. Only a committed import reports `Created`, `Opened` and `Written`.
  Errors clean up the staging tree, and boot reclaims one abandoned by process death.
- A provider write reports `Opened`, writes the object directly, and reports `Written` on close if
  the path still resolves within the authorized tree (`IN_MODIFY`, `IN_CLOSE_WRITE` in the guest).
  Close clears the host-writer record before revalidating the path.
- Host configuration reads and writes accept absolute, NUL-free paths without `..` components.
  Components over 255 bytes return `ENAMETOOLONG`. Validation precedes directory creation.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/vfs` (path walks, namespace and metadata syscalls, tmpfs instances, the no-BKL
  resolver), `kernel/files` (opening objects and memfds), `kernel/fileio` (sharing, unsharing and
  syncs), `kernel/mount`
  (`Vfs::open`'s boot with the volatile list), `kernel/process` (`syscall::fast`), the machine
  (waker, timer `commit_due`, `sync`, `trim_memory`, teardown, the store registry,
  `take_changed_dirs`), `kernel/inotify` (`host_change`), host wrappers in `lib.rs` (JNI and
  `appine-run`).

### Outbound

- rusqlite with bundled SQLite (WAL hook, checkpoints); `appine_hal` (`open_at`, `stat_at`,
  `chmod_at`, `unlink_at`, times, `flock`, `map_file`, `fsync`, `syncfs`, `sync_file_range`,
  `statvfs`); the `tar` and `flate2` crates; `kernel::bkl_holder`; `bug::catch` (`kernel/bug`);
  `mm::{forget_writably_shared, try_enter_fast_unlink}` (`kernel/hostmem`).

## Invariants and gotchas

- The commit counter is bumped only after `COMMIT` succeeds; the reaper and the cache both rely on
  this ordering.
- Cache contents always describe the database at the commit count they are labelled with; fills
  whose query raced a commit are dropped.
- Only the thread holding the owning kernel's BKL may use a kernel's `Store` (checked in debug and
  `borrow-check` builds).
- Objects are always addressed by inode number, never by guest path.
- Boot cleanup can free inode numbers for immediate reuse. It drains all doomed objects before
  commit and unlinks them itself only after the commit is durable, while it still holds the
  exclusive lock. The reaper unlinks by number and could otherwise delete a reused object.
- The first persistent write invalidates the saved durability marker. The last departing connection
  can restore it under exclusive ownership after checking the connection epoch, boot token, final
  commit, durability watermark and inline deletion queue. A missing or stale marker forces even an
  empty exclusive cleanup to sync metadata.
- A shared lock with zero users can follow a failed cleanup. Joining before the exclusive
  downgrade and retrying on zero prevent concurrent openers from bypassing recovery and WAL sync.
  The store explicitly unlocks `lock` on drop and keeps `Commits`'s mapping and `Meta`'s `syncfs`
  descriptor on separate open file descriptions so a surviving `Meta` cannot retain the flock.
- Boot preserves zero-link rows that still number shared objects. Allocation also considers
  `shared.ino`, which reserves an adopted tmpfile number after its persistent inode row is removed.
- When two or more rows use one object, every one of them is held, and nothing may write that
  object in place; a row never just repeats a plain file (object its own number, not held).
- A number becomes a shared object only along with a `shared` row for its own file, so a plain
  file's object is never used by another row.
- A crash that leaves `users` too high disables deferred commits until the next exclusive open.

- A failed `COMMIT` loses every deferred operation already reported as successful (the documented
  cost of deferral; only host I/O errors or a full disk trigger it).
- Cached directory listings are not invalidated by chmod/chown, so their permission bits can be
  stale; every current caller uses only the file-type bits.

## Confirmed bugs / technical debt

- **Whole-file sharing:** the first change to a file sharing its object copies all of it, where
  btrfs and XFS copy only the extents written.


## Open questions

- None.

## To verify

- The crash test covers ext4 hosts only; whether a durable commit implies a durable object dentry on
  f2fs (common on phones) is not checked.
