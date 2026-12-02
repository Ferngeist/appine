# kernel/fuse Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/fuse.md` for the paired decision history.
>
> Verified: 2026-11-26 (full mapping: source-verified rewrite; 18 adversarial claims checked by independent verifier — 13 confirmed, 5 partial, 0 refuted; all partial findings and audit corrections patched below)
>
> Maintained: 2026-12-02 (targeted verification only since the full mapping; latest change: request append mode and growth checks for fd truncation)

## Responsibilities

The Linux 6.12 FUSE interface lets guest daemons read requests and write replies or cache notifications
on an attached `/dev/fuse`.

- `core/kernel/src/vfs/fuse.rs` owns the wire protocol, connection, device, node cache, retry queries,
  open/forget accounting and periodic mapped-page writeback.
- `core/kernel/src/syscall/fuse.rs` implements operations on FUSE nodes and handles. It orders pathname
  checks, mutations, I/O, mapping fills and eviction around waits that release the big kernel lock (BKL).

## Key types

- `Conn` owns instance options, namespaces, INIT state, device/open counts and queues. A `Req` has a wire
  message, Pending/Sent/Done state and independent background, forced and interrupted flags. `DevFile`
  records the device inode, opener namespace and optional connection.
- `Fuses` indexes connections by device and nodes by internal `FuseId` and (device, wire node ID).
  `Node::Fuse(mnt, id)` also identifies the mount. A cached node holds parent/name, attributes, children,
  link, lookup count, lock state and pins. `Entry` carries separate name and attribute deadlines.
- `Query` records a syscall miss. `Handle` counts an open, distinguishes daemon fh/open flags from file
  status flags, and supplies a borrow-free `Io` for waits. `Released` carries final-drop accounting.
- `Fill` pins an open description, `FillPages` holds shared mapped data, and `BgWriteback` owns an
  outstanding write's bytes and busy guard. `FuseExe` retains executed-node identity.
  `FileKind::FuseSnapshot` serves a reopened deleted image.

## Public entry points

| Caller | Principal entry points |
| --- | --- |
| Mount, daemon fd, poll | `Options::parse`, `send_init`, `dev_read`, `dev_write`, `dev_ioctl`, `DevFile::readiness`, `Conn::abort` |
| Walker, dispatcher | `cached_child`, `cached_attr_fh`, `new_syscall`, `need`, `serve`, `prefault`, `sweep` |
| File and namespace syscalls | `open`, `create`, `read`, `write`, `lseek`, `fill_dir`, `stat_fh`, `setattr`, `set_xattr`, `rename_at`, `bind_socket` |
| MM, exec, teardown | `map_fill`, `fill`, `sync_mapping`, `flush_dirty`, `fill_for_dump`, `program`, `file_caps`, `flush_at_exit`, `flush_released` |

## Data flow / lifecycle

### Establishing an instance

`/dev/fuse` (misc 10:229, mode 0666) opens unattached, dup shares the description. Unattached read/write
gives `EPERM`, poll `POLLERR`. Seek gives `ESPIPE`.

`fuse_mount` parses options before fd lookup. `fd/user_id/group_id/max_read` are decimal, `rootmode`
octal with a recognized type. Owners must map to kernel IDs. `allow_other/default_permissions` are
valueless. Accept `source=`, skip empty fields and bare ro/rw, sync/async, dirsync, mand/nomand,
lazytime/nolazytime. Bad options/numbers, unmapped IDs and `blksize` give `EINVAL`.

`fuse.<subtype>` needs a nonempty suffix. Suffix plus `subtype=` or duplicate subtype gives `EINVAL`.
Plain `fuse` accepts one empty `subtype=`. Mountinfo shows `.subtype` if present, connection-namespace
IDs, enabled permission options and requested max_read (floor 4096, omit `u32::MAX`).

- Missing/unopened fd gives `EINVAL`. An attached fd mounts the registered instance root again with
  original options and no new owner/rootmode/INIT (`ENOTCONN` if collected).
- Fresh instances need rootmode, user_id, group_id and a FUSE device opened in caller's user namespace.
  VFS allocates device/mount and sets superblock owner. Root node 1 starts self-parented with supplied
  mode and no fresh attributes. Mount attaches fd and queues background INIT without waiting.

