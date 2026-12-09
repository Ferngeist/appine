# vfs

## Overview
This module is the virtual filesystem. The inode store is the root filesystem, and `/dev` nodes are kept in it too. `Vfs::open` builds the boot mount tree:
- `/proc` (procfs)
- `/dev` (a tmpfs holding the standard device nodes), with `/dev/pts`, `/dev/shm`, and mqueue inside it
- `/sys` and `/sys/fs/cgroup`
- `/run` (a tmpfs)

The content of synthetic filesystems comes from kernel state through the `Pseudo` trait. Overlay and FUSE filesystems can be mounted later. [mod.rs:module docs] [mod.rs:Vfs::open]

The submodules are:
- `store`: SQLite plus host object files (`LocalStore`)
- `broker`: the `Store` the kernel uses, a `LocalStore` or a client of the host broker, and the broker itself (`serve`, `serve_workspace`)
- `broker_wire`: the broker's framing and descriptor passing
- `workspace_files`: the host's file channel into a running workspace (revision-checked reads and uploads)
- `overlay`: overlayfs on store layers
- `fuse`: guest daemons served through `/dev/fuse`
- `dev`: device numbers and nodes
- `import`: rootfs tar.gz import
- `browse`: host DocumentsProvider access

[mod.rs:pub mod]

## Interface
- `Vfs` covers the mount table, path resolution, and mount namespaces. It provides `Vfs::open(dir)` and `Vfs::store()`. Resolution and mount operations are crate-internal. [mod.rs:Vfs] [mod.rs:Vfs::open] [mod.rs:Vfs::store]
- `Node` is a filesystem node plus the mount it was reached through (`Store`, `Pseudo`, `Overlay`, or `Fuse`), equivalent to Linux `struct path`. [mod.rs:Node]
- `Pseudo` is the trait that the synthetic filesystems in `crate::pseudo` implement: lookup, readlink, magic-link follow, and search permissions. [mod.rs:Pseudo]
- `write_file` / `read_file` are host access to guest paths in the store. They do not follow symlinks, and `write_file` creates missing parent directories with mode 0755. [mod.rs:write_file] [mod.rs:read_file]
- `store::Store` (defined in `broker`) is the inode API the kernel uses. It routes each call to a `LocalStore` in this process or, for a workspace worker, to the host broker (`Store::remote`). `Vfs::from_store` boots a `Vfs` on either. [broker.rs:Store] [mod.rs:Vfs::from_store]
- `store::LocalStore` is the store itself:
  - `create`, `open(dir, volatile)`, `open_short` and `open_workspace`
  - lookup, stat, readdir, mkdir, create_file, link, rename, xattr, inode flags, and the time and owner setters
  - `transaction`, `snapshot`, `inode_transaction` and `commit`
  - tmpfs (ephemeral) inodes from `EPHEMERAL_INO_BASE` up, and linkable `O_TMPFILE`s that a link into tmpfs adopts
  - whole-file reflink through `try_share`, undone by `make_private` (`unshare` jobs locally)
  - `open_object` for direct host-file access, and `mapping_object`, whose shared flock pins a mapped object

  [store.rs:LocalStore]
- `broker::serve` / `serve_workspace` answer a worker's requests on a socket. The protocol carries guest inode numbers and attached object descriptors only; the module docs hold the table of how each `LocalStore` method crosses it (forwarded op, answered by the client, or refused with `EOPNOTSUPP`). [broker.rs:module docs]
- `import::import_tar_gz` imports a rootfs in one transaction and returns an `ImportReport`. [import.rs:import_tar_gz]
- `dev`:
  - `ensure_dev_nodes` and `populate` create the standard nodes.
  - `open` maps an inode to a `Device`.
  - `rdev` / `split_rdev` encode and decode device numbers.

  [dev.rs:ensure_dev_nodes] [dev.rs:populate] [dev.rs:open]
- `browse` provides store-only host operations. `stat`, `list`, `open` and `search` read; mutation helpers such as `create`, `open_write` and `written` record changes for the kernel's inotify hand-off. [browse.rs:stat] [browse.rs:list] [browse.rs:open] [browse.rs:search] [browse.rs:Change] [../lib.rs:browse_changing]
- `Cached::stat` is BKL-free resolution and stat from the metadata cache, used by `syscall::fast`. [mod.rs:Cached::stat]

