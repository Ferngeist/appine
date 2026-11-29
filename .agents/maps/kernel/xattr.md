# kernel/xattr Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/xattr.md` for the paired decision history (decisions from before the split are D38 and D50 in `.agents/decisions/kernel/vfs.md`).
>
> Verified: 2026-11-11 (split out of the kernel/vfs full mapping of 2026-11-10; the boundary was checked against the source at the split)
>
> Maintained: 2026-11-30 (targeted verification only since the full mapping; latest change: Linux 6.12 empty POSIX ACL removal, overlay copy-up and backing-filesystem mode and ctime changes)

## Responsibilities

`kernel/xattr` implements the extended attribute syscalls and POSIX ACL handling from
Linux 6.12's `fs/xattr.c` and `fs/posix_acl.c`.

- the setxattr, getxattr, listxattr and removexattr families (by path, by path without following
  the last link, by fd);
- name prefixes, sizes and the permission rules of each namespace (`xattr_permission`);
- `system.*` as the two POSIX ACL attributes: checked, stored with kernel IDs, shown in the reader's
  user namespace, an access ACL of only the base entries turned into a chmod;
- `security.capability`: its checks on write and conversion between v2 and v3 for each reader.

Root: `core/kernel/src/syscall/xattr.rs` and `core/kernel/src/vfs/acl.rs`.

Outside the module: storage of the values (`kernel/store`); the overlay's own attributes and
copy-up before a change (`kernel/overlay`); xattrs of FUSE files (`kernel/fuse`); capability
checks and `FileCaps` (`kernel/cred`); path resolution (`kernel/vfs`); fd lookup (`kernel/files`);
`IN_ATTRIB`
(`kernel/inotify`).

## Key types

- `Target` — `Path(address, follow)` or `Fd(fd)`, the three forms of each call.
- `AclEntry` — one POSIX ACL entry as (tag, permissions, ID).

## Public entry points

- **Syscalls** (from the dispatcher only): `setxattr`, `getxattr`, `listxattr`, `removexattr`,
  each with its `l` and `f` forms.

## Data flow / lifecycle

### Extended attributes

