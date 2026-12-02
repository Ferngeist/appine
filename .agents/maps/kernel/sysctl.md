# kernel/sysctl Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/sysctl.md` for the paired decision history (pre-split decisions are D16, D22 and the sysctl parts of D8, D9, D15, D21, D25, D28 and D31 in `.agents/decisions/kernel/procfs.md`).
>
> Verified: 2026-12-02 (full refresh verified against current source; 12 adversarial claims: 5 confirmed, 7 partial, 0 refuted; 4 source bugs confirmed)
>
> Maintained: 2026-12-02 (updated reserved-port bitmap writes, sysctl access probes and per-IPC-namespace mqueue bounds)

## Responsibilities

`core/kernel/src/pseudo.rs` presents the guest's sysctl tables under `/proc/sys`. It chooses the namespace for each node, supplies its mode and owner, formats values, and translates writes into kernel or namespace state. The shared procfs tree and file snapshots belong to `kernel/procfs`. Network table definitions and device configuration belong to `kernel/netns`.

### Fixed tree

`STATIC` has 133 `sys/` paths plus four separate `sysvipc/` paths. The fixed directories, including their parents, are `sys/`, `debug`, `dev/tty`, `fs/{inotify,mqueue}`, `kernel/{random,seccomp}`, `net/{bridge,core,ipv4/conf,ipv6/conf,unix}`, `user` and `vm`. The eight `user/max_*_namespaces` kinds are cgroup, ipc, mnt, net, pid, time, user and uts. Missing entries include `fs/file-nr`, Yama and `kernel/io_uring_{disabled,group}`. The io_uring syscalls return `ENOSYS`. The guest reports `kernel/osrelease` as `6.12.0-appine`.

## Key types

| Node | Backing state |
|---|---|
| `PseudoNode::Static(path)` | Fixed directories, global leaves, user limits and `vm/memfd_noexec`. |
| `NetStatic(path, PinnedNet)` | Six fixed leaves in the lookup task's network namespace. |
| `NetSysctl(path, PinnedNet)` | A plain `netconf::SYSCTLS` row. Each namespace stores written strings in `NetConf::sysctls`. |
| `NetConf(v6, dir, name, PinnedNet)` | Family and `ConfDir::{All, Default, Dev(ifindex)}`. Empty name identifies the directory. |
| `IpcSysctl(path, PinnedIpc)` | Pinned IPC namespace ID selects SysV tunables or POSIX mqueue limits. |
| `UtsSysctl(path, PinnedUts)` | Hostname or domain name with a separate event counter per name. |
| `PidSysctl(path, PinnedPid)` | Last PID in the lookup process's active PID namespace, independent of the proc mount. |

Pinned wrappers hold an `Rc` and compare/hash by immutable namespace ID. These nodes belong to `Fs::Proc`. Stat and readdir use `node_ino` / `ino_of` to hash the variant and fields. Static user-limit and memfd leaves keep one inode across backing namespaces.

## Public entry points

- `View` lookup/parent/name/kind, `readdir`, `stat` and `sysctl_kind` implement traversal and metadata. `open_pseudo` calls the permission and content hooks. `pollable`, `poll_event` and `has_iter` serve poll and AIO.
- `is_sysctl_write` selects gathered I/O. `pseudo::write` takes kernel state, writer TID/credentials, opener credentials, current namespaces, node, input prefix, position and count. It returns consumed bytes and next position or errno.
- The crate-visible `RECORDED` table defines modes, defaults and bounds. `recorded_value` reads a `Kernel::sysctls` override or the table default.

## Data flow / lifecycle

### Lookup and ownership

Lookup tries `STATIC` before the plain network table. Readdir combines immediate fixed and visible table children. `NET_CONF4` and `NET_CONF6` are path prefixes `sys/net/ipv4/conf/` and `sys/net/ipv6/conf/`. Under each, `netdev::conf_dirs` supplies all, default and devices. Lookup and kind check device existence. Missing-path accounting skips unknown interface names but counts unknown knobs below a normalized interface path.

