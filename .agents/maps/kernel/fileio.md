# kernel/fileio Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/fileio.md` for the paired decision history (decisions from before the split are D3, D4 and the truncate-through-fd-link half of D2 in `.agents/decisions/kernel/files.md`, plus D11, D22, D24, D29, D33, D45, the `write_sync` half of D17, the write-path half of D41 and the file I/O halves of D36 and D37 in `.agents/decisions/kernel/vfs.md`).
>
> Verified: 2026-12-02 (full refresh; 15 adversarial claims independently verified — 11 confirmed, 4 partial, 0 refuted; all partial statements, source-audit discrepancies, and confirmed bugs applied)
>
> Maintained: 2026-12-17 (targeted verification only since the full mapping; latest change: request OOM recheck and timer wake on memory.high writes in write_proc)

## Responsibilities

In `core/kernel/src/syscall/fs.rs` this module owns `write_at`, `clone_range` and the clone/dedupe
ioctl arms, Reading and writing, `lseek`, Cache hints and syncing (including `cachestat`),
truncate and fallocate, and `check_seals`, `seals_permit`, `remove_privs` and `truncating`.
Overlay copy-up belongs to `kernel/overlay` and pipe I/O and splice to `kernel/pipe`.

## Key types

- `OpenFile` aliases share flags, `pos`, `pos_busy` and `reads`. `Regular { ino, file, cow }`
  holds the store inode and host fd. A `cow` writer has a read-only fd on a held object.
  `retired` pins replaced regular handles, `ovl_lower` the old lower handle after copy-up.
  `regular_backing` includes `O_PATH` via `path_object`.
- `IoPath` selects the backend before dropping the open-file borrow. `Host` carries a raw fd.
  `Pipe`, `Pty` (side and hangup generation), `Socket`, `EventFd`, `TimerFd`, `SignalFd`,
  `Inotify`, `AlsaControl`, `AlsaPcm`, and `AlsaTimer` carry backend objects. `Pagemap` and `Mem` upgrade the open-time `Mm` or carry
  `None`. `Kmsg` uses the open cursor, `ProcKmsg` the shared log, `Loop` the block device,
  and `Fuse` a daemon handle. `FuseDev` is a unit variant. Its handler looks up the connection
  from the open description when needed. `Local` covers store files, snapshots, other
  devices, synthetic files and unsupported kinds. Ordinary store/host transfers unlock the
  big kernel lock (BKL). Local synthetic/snapshot reads and regular append/tmpfs writes hold it.
- `IoFlags { nowait, append }` defaults both fields to false. Write entry points resolve
  per-request append against the open flags before dispatch. `PosGuard`/`TwoPosGuard` own
  position locks. `IovCursor` tracks a segment and offset for partial copy-out or exact copy-in.
  `PinnedRange` reports usable length, fault status and `PinnedIo`'s owned `Arc<HostRegion>` spans.
- `IoScratch` takes the vector from thread-local `IO_SCRATCH: Cell<Vec<u8>>`. It exposes an
  exact slice and retains up to `IO_CHUNK` (64 KiB). Reentry can allocate a second vector.
  Oversized requests are transient. Drop favors the larger eligible buffer.
- `Kernel::unsharing` tracks inodes being copied. `Unshare` holds both objects and copy length.
  `MappingObject` pairs the selected host file with `reconcile`.

## Public entry points

- `read`/`write`, `pread`/`pwrite`, `readv`/`writev`, `pvectored` (`preadv`/`pwritev` and
  `preadv2`/`pwritev2`), `lseek`, `sendfile`, `copy_file_range`, `FICLONE`/`FICLONERANGE` and
  `FIDEDUPERANGE`. `write_at` is a positioned kernel-buffer write for a core dump.
- `truncate`, `ftruncate`, `fallocate`, `fadvise64`, `cachestat`, `cache_hint` (`sync_file_range`,
  `readahead` and the lookup for `syncfs`), `fsync` (also `fdatasync`) and `sync`.
- Internal callers use `read_file`/`write_file` and their `_with` variants for guest buffers,
  `vectored`/`vectored_with` for guest vectors and `read_bytes`/`write_bytes` for kernel slices.

## Data flow / lifecycle

### Request validation and position ownership