`FUSE_INIT` offers 7.41, 128 KiB readahead and a 64-byte request (reserved bytes zero). Low flags:
`ATOMIC_O_TRUNC`, `EXPORT_SUPPORT`, `BIG_WRITES`, `DONT_MASK`, `AUTO_INVAL_DATA`, `NO_OPEN_SUPPORT`,
`PARALLEL_DIROPS`, `HANDLE_KILLPRIV`, `MAX_PAGES`, `NO_OPENDIR_SUPPORT`, `INIT_EXT`. High word: only
`HAS_EXPIRE_ONLY` (bit 35 overall). Backing-file passthrough is deferred (both device ioctls `ENOTTY`).
The offer omits ASYNC_READ, WRITEBACK_CACHE, READDIRPLUS, remote locks and splice flags.

Zero-fill short replies to 64 bytes, even partial major/minor. Daemon error or decoded major ≠7 refuses
later RPCs (`ECONNREFUSED` until abort takes precedence). Oversized reply or valid error with data also
consumes INIT and refuses connection (`EINVAL` on device write). Keep successful minor verbatim. Before
minor 6 negotiate zero flags, else intersect daemon's 64-bit flags with offer (`flags2` only with daemon
`FUSE_INIT_EXT`). Page ceiling: 32, or returned max_pages clamped to 1–256 with MAX_PAGES. Clamp reply
max_write and mount max_read to 4096 through ceiling × 4096 bytes. Before minor 5 max_write is 4096.

### Request and device state

After INIT, `call` maps fsuid/fsgid through the connection user namespace (overflow IDs if unmapped) and the
caller's thread ID through its PID namespace (zero if invisible). `call_as` uses supplied credentials,
including real IDs for access without AT_EACCESS. Background credentials are zero. The 40-byte
little-endian input header holds length, opcode, unique, node ID and credentials. Normal uniques start
at 2, step by two. Enqueue appends to pending FIFO and wakes readers. Callers drop BKL and wait on a
separate answer object.

During INIT a kill ends ordinary waits (`EINTR`), forced waits can continue. Signals mark interruptible
requests. Queue supported `FUSE_INTERRUPT` at once if sent, at delivery if pending. Its header unique sets the
original's low bit, its body names the original. Kill retracts unread ordinary requests (`EINTR`).
Sent/forced requests stay outstanding. Killed forced callers start no new interrupt. At shutdown a killed
waiter abandoning a sent/forced request marks it background and returns `EINTR`.

| Device operation | Contract |
| --- | --- |
| Read | Require `max(8192, 80 + max_write)` bytes before abort check. Serve live interrupts, eligible forgets, then oldest pending request. Empty nonblocking read `EAGAIN`, interrupted empty blocking read `ERESTARTSYS`. |
| Forget | Drain if no requests pending. While both queues stay populated, alternate 16 forget messages and eight ordinary requests. One entry or minor <16 uses `FUSE_FORGET`, else `FUSE_BATCH_FORGET` packs as many (node ID, nlookup) pairs as fit. One unique, no reply slot per message. |
| Oversized request | Skip and keep reading. Foreground SETXATTR gets `E2BIG`, other foreground requests `EIO`. Drop oversized background requests. |
| Write | Require 16-byte header and exact length (`EINVAL`). After abort check, unique zero dispatches notification. Errors need only header, errno −511 to −1. Require `Sent` request (`ENOENT`). Interrupt reply is header-only. Original stays `Sent`. `EAGAIN` requeues. `ENOSYS` disables interrupt generation (`no::INTERRUPT`). Queued interrupts remain deliverable while original is `Sent`. |
| Completion | Foreground waiter takes Done result. Device writes consume background INIT, RELEASE and periodic WRITE completions. Cache ENOSYS per OPEN/OPENDIR, FLUSH, ACCESS, CREATE, FSYNC/FSYNCDIR, xattr opcode, LSEEK, FALLOCATE, RENAME2 or STATX. Callers define fallbacks. |
| Poll and clone | Live borrowable device is writable, readable for pending requests, forgets or live interrupts. Unattached/aborted gives `POLLERR`, borrow conflict only writable bits. `FUSE_DEV_IOC_CLONE` reads source fd and attaches unattached destination to its connection. Opener namespaces must match. Invalid source/destination `EINVAL`, unknown command `ENOTTY`. |

Scalar/vector device I/O stages up to 8 MiB per chunk. Writes can dispatch several independently
validated chunks. Empty scalar write or zero-total `readv` returns 0 before attachment/framing.

