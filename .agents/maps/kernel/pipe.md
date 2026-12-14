# kernel/pipe Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/pipe.md` for the paired decision history (decisions from before the split are D31 and D54 in `.agents/decisions/kernel/vfs.md`).
>
> Verified: 2026-12-04 (full source-verified refresh; 15 adversarial claims checked: 15 confirmed, 0 partial, 0 refuted, 0 external_unverifiable)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: lock-free FastPipe::poll_state readiness mirror for BKL-free ppoll and Pipe::set_capacity sync)

## Responsibilities

`kernel/pipe` implements anonymous pipes (`pipe2`), per-inode FIFOs (`Kernel::fifos`, `open_fifo`), the BKL-free anonymous pipe fast path, and `splice`/`tee`/`vmsplice` (`fs/pipe.c`, `fs/splice.c`).

Root: `core/kernel/src/pipe.rs`; `syscall/fs.rs` (`open_fifo`, `pipe2`, `F_GETPIPE_SZ`/`F_SETPIPE_SZ`, pipe `FIONREAD`, `splice`..`Splicing`, `pipe_read_user`/`pipe_read`/`pipe_write_user`/`pipe_write`/`broken_pipe`); fast-pipe hooks in `syscall/fast.rs` (`Fast::pipe_io`, `fd_epoch`, `pipes`), `fd.rs` (`FAST_PIPE_MAX_FD`, `FastPipeFd`, `FdTable::{pipe_epoch, invalidate_pipe_fds, fast_pipes}`), and `kernel.rs` (`FastPipeSync`, `FastPipeGate`, `pipe_watch_bit`, `Kernel::{has_object_watchers, has_edge_pipe_watchers, pipe_watch_mask}`, `Shared::try_enter_fast_pipe`).

Outside: fd tables/reopens (`kernel/files`), I/O/sendfile (`kernel/fileio`), BKL/fast dispatch/waits (`kernel/process`), poll/`O_ASYNC` (`kernel/poll`), `/dev/fuse`/FUSE FIFOs (`kernel/fuse`), AF_UNIX (`kernel/unix`), `pipe-max-size` (`kernel/sysctl`), `AnonAttrs` (`kernel/vfs`).

## Key types

- `Pipe` — BKL wrapper over `core: Arc<FastPipe>` (derefs to `PipeCore`), BKL-only `vm_sources: VecDeque<Option<VmSource>>` (aligned with `slots` while `vm_slots != 0`), and BKL-only `external_sources: Vec<OwnedFd>` (non-blocking host pipe read ends attached via `attach_external_source` for host→guest clipboard paste); `Drop` clears `buf`/`slots`/`external_sources` and sets `poll_state = FAST_PIPE_DYNAMIC` under BKL even if a fast caller holds `Arc<FastPipe>`. `set_capacity` updates `capacity` and resyncs `poll_state`.
- `FastPipe` — `Sync` bridge: `kernel_id`, `lock: Mutex<()>` (`try_lock` only), `poll_state: AtomicU32` (lock-free readiness mirror for BKL-free `ppoll`: low 16 bits read events, bits 16..30 write events, bit 31 `FAST_PIPE_DYNAMIC` for FIFO/external-source/dropped pipes), `inner: UnsafeCell<PipeCore>`.
- `PipeCore` — `Send` state: `PipeBytes` (power-of-two `MaybeUninit<u8>` ring buffer), `slots: VecDeque<CoreSlot>` (`start`, `end`, `mergeable`), `vm_slots`, `reserved`, `capacity`, `readers`, `writers`, `ino`, `fifo: Option<Ino>`, `reader_opens`, `writer_opens`, `writes`/`room` (`EPOLLET`), `splicing`, `fast_atime_ns`/`fast_mtime_ns`, `has_external_source`.
- `PipeUserPage` — translated 4 KiB guest page slice (`1..=PIPE_BUF`, no wrap, single page).
- `VmSource` — live `vmsplice` source (`Weak<RefCell<Mm>>`, `page`, `PageWatch`).
- `PipeEnd` (`FileKind::Pipe`) — `pipe`, `read`/`write`, `hup_after: Option<u64>`.
- `FastPipeFd` (`fd.rs`) — cached anon pipe (`SyncWeak<FastPipe>`, `watch_bit`, `read`, `write`), `fd < 1024`.
- `FastPipeSync` / `FastPipeGate` (`kernel.rs`) — cache-line-aligned gate (`BKL_ACTIVE` MSB + fast count) and 64-bit `watch_mask` Bloom filter on `Shared`.
- `Kernel::fifos` (`BTreeMap<Ino, Weak<RefCell<Pipe>>>`) — weak per-inode FIFO table.

