# kernel/mount Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/mount.md` and pre-split D2, D4, D6–D8, D10, D30, D32, D35, D48, D52, D53 in `.agents/decisions/kernel/vfs.md`.
>
> Verified: 2026-11-26 (full mapping: 18 adversarial claims checked by independent verifier — 13 confirmed, 5 partial corrected below, 0 refuted; 4 recorded debt bullets verified and 5 audit refinements/bugs folded in)
>
> Maintained: 2026-12-02 (targeted checks of creation, moves, contexts, queries and unmounts)

## Responsibilities

Boot mounts, guest mount syscalls, cross-namespace mount graph, instance state, propagation, locks,
namespace copy and detached-tree collection. Procfs consumes mount data and change counters.

`core/kernel/src/` contains `syscall/mount.rs`, `syscall/mount/{context,query}.rs` and the `vfs/mod.rs`
mount table/namespace methods. `kernel/vfs` owns tmpfs options/storage, walks, file-operation flag checks
and chroot, `kernel/overlay` overlay options/layer prep/node sweep, `kernel/ns` namespace dispatch/accounting.

## Key types

- `Node` pairs a mount ID with a store inode, pseudo node, overlay ID or FUSE ID. `in_mount` retags the
  same object. A `Dentry` records its parent node and name.
- `Mount` records monotonic 64-bit `unique_id` (stable on move/detach, fresh on clone, reserved for
  `ANON_MOUNT`), legacy `id`, namespace `ns`, kind `fs`, instance device `dev`, source and a root
  tagged with its own ID. `point` identifies the node on the parent mount (`parent()` derives its ID).
  `at` distinguishes the store dentry used as a point. `root_at` records a bound source name, `root_gone`
  its deletion. A namespace root, anonymous clone root or disconnected mount can have no point.
- `flags` holds `ms::PER_MOUNT`, `locks` the in-place and access restrictions, `expiring` the unmount
  mark. `owner` records instance ownership on each mount (None means initial user namespace). `pin` holds
  a strong namespace reference for nsfs or a dynamically mounted mqueue. Separate `ns_pin` holds the
  stashed nsfs inode/dentry for inotify.
- `Mounts` owns the attached `list`, `detached`, ID/device allocators, instance tables and kernel-wide
  `collect_pending`. `by_id` indexes both vectors by ID and location. `children` indexes both by parent,
  preserving table order within each vector.
- `MntNs` has a monotonic 64-bit `unique_ns_id` (nsfs mount queries, `statmount`), increasing nsfs inode
  `id`, owner and `anon` bit. A task's `FsContext` holds it alongside
  root, cwd and umask. `Vfs` owns the boot namespace and registers later ones weakly. Namespace-file
  references and `OpenFile::tree` can outlive their creators.
- `FsContextFile` (`FileKind::FsContext`) holds create/reconfigure phase, pending anonymous namespace/
  mount root, source, superblock flags/options, overlay `LayerPath` and FUSE device pins, bounded error log.
- `Propagation` has a peer group, a master group (zero for absent) and an unbindable bit. A shared mount
  can also be a slave. `Target` carries namespace, point, optional dentry, group and master chain.
- Temporary `Index`: positions for every attached entry, child links for distinct parents, spots for
  points (parentless anonymous root: position only). Peer/slave maps exclude live anonymous namespaces.
  `GroupAlloc` reserves both lists' groups/masters and allocates the lowest free positive number.

## Public entry points

| Interface | Entries |
| --- | --- |
| Dispatch | `umount2` (39), `mount` (40), `pivot_root` (41), `open_tree` (428), `sys_move_mount` (429), `fsopen` (430), `fsconfig` (431), `fsmount` (432), `fspick` (433), `mount_setattr` (442), `statmount` (457), `listmount` (458). |
| Namespace and graph | `Vfs::open` / `open_with_gpu`, `init_ns`, `find_ns`, `find_unique_ns`, `adjacent_ns`, `pinned_ns`, `ns_root`, `copy_ns`, `anon_ns`, `mounts`, `mount`, `mount_ns`, `unique_mount_id`, `find_unique_mount`, `has_instance`, `mount_root` / `any_mount_root`, `children`, `subtree`, `count_in`. |
| Mutation | `add_mount` / `add_mount_unattached`, `clone_mount` / `clone_ns_mount`, `add_copies`, `attach_tree`, `move_mount`, `attached`, `propagation_targets`, `propagate`, `propagated_busy`, `umount_tree`, `set_propagation`, `set_mount_prop`, `update_mount`, `set_mount_attrs`. |
| Consumers | `mount_flags`, `readonly`, `sb_flags`, `mount_dev`, `dev_of`, `fs_of`, `mounts_from`, `root_path`, `type_of`, `sb_options`, `mount_events_of`, `mount_nodes`, `is_store_point`, `is_point_in`, `roots_removed`, `detach_store_point`. |
| Lifetime | `vfs::released`, `released_detached`, `has_dead_ns`, `defer_collect`, `collect`, `syscall::mount::{collect_released,collect_unused}`. |