Fixed net directories resolve children in the caller's current namespace even through an old cwd or dirfd after unshare/setns. Once `getdents64` starts listing a fixed net dirfd, the open description caches the generated entries. A seek to zero clears the cache, so the next listing uses the caller's current namespace. A dynamic conf directory pins its namespace for further lookup. Its parent is the shared conf root. Static IPC directories likewise pin only when resolving a scoped leaf.

### Open permissions

Directories are 0555. Recorded and plain network leaves take table modes. Other leaves are 0644 if writable and 0444 otherwise. Stat reports size zero. `ns_root_owner` maps UID and GID zero down through the network or IPC owner's user namespace, falling back to global zero independently for either unmapped ID. Static net directories use the current net owner. Generic nodes use global root via `owner_of`.

`open_pseudo`, `faccessat` and `faccessat2` use the same proc_sys_permission/test_perm rules. Access probes deny execute on regular sysctl files and deny write on read-only leaves even with `CAP_DAC_OVERRIDE`. Without `AT_EACCESS`, `Cred::for_access` adjusts filesystem IDs and capabilities. The sysctl table checks still use effective IDs. Access mode selects read, write or both. `O_TRUNC` adds write permission without changing data. `O_PATH` bypasses the ordinary open check.

| Table | Permission check |
|---|---|
| `user/max_*` | Everyone may read. A write request requires effective `CAP_SYS_RESOURCE` in the opener's own user namespace. |
| IPC | Compare effective UID to mapped stat UID, then effective or supplementary GID to mapped stat GID. Select owner, group or other bits accordingly. |
| Network | Compare against global UID/GID zero. `CAP_NET_ADMIN` in the pinned net namespace's owning user namespace also selects owner bits. Static directories use the current net owner. |
| Generic (including UTS and PID) | Compare against global UID/GID zero using the same effective IDs and supplementary groups. |

Missing bits return `EACCES` even for root. A write-open that passes permissions on a read-only mount returns `EROFS`. Unwritable sysctls have no deferred `unwritable_error`. `open_unwritable` rejects them with `EACCES`. Mode 0200 `drop_caches` denies read-capable opens. Reading its write-only fd returns `EBADF` before the internal `unreadable` guard (`EINVAL`).

For writes reaching `pseudo::write`, `mmap_min_addr` requires initial `CAP_SYS_RAWIO`, and `dmesg_restrict`, `kptr_restrict`, `tainted` and `unprivileged_bpf_disabled` require initial `CAP_SYS_ADMIN` before offset handling. `actions_logged` requires initial `CAP_SYS_ADMIN` when applying nonempty input at offset zero. A failed capability check returns `EPERM`. An empty `writev` returns after descriptor checks. `Cred::capable` checks an effective bit in the initial user namespace, `capable_here` in the caller's, and `ns_capable` walks target ancestors including the child-owner grant.

### Descriptor I/O and notifications

- Open saves credentials and usually one fresh snapshot. Unreadable leaves start empty. Memfd and failed conf generation start nonfresh. Opening an unset IPv6 `stable_secret` succeeds. A nonempty read at zero returns `EIO` until it is set.
- A zero-byte read leaves the snapshot untouched and succeeds on an unset `stable_secret`. A nonempty read/pread at zero consumes the fresh snapshot once unless an event invalidates it, then regenerates on later reads at zero using current task and opener credentials. Nonzero reads slice cached bytes. For `vm/memfd_noexec`, a nonempty read at zero samples the caller's active PID namespace. Positive-offset reads return EOF, and readv counts as one read. Positioned I/O preserves the shared position.
- `write_sysctl_iov` validates the scalar or vectored transfer up to 0x7ffff000 bytes before mutation, retaining the first page minus one byte. A tail fault fails the whole write. Successful writes reaching `write_proc` clear `fresh` on the writing description. An empty `writev` preserves freshness and returns zero after offset and descriptor-mode checks.
- `SysctlWrite::Advance` applies nonempty input at zero and advances by count even when skipping input at a nonzero offset. `Unsigned` leaves an initial write at zero (including pipe-max-size). `Ipv6Fixup` applies only at zero, returns min(count,1) and preserves position. `Bitmap` applies at any offset and advances. Static network, IPC, PID and UTS leaves use Advance.
- All sysctl files support epoll and both AIO iterator operations. Ordinary leaves report read/write readiness. UTS baseline is `POLLIN|POLLRDNORM`. A nonempty UTS sysctl write applied at zero increments the matching counter and wakes waiters, even when the name is unchanged. A successful `sethostname` or `setdomainname` does the same. Poll/epoll adds `POLLPRI|POLLERR` until reported for that open description. Reads leave the notification pending.