`pread`/`pwrite` reject negative offsets before fd lookup. `pvectored` rejects unknown bits
with `EOPNOTSUPP` before offset or fd checks. V2 accepts −1 for shared position and supports
`RWF_HIPRI` (inert), `RWF_DSYNC`, `RWF_SYNC`, `RWF_NOWAIT`, `RWF_APPEND` and `RWF_NOAPPEND`
without changing open flags. NOWAIT affects readiness and position acquisition. Host disk
I/O and daemon requests can still wait.

`positional` admits Local, pagemap, proc mem, loop, seekable FUSE and regular host fds.
Kmsg and proc kmsg ignore explicit offsets. Other stream routes give `ESPIPE` before mode
checks, except `O_PATH` gives `EBADF`. The AIO `seekable` predicate excludes both kmsg paths.

`PosGuard::lock`/`lock_with` acquire, `lock_if`/`lock_if_with` test a condition, and
`lock_positioned` also tests for regular, FUSE (including snapshots) or proc mem. Implicit transfers
on those kinds serialize across chunks/iovecs. `pos_busy` is 0 free, 1 held, 2 contended. NOWAIT
gives `EAGAIN`, a killed waiter `EINTR`. Blocking contenders mark 2 and wait on `wake::LOCK`.
Drop clears the lock and wakes only on 2. `TwoPosGuard` uses pointer equality for aliases,
waits holding neither position and claims both atomically under the BKL. `pos_held` prevents
reacquisition. `unlocked_io` snapshots the position and advances an implicit offset on success.

`verify_read_range` checks regular readability and offset plus original scalar count against
`i64::MAX` (`EINVAL`) before EOF or `MAX_COPY` (`MAX_RW_COUNT`, `0x7ffff000`). Vector import
rejects count over `UIO_MAXIOV` (1024) or total over `isize::MAX` with `EINVAL`. It imports
all 16-byte descriptors, clips the crossing iovec and drops later payloads. Regular vectored
reads check the signed sum with this capped total.

### Scalar reads and access times

Store regular reads try pinning, then `read_bytes_inner` into scratch and `write_user_partial`.
Regular store/host files, proc files without klog, zero/full, random and loop fill until
short or complete. Other scratch reads stop after one piece. The step is 64 KiB, or 8 MiB
for FUSE files/device. Guest copies can grow a grows-down VMA or refresh a stale extent and
retry. Scratch copy-out faults return the delivered prefix or `EFAULT`. `give_back` rolls back
undelivered bytes only for implicit regular/FUSE reads, bounded by actual position movement.

`file_accessed` skips `O_NOATIME`, readonly/noatime mounts and inode NOATIME. Relatime is due
when atime is no newer than mtime or ctime, or is at least a day old. Scalar and ordinary vector loops attempt one
update, including on a nonempty store read reaching EOF. Positive local/FUSE reads can emit
`IN_ACCESS`. On the BKL path `note_read` counts reads, accounts pipe read time and wakes the timer
for `O_ASYNC`. Eligible scalar pipe I/O can complete in guest mode and retain its timestamp on the
pipe (`kernel/pipe`).

### Pinned regular-file transfers

`read_regular_zero_copy` follows overlay copy-up per batch, excluding logical memfd overrides.
`write_regular_zero_copy` needs a non-append, non-tmpfs output without a seals entry. One
batch spans up to 2 MiB. A single inline span uses unlocked `pread`/`pwrite`. Up to 16 spans
use `preadv`/`pwritev` with a stack iovec array.

`Mm::pin_io` needs backed memory with write permission for a file read, read permission for
a file write. FUSE `Fill`, tracked pages (including tmpfs), reserved/foreign/GPU memory and
writes into a CoW-marked VMA use scratch. An unread FUSE page can request `FUSE_RETRY`.
Anonymous destinations prepare writes, settle borrowed/lent pages (64 KiB cap on overlap)
and install soft PTEs. Anonymous sources stop before borrowed pages. Destination spans hold
`HostRegion::io_write_pins` until drop. Fork copies affected private memory instead of lending
it, preserving shared mappings.

A gap, overflow, permission or backing fault can terminate a valid prefix. `pin_user_io`
repins once if `grow_for_limited` repairs the remainder. Span limits start another batch,
ineligible memory resumes via scratch, and a genuine fault can yield page-granular progress.
A first-byte source fault gives `EFAULT`. A first-byte destination fault uses scratch so a
read at EOF can still succeed.

### Scalar writes, append and limits

`write_file_inner` checks position and mode and takes the needed guard. `fsize_allowed_flags`
rejects immutable regular inodes (`EPERM`) and shortens the request to `RLIMIT_FSIZE` room.
A nonempty write starting at/beyond a finite limit sends `SIGXFSZ` and gives `EFBIG`.
`check_fsize` tests a proposed length. FUSE calls `fsize_room` at its chosen offset.