Scalar/vector reads commit after full copy to daemon memory. Splice to pipe (device O_NONBLOCK)
needs `ceil(message length / PIPE_BUF)` free pipe slots and commits after full insertion. Commit marks
ordinary requests `Sent`, queues needed interrupts and dequeues delivered interrupts/forgets (one unique per forget message).
Copy faults (`EFAULT` even after a prefix) or too few slots (`EIO`) preserve queue order and forget interleaving counter.

Pipe-to-device splice reserves pipe, snapshots available bytes up to requested length (including live
vmsplice data), then writes. Header-length mismatch gives `EINVAL` before consumption.

### Notifications

- INVAL_INODE expires attributes on a known node (`ENOENT` if absent). Negative offset stops there.
  Otherwise revoke overlapping mapped pages in every mm, through EOF for a nonpositive length.
- INVAL_ENTRY and DELETE check name length (≤1024) and terminating NUL. INVAL_ENTRY with EXPIRE_ONLY
  stales parent attributes and clears lookup deadline/syscall token (`ENOENT` if parent/entry missing).
  Open descriptions keep dentry and proc-fd path. Next walk requests LOOKUP. Ignore other flag bits.
  Ordinary invalidation and DELETE forget name, stale known parent attributes and disconnect matching
  open descriptions. DELETE consumes child ID but acts on parent/name.
- STORE checks payload length, offset addition and node identity, extending cached size as needed. With
  live backing, nonempty STORE advances generation, fills full cold pages and complete EOF tails, updates
  partial materialized pages' slices and tracked clean bytes, and leaves partial cold pages cold. Touching
  materialized pages invalidates overlapping Tier 1 executable translations. Zero-byte STORE skips live
  backing updates even when extending `attr.size`.
- POLL succeeds without a wake action. RETRIEVE gives `ENOSYS`, unknown codes `EINVAL`. Guest inotify events
  originate separately at syscall level.

### Walks and retries

`new_syscall` gives the thread a globally fresh token, clearing lookup errors, program copies and
capability results. Names/attributes survive to their own deadlines or through the fetching syscall
even at zero TTL. Symlink targets last one token. Walks read cached type, parent (including `..`) and target.

On miss, `need` records a `Query` and returns internal `FUSE_RETRY` (600). Components over 1024 bytes
give `ENAMETOOLONG`. On a plain-name miss `lookup_walk` batches consecutive plain names, stopping before
dot, dot-dot, empty/oversized names or other steps. One name uses `Query::Lookup`. `Query::LookupWalk`
reuses later cached children and sends one LOOKUP per miss in one service pass. Before continuing, check
kill, crossings, directory type and search permission, fetching attrs directly as needed. Ordinary walk
resumes at symlink, crossing, error or batch boundary.

LOOKUP `ENOENT` caches absence for the token, successful node ID zero supplies a negative-entry deadline.
Except `EINTR`, other errors enter per-thread `LOOKUP_ERRORS` by (parent, name) for replay. Fresh child
entries win. Enter/forget clears name error. Empty/NUL-containing READLINK targets give `EIO`.

On retry, dispatch services a wanted mapping page first (fill failure `EFAULT`, `EINTR` becomes
`ERESTARTSYS`), else `serve` takes the query. Success replays with the same token. Missing query or more
than 16,384 retries gives `EIO`.

### Node identity and eviction

`enter` rejects root ID 1 as a child (`EIO`). Known same-type IDs gain a lookup count, different types
get fresh internal IDs. Entering a known directory beneath itself gives `ELOOP` after incrementing nlookup.
Success records parent/name, attrs, recency and token, clearing cached link/unlink state. A new name
can rescue a doomed wire ID. `moved` updates nonroot files/directories unless cyclic. Even with multiple
names a node records only one parent/name.

The key `3 << 62 | id` names the node to locks, executable write exclusion, inotify and AF_UNIX. `id_of`
decodes it. The daemon's stat inode can use all 64 bits. Eviction returns the node's accumulated nlookup.

`sweep` drains removed mapping ranges before checking `SWEEP`. `in_use` retains task roots/cwds, fd nodes
(including O_PATH), distinct mms' executable/mapped image keys, live groups' FuseExe nodes, mount roots,
points and recorded dentry parents, and inotify watch keys. Holder borrow conflict re-arms SWEEP and any
full-drop request. Connection borrow conflict in `evict` returns 0 without re-arming. `evict` adds instance
roots, counted opens, live path/socket pins, I/O or directory locks/waiters and requests still in the table (including
rename's other directory and link's source), then retains their ancestors.