### Global and namespace value handlers

Numeric inputs below are decimal UTF-8 with surrounding whitespace. Bounds are inclusive. Invalid syntax, arity or range returns `EINVAL` unless specified. `netconf::parse_int` accepts an optional sign.

| Leaf under /proc/sys | Initial value | Write contract |
|---|---|---|
| `fs/aio-max-nr`, `fs/lease-break-time` | 65536 slots, 45 seconds | Full u64 including zero. Read-only `fs/aio-nr` reports live charge, initially zero. |
| `fs/inotify/{max_queued_events,max_user_instances,max_user_watches}` | 16384, 128, 1048576 | usize in 0..INT_MAX. New instances capture queue capacity. |
| `fs/mount-max`, `fs/nr_open` | 100000, 1048576 | 1..INT_MAX mounts, 64..1048576 fds. |
| `fs/pipe-max-size` | 1 MiB | 0..2^31 bytes, rounded up to a power of two with minimum 4096. |
| `kernel/threads-max` | min(physical MiB or 4096 if unknown, half host fd limit), floored at 20 | 20..0x3fffffff. Existing rlimits retain their values. |
| `kernel/pid_max` | 4194304 | `max(301, 8 × host_cpus().len())`..4194304. The first sample counts up to 64 CPUs available to the host process. Exclusive upper bound for allocation and requested TIDs. |
| `kernel/ns_last_pid` | Allocator cursor minus one | 0..pid_max. Initial namespace clamps next candidate to 2..pid_max. Child sets it to input + 1. |
| `user/max_*_namespaces` | Unwritten limit is `min(threads_max / 2, INT_MAX)` in the initial user namespace, INT_MAX in children | 0..INT_MAX. `Ucounts` reads and writes target the opener's user namespace. |
| `vm/{max_map_count,mmap_min_addr,overcommit_memory}` | 65530, 32768, 0 | Process-wide atomics. Accept 0..INT_MAX, full u64, and 0..2 respectively. Overcommit 1 skips the fork commit check. |
| `dev/tty/legacy_tiocsti` | 0 | Signed i32, nonzero reads back as 1. TIOCSTI returns `EIO` first on a hung-up tty. On a live tty, a caller lacking initial `CAP_SYS_ADMIN` gets `EIO` when injection is disabled and `EPERM` on a master or non-controlling tty when enabled. |
| `fs/{protected_symlinks,protected_hardlinks}` | Both 1 | Accept 0 or 1. |
| `kernel/{hostname,domainname}` | localhost, (none) | Strip one trailing LF, store up to 64 bytes, reject longer names. Child UTS namespaces copy names and start fresh event counters. |
| `kernel/{core_pattern,core_uses_pid,modprobe}` | core, 0, /sbin/modprobe | Pattern drops one trailing LF and truncates to 127 bytes. PID suffix converts i64 to Boolean. Modprobe stores up to 255 bytes before LF or NUL. |
| `kernel/{tainted,panic,dmesg_restrict,unprivileged_bpf_disabled}` | 0, 0, 0, 2 | OR bits 0–18 of u64 into taint. Panic records i32. Dmesg accepts 0..1. BPF accepts 0..2, changing away from 1 returns EPERM. |
| `kernel/printk` | 7, 4, 1, 7 | Require valid UTF-8 across the supplied prefix, then replace up to four leading i32 values split on ASCII whitespace. A bad first token fails, a later bad token ends the update. |
| `kernel/printk_devkmsg` | ratelimit | Match prefix on/off/ratelimit within nine bytes before LF/NUL. Total length must equal matched keyword length plus one. |
| `kernel/seccomp/actions_logged` | All available actions except allow | Split before LF/NUL on literal spaces, stop at first empty name. Unknown names or allow fail. Replace entire mask. `actions_avail` lists supported names. |
| `kernel/{msgmax,msgmnb,msgmni,sem,shmmax,shmall,shmmni}` | 8192, 16384, 32000, [32000, 1024000000, 500, 32000], U64_MAX−2^24, U64_MAX−2^24, 4096 | One u64 or exactly four whitespace-separated u64s for sem. Zero allowed. Msgmax, msgmnb and first three sem fields ≤ INT_MAX. Msgmni, shmmni and last sem field ≤ 32768. |
| `fs/mqueue/{queues_max,msg_default,msg_max,msgsize_default,msgsize_max}` | 256, 10, 10, 8192, 8192 per new IPC namespace | Counts (`msg_default`, `msg_max`) accept 1..65536. Sizes (`msgsize_default`, `msgsize_max`) accept 128..16777216 bytes. `queues_max` accepts and reads back signed i32 and uses the corresponding unsigned 32-bit count for queue creation. New queue defaults are capped by configured maxima. |