## Public entry points

- **Syscalls**: `pipe2`, `splice`, `tee`, `vmsplice`; `read`/`write` (63/64) fast path (`Fast::pipe_io`); `F_GETPIPE_SZ`/`F_SETPIPE_SZ` (`fcntl`); `FIONREAD` (`ioctl`).
- **Kernel-internal**: `open_fifo`, `PipeEnd::open`, `pipe_read_user`/`pipe_read`/`pipe_write_user`/`pipe_write`, `splice_reads`/`splice_writes`/`splice_into_pipe`, `wait_splice_done`, `anon_pipe_target`/`note_pipe_io_time`, `pipe::object`.

## Data flow / lifecycle

### Pipes and FIFOs

- `pipe2` accepts `O_CLOEXEC|O_NONBLOCK|O_DIRECT` (`O_DIRECT` ignored, omitted from flags; others `EINVAL`). Capacity defaults to `PIPE_CAPACITY` (64 KiB), capped at `pipe-max-size` (1 MiB) without `CAP_SYS_RESOURCE`. Assigns monotonic `ino` (`PIPE_DEV = 0xd`), creates `AnonAttrs` when VFS exists, installs both fds via the bounded installer, and rolls back on second-fd or user-`put` failure.
- `F_GETPIPE_SZ`/`F_SETPIPE_SZ` (`EBADF` on non-pipes): rounds `arg as u32` up to a power of two in `[PIPE_BUF, 1 << 31]` (`EINVAL` otherwise); growing above both `pipe-max-size` and current capacity without `CAP_SYS_RESOURCE` returns `EPERM` (shrinking/keeping allowed); shrinking below `used_slots() * PIPE_BUF` (occupied + reserved) returns `EBUSY`. Success updates `capacity`, bumps `room`, and wakes waiters.
- `open_fifo` shares one `Pipe` per inode in `Kernel::fifos` (pruning dead entries): access mode 3 `EINVAL`; `O_WRONLY|O_NONBLOCK` with `readers == 0` `ENXIO`; `O_RDONLY|O_NONBLOCK` succeeds (setting `hup_after = Some(writer_opens)` at 0 writers so `POLLHUP` waits for a writer); `O_RDWR` never waits; blocking one-ended opens wait until a peer exists or `peer_opens` changed (`ERESTARTSYS` on signal).
- `PipeEnd::open` bumps counts/`*_opens` and wakes waiters; `Drop` decrements and wakes for EOF/`EPIPE` (and clears `external_sources` on anonymous pipes when `readers` hits 0 so host writers observe `EPIPE` immediately). Writing with `readers == 0` sends `SIGPIPE` to current thread and returns `EPIPE` (or short count). Writes `<= PIPE_BUF` (4096) are atomic; larger ones may be partial. Empty reads drain already-buffered guest bytes first, then pull non-blockingly from `external_sources` (`pull_external`, pruning EOF sources), return `0` only once `writers == 0 && !has_external_sources()`, and otherwise return `EAGAIN` or wait on both `pipe::object` and `external_wait_fds()`. `FIONREAD` adds host `FIONREAD` of any `external_sources` to `bytes().len()`.
- `pipe_read_user` waits for `!splicing` and data/EOF, copies up to `IO_CHUNK` before draining (`EFAULT` consumes nothing, wakes no writers), using direct `copy_to_page` for one translated writable page when `!has_vm_sources()`, else `IoScratch` + `write_user_partial`, then calls `note_read`.
- `pipe_write_user` first tries direct `single_pipe_buffer` + `mmu.translate(READ)` + `write_user_page` when the write fits one page without blocking; otherwise uses a 256 B stack buffer for `total <= 256` (4 KiB otherwise): merges an initial `total % PIPE_BUF` prefix into the tail slot if `mergeable && end + tail <= PIPE_BUF` and it copies cleanly, then commits `PIPE_BUF` slots one by one. Faults discard the incomplete page and return committed bytes (`EFAULT` if none), flushing `pipe_arrivals` once per burst before returning or waiting.
- Prefix reads keep a slot until its last byte leaves. Freeing a slot bumps `room` when `!writable` or on a splice move, and wakes writers when `free_slots() == 0` or on a splice move. `pipe_arrivals` wakes waiters on empty-to-nonempty (`has_object_watchers`, checking `EpollWatches::has_object` with borrow-contention fallback, `!ex_gates.is_empty()`, and `waiters`), calls `poll::arrived` when appending to a non-empty pipe or writing multiple chunks with `has_edge_pipe_watchers()` (checking `edge_waiters`, `ex_gates`, `fasync`, and `EpollWatches::has_et_pipes` with borrow-contention fallback), calls `note_pipe_io_time`, and advances `writes`.

