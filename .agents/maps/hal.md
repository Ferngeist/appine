# hal Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/hal.md` for the paired decision history.
>
> Verified: 2026-11-23 (full verification: 10 claims checked by 2 independent verifiers across `lib.rs` and `net.rs` — 8 confirmed and 2 partial, both corrected below; no bugs found)
>
> Maintained: 2026-12-16 (targeted verification only since the full mapping; latest change: multiplex Android resolver descriptors on a lazy process-wide thread and add dup_owned, pipe_nonblock, and eventfd_nonblock helpers for display bridge)

## Responsibilities

`hal` (crate `appine-hal`, depending only on `libc`) is the host abstraction layer under the kernel
layer. It wraps the host syscalls the kernel needs, with one implementation for Android (bionic)
and Linux (glibc), the only hosts it builds for, returning raw host errnos:

- memory: anonymous and reserved mappings, file mappings, discard, hole punching and non-destructive
  madvise hints, msync, residency queries;
- files and storage: `*at` calls on the object directory, positional and plain I/O, `sendfile`
  copies, `fallocate`, the fsync family, `flock`, `ioctl`, `statvfs`, fd limits, randomness;
- host statistics: process memory usage, host meminfo, CPU set and sysfs, per-thread CPU time and
  context switches;
- waiting: `poll`/`ppoll`, `Event` (hybrid futex + eventfd), `Edges` (edge-triggered host epoll on
  one fd), `Watch` (level-triggered host epoll over many fds), `HostEpoll` (host epoll for guest
  epoll backing);
- threads and time: tid, thread names, CPU clocks, affinity, nice, ioprio, clocks, the kernel's
  timezone, a read-only `adjtimex`, and where the host mapped its vDSO and vvar pages;
- networking: nonblocking host sockets, interfaces, routes, source selection, DNS resolution;
- terminal helpers for the CLI: raw mode, a `SIGWINCH` pipe and a stop-signal pipe.

Root: `core/hal/src/lib.rs`, `core/hal/src/net.rs`, `core/hal/src/net/android_dns.rs`.

Outside the module: every policy built on these primitives (`kernel/*`); the Android-side network
callbacks and JNI (`android`); the CLI front end (`hosts/cli`).

## Key types

- `FileMapping` — `ptr` at the requested offset; `base`/`len` the host-page-aligned range actually
  mapped (what `unmap` takes).
- `MemoryUsage` (RssAnon — VmRSS before Linux 4.5 —, RssShmem, VmSwap), `MemInfo` (a subset of
  host `/proc/meminfo`), `FsStats` (statvfs; block size `f_frsize` or `f_bsize`).
- `Event` — wakes one thread from another via a hybrid atomic state word (`SYS_futex`) + eventfd
  (`EFD_CLOEXEC|EFD_NONBLOCK`): `signal`, `clear`, `is_signaled`, `wait`, `poll_with`, `fd`.
- `Edges` — a host epoll with `EPOLLIN|EPOLLOUT|EPOLLRDHUP|EPOLLET` on one fd; `take()` returns
  read/write edge booleans (several arrivals between calls fold into one).
- `Watch` — a level-triggered host epoll over many fds (raw ICMP taps), with an errors-only mode.
- `HostEpoll` — a host epoll (`EPOLL_CLOEXEC`) used by guest epolls to monitor host-backed
  descriptors in O(ready): `new`, `add`, `modify`, `remove`, `wait_now` (64-slot stack buffer with
  heap fallback), `fd`.
- `ClockWatch` — a timerfd on the host's `CLOCK_REALTIME`, armed at 2^40 s with
  `TFD_TIMER_ABSTIME|TFD_TIMER_CANCEL_ON_SET`; Linux cancels it when the wall clock is set and when
  the device resumes (`timerfd_resume`); `take()` reads `ECANCELED`, re-arms and reports a jump.
  None when the host refuses the timerfd (a seccomp policy).
- `RawMode` — `cfmakeraw` guard restoring the terminal on drop.
- `Received` (recvmsg result: length, raw address ≤ 128 bytes, control bytes, flags), `Interface`
  (name, index, flags, MTU, MAC, addresses with prefix lengths), `Route` (family, destination,
  prefix, gateway, interface, metric).