## Data flow / lifecycle

### Boot and mount identity

`open` delegates to `open_with_gpu(dir, false)`. Exclusive store boot cleanup empties `dev/shm` and `run`
and removes old detached directories. Joining an active store skips cleanup. Each VFS builds these
private, unlocked mounts, owned by the initial user namespace, in the order shown, with no superblock flag
entries. All use relatime.

| Point | ID | Instance and additional flags |
| --- | ---: | --- |
| `/` | 1 | Parentless store, device `0x801`, source `appine`. |
| `/proc` | 2 | Procfs, nosuid/nodev/noexec. |
| `/dev` | 7 | Tmpfs, mode 0755, nosuid. |
| `/dev/pts` | 3 | Devpts, nosuid/noexec. |
| `/dev/shm` | 8 | Tmpfs, mode 01777, nosuid/nodev. |
| `/dev/mqueue` | 9 | Initial IPC mqueue, nosuid/nodev/noexec. |
| `/sys` | 4 | Sysfs, nosuid/nodev/noexec. |
| `/sys/fs/cgroup` | 6 | Writable cgroup2 on `CGROUP_POINT` if sysfs mounted, nosuid/nodev/noexec. |
| `/run` | 10 | Tmpfs, mode 0755, 20% of RAM in pages, 819200 inodes, nosuid/nodev. |

Skip mounts lacking point directories. Ordinary /dev falls back to store if tmpfs creation/population fails. GPU needs
populated /dev tmpfs and successful GPU node creation. /tmp stays in store. Node-less fdinfo uses ID 5,
new mount IDs start at 11. Devices, including boot tmpfs, start at `0x30`, skipping reserved lower values
and store `ROOT_DEV` (`0x801`).

### Legacy mount dispatch and instance creation

`mount` reads optional type/source, probes non-null data, then reads a C string (4096-byte cap, empty on
failure after first-byte probe). Save target, lift to top mount, drop dentry if lifted. Strip legacy magic prefix,
reject `MS_NOUSER` (`EINVAL`), require `may_mount` (`SYS_ADMIN` over caller's mount namespace owner or
`EPERM`). Try remount on saved node, then bind, propagation change, move, new mount on lifted target.
Default relatime unless noatime. Strictatime clears both.

New mounts check null/unknown type (`EINVAL`/`ENODEV`), `SYS_ADMIN` over caller's PID/network/cgroup/IPC
namespace owner for proc/sysfs/cgroup2/mqueue respectively, then proc/sysfs visibility. `may_mount_on`
rejects pseudo OpenFd/OpenExe/Fd/FdInfo (`ENOENT`). Check caller-namespace attachment (`check_mnt`, `EINVAL`),
same-instance conflict (`EBUSY`) and directory type (`ENOTDIR`). Plan quota before devpts/overlay/FUSE/tmpfs
options, then set up the instance in the target namespace and propagate.

| Type | Device and view | Owning user namespace |
| --- | --- | --- |
| proc | Fresh. `proc_pid_ns` selects PID namespace by device, default initial. | PID namespace owner |
| devpts | Fresh `PtsRoot(dev)`. Per-device options map UID/GID in caller's namespace. | Mounter's |
| tmpfs | Fresh detached store directory with parsed mode, owner and limits. | Mounter |
| overlay | Fresh. Overlay supplies root, layers, options and tmpfs layer pins. | Mounter |
| fuse or fuse.subtype | Fresh or reused device/connection. | Mounter if fresh, else connection owner |
| sysfs | Boot in initial netns, one device per other registered netns. | Initial |
| cgroup2 | Boot. Caller cgroup namespace root ID, empty filename, generation 0. | Initial |
| mqueue | `mq_dev` is `0x13` for initial IPC, else lazy per namespace. Pins IPC namespace. | IPC namespace owner |