- Last unlink, rmdir or non-exchange last-link overwrite marks nonroot node unlinked and `doomed`, requesting
  a sweep. Use cached nlink, decremented for files, zeroed for directories. Request completion on a doomed
  node with no opens or final synthetic close can retrigger sweep.
- Remove unused doomed nodes and unused descendants leaves-first from a hash set, even below bulk threshold,
  without age sorting. New node above `sweep_at` schedules work. After doomed pass, count >16,384 triggers
  bulk trimming toward 12,288. `vm.drop_caches` 2/3 targets all unused nodes. Trim oldest-entered eligible
  leaves first.
- Bulk work sets `sweep_at = max(16384, live + max(live / 4, 4096))`. Threshold can fall as nodes go. On full
  drop, nodes held only by RELEASE/RELEASEDIR lose aliases in their recorded parent and are doomed pending
  reply. Independent pins may retain unlinked nodes until later sweeps.
- Eviction removes node, mapping registration and indices still pointing to it. Prune gone-node names and
  expired negative entries, queue counts for non-aborted connections and wake readers. Whole-instance
  collection removes tables directly.

### Permissions and metadata reads

`Conn::allows` gates even root. With allow_other, require connection user namespace or descendant. Else
real/effective/saved UIDs must all match user_id, all three GIDs group_id (kernel IDs). With
default_permissions, `Vfs::fuse_permission` checks cached attrs, requesting stale ones on retry. Callers
able to search all directories may skip attr fetch for directory search. Without default_permissions,
regular exec still needs an execute bit. Access and chdir/fchdir/chroot use ACCESS for daemon-decided
permission. Unsupported ACCESS succeeds.

Stat denial gives `EACCES`, statfs denial only `FUSE_SUPER_MAGIC` (other words zero). Stat uses instance
device, daemon inode, mapped owners and daemon block size if nonzero. STATFS supplies capacity/file counts
and sizes. Attr parsing rejects unknown file types. GETATTR/SETATTR/STATX reject type changes (`EIO`).
Birth-time statx uses opcode 52 from minor 39 without an INIT flag. Valid cached birth time suffices
unless force-sync. Dispatch outside the store snapshot and retain even results lacking birth time for
syscall replay. The STATX result mask signals birth time. ENOSYS disables STATX on this connection and
falls back to GETATTR. Older minors use GETATTR directly.

For a stale regular file opened by the daemon, `Handle::fh()` supplies `FUSE_GETATTR_FH`, even for numeric
fh zero. This reaches fstat, empty-path fd stats, proc-fd stats, copy_file_range size checks, first mmap
backing creation and fd-based attribute changes. These cached lookups can use fresh attributes.
Directory, O_PATH and synthetic opens supply no regular fh.

### Open and create

- Symlink open gives `ELOOP`, directory with write/CREAT/TRUNC `EISDIR`. Regular truncating open needs
  writable mount/superblock (`EROFS`) and adds write to permission mask. After permission checks,
  O_NOATIME requires ownership (`EPERM`), regular write needs writable mount, writing/truncating an
  executing image gives `ETXTBSY`, O_DIRECTORY needs directory. O_PATH opens a path description.
- Standalone OPEN/OPENDIR strips O_CREAT, O_EXCL and O_NOCTTY. It strips O_TRUNC unless INIT accepted
  ATOMIC_O_TRUNC. Per-opcode ENOSYS yields counted synthetic handles (fh zero, KEEP_CACHE, no release)
  for this and later opens of that kind. Non-atomic truncation follows OPEN with size SETATTR. Atomic
  truncation holds the I/O lock across OPEN and backing resize to zero.
- CREATE needs writable mount and parent write/search. Send flags less O_NOCTTY, mode and umask. DONT_MASK
  leaves permission masking to daemon. Success needs regular entry and open result. ENOSYS falls back to
  MKNOD under parent lock, then OPEN without O_TRUNC after unlock. EEXIST without O_EXCL on either path
  invalidates cached absence and retries lookup. Successful fallback reports one creation.
- OPEN and CREATE share `finish_open`. For regular handles without retained O_TRUNC, absence of
  `FOPEN_KEEP_CACHE` invalidates the inode's mapped pages across aliases. Retained truncation resizes
  backing even with KEEP_CACHE, including CREATE returning an already mapped inode.