## Public entry points

- Memory: `map_anonymous(len, reserve)`, `map_inaccessible`, `unmap`, `discard`, `remove`,
  `advise`, `map_file`,
  `map_file_read_only`, `map_file_over`, `msync`, `populate`, `page_size`, `resident_pages`, `page_residency`,
  `touched_pages`, `swapped_pages`, `private_pages`, `has_private_pages`, `pagemap_readable`, `cachestat`.
- Statistics: `memory_usage`, `memory_info`, `ram_and_swap`, `host_meminfo`, `host_vmstat`,
  `host_swaps`, `statvfs`,
  `fd_limit`, `raise_fd_limit`, `host_cpus`, `cpu_sysfs`, `cpu_sysfs_readable`, `thread_cpu_clock`,
  `thread_system_ns(_self)`, `thread_ctxt_switches(_self)`, `thread_activity`.
- Files: `open_dir`, `open_at`, `stat_at`, `fstat`, `chmod_at`, `unlink_at`, `set_times_at`,
  `set_times_fd`, `read`, `write`, `pread`, `pwrite`, `fallocate`, `fadvise`, `lseek`, `copy_file`, `fsync`,
  `sync_file_range`, `syncfs`, `flock`, `ioctl`, `dup`, `dup_owned`, `pipe_nonblock`, `eventfd_nonblock`, `memfd`, `fill_random`, `drain`, `isatty`.
- Waiting and threads: `poll`, `Event`, `Edges`, `Watch`, `HostEpoll`, `ClockWatch`, `gettid`, `set_thread_name`,
  `set_thread_affinity`, `set_thread_nice`, `set_thread_ioprio`, `thread_ioprio`, `clock_gettime`,
  `clock_getres`, `timezone`, `host_vdso` (`HostVdso`), `adjtimex_query`, `RawMode`, `sigwinch_notifier`, `stop_notifier`.
- Network (`net`): `socket`, `close`, `bind`, `connect`, `listen`, `accept`, `sockname`,
  `setsockopt`, `getsockopt`, `get_ao_keys`, `get_filter`, `shutdown`, `sendmsg`, `sendmsg_iov`, `recvmsg`,
  `recvmsg_opt`, `recvmsg_iov`, `interfaces`, `routes`,
  `tx_queue_len`, `source_for`, `sockaddr`, `submit_dns`, `DNS_MAX_INFLIGHT`, `dns_query` (Linux), `preload_android_resolver` (Android).

## Data flow / lifecycle

### Errors and hosts

- Every function returns the raw host errno (`last_errno` falls back to `EIO`); the kernel wraps it
  and passes it to the guest unchanged, which is correct because both hosts number errnos as the
  guest does.
- Android and Linux share one implementation; per-host divergences are `cfg` branches: DNS
  (`android_res_nsend` vs. the host's resolv.conf servers), `adjtimex` (synthesized on Android,
  where the call is forbidden) and the errno location in signal handlers. Any other target (macOS
  included) stops at a `compile_error!`; on macOS, development goes through `scripts/dev`.

### Memory