`vm/memfd_noexec` is global-root-owned, mode 0644. A nonempty read at offset zero samples the caller's active PID namespace. Positive-offset reads return EOF. Effective scope is the maximum of local and ancestor values, initially zero. A child inherits the effective scope. A write reaching the handler uses the writer's active PID namespace and credentials. It requires global effective UID zero and `CAP_SYS_ADMIN` in that namespace's owning user namespace (`EPERM`). Local scope may decrease to the effective parent floor and may never exceed 2.

At zero, `memfd_scope_input` accepts one base-zero token under 21 bytes (decimal, leading-zero octal, or hex), rejects leading plus and maps overflow to EINVAL. Leading padding includes space, tab through carriage return and byte 0xa0. The first separator after the token must be space, tab or LF. It consumes following padding and returns the consumed length. At a nonzero offset or for an empty scalar write, the handler stores the effective scope locally and advances by count. An empty `writev` returns zero after offset and descriptor-mode checks. Scope 1 defaults memfds to nonexecutable with an exec seal. Scope 2 rejects explicit executable creation with EACCES.

Read-only values include `fs/file-max` = I64_MAX, `fs/pipe-user-pages-{hard,soft}` = 0/16384, `kernel/cap_last_cap` = 40, `ngroups_max` = 65536, `sched_rr_timeslice_ms` = 100, `ostype` = Linux and `version` = `#1 SMP PREEMPT appine`. In `kernel/random`, `entropy_avail` and `poolsize` are 256. `boot_id` is fixed per boot and `uuid` is generated per content snapshot.

### Recorded limits

The private `recorded` helper looks up a `RECORDED` row by path. All 42 rows use the signed decimal parser. Modes are 0644 except for `drop_caches` (0200) and both mmap randomization settings (0600). Parent directories are relative to `/proc/sys`. I is INT_MAX, L is I64_MAX and H is floor(L / 250).