Store files use `regular_append_offset` for positioned appends and choose logical EOF for
implicit `O_APPEND`/`RWF_APPEND` writes. For regular `FileKind::Host` stdio, `append_offset`
substitutes host EOF only for an explicit offset. Implicit `pwritev2(..., -1, RWF_APPEND)`
passes no offset and calls host `write` at the current host position if the fd lacks host
`O_APPEND`. On store and FUSE files, `RWF_NOAPPEND` suppresses the open append flag at an explicit
offset or the shared position (−1). A nonempty vector with both append flags gives `EINVAL`.
On an append-only store inode opened with `O_APPEND`, `RWF_NOAPPEND` gives `EPERM` for nonempty writes
and permits reads. Upstream Linux 6.12 checks the inode flag for both directions in
`kiocb_set_rw_flags`. Otherwise inode APPEND independently forces writes to EOF. FUSE serializes the daemon size query and append per node.
A suppressed append skips that query and clears `O_APPEND` in the WRITE request.

- `RegularWriteMode::ZeroCopy` prepares a `cow` writer after pinning, rechecks flags/seals
  after unsharing and rereads flags, seal presence and `cow` after unlocked batches. It can
  stop at prior progress, unshare or fall back. It strips privileges once and finishes positive
  progress with `object_modified` and `IN_MODIFY`.
- `write_regular_bkl` handles append/tmpfs. It copies chunk zero before quota/seal checks,
  preserving fault or FUSE retry precedence over `ENOSPC`/`EPERM`. Unsharing requires fresh
  flags, effective offset, size room, quota and seals. The BKL covers final admission, writes
  and charge. Privilege removal, accounting and notification occur outside the per-chunk work.
- Generic writes copy each scratch chunk completely before submission. `prechecked_flags.take()`
  reuses the initial flags once. Later chunks recheck, and pinned fallback drops the cached
  value. `write_local` tests effective offset, size limit, quota and seals, prepares nonempty
  regular writes, strips privileges and rechecks tmpfs room after CoW preparation. A late
  fault returns completed chunks.
- `remove_privs` checks store attrs and `has_file_caps` to skip unnecessary mutation. Without
  `capable_wrt(st, CAP_FSETID)` it clears setuid and clears setgid when group-executable or
  the writer is outside the file's group. File capabilities are removed even when set-id bits are kept.

### Device and synthetic byte paths

- `Host` uses unlocked `pread`/`pwrite` on positioned regular stdio, host `read`/`write`
  otherwise. Regular fds skip polling. Nonregular stdio polls `POLLIN`/`POLLOUT` before I/O.
  `wait_host` probes immediately, returns `EAGAIN` for nonblocking or waits on the host fd
  with signal interruption (`ERESTARTSYS`). Writes poll per `PIPE_BUF` piece and can finish
  short. Host `EPIPE` sends guest `SIGPIPE`.
- Null reads EOF, zero/full read zeros, random/urandom use host `getrandom` with flags zero. Null, zero
  and random discard writes, full gives `ENOSPC` on nonempty writes. Loop-control lacks byte
  I/O. Loop devices translate to positioned backing I/O within device size.
  Reads at end return zero, a shortened backing supplies zeros. Nonempty writes to read-only
  loops give `EPERM`, at end or unbound `ENOSPC`. Backing errors/rundown give `EIO`.
- `/dev/kmsg` reads one extended record and advances the sequence before checking size
  (`EINVAL`), reporting `EPIPE` on record loss. `/proc/kmsg` consumes syslog's shared stream,
  writes give `EIO`.
- `/proc/<pid>/pagemap` checks position and length for eight-byte alignment before checking
  the open-time `Mm`. Misalignment gives `EINVAL` even after expiration. An aligned read on
  an expired `Mm` returns EOF. `/proc/<pid>/mem` checks expiration first and returns EOF if
  expired. Otherwise it uses the position as an address for forced pagewise access with
  growth/FUSE retry. An inaccessible page gives `EIO` or prior progress.
- FUSE snapshots read host bytes at offset. Proc files read cached content (namespace files
  and unreadable nodes give `EINVAL`). Message queues read a status line, filesystem contexts
  their log. Epoll, pidfd, seccomp notification and BPF give `EINVAL` on local reads.