Store (ext4 in listings) and nsfs (device `0x4`) cannot mount by name. At mount roots compare sysfs netns,
mqueue root IPC ID or cgroup2 kind alone for same-instance conflicts. Fresh procfs/devpts/tmpfs/overlay/FUSE
and first noninitial sysfs/mqueue mounts set owner and requested superblock ro/sync/dirsync/mand/lazytime.
Reuse records owner and keeps flags.

FUSE parses options before fd lookup (`EINVAL` for empty type suffix, subtype in both type/options or
missing/unopened fd). Attached FuseDev reuses its connection (`ENOTCONN` if unregistered). Fresh mounts need
rootmode, user_id, group_id and FuseDev opened in caller's user namespace. Create mount, attach device,
queue FUSE_INIT and propagate without waiting for a reply.

### Visibility, locks and bind trees

`visible_locks` checks mount_too_revealing on legacy new mounts and requested `fsmount` attributes.
Bypass if initial user namespace owns mount namespace. Else require same-kind full-root procfs/sysfs
witness in caller's namespace (`EPERM` otherwise). Ro lock or ro superblock requires ro request and
supplies ro lock. Locked atime requires identical noatime/nodiratime/relatime. No direct in-place-locked
child except at empty sysfs `CGROUP_POINT`. Only ro/atime locks transfer. Ignore device/PID/netns equality.

Ordinary bind follows final symlinks on nonempty source. Check `may_mount_on` and directory status
(`ENOTDIR` on mismatch). `EINVAL`: unbindable source, wrong attached namespace either side, nonrecursive
bind uncovering locked child. `has_locked_children` tests direct children with point at source or recorded
directory (else point) below source.

For `MS_REC`, `plan_copies` indexes an attached snapshot before insertion. Depth-first, record parent
indices and prune unbindable branches (`EPERM` if pruned root locked in place). After quota planning,
`add_mount_unattached` inserts bind root on attached list: shared fs/device/flags/source, bound file
dentry, inherited locks except `MOUNT`, `of_bind`, empty owner/pins. `add_copies` retags child points,
keeps child locks/owner/pins/root deletion metadata, clears expiry. `attached` applies shared-parent type
tree-wide before propagation.

`bind_ns` accepts namespace files even on foreign source mounts (lookup may give `ENOENT`). Pinned mount
namespace must be newer than caller's (`EINVAL`). Check destination namespace, mountability and non-directory
type in order. Plan, then create zero-flag nsfs mount with namespace/stashed-inode pins. Only `move_tree`
also checks recipient age.

### Remount and read-only transitions

Remount needs the exact root of an attached mount in the caller's namespace (`EINVAL`). Omitted atime
options retain old bits. `keeps_locked` rejects clearing locked ro/nodev/nosuid/noexec or changing the
locked atime triple (`EPERM`). Full tmpfs remount parses option syntax and translates UID/GID before
checking `SYS_ADMIN` over instance owner, busy holders on requested ro transition, then validating and
applying block/inode limits. Bind remount skips instance checks.

| Read-only transition | Reason for `EBUSY` |
| --- | --- |
| Bind remount sets a previously clear per-mount RDONLY bit | `writers` contains this ID. |
| Full remount, effective superblock rw to ro | `sb_busy` finds writer/deleted holder on device, even through detached mounts. |
| `mount_setattr` sets ro | After all selected lock checks, writer on any mount turning ro. |

`writers` scans writable task fd-table/loop backing descriptions by node mount: regular files except
seals-map memfds, synthetic Proc files and FUSE handles. Excludes O_PATH, special files and mappings alone.

`sb_busy` checks writers by `mount_dev`, then deleted holders on-device: fds, Unix transfers, loop
backings, roots/cwds, distinct address spaces, store/overlay executables. Count non-memfd store inode
with successful zero-link stat, unlinked overlay node or cached FUSE node marked unlinked. Skip
unborrowable open files for deletion. `Mm::mapped_file_inos` gives backing open files for private/shared
FUSE fill-backed mappings, mount/inode-label pairs otherwise (store, tmpfs, overlay backing inodes,
`FuseSnapshot` tagged keys).