### BKL-free anonymous pipe fast path

- `FdTable::pipe_epoch` bumps on `replace_slot`, `close`, `close_on_exec`, and `close_range` when any fast fd (`Pipe`, `Pty`, or `Socket::Inet`) changes; `fast_pipes()` snapshots non-FIFO readable/writable pipes without `hup_after` for `fd < 1024`. `Fast::refresh` rebuilds `pipes` (and `ttys`/`inets`) under BKL when `fast_epoch`, `pipe_epoch`, or the `pipe_epoch` `Arc` pointer changes (`unshare(CLONE_FILES)`).
- `Shared::try_enter_fast_pipe` increments `gate` while `BKL_ACTIVE` is clear (`count < BKL_ACTIVE - 1`); `FastPipeGate::drop` decrements (`Release`). `Bkl::new` sets `BKL_ACTIVE` (`Acquire`) and spins 64 iterations before yielding until `gate == BKL_ACTIVE`. `Bkl::drop` stores `pipe_watch_mask()` — O(1) `u64::MAX` when `edge_waiters`, `ex_gates`, `fasync`, or `aio_polls` is non-empty (or on `epoll_watches` borrow contention), else cached `Kernel::pipe_watch_cache` while `!pipe_watch_dirty`, recomputing on dirty from `EpollWatches::watch_mask()` (OR of `by_object` and `exclusive_objects` keys) plus `pipe_watch_bit(obj)` for object-specific `wake::FILE` waiters (`u64::MAX` on any wildcard `FILE` waiter) — and clears `BKL_ACTIVE` (`Release`). Unrelated epoll fds no longer force `u64::MAX`.
- `Fast::pipe_io` runs scalar `read`/`write` (63/64) in `FastOutcome::InGuest`: checks `FastPipeFd` direction, `PipeUserPage::fits`, `FastPipeGate`, `!pipe_watched`, matching `fd_epoch`, live `Arc<FastPipe>`, and `cpu.translate` (`READ` for write, `WRITE` for read — CoW RO or unmapped destinations fall back). `FastPipe::with_core` checks `kernel_id`, takes `lock.try_lock()`, rejects `fifo.is_some() || splicing || vm_slots != 0 || has_external_source`, and runs `try_fast_read` (`readers > 0 && !buf.is_empty()`) or `try_fast_write` (`writers > 0 && readers > 0` and room to merge or take a slot), updating `poll_state` on commit. Any miss falls back untouched. `FastPipe::fast_readiness(read, write)` serves BKL-free `Fast::ppoll` directly from `poll_state` without taking `FastPipeGate` (synchronized on every buffer/endpoint/capacity/external-source mutation and debug-checked against BKL `poll::readiness`).
- Fast I/O stamps `wall_ns()` into `fast_atime_ns`/`fast_mtime_ns`. BKL I/O (`note_pipe_io_time`) clears the matching stamp and updates `Vfs::pipe_io_time`; anonymous `stat`/`chmod`/`chown`/`utimensat` (`anon_pipe_target`) flush `take_fast_io_time()` (`mtime_ns` updates both `mtime_ns` and `ctime_ns`) into `AnonAttrs`.