| Inclusive write range | Leaf and default |
|---|---|
| I32_MIN..I | `debug/exception-trace` 0, `kernel/core_pipe_limit` 0, `kernel/panic_on_oops` 0, `kernel/perf_event_mlock_kb` 516, `kernel/perf_event_paranoid` 2, `kernel/randomize_va_space` 0, `kernel/sysrq` 1, `vm/dirty_writeback_centisecs` 500, `vm/overcommit_ratio` 50 |
| 0..65535 | `fs/overflowgid` 65534, `fs/overflowuid` 65534, `kernel/overflowgid` 65534, `kernel/overflowuid` 65534, `kernel/perf_event_max_contexts_per_stack` 8 |
| 0..2 | `fs/protected_fifos` 1, `fs/protected_regular` 2, `fs/suid_dumpable` 0, `kernel/kptr_restrict` 0 |
| 0..1 | `kernel/hung_task_all_cpu_backtrace` 0, `kernel/hung_task_panic` 0, `kernel/sched_schedstats` 0 |
| 0..4194304 | `kernel/hung_task_check_count` 4194304 |
| 0..H | `kernel/hung_task_check_interval_secs` 0, `kernel/hung_task_timeout_secs` 120 |
| -1..I | `kernel/hung_task_warnings` 10, `kernel/sched_rt_runtime_us` 950000 |
| 1..1 | `kernel/modules_disabled` 0 |
| 0..100 | `kernel/perf_cpu_time_max_percent` 25, `vm/dirty_background_ratio` 10, `vm/dirty_ratio` 20 |
| 1..I | `kernel/perf_event_max_sample_rate` 100000, `kernel/sched_rt_period_us` 1000000 |
| 0..655360 | `kernel/perf_event_max_stack` 127 |
| 1..L | `vm/dirty_background_bytes` 0 |
| 8192..L | `vm/dirty_bytes` 0 |
| 0..I | `vm/dirty_expire_centisecs` 3000 |
| 1..4 | `vm/drop_caches` 0 |
| 18..33 | `vm/mmap_rnd_bits` 18 |
| 11..16 | `vm/mmap_rnd_compat_bits` 11 |
| 0..31 | `vm/page-cluster` 3 |
| 0..200 | `vm/swappiness` 60 |
| 1..3000 | `vm/watermark_scale_factor` 10 |

Six recorded controls have consumers. Nonzero `debug/exception-trace` enables unhandled-exception reports (Android seeds 1 at boot). Credential, user namespace and exec transitions consult `suid_dumpable`. Sticky-directory `O_CREAT` checks consult `protected_fifos` and `protected_regular` (1 for world-writable, 2 also for group-writable, with ownership exceptions). FUSE reads `dirty_writeback_centisecs` directly, with nonpositive values disabling periodic writeback. Writing 2 or 3 to `drop_caches` requests a sweep of unused FUSE nodes at syscall completion.

### Network tables and handlers

`netconf::SYSCTLS` has 159 rows (11 core, 123 IPv4, 24 IPv6, one Unix). Only the initial net namespace exposes core/{netdev_max_backlog,rmem_default,rmem_max,wmem_default,wmem_max}. Modes are 0644 except for tcp_fastopen_key (0600), both congestion-control lists, tcp_ehash_entries and udp_hash_entries (0444). Known total host memory determines defaults for tcp_ehash_entries, tcp_max_tw_buckets and tcp_max_syn_backlog.

For non-bitmap entries, `netconf::sysctl_write` strips trailing LF/NUL and trims UTF-8 text. Decimal i64 words replace the leading slots of the old vector. Missing slots retain their values, surplus words are ignored and invalid consumed input fails atomically. `sysctl_bounds` narrows tcp_rmem (4096..INT_MAX), tcp_rto_min_us (1..INT_MAX), icmp_msgs_burst/per_sec (0..INT_MAX), fib_multipath_hash_seed (u32), tcp_backlog_ack_defer/shrink_window/plb_enabled (0..1), PLB idle/rehash rounds (0..31), cong_thresh (0..256), suspend_rto_sec (0..255), tcp_syn_linear_timeouts (0..127) and udp_child_hash_entries (0..65536).

Plain network writes reject invalid UTF-8 with `EINVAL`. For valid text, `tcp_congestion_control` accepts `reno` or `cubic` and returns `ENOENT` for other names. Each comma-separated `tcp_fastopen_key` key contains four hyphen-separated hexadecimal integers, each permitting a leading `+` within its eight-byte limit. `ipv4/ip_local_reserved_ports` uses one bitmap parser at every offset. Each item is a base-zero port or an ordered inclusive range within 0..65535. Commas and newlines separate items. A trailing comma is accepted. A newline-only write clears the set at zero and preserves it at positive offsets. Zero-length writes consume nothing. Offset zero replaces the set and positive offsets add to it. Readback lists sorted, coalesced decimal ranges. A page-limited write returns the consumed prefix so the caller can retry the remaining item. In `pseudo::sysctl_write`, IPv4 defaults to Unsigned outside its Advance list and bitmap case. IPv6 defaults to Advance outside its Unsigned list. Core uses Unsigned for txrehash and the two xfrm_aevent entries.