- Names need a `security.`, `system.`, `trusted.` or `user.` prefix (`EOPNOTSUPP`); bad name
  lengths `ERANGE`; values over 64 KiB `E2BIG`. After the read-only mount check (`EROFS`), writes
  and removals reject inodes with `FS_IMMUTABLE_FL` or `FS_APPEND_FL` (`EPERM`, matching Linux
  6.1's `xattr_permission` — including lower-only overlay inodes before copy-up), while reads and
  listings remain allowed and internal store xattr operations for copy-up/ACL inheritance are
  unaffected. Unprivileged `trusted.*` reads `ENODATA`, writes
  `EPERM` and is hidden from listings. `user.*` is for regular files and directories only
  (elsewhere reads `ENODATA`, writes `EPERM`), needs read or write permission, and on a sticky
  directory only its owner may write it (`xattr_permission`); writing `security.*` other than the
  capability needs `CAP_SYS_ADMIN`.
- Store and overlay support two `system.*` attributes, `system.posix_acl_access` and
  `system.posix_acl_default`. Writes check for a read-only mount (`EROFS`) and immutable or
  append-only inode (`EPERM`) before checking the name (`EOPNOTSUPP`) and decoding the value.
  An incomplete 1–3 byte header, incorrect entry length, unknown tag or unmapped named ID
  gives `EINVAL`. An unsupported version gives `EOPNOTSUPP`. A zero-length value (including a
  null pointer) and a version-2 header with no entries both remove the ACL. The ACL handlers
  ignore `XATTR_CREATE` and `XATTR_REPLACE`.
- Symlinks reject ACLs with `EOPNOTSUPP`. On a non-directory, setting a default ACL fails
  with `EACCES` and removing it succeeds before the ownership check or copy-up. Other changes
  require ownership or `CAP_FOWNER` (`EPERM`), then valid entry order and rwx bits (`EINVAL`).
  An absent lower-only ACL gives `ENODATA` before copy-up, except when an access ACL change
  must clear setgid, which copies up the inode. A base access ACL changes the mode and has no
  stored value. Extended ACLs retain kernel IDs. Reads translate them into the reader's user
  namespace (unmapped IDs appear as -1) and require no ownership or access permission.
- Removing an access ACL on direct store (ext4) preserves mode. Tmpfs and overlay clear setgid
  for an owner outside the inode's group without `CAP_FSETID`. A successful removal advances
  ctime when an ACL existed. A missing ACL also advances ctime on tmpfs (including a tmpfs upper),
  except for the successful default-ACL no-op on a non-directory.
- Setting an access ACL atomically projects its owner, group class (mask or owning group) and
  other permissions into the mode. Chmod and older stores use those mode bits for the matching
  entries when reading or enforcing the ACL; named entries retain their own permissions.
- `kernel/cred` checks a non-owner against the named user first, then matching group entries
  under the mask, then other if no group matched. File creation, mkdir, mknod and AF_UNIX bind
  inherit a parent default ACL in the creation transaction. Requested mode bits limit the
  inherited access ACL; directories also retain the full default. Copy-up retains the source ACL.
- `security.capability` (`cap_convert_nscap`, `cap_inode_getsecurity`): writes accept v2/v3 (the
  magic checked under a mask, so stray flag bits pass) and need `CAP_SETFCAP` over the file in the
  writer's namespace (owner and group mapped there; removal too); a v2 written with
  `CAP_SETFCAP` in the initial namespace is stored as is, anything else as a v3 whose rootid is
  the kernel ID of the writer's namespace root (or the rootid given; `EINVAL` unmapped). Reads: a
  root mapped to a nonzero ID in the reader's namespace gives a v3 with that rootid, a root owning
  the reader's namespace (or an ancestor's) a v2, any other `EOVERFLOW`. A non-empty value neither
  v2 nor v3 is `EINVAL` at write; an empty one is stored unchecked and reads as `EINVAL` (6.1
  skips the conversion for size 0).
- Synthetic nodes: `getxattr` rejects `system.*` with `EOPNOTSUPP`, checks `xattr_permission`
  (so unprivileged `trusted.*` and `user.*` on character devices such as `/dev/pts/ptmx` return
  `ENODATA`), then returns `ENODATA` on kernfs nodes (sysfs, cgroup2) and `EOPNOTSUPP` on procfs,
  devpts, nsfs and mqueue; set/remove `EOPNOTSUPP` (`EROFS` first on ro), empty list (0, matching
  Linux's `security_inode_listsecurity` fallback); pipes and sockets `EOPNOTSUPP`.
- Overlay nodes are copied up before a change and read through their topmost inode, and the
  overlay's own attributes are refused (`kernel/overlay`); FUSE files ask the daemon
  (`kernel/fuse`). Empty ACLs use the daemon's remove request, and nonempty ACLs use its set
  request with zero flags. Successful changes report `IN_ATTRIB` (`attrib`), except for the
  default-ACL removal no-op on a store or overlay non-directory.

## Dependencies (inbound / outbound)

### Inbound

- The syscall dispatcher calls the xattr handlers. The store decodes cached ACLs, credentials
  apply access ACLs, and namespace creation in the VFS, file and UNIX-socket paths inherits defaults.

### Outbound

- `kernel/store` (the values), `kernel/vfs` (resolution, mount flags), `kernel/overlay` (copy-up,
  own attributes), `kernel/fuse` (the daemon's xattr requests), `kernel/cred` (`FileCaps`,
  capability checks, ID mapping), `kernel/inotify` (`IN_ATTRIB`).

## Invariants and gotchas

- IDs inside stored ACLs and v3 capabilities are kernel IDs; every read converts them for the
  reader's namespace, so code that copies a value between files must copy the stored form.

## Confirmed bugs / technical debt

None recorded.

## Open questions

None recorded.

## To verify

- None beyond the full mapping's: the 6.1 comparisons here were checked from knowledge of the
  kernel, not against its source.