- `refresh_pseudo` at offset zero reuses fresh readable content if the event generation is
  current and `pseudo::gone` is false. Otherwise regeneration uses the opener's credentials.
  Reaped process entries can give `ESRCH` and removed cgroup entries `ENODEV`. Nonzero offsets
  ordinarily use the snapshot. Environ clears its bytes at any offset if the open-time `Mm`
  expires and can refresh a live snapshot at zero.

### Vector dispatch and empty operations

- `net::rw` takes all socket iovecs, preserving one datagram. PTYs and nonregular stdio
  scatter one read or gather writes across iovecs in 64 KiB chunks. `write_gathered` can
  submit earlier segments on a copy fault. Pipe reads peek and consume only the delivered
  prefix. Writes compute one possible initial tail merge, then copy and commit `PIPE_BUF`
  units across iovecs. A fault discards the incomplete unit.
- `read_scattered` scatters one eight-byte eventfd/timerfd count. A readv total of one to
  seven bytes gives `EINVAL`. A zero total returns zero after position and mode checks.
  A fault can return a prefix shorter than eight after consuming the count. Eventfd writes
  iterate per iovec. Scalar/vector `read_signal_records` needs 128 bytes, limits each call to
  64 KiB, and dequeues one signal before copying it. Only the first may block. A fault consumes
  that record, counts only earlier complete records (or `EFAULT`), and leaves later signals pending.
- `/dev/fuse` commits one staged request after all guest copies succeed. A later iovec fault
  can leave a visible prefix and the whole request pending. Writes gather reply header and
  data up to 8 MiB per piece. A nonempty `/dev/kmsg` writev checks mode and `LOG_LINE_MAX`
  (1024 bytes), copies with `Mm::read` without grows-down retry and submits at most one record.
  It returns the full byte count even when logging is disabled or the rate limiter drops the record.
- `write_sysctl_iov` serves scalar and vectored writable sysctls. It checks position and mode,
  retains up to `PAGE_SIZE - 1` parser bytes and validates the discarded suffix through the
  `MAX_COPY`-capped transfer count before applying any change. A late fault preserves value
  and position. `is_memfd_noexec` selects a two-byte digit/newline scatter at zero, EOF at
  nonzero offsets and nonroot effective UID `EPERM` before write payload copy. The handler
  also checks namespace `SYS_ADMIN`.
- `write_proc` passes the writer, opener, namespaces, position and caller-supplied count to
  `pseudo::write`. For IPv6 `disable_ipv6`, it snapshots the target network namespace if
  watched and dispatches any nonempty rtnetlink diff before propagating the write result.
  Success updates the implicit position and clears freshness. Successful `memory.max` and `memory.high` writes
  request an OOM recheck and timer wake. Positive writes invoke the `IN_MODIFY` notification hook.
- Remaining vectors iterate under any implicit position guard through final sync. Regular writes
  limit the aggregate to file-size room. The first iovec can be empty. Later empty iovecs are
  skipped. A short iovec or error after progress ends the transfer. Positive writev flushes once.
- Zero-total vectors return zero after import, positional and mode checks, even for a readable
  directory, epoll, fixed-record fds, sockets or the FUSE device. Kmsg writev checks mode and
  skips the record. Empty scalar reads of regular files, pipes, host fds, PTYs, loop and FUSE
  files finish immediately. Directories give `EISDIR`, epoll/eventfd/timerfd/signalfd `EINVAL`.
  Inotify checks readiness or queued record size. The FUSE device gives `EPERM` unattached or
  `EINVAL` attached. Empty socket reads consume nothing. Scalar empty writes can send an empty
  datagram, log a kmsg record or enter a sysctl handler. Pipes return zero before checking
  readers. Most other writable kinds skip byte dispatch, including full and eventfd.

### Seeking

`lseek` dispatches FUSE first, otherwise follows overlay copy-up and takes the required
position guard. Ordinary SET/CUR/END results must fit a nonnegative signed position.

- Regular END uses max(host, logical size). `SEEK_DATA`/`SEEK_HOLE` outside the file gives `ENXIO`. Inside
  a logical memfd tail, HOLE returns the offset and DATA gives `ENXIO`. In the host prefix
  `seek_data_or_hole` combines host extents with tmpfs data instantiated by mappings. Untouched
  fallocate reservations count as holes. Host `ENXIO` means end of extents, other host errors
  assume data to EOF.