- `map_anonymous` maps RW private anonymous memory (guest permissions live in the soft-MMU), adding
  `MAP_NORESERVE` for reservations; `map_inaccessible` maps `PROT_NONE` with `MAP_NORESERVE` (used
  only by the kernel's bug-simulation test hook).
- `map_file` maps shared or private file ranges (private mappings are always RW copy-on-write;
  only shared read-only ones are read-only), rounding the offset down to the host page (16K on some
  devices) and the length up; `map_file_read_only` serves shared read-only mappings;
  `map_file_over` maps a file shared over an existing host range with `MAP_FIXED`, replacing the
  old mapping in one step. Store shared mappings now retain a stable backing object.
- `discard` is `MADV_DONTNEED`, `remove` is `MADV_REMOVE` (the host punches the hole in the file or
  shared memory behind a writable shared mapping), and `advise` forwards non-destructive `madvise`
  hints (`MADV_NORMAL`, `MADV_RANDOM`, `MADV_SEQUENTIAL`, `MADV_WILLNEED`), all on host-page-aligned
  ranges; residency comes from `mincore` (`resident_pages`, `page_residency`)
  or `/proc/self/pagemap` (`touched_pages`, present or swapped bits — zram pages count as touched;
  `swapped_pages`, counting swapped 4K pages in bounded 64K-host-page windows;
  `private_pages` and `has_private_pages`, per-page and aggregate checks for present non-file or
  swapped pages; `pagemap_readable` selects guest write tracking when entries are unavailable), all in 4K units (pages within one 16K host page
  share a result, so `resident_pages` may count 4K pages just outside the range); `cachestat` maps
  the file in chunks to count cached pages.
- `memory_usage` reads `/proc/self/status`; `host_meminfo` copies host `/proc/meminfo` (falling
  back to `sysinfo`); `host_vmstat` and `host_swaps` return host `/proc/vmstat` and `/proc/swaps`
  when readable and not empty (None otherwise);
  long-lived fds for `/proc/self/status` and pagemap are kept in `OnceLock`s.

### Files and storage

- The store opens its object directory with `open_dir` (`O_PATH`) and addresses objects with
  `open_at` (always `O_CLOEXEC`, follows symlinks, applies the umask), `stat_at`, `chmod_at`,
  `set_times_*`, `unlink_at`; `flock` and a shared mapping of the `lock` file coordinate store users.
- `fallocate` passes the Linux `FALLOC_FL_*` mode through (a host filesystem without it answers
  `EOPNOTSUPP`). `fadvise` forwards `posix_fadvise(fd, offset, len, advice)` directly, returning the
  raw errno on non-zero return (used for best-effort `POSIX_FADV_WILLNEED` readahead).
- `memfd` makes an empty close-on-exec, non-executable host file in memory (`memfd_create` with
  `MFD_CLOEXEC | MFD_NOEXEC_SEAL`, falling back to `MFD_CLOEXEC` on `EINVAL` for pre-6.3 host
  kernels): the kernel layer's copies of FUSE files for mappings and execve and bundled-libc
  snapshots.
- `read`/`write`/`pread`/`pwrite`/`fallocate`/`copy_file`/`flock` retry `EINTR`; others do not; partial
  transfers are returned as is. `copy_file` seeks the output fd and calls `sendfile` (callers fall
  back to chunked copies on `EINVAL`/`ENOSYS`/`EOPNOTSUPP`/`EXDEV`).
- Durability: `fsync(data_only)`, `sync_file_range` (raw syscall, arm64 argument order), `syncfs`,
  `msync`.
- `raise_fd_limit` raises the soft `RLIMIT_NOFILE` at machine start (after the store is opened; the
  result is ignored and `fd_limit` re-reads the limit later); `fill_random` fills the buffer with
  the host's `getrandom` (retrying `EINTR` and short results), so it needs no fd.

### Waiting, threads, CPUs, time

- `poll` uses `ppoll` with nanosecond timeouts (seconds clamped to `i32::MAX`), uses a 16-slot stack
  `pollfd` buffer (heap fallback above 16 fds), zeroes every caller `revents` before `ppoll` so
  error returns never leave stale bits, and returns `EINTR` to the caller, which treats it as a
  wakeup.
- `Event` tracks signal and waiter state in an atomic word (`EVENT_SIGNALED`, `EVENT_FUTEX_WAIT`,
  `EVENT_FD_WAIT`, `EVENT_FD_PINNED`, `EVENT_FD_DIRTY`) paired with a lazy-use eventfd.
  `is_signaled` is an `Acquire` load with no syscall. `signal` sets `EVENT_SIGNALED` (`SeqCst`),
  wakes `SYS_futex(FUTEX_WAKE_PRIVATE, 1)` only when `EVENT_FUTEX_WAIT` is set, and writes 1 to the
  eventfd (marking `EVENT_FD_DIRTY`) only when `EVENT_FD_WAIT` or `EVENT_FD_PINNED` is set.
  `wait(timeout)` parks on the state word via `SYS_futex(FUTEX_WAIT_PRIVATE)` without touching the
  eventfd, preserves remaining time across spurious `rc == 0`/`EAGAIN` retries, and leaves
  `EVENT_SIGNALED` set. `poll_with(fds, timeout)` returns immediately (with a zero-timeout poll of
  `fds`) if already signalled, otherwise sets `EVENT_FD_WAIT`, zeroes caller `revents`, runs `ppoll`
  over a 9-slot stack `pollfd` buffer (heap fallback above 8 host fds), drains the eventfd once on
  `POLLIN`, and returns `(ready_host_fds, signaled)` without clearing `EVENT_SIGNALED`. `clear`
  drains the eventfd with a single 8-byte read only when `EVENT_FD_DIRTY` or `EVENT_FD_PINNED` is
  set and clears `EVENT_SIGNALED`; `fd()` sets `EVENT_FD_PINNED` (mirroring a pending signal to the
  eventfd) for external pollers.
- `HostEpoll` wraps `epoll_create1(EPOLL_CLOEXEC)` and exposes its raw `fd()` (readable whenever any
  registered host descriptor is ready) plus non-blocking `wait_now` into caller-supplied
  `(data, events)` slices.
- `host_cpus` snapshots the process's affinity once (first N CPUs, N = `available_parallelism`
  capped at 64; fallback `0..n`), taken at kernel creation; guest CPU i is `host_cpus()[i]`.
  `cpu_sysfs` reads host CPU sysfs files (unreadable → `None`); `cpu_sysfs_readable` checks
  directory metadata or opens and reads 1 byte on the stack without allocating the full file.
