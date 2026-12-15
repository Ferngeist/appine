# kernel/mount Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/mount.md` and pre-split D2, D4, D6–D8, D10, D30, D32, D35, D48, D52, D53 in `.agents/decisions/kernel/vfs.md`.
>
> Verified: 2026-12-12 (full refresh: 16 adversarial claims checked by independent verifier — 16 confirmed, 0 partial, 0 refuted; 6 confirmed bugs/debt items recorded below)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: collect_released/collect_unused ephemeral memfd sweep parameter and Kernel::seals cleanup)

## Responsibilities

Boot mounts, guest mount syscalls, cross-namespace mount graph, instance state, propagation, locks,
namespace copy, Linux 6.12 filesystem contexts and mount queries, and detached-tree collection.
Procfs consumes mount data and change counters.

Owned files in `core/kernel/src/`: `syscall/mount.rs`, `syscall/mount/{context,query}.rs`, and the
`vfs/mod.rs` mount table/namespace methods. `kernel/vfs` owns tmpfs options/storage, walks,
flag checks and chroot; `kernel/overlay` owns overlay options/layers/sweep; `kernel/ns` owns
namespace dispatch/accounting.

## Key types

- `Node` pairs a `MountId` with a store inode, pseudo node, overlay ID, or FUSE ID (`in_mount`
  retags). `Dentry` is `(Node, Vec<u8>)` (parent node and name).
- `Mount` holds monotonic 64-bit `unique_id` (starts at `(1 << 31) + 1`, stable on move/detach,
  fresh on clone; `1 << 31` reserved for `ANON_MOUNT`), legacy 32-bit `id`, `ns`, `fs`, `dev`,
  `source`, and `root` tagged with `id`. `point` names the parent node (`parent()` derives its ID);
  `at` records a store point dentry; `root_at` records a bound source name and `root_gone` its
  deletion. Namespace roots, anonymous clone roots, and disconnected mounts have `point: None`.
- `flags` holds `ms::PER_MOUNT`, `locks` in-place/flag restrictions, `expiring` the unmount mark,
  `owner` instance userns (`None` = initial), `pin` strong namespace ref (nsfs or dynamic mqueue),
  and `ns_pin` the stashed nsfs inode/dentry for inotify.
- `Mounts` owns attached `list` (mountinfo order), `detached`, `by_id` (`MountLoc::{Attached,
  Detached}`), `children` (table-ordered per vector), `next`, `next_dev`, and per-dev/per-ns maps
  (`tmpfs`, `proc_ns`, `sys_ns`, `mq_dev`, `devpts`, `sb_flags`). `Drop` subtracts remaining
  detached entries from global `DETACHED_MOUNTS`.
- `MntNs` holds monotonic 64-bit `unique_ns_id`, nsfs inode `id`, `owner`, `anon`, and
  `sweeps: Option<Rc<Cell<u32>>>` shared with `Vfs::sweep_bits` on non-initial namespaces so `Drop`
  sets `VFS_DEAD_MNT_NS`. `FsContext` holds it with root/cwd/umask. `Vfs` owns `init_ns` and keeps
  later namespaces weakly.
- `FsContextFile` (`FileKind::FsContext`) holds `Phase` (`Create`, `Reconfigure(Box<Mount>)`,
  `AwaitingMount(Rc<MntNs>, MountId)`, `Failed`), `fs`, `name`, `source`, `sb_flags`/`sb_mask`,
  validated `options`, pinned `fuse_fd`, overlay `LayerPaths` (`LayerPath` pins its mount), and an
  8-entry error `log`.
- `Propagation` holds `group`, `master` (0 = absent), and `unbindable` (shared can also be slave).
  `Target` carries `ns`, `point`, optional `at`, `group`, and nearest-first `masters`.
- Temporary `Index` records attached positions, child links (excluding self), point spots, and
  peer/slave maps excluding live anonymous namespaces. `GroupAlloc` reserves groups/masters across
  both lists and hands out the lowest free positive ID.

## Public entry points