### splice, tee and vmsplice

- `splice` order: `len == 0` -> `0`; flags outside `SPLICE_F_ALL` (`MOVE|NONBLOCK|MORE|GIFT`) -> `EINVAL`; fd lookup/`O_PATH` -> `EBADF`; non-zero pipe offset -> `ESPIPE`; user offset read -> `EFAULT`; access modes -> `EBADF`; no pipe, `O_APPEND` output (including FIFOs), or `!splice_reads`/`!splice_writes` -> `EINVAL`; explicit offset on unseekable end or negative offset -> `EINVAL`.
- `splice_reads`/`splice_writes` (shared with `sendfile`): allow regular, pipe, socket, PTY, host fd, FUSE file/snapshot, `/dev/fuse`; reject dirs, eventfd, timerfd, signalfd, epoll, inotify, other anon files. Devices allow both except `/dev/null` (no read), `/dev/full` (no write), `/dev/kmsg` and `/dev/loop-control` (neither). `FileKind::Proc` reads allow all except per-process entries other than `mounts`/`mountinfo`, `fdinfo`, `ns/*`, `/proc/kmsg`; writes allow only kernfs (`sysfs`, `cgroup2`) and `/proc/sys` (`pseudo::has_iter(node, true)`).
- Pipe-to-pipe (`splice` `take=true`, `tee` `take=false`, same pipe `EINVAL`): waits for data (`pipe_wait_data`, proceeding at EOF) then room (`wait_room`, `SIGPIPE`+`EPIPE` without readers), nonblocking on `SPLICE_F_NONBLOCK` or either `O_NONBLOCK`; `splice` also calls `wait_splice_done` on `src`. On race, `tee` returns `0`; `splice` retries (`EAGAIN` if nonblocking). `Pipe::transfer` copies up to `dst.free_slots()` slots (lazy 4 KiB scratch for live `vmsplice` slots); whole moved slots keep `mergeable`, `tee`/partial moves clear it.
- Pipe-to-file waits for data (`SPLICE_F_NONBLOCK` or input `O_NONBLOCK`) and `!splicing`, holds `Splicing` across `snapshot(len)`, optional `PosGuard`, and `write_bytes_inner` (looping for regular/FUSE files so `RLIMIT_FSIZE` short writes raise `SIGXFSZ` on the next slice while returning written bytes), then calls `pipe_consume` and `write_sync`. Spliced `/dev/fuse` replies (`dev_write`) must match header `len` to supplied bytes (`EINVAL` keeps pipe bytes).
- File-to-pipe: `/dev/fuse` (`dev_read_with`) takes one request using device `O_NONBLOCK` (`EIO` if `message.len().div_ceil(PIPE_BUF) > free_slots`). Other inputs (`splice_into_pipe`) wait for room (`SPLICE_F_NONBLOCK` or output `O_NONBLOCK`), lock `PosGuard` and recheck, align regular-file slots to `file_offset % PIPE_BUF`, hold `PipeSlots` across `splice_read` (`ENOTCONN` -> `EINVAL`), and push nonmergeable slots. `splice_read` uses input `O_NONBLOCK`, except AF_UNIX `SOCK_STREAM` also honors `SPLICE_F_NONBLOCK` and pipe `O_NONBLOCK` (TCP does not).
- `tee`: flags (`EINVAL`), `len == 0` (`0`), fds/modes (`EBADF`), both-pipe/distinct (`EINVAL`). `vmsplice`: flags (`EINVAL`), fd/mode (`EBADF`), `iovecs` (`0` if total 0), pipe (`EBADF`); writes if writable (including `O_RDWR` FIFOs), reads via `pipe_read_user` otherwise, waiting unless `SPLICE_F_NONBLOCK` (ignoring pipe `O_NONBLOCK`). Write-side slices at guest page boundaries (`base % PIPE_BUF`) and stores `VmSource` + snapshot. `copy_out`/`transfer` sample live bytes while `VmSource::read` succeeds (alive unborrowed `mm`, current `PageWatch`, readable PTE, `mm.read` ok), else fall back to snapshot; unrelated unmaps keep the watch valid while OOM/`process_mrelease` discard expires it. `transfer` propagates `VmSource` and stores sampled bytes as destination fallback.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/files` / `kernel/fileio`: FIFO opens, `PipeEnd::open`, `F_GETPIPE_SZ`/`F_SETPIPE_SZ`, `FIONREAD`, `FdTable` pipe epochs/snapshots, read/write, `sendfile`.
- `kernel/process` / `kernel/poll` / `kernel/fuse` / `kernel/vfs`: `Fast::dispatch` (63/64), `Fast::refresh`, `Bkl::new`/`drop`, readiness/`EPOLLET`/`hup_after`, FUSE FIFOs & `/dev/fuse` splice, `anon_pipe_target`.

### Outbound

- `kernel/fileio` / `kernel/files`: `read_bytes_inner`, `write_bytes_inner`, `write_sync`, `PosGuard`, `IoScratch`, `IovCursor`, `iovecs`, `seekable`, `needs_pos_lock`, `note_read`, `FdTable`/`OpenFile`/`FileKind::Pipe`.
- `kernel/process` / `kernel/poll` / `kernel/signal`: `Cx::wait_object`, `request_wake_object`, `wake`, `bkl_holder`, `FastPipeGate`, `poll::arrived`, `Signal::PIPE`.
- `kernel/sysctl` / `kernel/cred` / `kernel/tty` / `kernel/vfs` / `kernel/unix` / `kernel/mm` / `kernel/mmu`: `pipe_max_size`, `CAP_SYS_RESOURCE`, `wall_ns`, `Vfs::{anon_attrs, pipe_io_time}`, `pseudo::has_iter`, `fuse::dev_read_with`, `net::recv`, `Mm::read`, `Mmu::{translate, watch_readable_page}`, `Cpu::translate`.

## Invariants and gotchas

- `PipeSlots` reserves `reserved` across unlocked `splice_read`: `free_slots()` subtracts `slots.len() + reserved`; poll's `writable()` checks only `slots.len()`.
- `Splicing` holds `splicing = true` across pipe-out writes so BKL consumers wait (`wait_splice_done`) regardless of `O_NONBLOCK` and fast callers fall back; writers do not wait.
- Off-BKL `PipeCore` access requires matching `FastPipeGate` + `lock.try_lock()` and must never block under the gate (stalls `Bkl::new`). `vm_sources` is BKL-only (`with_core` rejects `vm_slots != 0`).
- BKL paths touching anonymous pipe `AnonAttrs` must use `anon_pipe_target`; BKL I/O must clear superseded fast stamps via `note_pipe_io_time`.
- `watch_mask` Bloom false positives (~1/64 per unrelated `wake::FILE` waiter or watched epoll object) fall back safely; global watchers (`edge_waiters`, `ex_gates`, `fasync`, `aio_polls`, wildcard `FILE` waiters) force `u64::MAX`.
- `PipeUserPage` copies via raw pointers without `&[u8]`/`&mut [u8]` over guest RAM; `Fast::pipe_io` keeps `in_guest` true so `Mm::sync`/`shootdown` waits before freeing backing pages.

## Confirmed bugs / technical debt

- `pipe2` rejects `O_NOTIFICATION_PIPE` with `EINVAL` (no watch-queue notification pipes / `ENOPKG`).
- `vmsplice` does not pin guest pages: if source `Mm` exited or is mutably borrowed, the page is unreadable, or its `PageWatch` expired, readers fall back to the `vmsplice`-time snapshot and miss later writes.
- Closing a pipe end while pipe-out `splice` holds `splicing` does not wait for the splice to finish (Linux close takes the pipe lock).

## Open questions

None.