- Directories accept SET/CUR and discard cached entries on rewind. For END/DATA/HOLE the
  store uses EOF `i64::MAX`, procfs/sysfs/cgroup2 use zero. DATA returns a valid offset and
  HOLE returns EOF, otherwise `ENXIO`. Other non-FUSE directories reject these modes (`EINVAL`).
  FUSE files and directories reject `FOPEN_NONSEEKABLE`/`FOPEN_STREAM` (`ESPIPE`). Seekable
  FUSE locks `pos_busy`. Regular END requests size with the handle. DATA/HOLE use `FUSE_LSEEK`
  with size fallback if unsupported. Directories use fresh size or `FUSE_GETATTR` without
  a file handle. A FUSE snapshot models one dense extent.
- Host stdio calls host `lseek`. Proc and queue END use snapshot/status length. Loop SET/CUR/END
  stay within device size (CUR zero returns current position). Kmsg takes zero offset, setting
  its sequence to oldest/last-clear/next on SET/DATA/END and returning zero. Other simple
  devices return zero. Path gives `EBADF`. Pipe, PTY, socket, epoll, eventfd, timerfd, signalfd,
  inotify, pidfd, seccomp notification, FUSE device, filesystem context, BPF, render, fence,
  and ALSA control/PCM/timer descriptions give `ESPIPE`.

### Sendfile and range copies

`sendfile` looks up input then output and checks read/write modes (`EBADF`). Input must be
store regular, FUSE snapshot, seekable FUSE file or device, and pass `splice_reads` (excludes
null, kmsg, loop-control). Non-pipe outputs require `splice_writes` and reject `O_APPEND`
(`EINVAL`). Check protected output flags, import a nonnegative input offset, verify the
original regular read range, then cap at `MAX_COPY`.

For a nonzero pipe copy, `splice_into_pipe` waits for room, takes any implicit source
position and rechecks readers/slots. It reserves slots including the regular source's first-page
offset, publishes nonmergeable pages and releases unused slots. Non-pipe sendfile tries
`copy_regular`, else copies in 64 KiB pieces until short. Both it and `copy_data` roll back
the unwritten part of an implicit read, bounded by actual movement. Later transfer errors
return prior progress.

`copy_file_range` checks both fds/`O_PATH`, fetches both optional signed offsets, then rejects
nonzero flags. Before acquiring `TwoPosGuard`, check input then output kind (regular, FUSE
or snapshot accepted, directory `EISDIR`, other `EINVAL`), modes/output append (`EBADF`),
mount device numbers (`EXDEV`, memfd uses its root mount), protected destination (`EPERM`)
and unsigned wrap of explicit offsets plus length (`EOVERFLOW`). The guard holds implicit
positions and the host output position for a regular pair. After a wait, recheck the descriptions.
Under the guard, check unsigned wrap at the actual positions, follow input copy-up and clip
to logical input size, cached FUSE size or snapshot length. Clip to `RLIMIT_FSIZE` (starting
at or beyond a finite limit signals `SIGXFSZ` and gives `EFBIG`) and maximum file size
(start at `i64::MAX` gives `EFBIG`). Same-inode/node overlap, then negative positions or
signed ends give `EINVAL`. Cap at `MAX_COPY` and return zero for an empty range.
The guard spans `whole_copy`/`try_share` and fallback. Sharing advances implicit positions
and emits access/modify events.
Otherwise `copy_data` tries the host path then scratch, including FUSE daemon I/O. It
continues after a wholly written short read.

`copy_regular` follows input copy-up, prepares nonempty output and requires distinct regular
inodes with host handles and a store destination inode. Append, seals-table or tmpfs output,
or a logical memfd input override selects fallback. The caller holds any implicit
input position and the output position through the size/privilege checks and transfer. HAL seeks the
output, then runs host sendfile outside the BKL. Only implicit guest positions advance.
Host `EINVAL`/`ENOSYS`/`EOPNOTSUPP`/`EXDEV`/`EOVERFLOW` select fallback. Positive copies invalidate
metadata and emit access/modify. Sync or explicit offset writeback can fail after copying.

### Clone ioctls and object identity

`FICLONE` takes a source fd and zero offsets/length. `FICLONERANGE` imports a 32-byte
source-fd/offset/length/destination-offset struct. `io_file` checks the destination before
argument import, the source after it (invalid/`O_PATH` gives `EBADF`).

1. `clone_range` checks mount ID/memfd marker (`EXDEV`), either directory (`EISDIR`), either
   non-`Regular` (`EINVAL`), access/destination append (`EBADF`), protected destination
   (`EPERM`), then memfd, overlay or common tmpfs mount (`EOPNOTSUPP`).