Lower-only overlay adds effective superblock ro (full rw remount: `EROFS` after busy test). Only tmpfs
uses remount data: evict unused unlinked files, reconfigure before flags. Nonzero size/inode cap on
unlimited instance or below usage: `EINVAL`. Omitted limits stay, zero means unlimited, inode32/64 may
change, root mode/uid/gid stay. Full remount sets device-wide ro/sync/mand/lazytime, preserving dirsync.
Both forms update this mount's flags and advance the fast-path epoch last.

### Propagation changes, planning and attachment

Legacy change-type uses `any_mount_root` on the lifted target, including detached roots, with no
subsequent caller-membership check. It accepts exactly one of shared/slave/private/unbindable plus
optional REC/SILENT. Recursive change follows connected children on both lists.

- Shared retains groups/masters, assigns each ungrouped mount a fresh group and clears unbindable.
  `add_mount_inner` does this for fresh mounts under shared parents, `attached` tree-wide for bind/move.
- Slave makes a departing shared member a slave of the old group if any members remain. An ungrouped mount
  retains its state, including unbindable. Private clears the record. Unbindable clears group and master
  and sets its bit. `leave_groups` batches changes, finds groups emptied across both lists and memoizes
  old master chains to redirect affected slaves to surviving master or zero.
- `of_bind` preserves group/master and clears unbindable. `of_slave_copy` makes a shared source's group
  the copy's master and clears its group. For an ungrouped source the master stays. Both cases clear
  unbindable.

Before attachment, `propagation_targets` visits the shared parent's other peers, then slave groups depth
first. It records each recipient's nearest-first master chain. An unshared parent has no recipients. A
live anonymous clone reserves group numbers but cannot receive via the peer/slave maps. An already
attached source can contain recipients of its own move. New copies never re-enter the plan.

Visibility requires the translated point to equal the recipient root or the root to be in the underlying
filesystem ancestor set of the point (store dentry parent when available). The VFS computes this set once
with normalized mount IDs. Targets at their own root drop `at`, since the original directory may be
outside that mount. `Index::at_place` prefers an exact optional dentry match at the point, otherwise its
first occupant.

`plan_attach` charges per namespace: new 1, bind root + planned descendants, all attached anonymous
entries on anonymous move, 0 locally on ordinary move, full tree per recipient. `any_ns_over` counts
attached mounts only for growth. Over `fs.mount-max` gives `ENOSPC` before topology changes. Equality
passes, as can zero growth after a limit cut. Anonymous clone/namespace copy skip this check. Path access
can clear expiry before quota planning. Legacy overlay work-directory prep follows it.

`propagate` snapshots source breadth-first, indexes occupants. Peers take bind propagation, slaves take
per-node masters from nearest upstream group receiving copies (original at top). Unshared slaves lack a
group, shared slave peers reuse one new group per tree position. Append in recipient order, parent first.
Move occupant onto copy root. Copies keep instance metadata, clear expiry. If caller/recipient mount namespace owners
differ, `locked_tree` locks in-place, atime and set ro/nodev/nosuid/noexec bits.
Propagated roots clear in-place lock, descendants keep it.

### Modern mount API and fd lifetime

`walk_at` honors per-operation empty-path and final-symlink flags. Empty without permission gives
`ENOENT`. Otherwise AT_FDCWD selects cwd, or an fd supplies its node (`EBADF` if absent) and a linked
dentry for non-directories. Named lookups lift, `..` after stepping up, stopping at task root. Dot,
starting root, empty-path fd and magic-link target stay on the reached mount without lookup.

- `open_tree` accepts `AT_EMPTY_PATH`, `AT_NO_AUTOMOUNT`, `AT_SYMLINK_NOFOLLOW`, `AT_RECURSIVE`,
  `OPEN_TREE_CLONE` and `OPEN_TREE_CLOEXEC`. It rejects
  unknown flags or recursive without clone (`EINVAL`), then checks `may_mount` only for clone, before
  lookup. Plain O_PATH carries a path if available (synthetic name for internal namespace files). Clone
  returns O_PATH on a **parentless attached-list mount in an anonymous namespace** held by `OpenFile::tree`.
- Procfs, detached or derived namespace files outside attached nsfs roots get fresh nsfs clones with
  namespace/inode pins. Exact attached nsfs roots clone normally but bypass source membership, inherit
  pins and clear `root_at`. Regular clones reject unbindable sources. Other ordinary sources need
  caller-namespace attachment. Nonrecursive checks locked children, recursive uses bind copy plan.
  Root keeps instance metadata/flag locks, clears expiry/in-place lock. Children keep locks.