| Interface | Entries |
| --- | --- |
| Dispatch | `umount2` (39), `mount` (40), `pivot_root` (41), `open_tree` (428), `sys_move_mount` (429), `fsopen` (430), `fsconfig` (431), `fsmount` (432), `fspick` (433), `mount_setattr` (442), `statmount` (457), `listmount` (458). |
| Namespace / graph | `Vfs::{open,open_with_gpu,init_ns,find_ns,find_unique_ns,adjacent_ns,pinned_ns,ns_root,ns_root_mount,copy_ns,anon_ns,mounts,mount,mount_ns,unique_mount_id,find_unique_mount,mount_reachable,has_instance,mount_root,any_mount_root,children,subtree,subtree_has_unbindable,count_in}`. |
| Mutation | `add_mount` / `add_mount_unattached`, `clone_mount` / `clone_ns_mount`, `add_copies`, `attach_tree`, `move_mount`, `attached`, `propagation_targets`, `propagate`, `propagated_busy`, `umount_tree`, `set_propagation`, `set_mount_prop`, `update_mount`, `set_mount_attrs`. |
| Consumers | `mount_flags`, `accessed`, `readonly`, `sb_readonly` / `sb_readonly_node`, `sb_flags`, `set_sb_flags`, `mount_dev`, `dev_of`, `fs_of`, `mounts_from`, `root_path`, `type_of`, `sb_options`, `mount_events_of`, `mount_nodes`, `is_store_point`, `is_point_in`, `roots_removed`, `detach_store_point`. |
| Lifetime | `vfs::released`, `released_detached`, `has_dead_ns`, `has_mount_or_tmpfs_sweep`, `defer_collect`, `collect`, `syscall::mount::{collect_released,collect_unused}`. |

## Data flow / lifecycle

### Boot and mount identity

`open` calls `open_with_gpu(dir, false)`. `Store::open` empties `dev/shm` and `run` (plus old
detached dirs) on exclusive boot, skipping cleanup when joining an active store.
`boot_mount_points` probes `/proc`, `/dev`, `/sys`, `/run`, device-node presence, and missing
`/etc/resolv.conf` in one snapshot; missing devices trigger `dev::ensure_dev_nodes` and re-probe,
and missing `/etc/resolv.conf` writes `nameserver 127.0.0.53`. All boot mounts are private,
unlocked, initial-userns owned, lack `sb_flags`, and use `RELATIME`:

| Point | ID | Instance and extra flags |
| --- | ---: | --- |
| `/` | 1 | Parentless store, `ROOT_DEV` (`0x801`), source `appine`. |
| `/proc` | 2 | Procfs (`0x17`), nosuid/nodev/noexec. |
| `/dev` | 7 | Tmpfs, mode 0755, nosuid, source `tmpfs`. |
| `/dev/pts` | 3 | Devpts (`0x18`), nosuid/noexec, source `devpts`. |
| `/dev/shm` | 8 | Tmpfs, mode 01777, nosuid/nodev, source `shm`. |
| `/dev/mqueue` | 9 | Initial IPC mqueue (`0x13`), nosuid/nodev/noexec. |
| `/sys` | 4 | Sysfs (`0x16`), nosuid/nodev/noexec. |
| `/sys/fs/cgroup` | 6 | Writable cgroup2 (`0x1a`) on `CGROUP_POINT` if sysfs mounted, nosuid/nodev/noexec, source `cgroup`. |
| `/run` | 10 | Tmpfs, mode 0755, 20% RAM pages, 819200 inodes, nosuid/nodev. |

Missing point dirs are skipped. `/dev` falls back to store if tmpfs setup fails; GPU mode requires
populated `/dev` tmpfs and `dev::populate_gpu` (else `ENODEV`). `/tmp` stays in store. `ANON_MOUNT`
is ID 5; dynamic IDs start at 11. `Mounts::alloc_dev` allocates from `0x30`, skipping `< 0x30` and
`ROOT_DEV` (including wraparound).

### Legacy mount dispatch and instance creation