- S_IFIFO uses FIFO table by `key(id)`, S_IFCHR uses `open_char_device` by rdev, S_IFBLK `loopdev::open`.
  Char/block give `EACCES` for MS_NODEV or non-initial superblock user namespace (SB_I_NODEV). After mount
  permission, check nonzero rdev against cgroup device BPF. FIFO/char pin across dispatch. Descriptions
  exposing FUSE nodes may pin via `OpenFile::fuse_path`. O_DIRECT on FIFO/char gives `EINVAL`, S_IFSOCK
  open `ENXIO`. Special opens skip FUSE_OPEN.

### File and directory I/O

Regular READ/WRITE split at negotiated limits and stop on short reply. Scalar staging caps at 8 MiB.
Daemon error after a completed piece may yield a partial count. READ clips excess and overlays dirty
mapped bytes. WRITE count beyond submitted length gives `EIO`. Accepted bytes update materialized backing
and clean baselines. Writes expire attrs.

`PosGuard` serializes implicit regular-file position changes and seek per description (`getdents64` has
its own path). Explicit offsets preserve position. Read counts bytes copied out. `FOPEN_STREAM`
starts ordinary I/O at zero without advancing. STREAM/NONSEEKABLE reject explicit-offset `pread`/`pwrite`
and seek (`ESPIPE`). Native AIO ignores offset on these handles and uses it on seekable ones.
An append selected by `O_APPEND` or `RWF_APPEND` uses GETATTR for EOF and holds node `io_busy`
through WRITE across opens. `RWF_NOAPPEND` suppresses the open's append flag and its EOF lookup.
RLIMIT_FSIZE cuts writes or gives SIGXFSZ and `EFBIG` at limit.

`FIONREAD` uses fd stat on live regular FUSE files and FuseSnapshot: wrapping size minus position narrowed
to signed 32 bits (may be negative past EOF). File SEEK_END sends GETATTR. DATA/HOLE tries LSEEK unless
known unsupported. Fallback: data to EOF, hole at EOF. Fallback offsets <0 or
≥EOF give `ENXIO`. Invalid whence, negative result or CUR/END overflow gives `EINVAL`.

READDIR reads one page at a time from offset zero, following the last parsed daemon offset until empty
reply. Keep inode, type, names and supplied dot entries. Empty, slashed, truncated or >1024-byte names
give `EIO`. Cache full vector per description. Guest getdents64 uses next index as d_off. Directory
SET/CUR/END/DATA/HOLE uses cached size or handle-free GETATTR as needed, never LSEEK. A successful
directory seek returning zero clears the listing.

`write_sync` sends `FUSE_FSYNC` for synchronous regular FUSE output (including sendfile, splice,
copy_file_range) unless FSYNC is known unsupported. O_SYNC/RWF_SYNC: full sync, O_DSYNC/RWF_DSYNC:
data-only. File sync writes back node before FSYNC, directory sync uses FSYNCDIR. Unsupported sync
succeeds, other errors may reach writer after bytes moved. Range copies use kernel read/write loops.

### Directory changes and Unix sockets

Mutations hold `dir_busy` across the RPC and child-entry update (`LINK` stales the source and socket bind
installs `sock_pin` after the creation helper returns). `dir_waiters` pins waiting directories.
Distinct directories proceed independently. Cross-directory rename pins both parents before waiting,
first taking `rename_busy` for directory moves (including exchange), then locking in increasing FuseId
order and rechecking ancestry. Waits observe kill/shutdown/abort. Guard drops unlock and wake waiters.