- Per-thread: `gettid`, `set_thread_name` (15 bytes), `thread_cpu_clock` (`pthread_getcpuclockid`),
  `getrusage(RUSAGE_THREAD)` for the calling thread, `/proc/self/task/<tid>/{stat,status}` for
  others; `thread_activity` gives another thread's name and whether it is running, in a host
  syscall (from `syscall`, which only the process itself can read) or else its `stat` state, for
  the BKL watchdog's reports; `set_thread_affinity`/`set_thread_nice`/`set_thread_ioprio` act on host tids and ignore
  failures (the kernel applies its own policy first: nice floor −4, RT ioprio downgraded).
- `clock_gettime`/`clock_getres` pass clock ids through; `timezone` makes the raw gettimeofday
  syscall (glibc's wrapper zeroes the timezone) and returns the kernel's `sys_tz`; `adjtimex_query`
  makes the real read-only call on Linux and synthesizes an unsynchronized state on Android.
- `host_vdso` takes the vDSO's start from `AT_SYSINFO_EHDR` and its length from the `[vdso]` line of
  `/proc/self/maps`, and the vvar start from the contiguous `[vvar*]` mappings right below it; None
  when either is missing.
- CLI: `RawMode::enter` on stdin; `sigwinch_notifier` installs a handler writing one byte to a
  nonblocking pipe, and `stop_notifier` handlers for SIGINT, SIGTERM and SIGHUP writing each
  signal's number to another (each callable once per process; the CLI calls each once). Both
  handlers keep the interrupted code's `errno`, and a failing `sigaction` closes the pipe (and
  restores the stop signals already caught).

### Networking

- Sockets are created `SOCK_NONBLOCK|SOCK_CLOEXEC` (`accept4` likewise); addresses, options and
  control bytes pass through raw (shared arm64 Linux ABI; `sockaddr` writes the Linux layout);
  `sendmsg` and `unsafe sendmsg_iov` (vectored, 64-slot stack `iovec` buffer with heap fallback)
  always add `MSG_NOSIGNAL`; `recvmsg_opt` and `unsafe recvmsg_iov` (64-slot stack `iovec` buffer
  with heap fallback) clamp the address to 128 bytes, forward caller `flags` unchanged (returning
  the full datagram length when the caller passes `MSG_TRUNC`), and skip address/control setup when
  `!need_addr` or `control_len == 0` (using a dedicated fast path when both are omitted, and a
  512-byte stack buffer for `0 < control_len <= 512` before heap fallback); `recvmsg` delegates to
  `recvmsg_opt` with `need_addr = true`;
  `getsockopt` sizes its buffer by optlen in bytes, so options whose
  optlen means something else need their own call: `get_filter` sizes `SO_GET_FILTER`'s buffer by
  its count of 8-byte instructions. `get_ao_keys` passes the search record to TCP_AO_GET_KEYS,
  bounds host storage at 1 MiB, and returns packed records, native record size and total matches.
  `accept` and `sockname` do not clamp, which is safe because only
  `AF_INET`/`AF_INET6` host sockets exist (AF_UNIX and netlink never reach the hal) and Linux caps
  the reported length at 128.