`mount(2)` reads optional `fstype`/`source`, probes non-null `data` (1-byte `EFAULT`, then C string
≤4096 B, empty on failure), and walks `target`. Saves `resolved`, lifts via `vfs.mounted`, drops
`at` if lifted. Strips `MS_MGC_VAL`, rejects `MS_NOUSER` (`EINVAL`), checks `may_mount`
(`CAP_SYS_ADMIN` over caller's mount-ns owner, else `EPERM`). Default atime is `RELATIME` unless
`NOATIME`; `MS_STRICTATIME` clears both. Order: remount (on `resolved`), bind, propagation change,
move, new mount (`FsContextFile::new` + `create_mount` on lifted target).

`create_mount` checks null/unknown type (`EINVAL`/`ENODEV`), `CAP_SYS_ADMIN` over caller's IPC/PID/
net/cgroup ns owner for mqueue/proc/sysfs/cgroup2 (`EPERM`), and `visible_locks` for `Point` mounts.
Attached points check `may_mount_on` (rejecting pseudo `OpenFd`/`OpenExe`/`Fd`/`FdInfo` with
`ENOENT`), `check_mnt` (`EINVAL`), same-instance root conflict (`EBUSY`), directory type
(`ENOTDIR`), and `plan_attach`. Singleton reuse with `exclusive` (`CMD_CREATE_EXCL`) gives `EBUSY`.
Devpts/overlay/FUSE/tmpfs options run after quota planning, then instance creation and propagation.

| Type | Device and view | Owning userns (`Mount::owner`) |
| --- | --- | --- |
| proc | Fresh. `proc_pid_ns` maps non-initial PID ns by dev, default initial. | PID ns owner |
| devpts | Fresh `PtsRoot(dev)`. `PtsOptions` map UID/GID in caller's ns. | Mounter |
| tmpfs | Fresh detached store dir with parsed mode, owner, limits, `noswap`. | Mounter |
| overlay | Fresh. Overlay supplies root, layers, options, and tmpfs layer pins. | Mounter |
| fuse / fuse.subtype | Fresh or reused device/connection. | Mounter if fresh, else conn owner |
| sysfs | Boot (`0x16`) in initial netns; one device per non-initial netns. | Initial |
| cgroup2 | Boot (`0x1a`). Root is caller cgroup ns root ID, empty name, gen 0. | Initial |
| mqueue | `0x13` for initial IPC, else lazy per IPC ns (`mq_dev`). Pins IPC ns. | IPC ns owner |

Store (`ext4`) and nsfs (`0x4`) cannot mount by name. Same-instance root conflicts compare mqueue
IPC ID, sysfs netns ID, or cgroup2 kind alone. Fresh instances (and first non-initial sysfs/mqueue)
call `new_superblock` (`sb_flags` + `owner`); singleton reuse calls `set_owner` keeping existing
superblock flags.

`fuse_mount` parses options before fd lookup (`EINVAL` for empty `fuse.`, dual subtype, or bad fd).
Attached `FuseDev` reuses its connection (`ENOTCONN` if collected, `EBUSY` if `exclusive`). Fresh
FUSE needs `rootmode`/`user_id`/`group_id` and `FuseDev` opened in caller's userns (`EINVAL`),
then allocates mount, sets sb flags/owner, attaches device, queues `FUSE_INIT`, and calls
`fast_changed`.

### Visibility, locks and bind trees

`visible_locks` (`mount_too_revealing`, proc/sysfs on legacy mount and `fsmount`) bypasses when
initial userns owns caller's mount ns; else requires a same-kind full-root witness in caller's ns
(`EPERM` if none) with no direct `lock::MOUNT` child except at empty sysfs `CGROUP_POINT`. Locked
`READONLY` or `sb_readonly` requires `RDONLY` and yields `lock::READONLY`; locked `ATIME` requires
matching `NOATIME|NODIRATIME|RELATIME`. Only `READONLY`/`ATIME` transfer; dev/PID/netns equality is
unchecked.

`bind` requires nonempty source, follows final symlinks, checks `may_mount_on` and dir-kind match
(`ENOTDIR`), rejects unbindable source or wrong namespace (`EINVAL`), and when non-recursive checks
`has_locked_children` (direct `lock::MOUNT` child with `point == src` or `at` dir / `point` under
`src`). For `MS_REC`, `plan_copies` indexes an attached snapshot depth-first, pruning unbindable
subtrees (`EPERM` if any pruned mount has `lock::MOUNT`). After `plan_attach`,
`add_mount_unattached` adds bind root (keeping `fs`/`dev`/`flags`/`source`, file `root_at`,
`locks & !lock::MOUNT`, `of_bind()`, empty `owner`/`pin`/`ns_pin`), `add_copies` adds descendants
(retagging points/dentries, keeping child locks/owner/pins/`root_at`/`root_gone`, clearing
`expiring`), then `attached` and `propagate`.

`bind_ns` accepts `NsFile` even on foreign source mounts (`ENOENT` if ns gone), requires
`cx.mnt_ns() < pinned.id` (`EINVAL`), checks destination `check_mnt`, `may_mount_on`, non-dir
(`ENOTDIR`), plans quota, adds zero-flag nsfs mount with `pin` and `ns_pin`, and propagates.

### Remount and read-only transitions

`remount` requires an exact attached root in caller's ns (`EINVAL`). Omitted atime keeps old bits;
`keeps_locked` rejects clearing locked `RDONLY`/`NODEV`/`NOSUID`/`NOEXEC` or changing locked atime
(`EPERM`). Full remount calls `reconfigure_super`: parses tmpfs options first; checks
`CAP_SYS_ADMIN` over `m.owner` (default initial, `EPERM`); rejects mask outside `ms::REMOUNT_SB`
(`EINVAL`); checks `sb_busy` on rw→ro (`EBUSY`); rejects rw on lower-only overlay (`EROFS`, after
busy check); for tmpfs evicts unlinked files and runs `remount_tmpfs` (enabling `noswap` when off,
nonzero cap on unlimited, or cap < usage → `EINVAL`; 0 = unlimited; `inode32`/`64` changeable;
mode/uid/gid stay); updates `sb_flags`. Bind remount checks `writers` when setting per-mount
`RDONLY`. Both update mount flags and call `fast_changed`.

| Read-only transition | Reason for `EBUSY` |
| --- | --- |
| Bind remount turns per-mount `RDONLY` on | `writers` contains mount ID. |
| Full remount / `CMD_RECONFIGURE`, effective sb rw → ro | `sb_busy` finds writer or deleted holder on `dev` (attached or detached). |
| `mount_setattr` sets `RDONLY` | After lock checks, `writers` contains any target turning ro. |

`writers` scans writable descriptions in `Rc::as_ptr`-deduplicated task fd tables (iterating
`fds.files()`) and loop backings: non-memfd (`!seals`)
`Regular`, `Proc`, and `Fuse` handles (excluding `O_PATH`, specials, and mappings alone). `sb_busy`
checks `writers` on `dev`, then deleted holders across open files, Unix in-flight files, loop
backings, task roots/cwds, distinct mms, and task-group store/overlay executables (non-memfd store
`nlink == 0`, unlinked overlay, or cached FUSE `unlinked == true`; unborrowable open files skipped).
`Mm::mapped_file_inos` returns `FileRef`s for FUSE `Fill` mappings and `(mnt, ino)` pairs otherwise
(store, tmpfs, overlay backing inodes, `FuseSnapshot` tagged keys).

### Propagation changes, planning and attachment

Legacy `change_type` uses `any_mount_root` on lifted `target` (including detached roots, no
`check_mnt`), accepting one of `MS_SHARED`/`SLAVE`/`PRIVATE`/`UNBINDABLE` plus optional
`MS_REC`/`MS_SILENT`; recursion traverses connected children across both lists.

- `Shared` keeps existing `group`/`master`, assigns lowest free positive group via `GroupAlloc` to
  ungrouped mounts, clears `unbindable` (`add_mount_inner` for new mounts, `attached` tree-wide for
  bind/move).
- `Slave` makes a departing shared member slave of its old group if peers remain; ungrouped mounts
  stay unchanged (including `unbindable`). `Private` resets; `Unbindable` clears group/master and
  sets `unbindable`. `leave_groups` batches edits, finds emptied groups across both lists, and
  memoizes master chains to redirect slaves transitively to nearest surviving master or 0.
- `of_bind` preserves group/master, clears `unbindable`. `of_slave_copy` sets `master = group` and
  clears `group` for shared sources (keeping `master` for ungrouped), clearing `unbindable`.

`propagation_targets` builds `Index` excluding live anonymous namespaces, walks peers then slave
groups depth-first with nearest-first `masters`. Visibility requires translated `point == root` or
normalized `root` in `fs_ancestors` of `point` (`at` dir for store files); root targets drop `at`.
`Index::at_place` prefers exact `at` match, else first occupant.

`plan_attach` charges per ns: 1 (new), `1 + plan.len()` (bind), `count_in` (anon move), 0 locally
(ordinary move), full tree per recipient. `any_ns_over` counts attached mounts only for positive
growth; exceeding `Kernel::mount_max` returns `ENOSPC` before mutation (equality and 0 pass). Anon
clones and `copy_ns` skip this check.

`propagate` snapshots the attached subtree breadth-first and indexes occupants. Peers get `of_bind`;
slaves get masters from the nearest upstream group receiving copies (parent's group holds originals),
with shared slave peers sharing one new group per tree position. Existing occupants are tucked onto
copy roots (`set_point`). Different caller/recipient ns owners apply `locked_tree`; propagated roots
clear `lock::MOUNT`, descendants keep it.

### Modern mount API and fd lifetime

`walk_at` honors per-call empty-path (`ENOENT` if disallowed) and final-symlink flags. Empty +
`AT_FDCWD` returns cwd; fd returns its node (`EBADF` if none) and `current_dentry` when non-dir and
not unlinked. Nonempty calls `Vfs::walk` (named lookups and `..` lift; `.`, `/`, empty-path fds,
magic-link targets stay unlifted).

- `open_tree` accepts `AT_EMPTY_PATH`, `AT_NO_AUTOMOUNT`, `AT_SYMLINK_NOFOLLOW`, `AT_RECURSIVE`,
  `OPEN_TREE_CLONE`, `OPEN_TREE_CLOEXEC` (`AT_RECURSIVE` without clone → `EINVAL`; `may_mount` for
  clone before walk). Non-clone returns `O_PATH` fd with path (synthetic nsfs name for unattached
  `NsFile`). Clone returns `O_PATH` on a parentless attached mount in an anon ns held by
  `OpenFile::tree`.
- Unattached `NsFile` clones use `clone_ns_mount` (`pin` + `ns_pin`). Exact attached nsfs roots use
  `clone_mount` skipping `check_mnt` and clearing `root_at`. Regular clones reject unbindable,
  require `check_mnt`, check `has_locked_children` if non-recursive, and use `plan_copies`/
  `add_copies` if recursive. `clone_mount` keeps `owner`/`pin`/`ns_pin`/flag locks, clears
  `lock::MOUNT`/`expiring`.
- `alloc_anon_ns` charges `Counted::Mnt` to mount-ns owner + caller euid (`ENOSPC`). `open_tree`
  pins FUSE paths and nsfs inodes before `Cx::install_fd` (soft `RLIMIT_NOFILE`, capped by
  `nr_open`, else `EMFILE`).
- `sys_move_mount` checks `may_mount`, flags (`SET_GROUP | BENEATH` → `EINVAL`), walks source then
  target. `SET_GROUP` uses reached nodes; other moves and `MS_MOVE` use `move_tree`. `move_tree`
  lifts target (dropping `at` if lifted), requires attached source root, checks `check_mnt` (except
  parentless live anon root), rejects `lock::MOUNT` or dir mismatch (`EINVAL`). `BENEATH` requires
  attached lifted target root ≠ caller root, unlocked, attached in-ns parent, unovermounted source,
  source not under target, no propagation onto either root; attaches at covered mount's point.
  Checks `may_mount_on`, forbids moving attached mount from shared parent or unbindable-containing
  tree onto shared target, returns `ELOOP` when moving attached tree inside itself.
- `move_tree` enforces `mnt_ns_loop` (`caller_ns >= min_pinned` before `plan_attach`, any
  `target.ns >= min_pinned` after). `attach_tree` retags anon mounts into caller ns and sets root
  point; `release_anon_ns` clears matching `OpenFile::tree` on borrowable open/Unix-in-flight files.
  Ordinary move updates point in place. Both run `attached` and `propagate`; `BENEATH` then moves
  the covered mount onto the moved root.
- `MOVE_MOUNT_SET_GROUP` needs attached roots in live non-anon namespaces, `CAP_SYS_ADMIN` in both
  owners (`EPERM`), same `fs`/`dev`, target root at/under source root, source `group|master != 0`,
  target neither (`unbindable` allowed); applies `of_bind` (equal owners) or `of_slave_copy`, then
  `fast_changed`.
- `fsopen` checks `CLOEXEC` and `may_mount`, reads name (≤255 B), rejects `fuse.` (`EINVAL`) and
  unknown (`ENODEV`), installs `O_RDWR` fd. `fspick` checks `CLOEXEC | SYMLINK_NOFOLLOW |
  NO_AUTOMOUNT | EMPTY_PATH` and `may_mount`, requires attached in-ns root (`EINVAL`), pins
  `Box<Mount>` in `Phase::Reconfigure` with `sb_flags`. Context fds: `read_log` (`ENODATA`/
  `EMSGSIZE`), lseek `ESPIPE`, write `EINVAL`.

| `syscall/mount/context.rs` | Checks and effects |
| --- | --- |
| `fsconfig` | `fd < 0` → `EINVAL`; unknown cmd → `EOPNOTSUPP`; bad args → `EINVAL` (before fd lookup). Strings ≤255 B (`ENAMETOOLONG` → `EINVAL`); `SET_BINARY` aux `1..=1 MiB`; empty `SET_PATH` → `ENOENT`. |
| `SET_FLAG`..`SET_FD` | Copies value / gets fd before phase check (`Create \| Reconfigure`, else `EBUSY`). Common sb flags (`ro`/`rw`/`sync`/`async`/`dirsync`/`mand`/`nomand`/`lazytime`/`nolazytime`) match by key regardless of value type (`sb_flags`/`sb_mask`). Single `source`; overlay `LayerPaths` (`lowerdir=` vs `lowerdir+`/`datadir+`, pinning `LayerPath`); per-fs validation (incl. proc `hidepid`/`subset=pid`/`gid`, cgroup2 flags); FUSE `fd` pinning. `EINVAL` logs up to 8 entries. |
| `CMD_CREATE` / `CMD_CREATE_EXCL` | Checks `may_mount`, allocates anon ns, calls `create_mount(Anonymous, RELATIME)`. Exclusive singleton/attached-FUSE reuse → `EBUSY`. `FUSE_RETRY` keeps `Create`; other error → `Failed`; success → `AwaitingMount`, clearing `layers`/`fuse_fd`. |
| `fsmount` | Checks `may_mount`, `CLOEXEC`, `MOUNT_ATTR_*` (no `IDMAP`), valid atime; `Create \| Failed` → `EINVAL`; runs `visible_locks` before `AwaitingMount` check (`EBUSY` if `Reconfigure`). Installs `O_PATH` fd (`pin_fuse_path` + `tree`), applies flags/locks, cleans params, enters `Reconfigure`. |
| `CMD_RECONFIGURE` | Runs `reconfigure_super` with `sb_flags`/`sb_mask` (`dirsync` → `EINVAL`). Failure keeps params; success refreshes `sb_flags`, clears params, calls `fast_changed`. |

Linux 6.12 queries (`syscall/mount/query.rs`) read `mnt_id_req` (`VER0 = 24`, `VER1 = 32`):
`size < 24` or nonzero `spare` → `EINVAL`; `size > 4096` or nonzero bytes past 32 → `E2BIG`;
`id <= (1 << 31)` → `EINVAL`. Output buffers must fit below `TASK_SIZE_MAX (1 << 48)` (`EFAULT`).
Scope `ns == 0` or caller's `unique_ns_id` uses caller's root; foreign `unique_ns_id` needs live
non-anon ns and `CAP_SYS_ADMIN` over its owner (else `ENOENT`), using `ns_root_mount`. Explicit
mounts outside query root need `CAP_SYS_ADMIN` over target ns owner (`EPERM`).

- `statmount`: nonzero flags → `EINVAL`; masks `param` to `0x01..=0x80`; `size == 512` with string
  bits → early `EOVERFLOW`. `SB_BASIC` masks `sb_flags` to `RDONLY|SYNCHRONOUS|DIRSYNC|LAZYTIME`.
  `PROPAGATE_FROM` climbs masters to nearest visible peer in `ns`. `MNT_POINT` is empty if
  unreachable. Oversized string replies → `EOVERFLOW`; fixed-only replies truncate to
  `min(size, 512)` with written length in `SIZE`.
- `listmount`: unknown flags (`!LISTMOUNT_REVERSE`) → `EINVAL`; `count > 1_000_000` → `EOVERFLOW`;
  `0 < cursor <= (1 << 31)` → `EINVAL`. `LSMT_ROOT` (`u64::MAX`) starts at query root (including
  its mount if a mount root); explicit origins list direct attached children under `origin` and
  their attached subtrees in `ns`, sorted by `unique_id` (reversed if `LISTMOUNT_REVERSE`) and
  filtered by exclusive cursor.

### Attribute preparation and pivot

`mount_setattr` checks flags, `size` (`> 4096` `E2BIG`, `< 32` `EINVAL`), `may_mount`, nonzero
tail (`E2BIG`), returning 0 early if `set | clr | propagation == 0`. Validates propagation, 32-bit
attrs, atime (`clr` needs full `0x70` mask; `NODIRATIME` independent; set beats clear), and `IDMAP`
(clear or fd > `i32::MAX` `EINVAL`, missing fd `EBADF`, non-userns Proc `EINVAL`, initial userns
`EPERM`, other userns `EINVAL`). Walks target, requires attached in-ns root (parentless anon root
exempt), runs `set_mount_attrs` (checks all locks then `writers`, applies flags/propagation, calls
`mounts_changed_ns` only if flags changed), then `fast_changed`.

`pivot_root` checks `may_mount`, resolves `new_root` then `put_old` as dirs (`ENOTDIR`), lifts only
`put_old`, checks `check_mnt` for all three, rejects shared `put_old`, shared parent of `new_root`
or root, or `lock::MOUNT` on `new_root` (`EINVAL`), rejects unlinked store dirs (`ENOENT`) and
paths in current root mount (`EBUSY`), requires exact mount roots with `put_old` under `new_root`
under root (`EINVAL`). Three `move_mount` calls swap mounts, transferring `lock::MOUNT`. Every
task's root and cwd independently switch on exact node equality with old root, then `fast_changed`.

### Unmount, expiry and holder accounting

`umount2` checks flags (`EINVAL`), reads path, runs `resolve_mountpoint` (no expiry clear; follows
symlink unless `UMOUNT_NOFOLLOW`), then checks `may_mount` and initial-userns `CAP_SYS_ADMIN` for
`MNT_FORCE` (`EPERM`). Lifts node, requires attached in-ns root without `lock::MOUNT` (`EINVAL`).
“Own root” is `id == cx.root().mnt()`.

- `MNT_EXPIRE`: with `FORCE`/`DETACH`/own root → `EINVAL`; busy → `EBUSY`. First call sets
  `expiring` (`Vfs::expiring += 1`) and returns `EAGAIN`; `touch_mount` clears on access; second
  marked call proceeds.
- Valid `MNT_FORCE` on FUSE aborts before own-root/busy checks. Own root without `DETACH` checks
  `check_super_admin` if ro, else remounts superblock `RDONLY` + `fast_changed`. Otherwise,
  `point.is_none()` gives `EINVAL` (`DETACH`) or `EBUSY`. Without `DETACH`, `busy` (children or
  `in_use`) or `propagated_busy` gives `EBUSY`. Runs `umount_tree`, `collect_now`, `fast_changed`.
- `try_in_use` scans task roots/cwds, distinct-mm `mapped_mounts`, fd-table/Unix-in-flight/loop
  files via `note_file_mount`, and live-group `ExeFile::mnt` (store/overlay/FUSE). `note_file_mount`
  counts `file.node()`, filesystem `MessageQueue`, `FsContext` layer pins (plus `Reconfigure` mount
  when `collecting`), and pinned `Pty`.
- `propagated_busy` checks counterparts with 0 children or 1 root-covering child (`in_use` blocks
  even if locked). `umount_tree` gathers counterparts per `(parent_group, normalized_place)`, marks
  bottom-up as non-covering children leave, removes unlocked marked candidates + non-covering
  descendants, reparents surviving children to highest consecutive removed ancestor, and detaches.
- `detach` moves mounts to `detached`, increments `DETACHED_MOUNTS`, runs `make_private`, and keeps
  `point`/`at` only for `lock::MOUNT` mounts whose distinct parent leaves in the same batch.
  Namespace teardown and mount-point deletion detach locally without propagation.

### Copying and entering namespaces

`clone` rejects `CLONE_NEWNS | CLONE_FS`; `unshare(CLONE_NEWNS)` implies `CLONE_FS`. Both check
counts and call `new_mnt_ns` (`MntNs::standalone` without VFS). `copy_ns` snapshots attached mounts,
skips mount-ns-pinning mounts and descendants, preallocates IDs, retags roots/points/dentries;
callers remap root/cwd. Devices, owners, pins, and `root_gone` survive; `expiring` clears. Same
owner keeps propagation/locks; different owner applies `of_slave_copy` and `locked_tree` including
root. `namespaces` stores weak refs; `find_ns` checks `init_ns` or upgrades; `pinned_ns` checks both
lists; `adjacent_ns` finds nearest live non-anon ns by `unique_ns_id` for `NS_MNT_GET_NEXT`/`PREV`.

`setns` validates all kinds before commit. Mount entry needs `CAP_SYS_ADMIN` over target owner and
`CAP_SYS_CHROOT | CAP_SYS_ADMIN` in current/target userns using original creds (`EPERM` before
shared-fs `EINVAL`). Combined pidfd switches may copy shared fs preserving umask. Root and cwd
become `vfs.ns_root(ns.id)`.

### Removed mount points and deferred collection

Name removal checks local mount points (`is_store_point`/`is_point_in` → `EBUSY`; store matches
inode + `at`). `roots_removed` marks matching `root_at` gone across both lists, recording `root_at`
on last unlink for roots without one. Overlay remove/overwrite calls `detach_overlay_point` by
`OvlId`, marking roots gone. Both detach subtrees, set `VFS_COLLECT_PENDING`, and notify affected
namespaces.

- `FsContext`, `OpenFile::drop`, `LayerPath::drop`, `FsContextFile::drop` (`Reconfigure`), VMA
  `MountPin`, and `ExeFile` call `vfs::released`. When `DETACHED_MOUNTS == 0`, it returns
  immediately; else deduplicates ≤16 IDs per thread, collapses a 17th to `ANY_MOUNT`, and sets
  `tl_sweep::VFS_RELEASED`.
- At syscall end (gated by `tl_sweep::EPHEMERAL_CLOSED || tl_sweep::VFS_RELEASED || vfs.has_mount_or_tmpfs_sweep()`) and thread
  exit, `collect_released`/`collect_unused` evict unlinked tmpfs (forwarding `check_ephemeral`,
  which reclaims unreferenced ephemeral memfd inodes and clears `Kernel::seals`), then call `collect_now` if
  `released_detached() || has_dead_ns()`. `released_detached` drains `RELEASED`, clears
  `VFS_RELEASED`, and triggers on `VFS_COLLECT_PENDING`, matching detached ID, or leading
  `ANY_MOUNT` with any detached mount. Borrow conflicts in `try_in_use` call `defer_collect`.
- `collect` clears `VFS_COLLECT_PENDING` and `VFS_DEAD_MNT_NS`, prunes dead `namespaces`/
  `ns_events`, detaches dead-ns mounts, runs `keep_used` on `detached` (retaining held mounts +
  connected descendants, disconnecting orphans, decrementing `DETACHED_MOUNTS`), removes unmounted
  overlays then unmounted FUSE instances (aborting if borrowable, else waking readers), prunes
  `proc_ns`/`sys_ns`/`devpts` and dead `tmpfs_file_ranges`, removes detached tmpfs dirs outside the
  borrow (logging errors), and recurses if `has_dead_ns()` re-armed.

## Dependencies (inbound / outbound)

### Inbound

- Syscall dispatch runs `collect_released` in `post_syscall_sweeps` after FUSE release flush,
  deferred Unix GC, and FUSE node sweep (including before exec's ptrace stop). Thread exit runs
  `collect_unused`. Clone, unshare, setns, and nsfs ioctls call the namespace API.
- VFS walks, stat/statfs, and file ops consume traversal, flags, devices, `accessed`, and removal
  hooks. FUSE/overlay sweeps retain `mount_nodes` across both lists.
- Procfs reads `mounts_from` (one store snapshot), printing parent 0 for parentless roots,
  `root_path` (`//deleted`), flags, propagation tags, `type_of`, `source` (`none`), `sb_options`.
  `/proc/<pid>/mounts` combines mount + sb `RDONLY`. `pseudo::poll_event` attaches
  `mount_events_of(ns)`.
- Sysctl exposes `Kernel::mount_max` (default 100000, `1..=i32::MAX`). Procfs, sysfs, tty, and IPC
  read PID/netns views, devpts options, and `mq_dev`.

### Outbound

- VFS/store supply walks, ancestry, link counts, boot setup, and detached tmpfs roots. Tmpfs,
  devpts, overlay, and FUSE supply instance state and teardown hooks.
- Creds/namespaces supply caps, refs, and `Counted::Mnt`. Inotify supplies `pin_ns`. Task/fd/mm/
  exec/Unix/loop supply holder scans; `Cx::install_fd` enforces fd limits.

## Invariants and gotchas

- Keep `by_id` and `children` in sync (`push_attached`, `set_point`, `rebuild_index` after bulk
  edits). `update_mount` masks `ms::PER_MOUNT` and debug-asserts stable `id`/`parent()`. `list`
  order is mountinfo order; `point.is_none()` identifies a namespace root.
- Existing refs can traverse detached entries even when attached-root or `check_mnt` fails.
  `mounted` indexes direct children via `Mounts::children` (O(1) on childless mounts, scanning
  attached in reverse then detached in reverse via `partition_point` to preserve latest-attached-
  then-detached precedence), building a point map after 8 lifts. Static
  `Index` builds once per propagation/unmount pass.
- `mounts_changed_ns` rebuilds `Vfs::cached` and `Vfs::expiring`, then increments/wakes each
  distinct live non-anon namespace per call (counters start at 1; `pivot_root` calls it 3 times).
  `Shared::fast_changed` is separate. Propagation-only edits, `set_expiring`, and `roots_removed`
  emit no poll event.
- Forward `listmount` cursor filtering intentionally uses `id >= req.param.wrapping_add(1)` so cursor
  `u64::MAX` (`LSMT_ROOT`) wraps to `0` and returns from the start, matching Linux 6.12's
  `mnt_find_id_at(ns, last_mnt_id + 1)` unsigned wraparound.

## Confirmed bugs / technical debt

- `EMFILE` installing the `fsmount` fd leaves `FsContextFile` in `Phase::AwaitingMount`; Linux 6.12
  enters reconfiguration before fd allocation.
- Ordinary `bind` roots lose `owner`, `pin`, and `ns_pin`: full remount may need initial-userns
  authority on a foreign-owned instance, and mqueue binds lack the source IPC pin.
- `Vfs::collect` never prunes `Mounts::sb_flags` or `Mounts::mq_dev` after instance/ns turnover.
- `writers` misses writable files held only in Unix transfers or FUSE `Fill` mappings. `sb_busy`
  misses FUSE executables (`ExeFile::fuse`), tests mapping-only overlay holders by backing-store
  link count, and treats `FuseSnapshot` VMA tagged keys as store inodes.
- `bind_ns` checks pinned mount-ns age only against caller's ns, not propagation recipients (unlike
  `move_tree`).
- Explicit `vfs::released(ANY_MOUNT)` after ordinary IDs lands past index 0, so `released_detached`
  (`released[0] == ANY_MOUNT`) misses the wildcard rescan unless `VFS_COLLECT_PENDING` or
  `has_dead_ns()` also triggers.

## Open questions

- Should the cgroup2 kind-only same-instance check at mount roots distinguish different cgroup
  namespaces?

## To verify

- Linux 6.12 source parity remains unverified for superblock ownership and read-only holder
  accounting, namespace-file ordering, propagation copy/group order, and mount walk/lock/unmount
  error precedence.