2. Offsets, length and ends must fit nonnegative signed offsets. Stat both files. Zero
   length at source EOF succeeds, past EOF gives `EINVAL`, otherwise extends to EOF. Require
   4 KiB-aligned offsets and source before EOF. Bound count by input remainder, `RLIMIT_FSIZE`
   (at/beyond sends `SIGXFSZ`/`EFBIG`) and max signed size. Length must be block-aligned
   unless reaching EOF. Round up the EOF extent for overlap. Same-inode overlap or any
   shortening gives `EINVAL`.
3. Share a qualifying whole file and emit access/modify, else loop over positioned `copy_data`
   in `MAX_COPY` pieces (zero progress `EIO`). Success returns zero with positions preserved.

`FIDEDUPERANGE` imports only the 24-byte header. Nonzero reserved fields give `EINVAL`,
directories `EISDIR`, regular files `EOPNOTSUPP` and other types `EINVAL`.

A whole copy starts at zero on both ends, covers a nonempty input and leaves no old output
tail. `try_share` requires distinct regular store inodes outside memfd, overlay and tmpfs.
Reject a linkable tmpfile destination, a destination being unshared or listed in seals, an unlinked source, a provider writer
on either end or any writable non-`cow` source open. `writably_maps` tests shared `may_write`
source mappings, `maps_file` any destination mapping, by host device/inode. Strip destination
privileges, then probe both objects for mapping pins with exclusive nonblocking flocks inside
the store transaction. A pin or missing unlinked destination object selects copying. Sharing
preserves source times and destination atime, sets destination mtime/ctime and calls
`rehome` on destination descriptions. Overlay full copy-up can also share the lower object,
copying for a writable mapping, provider writer or pin and rehoming lower writers when needed.

`prepare_write` calls `make_private` only for regular `cow` opens. Sweep deleted shares and
wait for competing unshares. A private inode needs no copy, a sole remaining user settles
in place. Otherwise `Store::unshare` allocates a temporary object. Copy all data or the
`keep` prefix outside the BKL with the inode in `Kernel::unsharing`. Clear the marker, wake
waiters and enumerate opens again. Acquire replacement handles before `finish_unshare`
publishes. Abandon on copy/open failure, retry on changed source identity (`EAGAIN`).
Settle restores host atime/mtime and can advance ctime even for read-only mmap.

`opens_of` filters distinct fd tables via `Kernel::open_files_matching`, adds AF_UNIX in-flight
files and loop backings, skips mutably borrowed opens and deduplicates by description address.
`replace_object` retires regular handles and marks held writers `cow`. For `O_PATH` it replaces
`path_object` and clears its writable hint. No-copy unsharing rehomes if previously held or
still `cow`. `rehome` skips busy/failed reopens and invalidates the executable cache, as does
successful publication. Inotify replays provider `host_unshared` even without watches.

For non-memfd regular store mappings, `Store::mapping_object` opens an ephemeral backing directly
with `reconcile` clear. For persistent files it pins the backing with a shared flock when available.
On `EAGAIN`, mmap unshares and retries. A missing unlinked backing
uses the open fd. The fast lookup rechecks the connection epoch. `MappingObject::reconcile`
requests a scan unless first-user epoch and local history establish unchanged backing.
Before exposing the VMA, `reconcile_mapping` compares host identities and reopens enumerated
stale or `cow` descriptions against the pinned fd. It returns `EBUSY` if it cannot borrow an
enumerated description mutably. Enumeration itself skips descriptions already borrowed mutably.
Pins prevent clone switches on mapped backing. Provider replay updates descriptions in place.

### Truncation, seals and allocation

`truncate` rejects negative length before reading/following the path. FUSE checks type,
readonly, permission and size limit, then sets size and emits modify. A deleted regular
file or memfd reached via `/proc/<pid>/fd/N` uses its non-overlay backing and original
mount, falling back to a duplicated handle on `open_object` `ENOENT`. The memfd marker `pseudo` bypasses mount
readonly. Directories give `EISDIR`, other nonregular kinds `EINVAL`. Synthetic regular
files succeed unchanged after mount and permission checks.

