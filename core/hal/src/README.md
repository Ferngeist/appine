# hal/src

## Overview
`lib.rs` is the crate root of `appine-hal`: thin, mostly stateless wrappers over Linux/bionic syscalls and `/proc`/`/sys` reads used by the kernel layer and the CLI host. `net.rs` (`appine_hal::net`) passes guest socket operations through to nonblocking host sockets byte for byte, since guest and host share the arm64 Linux ABI.

## Interface
- Wrappers returning `Result<_, i32>` report host errno values. The kernel layer uses the same numbering for guest errors. [lib.rs:last_errno]
- Memory: `map_anonymous`, `map_inaccessible`, `unmap`, `discard` (`MADV_DONTNEED`), `remove` (`MADV_REMOVE`), `map_file`, `map_file_over`, `map_file_read_only`, `FileMapping`, `populate`, `cachestat`, `resident_pages`, `page_residency`, `touched_pages`, `has_private_pages`, `page_size` [lib.rs:map_anonymous] [lib.rs:FileMapping].
- Files and storage: `open_dir`, `open_at`, `read`, `write`, `pread`, `pwrite`, `fallocate`, `lseek`, `copy_file`, `fsync`, `sync_file_range`, `syncfs`, `msync`, `flock`, `fstat`, `stat_at`, `set_times_at`, `set_times_fd`, `TIME_NOW`, `chmod_at`, `unlink_at`, `ioctl`, `dup`, `memfd`, `statvfs`/`FsStats`, `raise_fd_limit`, `fd_limit`, `fill_random` [lib.rs:open_at] [lib.rs:fill_random].
- Waiting: `Event` (nonblocking eventfd), `Edges` (edge-triggered epoll on one fd, for guest `EPOLLET`), `Watch` (level-triggered epoll set), `poll` [lib.rs:Event] [lib.rs:Edges] [lib.rs:Watch] [lib.rs:poll].
- Threads, CPUs, time: `host_cpus`, `cpu_sysfs`, `gettid`, `set_thread_name`, `thread_cpu_clock`, `thread_system_ns(_self)`, `thread_ctxt_switches(_self)`, `thread_activity`, `set_thread_affinity`, `set_thread_nice`, `set_thread_ioprio`, `thread_ioprio`, `clock_gettime`, `CLOCK_BOOTTIME`, `ClockWatch`, `clock_getres`, `timezone`, `host_vdso`/`HostVdso`, `adjtimex_query`, `TIMEX_SIZE` [lib.rs:host_cpus] [lib.rs:host_vdso].
- CLI terminal helpers: `isatty`, `RawMode`, `sigwinch_notifier`, `stop_notifier`, `drain` [lib.rs:RawMode] [lib.rs:stop_notifier].
- `net`: `socket`, `bind`, `connect`, `listen`, `accept`, `sockname`, `setsockopt`, `getsockopt`, `get_filter`, `sendmsg`, `recvmsg`/`Received`, `shutdown`, `close`, `interfaces`/`Interface`, `tx_queue_len`, `routes`/`Route`, `source_for`, `dns_query`, `sockaddr` [net.rs:socket] [net.rs:dns_query].

## Invariants
- Only Linux and Android targets build; anything else is a `compile_error!` [lib.rs:compile_error].
- Host sockets are always created nonblocking and close-on-exec; blocking semantics are emulated by the kernel layer [net.rs:socket].
- Socket addresses, option values and control messages use native Linux layouts rather than a separate wire encoding. [net.rs:bind] [net.rs:setsockopt] [net.rs:sendmsg]
- Memory operations have per-call ownership rules: `unmap` consumes the original mapping, `discard` requires a page-aligned live subrange, and `map_file_over` replaces a mapping not in use as other memory. [lib.rs:unmap] [lib.rs:discard] [lib.rs:map_file_over]
- `dns_query` blocks: callers must not hold locks [net.rs:dns_query].
- `sigwinch_notifier` and `stop_notifier` may each be called only once; `stop_notifier` leaves nothing installed on failure [lib.rs:sigwinch_notifier] [lib.rs:stop_notifier].
- `fill_random` uses `getrandom` and opens no fd (guest processes share the app fd table) [lib.rs:fill_random].

## Side Effects
- mmap/munmap/madvise on host memory; file I/O, sync and metadata syscalls on caller-supplied fds [lib.rs:map_anonymous] [lib.rs:fsync].
- Reads host `/proc` (`self/pagemap`, `self/status`, `meminfo`, `vmstat`, `swaps`, `self/maps`, `self/task/<tid>/*`) and `/sys/devices/system/cpu/cpu<n>/*`; `/proc/self/pagemap` and `/proc/self/status` are opened once and cached [lib.rs:has_private_pages] [lib.rs:memory_usage] [lib.rs:cpu_sysfs].
- `raise_fd_limit` raises the process `RLIMIT_NOFILE` soft limit to the hard limit [lib.rs:raise_fd_limit].
- `set_thread_name`, `set_thread_affinity`, `set_thread_nice`, `set_thread_ioprio` change host thread attributes [lib.rs:set_thread_affinity].
- `sigwinch_notifier`/`stop_notifier` install process-wide SIGWINCH or SIGINT/SIGTERM/SIGHUP handlers writing to a pipe; `RawMode` changes terminal mode until dropped [lib.rs:sigwinch_notifier] [lib.rs:RawMode].
- `dns_query`: on Android calls `android_res_nsend` (Private DNS/VPN apply); on Linux reads `/etc/resolv.conf` and queries up to three name servers over UDP, retrying over TCP on truncation [net.rs:dns_query] [net.rs:nameservers] [net.rs:query_server].
- `interfaces` uses `getifaddrs`; `routes` reads `/proc/net/route` and `/proc/net/ipv6_route` and returns `None` when unreadable (Android 10+ apps) [net.rs:interfaces] [net.rs:routes].

## Verification
- Run (from `vendor/appine`): `cargo test -p appine-hal`