| Operation | Checks and effects |
| --- | --- |
| MKDIR, MKNOD, SYMLINK | Check dot names, existence, ro, parent write/search. MKDIR keeps permission/sticky bits. Device MKNOD checks CAP_MKNOD then cgroup ACC_MKNOD except char whiteout 0:0. Require requested type in type-specific replies. Enter child, stale parent. |
| LINK | Check destination existence and ro before mount identity (`EXDEV`). Protected hardlinks use cached attrs, ownership and mount read/write permission. Parent write/search precedes directory-source `EPERM`. Stale source on success. |
| UNLINK/RMDIR | Check dot names, trailing slash, ro, parent write/search, sticky (with default_permissions), type and mount points (`EBUSY`). Daemon decides emptiness. Drop name, stale parent/child, account for lost link. |
| Rename | Check mount identity, dot names, ro, source/destination, NOREPLACE/EXCHANGE, parent permissions/sticky, types, mount points, ancestry (cycle `EINVAL`). Flags select RENAME2 (unsupported `EINVAL`), else RENAME. Forget both names, expire affected attrs, move source. Exchange also moves other node, replacement accounts for lost link. |
| AF_UNIX bind | MKNOD with S_IFSOCK, 0777 and same umask policy. Dot names/collisions `EADDRINUSE`. Trailing slash: existing name `EADDRINUSE`, missing `ENOENT`. Live bound socket's weak `sock_pin` prevents eviction. Connect checks write permission and socket type before resolving binding by FUSE key. |

### Attributes, xattrs and privilege clearing

Chmod, chown, timestamp changes and truncation select SETATTR fields. Times distinguish omit, now and
explicit values. The request maps IDs up into the connection namespace and carries FH when supplied.
Attribute handlers enforce read-only state, mount access and, with default_permissions, local
owner/group/capability rules. Write permission can suffice to set both times to now. SETATTR under io_busy
caches the reply and uses its returned size for a size change.

Fallocate accepts zero, KEEP_SIZE, or KEEP_SIZE|PUNCH_HOLE. Unsupported mode or daemon ENOSYS gives
`EOPNOTSUPP`. A potentially growing operation checks RLIMIT_FSIZE. Success expires attributes and grows or
punches mapped backing as appropriate. Path truncate checks the requested length. For fd truncate
above RLIMIT_FSIZE, GETATTR fetches the current size under `io_busy`, using the daemon handle when
available. Only growth gives SIGXFSZ and `EFBIG`. The lock covers SETATTR as well.

Trusted xattrs require CAP_SYS_ADMIN (unauthorized read `ENODATA`, write `EPERM`). User xattrs need regular
file or directory type and mount read/write permission. Sticky directory writes also require `Cred::owns`.
Changing security.capability needs CAP_SETFCAP over the file, other security writes CAP_SYS_ADMIN. Size-zero
GET/LIST returns a length, an oversized reply to a nonzero buffer gives `ERANGE`. Values and daemon lists
pass through. Unsupported GET/LIST/SET/REMOVE each map to `EOPNOTSUPP`.

HANDLE_KILLPRIV delegates privilege clearing. Otherwise nonempty descriptor writes apply any needed mode
SETATTR and remove capabilities before WRITE. Non-atomic truncation combines size and any mode change in
SETATTR, then strips capabilities. Chown applies its mode rule and considers capability removal even for an
otherwise empty change. Write/truncate clear setuid and group-executable setgid without the relevant
CAP_FSETID. Non-directory chown clears setuid, and clears setgid for group execute or when neither group
membership nor capability preserves it. On regular files `remove_file_caps` probes capability length before
REMOVE when supported. `Node::no_sec` suppresses repeated killpriv probes after absence/removal. Explicit
capability set/remove updates the hint.

### Mappings and executable images

#### Demand paging and invalidation

Each live-file mapping's `Fill` retains its readable source description. The first creates a sparse memfd at
cached inode size (fh-aware GETATTR if needed). Opens, hard links and bind mounts of that node share
`FillPages` by file offset. Shared write permission, including mprotect upgrades, requires a writable fd.
Direct-I/O handles refuse shared mmap with `ENODEV`. Mount noexec restricts execution, and private stores
use host copy-on-write.

A fault takes io_busy and refreshes stale size with generation-checked GETATTR without recursive
invalidation. The default read window is up to 32 pages, sequential readahead up to 512. Short read-around
stores complete pages. If the faulted page is missing, `window_from` restarts there. Forward reads collect
the first page until complete, known EOF or an empty reply. Confirmed early EOF can fill the partial/empty
page without marking the whole window valid. A generation change discards an overtaken reply. Refill merges
dirty local bytes against their prior baseline.

Invalidation revokes overlapping translations in each distinct mm and expires filled ranges without waiting
for io_busy. Materialized bytes and local changes survive for reconciliation. With FUSE_AUTO_INVAL_DATA a
same-type LOOKUP, GETATTR or STATX reporting changed size or mtime after an earlier attribute reply invalidates
existing backing. Notifications and open policy can also invalidate. Shrink revokes translations before
resize. Hole punching clears affected resident bytes.