## Invariants
- A brokered worker never receives a host path or a directory descriptor. The host accepts an attached descriptor only for an object it issued for the same inode (`EBADF` otherwise), removes only the inode a name still resolves to (`ESTALE`), and bounds pins and transfers per connection (`EMFILE`). [broker.rs:Server]
- Broker scopes (`TXN`, `SNAPSHOT`, `TXN_INODE`) hold the database writer lock only on the host and roll back when the closure fails, the connection drops, or the scope idles past `SCOPE_IDLE`. A mapping's flock lives on the description sent to the worker, so it ends when the worker unmaps, closes or dies; the host's own pin is a separate description. [broker.rs:Server::scope] [broker.rs:Server::issue_with]
- A writable shared mapping of a held (shared) file makes it private first. Remotely the host unshares and copies in one `MAKE_PRIVATE` request, with the worker's BKL held, and the kernel then rehomes every description. [../syscall/fs.rs:make_private_checked]
- Host paths are only ever `objects/<number>`. Guest input never builds a host path, and import resolves `..`, absolute paths, and symlinks only inside the store namespace. [store.rs:module docs] [import.rs:module docs]
- Path resolution:
  - follows at most 40 symlinks (`MAX_SYMLINKS`);
  - needs search permission on every store directory it passes;
  - never takes `..` past the process root.

  Mount flags follow the mount the path was reached through. [mod.rs:MAX_SYMLINKS] [mod.rs:module docs]
- `Cached::walk` must stay one-to-one with `Vfs::walk_in`. When `Cached::walk` returns `None`, resolution falls back to the BKL path. [mod.rs:Cached::walk]
- Commits are deferred by `COMMIT_DELAY` (5 ms). Each operation is a savepoint. While another process has the store open, every operation commits immediately. [store.rs:COMMIT_DELAY] [store.rs:module docs]
- Durability: fsync/sync data is actually on disk; replaced-file data reaches the disk before the rename; an object is deleted only after the commit that removed its last link is on disk. [store.rs:module docs]
- Unlinked-but-open files keep `nlink = 0` rows until the next store open (boot). [store.rs:module docs]
- Path walks run in the store's read snapshot under the BKL and cannot wait. FUSE walk misses return `Errno::FUSE_RETRY`, and the syscall dispatcher retries them. [fuse.rs:module docs] [fuse.rs:need]
- `browse` ignores mounts and guest permissions. It exposes only directories and regular files, never FIFOs or devices. [browse.rs:module docs]
- Overlay lower layers are read-only. Copy-up happens per store transaction, and renaming a directory that has lower layers is `EXDEV`. [overlay.rs:module docs]

## Side Effects
- `Store::open` at boot (no other user):
  - empties the volatile directories (`dev/shm` and `run` for `Vfs::open`);
  - removes lost objects;
  - creates `/dev` nodes and `/etc/resolv.conf` when they are missing (at every boot, through the broker too).

  [store.rs:LocalStore::open] [mod.rs:boot_mount_points]
- A brokered store keeps its tmpfs trees in the host's memory for the connection: they are gone when the worker's connection drops. [broker.rs:module docs]
- Disk: `meta.db` WAL writes, `objects/<ino>` files, and a shared-mapped `lock` commit counter that invalidates other processes' caches. A background thread runs WAL checkpoints. [store.rs:module docs]
- FUSE: requests are queued to guest daemons with the BKL released. Unmounting the last mount or closing the last device file aborts the connection. [fuse.rs:module docs]

## Verification
- From `vendor/appine`: `cargo test -p appine-kernel vfs::`. Unit tests are in `mod.rs`, `store.rs`, `broker.rs`, `overlay.rs`, `fuse.rs`, `browse.rs`, and `import.rs`. The `broker.rs` tests run every op through `serve` on a socketpair, including error paths, dropped connections inside a scope, and a mapping pin outliving the connection.
- Coverage caveat: the module docs and public signatures of every file, plus parts of `mod.rs` (header, `Pseudo`, `resolve`, `Vfs`, `Cached`, `write_file`, `read_file`, `Vfs::open`), were read. The bodies of `mod.rs` (4.8k lines), `store.rs` (3.9k), `fuse.rs` (2.7k), and `overlay.rs` were not fully audited.