| Fixed net leaf | Default and write contract |
|---|---|
| `bridge/bridge-nf-call-iptables` | 1. Convert any signed i32 to Boolean. |
| `core/somaxconn` | 4096. Store 0..INT_MAX for readback. |
| `ipv4/ip_forward` | Alias of IPv4 all/forwarding, initially 0. |
| `ipv4/ip_local_port_range`, `ip_unprivileged_port_start` | 32768–60999 and 1024. Two ordered decimal ports in 1..65535, low ≥ start. Start must be in 0..65535 and ≤ low. |
| `ipv4/ping_group_range` | Initial (0,2147483647), new namespace (1,0). Two ASCII-whitespace-separated decimal IDs in 0..U32_MAX−1 must map in the writer's user namespace. Reversed guest or mapped order stores (1,0). Readback uses opener GIDs, 65534 for unmapped IDs. |

New net namespaces inherit the initial namespace's current IPv4 all/default settings. Below are the `netconf::V4` and `V6` default/device entries by initial value. IPv4 all/accept_source_route and IPv6 all/accept_dad start at zero.

| V4 default | Entries (33) |
|---|---|
| 0 | `accept_local`, `arp_accept`, `arp_announce`, `arp_filter`, `arp_ignore`, `arp_notify`, `bc_forwarding`, `bootp_relay`, `disable_policy`, `disable_xfrm`, `drop_gratuitous_arp`, `drop_unicast_in_l2_multicast`, `force_igmp_version`, `forwarding`, `ignore_routes_with_linkdown`, `log_martians`, `mc_forwarding`, `medium_id`, `promote_secondaries`, `proxy_arp`, `proxy_arp_pvlan`, `route_localnet`, `rp_filter`, `src_valid_mark`, `tag` |
| 1 | `accept_redirects`, `accept_source_route`, `arp_evict_nocarrier`, `secure_redirects`, `send_redirects`, `shared_media` |
| 10000 | `igmpv2_unsolicited_report_interval` |
| 1000 | `igmpv3_unsolicited_report_interval` |

| V6 default | Entries (62) |
|---|---|
| 1 | `accept_dad`, `accept_ra`, `accept_ra_defrtr`, `accept_ra_min_hop_limit`, `accept_ra_mtu`, `accept_ra_pinfo`, `accept_ra_rtr_pref`, `accept_redirects`, `autoconf`, `dad_transmits`, `enhanced_dad`, `ndisc_evict_nocarrier`, `router_solicitation_delay`, `suppress_frag_ndisc` |
| 0 | `accept_ra_from_local`, `accept_ra_min_lft`, `accept_ra_rt_info_max_plen`, `accept_ra_rt_info_min_plen`, `accept_source_route`, `accept_untracked_na`, `addr_gen_mode`, `disable_ipv6`, `disable_policy`, `drop_unicast_in_l2_multicast`, `drop_unsolicited_na`, `force_mld_version`, `force_tllao`, `forwarding`, `ignore_routes_with_linkdown`, `ioam6_enabled`, `keep_addr_on_down`, `mc_forwarding`, `ndisc_notify`, `ndisc_tclass`, `optimistic_dad`, `proxy_ndp`, `ra_honor_pio_life`, `ra_honor_pio_pflag`, `rpl_seg_enabled`, `seg6_enabled`, `seg6_require_hmac`, `use_oif_addrs_only`, `use_optimistic`, `use_tempaddr` |
| 64 | `hop_limit` |
| 65535 | `ioam6_id` |
| 4294967295 | `ioam6_id_wide` |
| 16 | `max_addresses` |
| 600 | `max_desync_factor` |
| 10000 | `mldv1_unsolicited_report_interval` |
| 1000 | `mldv2_unsolicited_report_interval` |
| 1280 | `mtu` |
| 1024 | `ra_defrtr_metric` |
| 3 | `regen_max_retry` |
| 2 | `regen_min_advance` |
| 60 | `router_probe_interval` |
| 4 | `router_solicitation_interval` |
| 3600 | `router_solicitation_max_interval` |
| -1 | `router_solicitations` |
| IPv6 address (unset) | `stable_secret` |
| 86400 | `temp_prefered_lft` |
| 604800 | `temp_valid_lft` |