`prefault` services selected user buffers before a syscall consumes data, advances offsets or installs fds.
These include scalar/vector I/O, poll arrays, copy/splice offsets, fd pairs and socket buffers. It leaves
errors for the syscall to surface. Stateful socket and remote-memory copies can fill locally.
MAP_POPULATE/MAP_LOCKED, mlock, mlock2, mlockall, remap_file_pages, MADV_WILLNEED and MADV_POPULATE use
operation-specific range walks. Core dumps force fills for ELF-header checks and selected data pages. Cold
pages are unavailable when the dumping task holds a serving device and no non-killed task holds one for that
connection.

#### Writeback

Foreground writeback compares tracked pages in range against clean bytes, clips contiguous changed runs at
current EOF and sends forced WRITE with FUSE_WRITE_CACHE through a retained shared writer. Only acknowledged
bytes from the submitted snapshot become clean. A short foreground mapped writeback gives `EIO`, leaving
unaccepted bytes dirty. Guest stores during an RPC can differ from the acknowledged snapshot.

MS_SYNC writes changed runs in shared ranges and waits for data-only FSYNC when supported. Regular fsync and
close write back the whole inode first. Unmap/fixed replacement records removed shared ranges with write
capability for syscall-end flushing. Exec and exit flush outgoing shared ranges. Failed teardown retains a
writable Fill and dirty backing for retry.

The machine timer calls `flush_dirty` under the BKL. `vm.dirty_writeback_centisecs` defaults to 500 (5 s),
disabled at ≤0. When due, an idle ready node with a writer, tracked bytes and known size can queue one
bounded dirty run. Its `BgWriteback` holds `bg_busy` against foreground `with_io` operations (exec snapshot
reads directly). A valid reply acknowledges its prefix. A full reply can chain another run. Short or failed
replies leave data for later. Dropping the guard on completion, error, oversized removal or abort clears the
bit and wakes waiters.

#### Exec, procfs and inotify

`process::open_fuse` requires a regular executable, mount execute permission and no MS_NOEXEC. Its internal
image inode is the FUSE key. `Query::Program` opens read-only, reports the logical open, fetches size and
copies up to it into a host memfd. A short ordinary READ ends the snapshot at the actual byte count. The
temporary handle drops. The syscall caches the copy by node ID for replay, including interpreter resolution.

The `mnt_may_suid` gate requires a mount without MS_NOSUID and a caller in the connection namespace or a
descendant. Exec also checks ID mappings, group execute for setgid and no_new_privs. For eligible images,
`Query::FileCaps` fetches up to 64 bytes of security.capability. Known unsupported GETXATTR skips the
request. ENODATA/EOPNOTSUPP records absence, ERANGE becomes EINVAL, EINTR propagates. Results/errors are
cached for replay. Exec parses capability bytes in the connection user namespace. Re-exec through a matching
recorded executable can fall back to saved bytes on ENOTCONN/ENOENT/ESTALE. Parsing still needs that
namespace.

`ExeFile::fuse` records the mount, node pin, stat, block size and capability bytes alongside `ExeFile.host`.
A linked `/proc/<pid>/exe` magic link follows the node across rename/replacement. Last unlink or a missing
node with a saved host file selects OpenExe. Readlink resolves the node's path when possible and otherwise
marks the recorded path deleted. Reopen produces a FuseSnapshot with zero links. Reads/mmap use saved bytes,
stat preserves FUSE identity, and re-exec rechecks execute permission, noexec and nosuid. Write-open while
executing gives ETXTBSY, otherwise the snapshot route rejects it with ENOENT after earlier checks.

Ordinary live FUSE mmap labels carry full-width daemon inodes. Program, interpreter and reopened
`FuseSnapshot` mappings carry internal keys. Maps/smaps distinguish ordinary mappings by the source path
allocation, preserving even high-bit daemon inode numbers. They resolve image keys to cached daemon inodes
(zero if missing) and skip store deletion marking in both FUSE cases.

Inotify watches use the node key. Descriptions track parent/name and unlink state for access, modify and
close events. Namespace changes report create, link count, deletion, paired rename cookies and move-self as
applicable. Unlink/replacement updates descriptions for IN_EXCL_UNLINK. Truncate/fallocate report
modification, chmod/chown and xattr changes report attribute events, and timestamp events depend on which
times changed. `Query::Program` reports the logical open before its GETATTR and data copy (outer exec can
fetch stale attributes earlier), so a later read failure can still deliver open and close. ExecOpens reuses
matching logical opens and avoids duplicate access events across retries.