Store order is type, readonly (`EROFS`), immutable, write permission, append-only, execution
(`ETXTBSY`), size limit, lease break, seals, `make_private(Some(len))`, privilege removal,
tmpfs measurement, truncate, path `IN_MODIFY`. Overlay checks the visible inode through the
limit, breaks its lease, copies up (no data for zero length) and enters the store path.
`ftruncate` rejects negative length before fd lookup. Bad and `O_PATH` fds give `EBADF`.
FUSE requires a writable fd (`EINVAL`). It holds the node's `with_io` lock across admission,
size `SETATTR`, mapped backing resize and privilege clearing. Above `RLIMIT_FSIZE`, it sends
a synchronous `GETATTR` using the original daemon handle when available, avoiding an fd lookup on syscall retry.
Growth then gives `SIGXFSZ` and `EFBIG` before `SETATTR` or privilege clearing. Store truncation
requires a writable regular file (`EINVAL`) and checks protected flags, then `RLIMIT_FSIZE`
on growth above the current logical size, then shrink/grow seals before breaking another
description's lease. Repeat admission after a lease break. A CoW writer rechecks admission
after waiting for an unshare, after rehoming on the no-copy path and after copying the retained
prefix. Admission or prefix-copy failure before publication preserves the shared object and
discards any staged copy.
Strip privileges, measure tmpfs, truncate the current backing and emit fd modify.
There is no executable check.

`check_seals` delegates for regular files. `seals_permit` skips absent entries. `F_SEAL_WRITE` and
`F_SEAL_FUTURE_WRITE` forbid data writes (`EPERM`). GROW/SHRINK compare proposed size with max(host,
logical memfd size). Truncate checks size only. Stat, `FIONREAD`, append, seek and copies
also use effective size. Buffered reads zero-fill the logical tail.

Before host shrink `truncating` checks metadata, visits distinct task Mms and calls
`file_truncated` by host device/inode. It clips beyond rounded EOF and synchronizes changed
spaces before resizing, skipping/logging busy ones. FUSE uses this for its mapped tail.
Successful host `set_len` clears a logical override. On host `EFBIG` for a seals-table inode,
`truncate_regular` records length through `i64::MAX` and requests mtime NOW (best effort).
It marks modification, forgets truncated tmpfs pages and accounts size. The unlinked sweep
clears overrides after registered opens, live descriptions, mappings and executable refs expire.

`fallocate` checks fd/`O_PATH` (`EBADF`), offset ≥ 0 and length > 0 (`EINVAL`), then generic
mode (`EOPNOTSUPP`). Allocation, ZERO_RANGE and UNSHARE_RANGE allow KEEP_SIZE. PUNCH_HOLE
requires KEEP, COLLAPSE_RANGE/INSERT_RANGE forbid it. Check writable (`EBADF`), immutable
for plain allocation/KEEP or both protected flags otherwise. FUSE checks signed end, then
delegates allocate, KEEP or PUNCH|KEEP. Otherwise pipe `ESPIPE`, directory `EISDIR` and
nonregular `ENODEV` precede end overflow `EFBIG`. Prepare regular backing, read sizes and
tmpfs state, check filesystem modes (allocate/punch, also ZERO outside tmpfs), limit for
non-KEEP, seals (punch/zero are writes), then missing-page quota. Recount possible drift
before `ENOSPC`. Remove privileges before modifying the range.

Tmpfs reserves guest quota and extends sparse backing as needed without marking data.
Punch revokes mapping translations before releasing whole pages. A logical memfd punch is
clipped to host EOF, touching only timestamps if wholly in the logical tail. Other work uses
host fallocate. On `EOPNOTSUPP` the fallback zeros existing bytes for punch/zero and extends
length when required. Success updates tmpfs page records, store modification state, quota
and `IN_MODIFY`.

### Cache hints and durability

- `fadvise64` ignores offset. Bad/`O_PATH` fd gives `EBADF`, pipe/socket `ESPIPE`, then
  negative length or advice outside 0–5 `EINVAL`. Otherwise a no-op. `readahead` requires
  readable (`EBADF`), then regular store file and nonnegative offset (`EINVAL`), ignoring count.
- `sync_file_range` checks fd/Path before flags outside 7, negative range or signed overflow
  (`EINVAL`). Nonzero flags sync regular objects unlocked. At each loop, `loopdev::sync_range`
  skips backing I/O for an unbound loop, a `LO_FLAGS_READ_ONLY` binding or a start at or
  beyond the device end. Otherwise it adds the backing offset and clips a crossing range
  to the available prefix (zero length means through end). `BLKROSET` alone permits backing
  sync. Directories succeed without I/O, as do regular files and loops with zero flags.
  Other kinds give `ESPIPE`.