`mc_forwarding` is read-only in each family. Numeric interface writes take one signed decimal i32 unless narrowed or widened by `netconf::check`. For IPv6 the two ra_honor_pio entries take 0..1, addr_gen_mode 0..3, ioam6_id 0..65535, ioam6_id_wide 0..U32_MAX, accept_untracked_na 0..2, ndisc_tclass 0..255, ra_defrtr_metric 1..U32_MAX and mtu 1280..INT_MAX. A device's unset IPv6 mtu reads its interface MTU, which also caps writes. `stable_secret` takes a trimmed IPv6 address. A nonempty read at zero returns `EIO` until set. Missing devices can return `ENODEV` from configuration access.

New devices inherit default values with per-entry override bits clear. IPv4 default writes propagate to existing devices without an individual override. Writing all/forwarding in either family or IPv6 all/disable_ipv6 also updates default and all devices. A `disable_ipv6` update reconciles IPv6 addresses. When the pinned namespace has a rtnetlink socket subscribed to a relevant notification group, `write_proc` takes snapshots before and after the write and sends notifications for observed changes. For IPv6 all or device forwarding and ignore_routes_with_linkdown, the position rule is Ipv6Fixup. For addr_gen_mode, ra_defrtr_metric, ioam6_enabled, ioam6_id, ioam6_id_wide and ndisc_evict_nocarrier it is Unsigned. Remaining interface writes use Advance.

## Dependencies (inbound / outbound)

### Inbound

- Procfs, open, file I/O, poll and AIO dispatch through the pseudo hooks. Clone checks threads-max independently of cgroup PID charging. PID allocation enforces pid_max. Namespace creation charges per-user counts through the ancestor chain.
- Fd-table growth/copying, RLIMIT_NOFILE and seccomp fd installation use nr_open. Pipe creation/resizing, mount propagation accounting, inotify, AIO reservation and lease breaks consult their corresponding limits.
- SysV IPC uses tunables for object limits, send/sem operations and IPC info. MM checks VMA and low-address limits. Fork checks overcommit. Memfd creation and TIOCSTI consult their switches.
- VFS and FUSE enforce link protections. Coredump, exec, credential changes and signals consume dump settings and taint. Syslog/kmsg, BPF and seccomp use logging/access policy. FUSE consumes writeback timing and cache drops.
- Bind consults privileged port start. Private-net ephemeral assignment keeps an unused host port and uses `ip_local_port_range` as its first search range when a collision requires remapping. IPv4 bridge hooks check bridge-nf-call-iptables. Routing uses forwarding and route_localnet. IPv6 address handling uses disable_ipv6, keep_addr_on_down and addr_gen_mode. AF_UNIX `socket` and `socketpair` sample `unix/max_dgram_qlen` (default 10) at creation, and datagram sockets retain it as their receive-queue limit.

### Outbound

The shared procfs view, `Cred`, namespace stores, `Ucounts`, MM atomics and HAL supply identity, storage and host defaults. `netconf` validates table writes, `netdev` applies interface updates, and seccomp and FUSE handle logging policy and cache drops.

## Invariants and gotchas

- An inode identifies a node. Its namespace pin, opener credentials and current caller can each play a different role in I/O.
- Keep registration, modes, value handlers and position rules consistent. `recorded_value` panics on unknown keys. FUSE also looks up its writeback key directly.
- Successful writes can advance without applying input. UTS snapshot refresh and poll acknowledgement use separate counters on the open description.

## Confirmed bugs / technical debt

- Hostname and domainname writes preserve arbitrary bytes. Their sysctl readback uses lossy UTF-8 conversion, so it can disagree with the same UTS name returned byte-for-byte by uname. `core_pattern` and `modprobe` also use lossy UTF-8 readback. Core-name expansion iterates the original stored pattern bytes, so the expanded name can differ from what the sysctl displays.

## Open questions

None.

## To verify

The Appine bounds above are source-verified. Exact upstream Linux 6.12 acceptance limits for aio-max-nr and lease-break-time remain an external parity check.