- `interfaces()` walks `getifaddrs` (one entry per name, index from `AF_PACKET` `sll_ifindex` with a
  once-per-interface `if_nametoindex` fallback when `AF_PACKET` is absent, flags from the first
  entry, MTU fixed at 65536 for loopback and 1500 otherwise, MAC from `AF_PACKET` entries,
  IPv4/IPv6 addresses with prefix lengths; no broadcast or scope), sorted by index.
- `routes()` parses host `/proc/net/route` (returning `None` when it is unreadable, as on Android)
  and optionally `/proc/net/ipv6_route` (omitting IPv6 routes if unreadable), filtering `RTF_REJECT`
  on IPv4 and `RTF_REJECT`/anycast/cache/local/multicast on IPv6; `source_for(dst)` connects a
  UDP socket and reads its local address; `tx_queue_len` reads sysfs.
- `submit_dns` on Android lazily starts one process-wide `dns-stub` thread. A bounded channel
  and `Event` wake it for submissions. It calls `android_res_nsend` on the default network
  via the same cached libandroid symbols as preload. `Event::poll_with` watches at most 128
  descriptors until the nearest 30 s deadline. `android_res_nresult` consumes a ready
  (`POLLIN`/`POLLHUP`/`POLLERR`) fd even on error. Dropping an unconsumed `QueryFd` calls
  `android_res_cancel`. Resolver errors
  reach the callback without a network fallback. On Linux each submission spawns a thread
  running `dns_query` against up to three servers from `/etc/resolv.conf`, UDP with one 3 s deadline per server
  (answers with another ID do not extend it) and ID check, TCP retry on truncation
  (length-prefixed, one deadline), `EHOSTUNREACH` without servers; a failed server moves on to
  the next. Both hosts preserve deadlines across `EINTR`.

## Dependencies (inbound / outbound)

### Inbound

- `core/kernel` throughout (mm, store, VFS, syscalls, timer thread, forwarder, raw ICMP, terminal,
  procfs, OOM); `hosts/cli` (`RawMode`, `sigwinch_notifier`, `stop_notifier`, `isatty`,
  `net::preload_android_resolver` on Android, tests).

### Outbound

- `libc` (syscalls, futex, epoll, eventfd, getifaddrs, termios, sigaction), `libandroid` loaded dynamically on Android (DNS),
  host files (`/proc/self/status`, `/proc/self/pagemap`, `/proc/meminfo`, `/proc/vmstat`,
  `/proc/swaps`, `/proc/net/route*`,
  `/proc/self/task/*`, `/sys/devices/system/cpu`, `/sys/class/net`, `/etc/resolv.conf`), Rust std
  (`available_parallelism`).

## Invariants and gotchas

- The HAL knows nothing of the BKL. Android DNS submission serializes worker creation and
  nonblocking enqueue, with resolver calls and completion callbacks outside that lock. Every function may run on any thread
  (calling-thread functions — `gettid`, `set_thread_name`, `thread_cpu_clock`, `_self` statistics —
  must run on the guest's own host thread).
- Guest pages are 4K while hosts may use 16K pages: file mappings and residency results are
  translated accordingly.
- `ioctl` is safe to call but trusts the caller's buffer size.
- `getsockopt` relies on the host reading optlen as a byte count; an option whose optlen means
  anything else (`SO_GET_FILTER`'s instruction count) needs a call of its own, or the host writes
  past the buffer.
- `net::sendmsg_iov` and `net::recvmsg_iov` are `unsafe` and require caller-validated host buffers
  that remain valid for the duration of the syscall.

## Confirmed bugs / technical debt

none

## Open questions

- Should `host_cpus` prefer big cores when the CPU quota is smaller than the affinity set?

## To verify

- Android permissions assumed by comments: `ioprio_*` allowed, `adjtimex` forbidden,
  `/proc/self/task/*` and pagemap readable, cpufreq sysfs blocked.