- `alloc_anon_ns` charges `Counted::Mnt` by mount namespace owner and caller's effective UID (`ENOSPC`).
  Both opens pin relevant FUSE paths/nsfs inodes before `Cx::install_fd`. `OPEN_TREE_CLOEXEC` sets CLOEXEC.
  Take lowest free unreserved slot below caller's soft limit even on shared tables.
  `nr_open` caps growth. No slot or blocked growth gives `EMFILE`. Failed clone install may leave a dead
  anonymous namespace for collection.
- `sys_move_mount` checks capability then flags (`MOVE_MOUNT_SET_GROUP | MOVE_MOUNT_BENEATH` gives
  `EINVAL`), walks source then target with separate symlink/empty-path flags. SET_GROUP uses reached nodes.
  Normal/beneath moves and MS_MOVE use `move_tree`. Lift target, drop dentry if lifted. Source must be an
  exact attached root. Both mounts need caller-namespace membership except parentless live anonymous sources.
  Lock in place or directory-status mismatch gives `EINVAL`. `MOVE_MOUNT_BENEATH` (`0x200`) needs an exact
  attached lifted target root, distinct from caller's root, unlocked in place, with live in-namespace parent.
  No overmounted source, source under target or propagation onto either root. Check `may_mount_on` at the
  attachment point (covered mount's point for BENEATH). No attached move from shared parent, no tree with
  an unbindable mount onto shared mount. Moving an attached tree inside itself gives `ELOOP`.
- `move_tree` checks caller ID before quota planning, recipient IDs afterward but before mutation. Each
  must be below the subtree's minimum pinned mount-namespace ID (`mnt_ns_loop`, `EINVAL`). `attach_tree`
  sets the root point, retags all attached anonymous entries into caller's namespace and keeps IDs/detached
  tags. `release_anon_ns` clears matching tree refs on mutably borrowable fd-table/Unix-transfer descriptions.
  Fds keep mount IDs. Next count check can purge the weak charge after last strong ref drops. Ordinary move
  changes point in place. Both apply shared-parent handling and propagate. Beneath tucks peer occupants
  over copies, then reparents the primary covered mount onto the moved root.
- `MOVE_MOUNT_SET_GROUP` requires exact attached roots in live non-anonymous namespaces and `SYS_ADMIN` in
  both owners. Then test same fs/device, retagged target root at/below source root, group or master on
  source, neither on target (unbindable qualifies). Clear unbindable via `of_bind` for equal owners, else
  `of_slave_copy`. Points stay fixed.
- `fsopen`/`fspick` require `may_mount`. Context fd (`O_RDWR`, `0o600`): empty read `ENODATA`, lseek
  `ESPIPE`, write `EINVAL`. `fspick` pins an attached mount root in the caller's namespace for reconfiguration.

| `syscall/mount/context.rs` | Checks and effects |
| --- | --- |
| `fsconfig` | Negative fd `EINVAL`. Before fd lookup, unknown command gives `EOPNOTSUPP`, malformed arguments `EINVAL`. |
| `SET_FLAG`, `SET_STRING`, `SET_BINARY`, `SET_PATH`, `SET_PATH_EMPTY`, `SET_FD` | Parameter copy or fd acquisition can fail before phase check. Common superblock flags match by key (`sync="false"` sets sync). Path-valued flags skip lookup. `source` takes one string. Overlay/FUSE pin layers/device fds. |
| `CMD_CREATE` / `CMD_CREATE_EXCL` | Shared `create_mount` builds anonymous tree. Exclusive singleton/attached-FUSE reuse gives `EBUSY`. Until `fsmount`, the parameter/command phase check gives `EBUSY`. Close releases anonymous namespace for collection. |
| `fsmount` | Check `may_mount`, `MOUNT_ATTR_*` except `MOUNT_ATTR_IDMAP`, then context root (`EINVAL` if absent). Visibility `EPERM` keeps tree for retry. Apply requested flags/inherited locks, transfer namespace to `O_PATH` fd, pin mount in context for reconfiguration. |
| `CMD_RECONFIGURE` | `reconfigure_super` applies selected bits to live instance. `dirsync` parses but gives `EINVAL` here. Failure retains parameters for retry. |

Successful `fsmount`/`CMD_RECONFIGURE` clears operation parameters and refreshes context superblock flags.

Linux 6.12 queries (`syscall/mount/query.rs`) read `struct mnt_id_req` (`VER0 = 24`, `VER1 = 32`).
Size >4096 or nonzero extension tail gives `E2BIG`. Size <24 or nonzero `spare` gives `EINVAL`.
Mount IDs and nonzero list cursors exceed `1 << 31`. Missing mount or absent/inaccessible foreign namespace
gives `ENOENT`. Query root is caller's root locally, root mount in a foreign namespace. An explicit mount
outside needs `CAP_SYS_ADMIN` in the target mount namespace's owner (`EPERM`).

- `statmount` silently masks to `STATMOUNT_*` bits `0x01..0x80`. Fixed-only replies truncate to
  `min(bufsize, 512)`. Requested strings that cannot fit give `EOVERFLOW`. Mountpoint is empty outside query root.
- `listmount` lists reachable mounts in unique-ID order (`LISTMOUNT_REVERSE` reverses it). `LSMT_ROOT`
  starts at query root, including its mount only at a mount root. Explicit origins list only descendants.

### Attribute preparation and pivot

`mount_setattr` checks flags, then size (over 4096 gives `E2BIG`, under 32 gives `EINVAL`), then
capability. Nonzero extension bytes give `E2BIG`. Zero set, clear and propagation succeeds before fd/path
lookup. Propagation must be zero or one known type. Unknown attributes give `EINVAL`. To change atime,
clear its whole mask and select relatime, noatime or strictatime. Nodiratime is independent. For ordinary
bits set wins over clear.

Before walking, clearing IDMAP or supplying an out-of-range fd gives `EINVAL`, missing in-range fd
`EBADF`. Only Proc holding a user namespace passes kind check (initial `EPERM`, others `EINVAL`).
Require exact attached root in caller's namespace except parentless anonymous roots bypass membership.
Recursion includes attached descendants. `set_mount_attrs` checks all locks, then writers, before
updating flags/optional propagation. Actual flag changes notify once per batch.

`pivot_root` requires `may_mount`, then resolves new_root as a directory before put_old (file new_root
gives `ENOTDIR` regardless of put_old). Only put_old gets an extra lift. All three mounts must belong to
the caller's namespace. Shared put_old mount, shared parent of either root, or locked new_root gives
`EINVAL`. Next, an unlinked store directory at new_root or put_old gives `ENOENT`. Either path in the
current root mount gives `EBUSY`. Both roots must be exact mount roots with put_old at or below new_root
and new_root at or below the current root.

Three point changes detach new_root from its point, place the old root on put_old, then place new_root at
the old root's former point/dentry. The old root's in-place lock transfers if set. For each task, root and
cwd independently switch only on full-node equality with the former root, including mount ID.

### Unmount, expiry and holder accounting

`umount2` rejects unknown flags (`EINVAL`) before reading the path. `resolve_mountpoint` walks without
clearing expiry, following the last symlink unless UMOUNT_NOFOLLOW. Walk errors precede `may_mount` and
the extra initial-user-namespace `SYS_ADMIN` for force (`EPERM`). Then lift the reached node and require
an exact, attached, in-namespace root without an in-place lock (`EINVAL`). “Own root” means the mount
containing the caller's root directory.

- EXPIRE with force, detach or own root gives `EINVAL`. A direct child or holder gives `EBUSY`. The first
  eligible request sets the mark and returns `EAGAIN`. A still-marked eligible request continues. Ordinary
  access through `touch_mount` clears a mark. Propagated busy checks come after first-pass marking.
- Valid `MNT_FORCE` aborts FUSE before root/busy checks. Unmounting caller's root without detach needs
  `SYS_ADMIN` over instance owner and remounts superblock ro, checking writers/deleted holders on transition.
  Repeat succeeds with same capability. For other unmounts, parentless roots give `EINVAL` with detach,
  else `EBUSY`. Without detach, direct children, holders or eligible busy propagation counterparts give
  `EBUSY`. Removal calls `umount_tree`, collects with fresh holders and advances fast-path epoch.
- `try_in_use` scans task roots/cwds, VMA mount pins in distinct address spaces, fd-table, Unix-transfer
  and loop backing descriptions, and executable mount IDs in groups with live threads. `note_file_mount`
  counts node mounts, filesystem-opened mqueues, `FsContext` overlay layer pins and pinned PTY endpoints,
  plus `fspick`/`fsmount` reconfiguration pins during collection. Standalone mq_open fds and sockets have
  no such holder. `ExeFile::mnt` includes store, overlay and FUSE. Unmount expects a complete scan.
- `propagated_busy` tests a counterpart in the parent's propagation tree when it has zero children or one
  covering its root. Its own holder ID blocks regardless of lock. `umount_tree` selects the original
  subtree, finds counterparts per shared-parent group and normalized place, then marks candidates as
  non-covering children go. Unlocked marked candidates seed extra removals, which include their
  non-covering descendants. Surviving children inherit the place of the highest consecutive removed
  ancestor.
- `detach` moves records to the detached list and makes them private. Only a locked mount whose distinct
  parent leaves in the same batch keeps its point/dentry. Existing references can still traverse those
  coverings. Namespace teardown and mount-point name removal detach locally without unmount propagation.

### Copying and entering namespaces

Clone rejects `CLONE_NEWNS | CLONE_FS`. Unshare with NEWNS implies unsharing fs. Both check namespace
limits and call `new_mnt_ns` with the resulting credentials' user namespace. Without a VFS only the
namespace object changes. `copy_ns` snapshots attached source mounts, omits each mount pinning a mount
namespace and its descendants, then preallocates all surviving IDs. Parents can follow children in list
order after a move or pivot. Root, point and dentry parents are retagged when mapped. The caller
translates root and cwd likewise, keeping original IDs for unmapped references.

Instance devices, owners, pins and deleted-root state survive copying. Expiry clears. Same-owner copies
retain propagation and locks. A different owner applies `of_slave_copy` and `locked_tree` even to the
root. The VFS registers the new namespace weakly. `find_ns` returns the initial namespace or upgrades a
weak reference. `pinned_ns` searches both mount lists for a held namespace.
For nsfs NEXT/PREV, `adjacent_ns` picks nearest unique ID in that direction from boot and live
non-anonymous registry entries. `count_in` totals attached mounts for the returned namespace's info.

Setns validates all requested kinds before commit. Mount entry requires `SYS_ADMIN` over the target owner
and both `SYS_CHROOT` and `SYS_ADMIN` in the current or simultaneously requested user namespace, using
original credentials. `EPERM` precedes mount-only rejection of a shared fs (`EINVAL`). A combined pidfd
switch can privately copy a shared fs, preserving umask, if all kinds allow it. User-namespace entry
itself rejects a shared fs. Root and cwd both become the topmost mount on the target namespace's
parentless root.

### Removed mount points and deferred collection

Name removal checks for a local mount point (`EBUSY`). Store matching uses inode plus recorded
directory/name when available. `roots_removed` marks matching bound source names gone on both lists,
recording a former dentry for a root without one on last unlink. Overlay remove and overwriting rename
call `detach_overlay_point` by overlay ID across bind aliases and mark matching roots gone. Both store and
overlay point removal detach subtrees on the deleted node, set `collect_pending` when mounts leave and
notify affected namespaces.

- `FsContext` reports replaced/dropped root and cwd. `OpenFile::drop` reports its mount, a distinct node
  mount, a pinned PTY and a wildcard for a held tree. VMA `MountPin` and `ExeFile` report their mount on
  drop. Per host thread, `released` deduplicates IDs and collapses a seventeenth distinct release to
  `ANY_MOUNT`.
- At syscall end and thread exit, `collect_released` and `collect_unused` first attempt unlinked-tmpfs
  eviction. `released_detached` consumes this thread's vector and the kernel-wide pending bit. Pending, a
  matching detached ID, a leading wildcard with any detached mount, or a dead weak namespace triggers a
  fresh scan. Unavailable task resources, file, group, loop or Unix channel make `collect_now` call
  `defer_collect` for retry on any host thread. Unix holders include blocked sends, packet rights and
  pending receive delivery. Installed fds take over at delivery.
- `collect` clears pending, prunes dead namespace references/events and detaches mounts outside the live
  set. `keep_used` retains held detached mounts plus connected descendants, disconnecting a surviving
  child whose parent goes. Both lists determine instance liveness. Remove unmounted overlays and nodes,
  then unused FUSE instances (abort a borrowable connection, otherwise wake readers). Live overlay layers
  retain their tmpfs devices. Prune unused procfs/sysfs/devpts entries and dead tmpfs ranges, then remove
  detached tmpfs directories outside the table borrow. Removal errors are logged. Collection repeats if
  dropping records releases the last strong reference to another registered mount namespace (`has_dead_ns`).

## Dependencies (inbound / outbound)

### Inbound

- Syscall dispatch runs mount collection after Unix/FUSE sweeps, including before a successful exec's
  ptrace stop. Thread teardown collects after releasing task resources. Clone, unshare and setns consume
  the namespace API.
- VFS walking, stat/statfs and file operations use mount traversal, flags, devices and removal hooks. FUSE
  and overlay node sweeps retain `mount_nodes` roots, points and both dentry parents across both lists.
- Procfs consumes `mounts_from` for the target task's root and namespace, omitting unreachable paths.
  Mountinfo prints 0 for a parentless root, root-in-filesystem (with `//deleted`), flags, propagation
  tags, type/subtype, source (`none` if empty) and superblock options. `/proc/<pid>/mounts` combines mount
  and superblock read-only. `pseudo::poll_event` attaches the target namespace's counter at open.
- Sysctl exposes `Kernel::mount_max` (default 100000, range 1 through `i32::MAX`). Procfs, sysfs, tty and
  IPC read PID/network namespace views, devpts options and mqueue devices. Cgroup pseudo nodes delegate
  file visibility and generation to the cgroup tree.

### Outbound

- VFS/store provide walking, ancestry, link counts, boot locking and detached roots. Tmpfs, devpts,
  overlay and FUSE supply instance state. FUSE owns connection abort/eviction, overlay its node cache/layer pins.
- Credentials and namespace code supply capability checks, references and counts. Inotify supplies nsfs
  inode pins. Task/fd/memory/exec/Unix/loop code identifies holders. Caller's fd allocator limits descriptors.

## Invariants and gotchas

- Maintain both indices: `push_attached` for append, `set_point` for attachment, rebuild after vector
  repartition/bulk edits. `update_mount` masks flags and debug-asserts stable ID/parent. List order is
  mountinfo order. Missing point identifies namespace root, especially after pivot.
- Traversal from an existing reference can consult detached entries even when an attached-root or caller
  namespace check fails. `mounted` prefers the latest attached match, then detached, and builds a point
  index after eight successful lifts. Static `Index` work is per pass. Materializing full slave master
  chains and copying a subtree to every recipient add costs beyond a single linear table scan.
- `mounts_changed_ns` rebuilds cached store mount points, fast-path eligibility and the attached expiry
  count. It increments/wakes each distinct live non-anonymous namespace supplied **per invocation**.
  Counters start at one. One syscall can invoke the helper several times. The shared fast-path epoch is
  separate. Propagation-only updates, expiry marking and root-name marking alone generate no mount poll
  event.

## Confirmed bugs / technical debt

- `EMFILE` installing `fsmount` fd leaves context awaiting mount. Linux 6.12.115 enters reconfiguration
  before fd allocation.
- Ordinary bind roots lose `owner`, `pin`, `ns_pin`: full remount may need initial-user-namespace authority
  on a foreign-owned instance, mqueue binds lack the source IPC reference.
- Collection leaves the superblock-flag and mqueue device maps populated after instance or namespace turnover.
- `writers` misses writable descriptions held only in Unix transfers or a FUSE `Fill` mapping. `sb_busy`
  misses FUSE executables, tests mapping-only overlay holders by backing-store link count (may disagree
  with overlay visibility), and treats a `FuseSnapshot` VMA's tagged FUSE key as a store inode instead of
  checking FUSE deletion.
- `bind_ns` checks pinned mount-namespace age only against the caller before propagating copies carrying
  that pin, without rejecting propagation recipients as new as or newer than the pinned namespace (unlike
  `move_tree`).
- Explicit `released(ANY_MOUNT)` after ordinary IDs can miss a detached rescan: only a leading wildcard
  counts. Dead-namespace detection and pending bit independently trigger scans.

## Open questions

Should the cgroup2 kind-only same-instance check at mount roots distinguish different cgroup namespaces?

## To verify

Linux 6.1 source parity remains unverified for superblock ownership and read-only holder accounting,
namespace-file ordering, propagation copy/group order, and mount walk, lock and unmount error precedence.
Historical Linux 6.8 observations cover individual cases.