### Close, abort and collection

Regular close records the synthetic-open and `FOPEN_NOFLUSH` state, attempts whole-inode writeback, then
uses the saved result and cached FLUSH support to decide whether to send forced FLUSH. When sent, FLUSH
carries a lock owner derived from the closing fd table. Close removes the fd and reports errors. Dup
replacement, close_range, close-on-exec and last-fd-table exit ignore flush errors. Directories have no
per-close FLUSH.

Final handle drop decrements the node's open count and queues background RELEASE/RELEASEDIR for a real
handle on a usable connection. A borrow conflict defers both actions in a thread-local `Released`.
`flush_released` retries under the BKL at syscall end and exit. The TLS destructor leaks residual records to
avoid dropping non-atomic references outside the BKL.

Last attached device close normally aborts. MNT_FORCE aborts before the busy check, so even EBUSY can leave
the mount aborted. Lazy detach preserves held mounts. Mount holders include cwd/root, fds and in-transit
descriptions, mapped mounts, loop backing and live groups' executables. `Vfs::collect` removes an instance
absent from both attached and retained detached mounts. Removal drops its cache and aborts if the connection
is borrowable, otherwise it wakes both sides.

Abort clears pending, interrupt and forget queues, drops background requests, preserves completed results
and ends unanswered foreground requests with ECONNABORTED. Readers, answer and lock waiters wake. New calls
get ENOTCONN, sufficiently large device reads ENODEV, well-framed writes ENOENT and poll POLLERR.

## Dependencies (inbound / outbound)

### Inbound

- VFS, mount and syscall dispatch own walks, mounts, retry and end-of-syscall cleanup. File, pipe, poll,
  xattr and AF_UNIX dispatch route operations by node and description kind.
- MM, guest faults, remote copies, core dumps and timers request fills or writeback. Exec consumes
  snapshots. Procfs consumes image keys and mount options and lists `nodev fuse`. Inotify consumes node keys
  and syscall events.

### Outbound

- Credential/namespace and cgroup code supplies ID conversion, permission and device checks. Mount tables
  supply flags, holders and read-only state. Request waits use kernel wake objects.
- File helpers supply position guards, size limits, write exclusion and special-device dispatch. The HAL
  supplies memfds. MM supplies backing and translation invalidation. Eviction reads task, group, fd, mount
  and watch registries.

## Invariants and gotchas

- Propagate FUSE_RETRY through existence and permission checks. Finish retryable checks before mutations, or
  fill locally to preserve completed work.
- Drop borrows before waiting. Another thread can sweep or unmount meanwhile. Across a wait, retain a
  handle, path pin, guard, request reference or scanned holder. Recheck node existence after an RPC before
  indexing.
- A path pin follows its description, including open_tree and O_PATH in transit over AF_UNIX. Node eviction
  and mount collection scan different holders. Ancestry checks, getcwd and proc-exe depend on acyclic
  parents.

## Confirmed bugs / technical debt

- POSIX, OFD and flock locks are local. The guest lacks fuseblk and fusectl. The client lacks protocol
  IOCTL, POLL, COPY_FILE_RANGE, TMPFILE, READDIRPLUS and notify RETRIEVE.
- First getdents64 reads the complete directory before returning entries. Memory and initial latency grow
  with the listing.
- READDIR parsing silently ignores an incomplete trailing header (<24 bytes), leaves the next offset
  unchanged on a nonempty reply with no complete record, and advances by padded record length without
  verifying trailing padding bytes exist.
- Zero-byte `STORE` with an offset past cached EOF extends `attr.size` while the `size > 0` guard skips
  resizing live mapped backing, leaving existing mappings at the old EOF.

## Open questions

- Can normal teardown reach the borrow conflicts where device drop skips its count update or instance
  removal wakes waiters without setting the abort flag?
- Would READDIRPLUS reduce lookup traffic enough to justify its lookup accounting?

## To verify

- Compare forced/interrupt waits, forget interleaving and insufficient splice capacity against
  a native Linux 6.12 daemon trace.
- Compare shared direct-I/O mapping refusal, short fault reads and partial cold-page STORE on Linux 6.12 with
  identical negotiated flags.