- `cachestat` checks fd/Path (`EBADF`), imports the 16-byte range (`EFAULT`), then requires
  zero flags (`EINVAL`). Length zero means through EOF, else the inclusive last byte is
  `off.wrapping_add(len - 1)`. A lower ending 4 KiB page gives zeros, same-page wrap queries
  one aligned page. HAL clips regular queries to host EOF and counts residency in `nr_cache`.
  Other counters and all five for other accepted kinds are zero. Copy out 40 bytes last.
- `write_sync` handles `O_DSYNC`/`O_SYNC` and `RWF_DSYNC`/`RWF_SYNC` (full sync wins).
  Positive scalar writes, writev once after its loop, non-pipe sendfile, `copy_file_range` and
  splice to a file propagate unlocked host fdatasync/fsync or FUSE fsync errors. Host stdio
  has no target here. Core dumps and loop backing writes use `write_bytes` directly.
- `fsync`/`fdatasync` check fd/`O_PATH` then `has_fsync` (unsupported `EINVAL`). FUSE files
  write back mapped data then use `FUSE_FSYNC`, directories use `FUSE_FSYNCDIR`, and daemon
  `ENOSYS` succeeds. FUSE and host stdio return directly. For each loop in a backing chain,
  `flush_target` stops at an unbound loop or a `LO_FLAGS_READ_ONLY` binding and the syscall
  succeeds without a flush. Otherwise it follows the backing even with `BLKROSET` set.
  Regular files follow overlay copy-up and flush the selected host object outside the BKL. When
  reopening a vanished upper returns `ENOENT`, the retained fd is flushed and store metadata is
  synced. A current backing skips the metadata step for ephemeral files or when the sole store
  connection proves the inode's metadata durable (`fdatasync` considers structural changes, `fsync`
  includes implicit atime). Otherwise `durable(false)` commits under the BKL and waits for WAL
  durability unlocked.
  Direct ephemeral store directories return success. Other non-FUSE directories take the metadata
  step. `sync` commits and syncs the store's
  entire host filesystem via `durable(true)`. `syncfs` does the same after lookup of any
  existing fd, including `O_PATH`. Without a VFS `durable` succeeds.

## Dependencies (inbound / outbound)

### Inbound

- Syscall dispatch, `kernel/files` clone ioctls and truncating opens, core dumps via `write_at`.
- Native AIO checks `has_iter`/`has_fsync`, selects the offset with `seekable`, prefaults
  FUSE buffers and invokes `*_with`. Request sync bits can trigger a separate `write_sync`.
  Loop backing I/O uses positioned byte helpers.
- Splice uses the file end of a transfer. Overlay rehomes lower writers. Inotify replays
  provider unshares. Mmap uses `make_private`, `reconcile_mapping` and `file_accessed`,
  mapped tmpfs removal uses `punch_tmpfs_maps`. FUSE calls position, size and truncation helpers.

### Outbound

- Fd tables, VFS paths/mounts and tmpfs accounting, overlay copy-up, store object/transaction
  APIs, leases and inotify. AF_UNIX and loop registries supply opens outside fd tables.
- MM pinning, fault retry and invalidation, HAL host I/O and durability, kernel wakes, signals
  and credentials. Pipe, terminal, socket, FUSE, loop, poll, timerfd, signal, log and pseudo
  handlers supply per-kind operations. `write_proc` calls rtnetlink and OOM hooks.

## Invariants and gotchas

- Release open-file borrows before waits. Obtain the host fd after write preparation and retain
  old regular handles through unlocked transfers. Pass `pos_held` through nested helpers.
- `IoScratch` retains its initialized high-water mark without re-zeroing. Expose only bytes
  populated in this operation.
- Coordinate tmpfs quota admission, modification and charge with mapped faults. A guest
  reservation can still exhaust host disk on write.

## Confirmed bugs / technical debt

- Store sharing switches the destination object before calling best-effort `rehome`. A failed
  reopen leaves that description on its old backing while sharing succeeds.
- On regular `FileKind::Host` stdio without host `O_APPEND`, implicit
  `pwritev2(..., -1, RWF_APPEND)` can overwrite data at the current host position.
- Logical memfd tails support descriptor reads, while writes and mappings still require
  host-representable backing.
- The store reports ext4 magic with whole-object clone support.
  Partial clones copy bytes and dedupe is unsupported.
- Emulated hole punching can retain host blocks.

## Open questions

None.
