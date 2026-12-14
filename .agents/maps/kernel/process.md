# kernel/process Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/process.md` for the paired decision history (also holds pre-split decisions on execve, namespaces, futexes, time, boot, and bug containment / BKL watchdog).
>
> Verified: 2026-11-27 (full mapping: 5 concerns; 17 claims checked by 1 independent verifier — 13 confirmed, 4 partial, 0 refuted, all patched; 3 confirmed bugs recorded)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: tl_sweep::EPHEMERAL_CLOSED gating ephemeral memfd sweep and Kernel::seals cleanup in post_syscall_sweeps and task exit)

## Responsibilities

`kernel/process` runs guest threads and processes inside the app's single host process: task/group
lifecycle (`clone`/`clone3`, run loop, exit, reparenting, reaping, `wait`, pgrps/sessions, pidfds,
`kcmp`), the BKL and borrow checking, syscall dispatch and sweeps, the no-BKL fast path, unified
wait/wake-up, host `Machine` stats/signals/waits/host-truncation sync, host-thread scheduling, and
remaining process-wide calls in `syscall/misc.rs` (CPU accounting, rusage/rlimits, `prctl`,
`personality`, host/domain names, `sysinfo`, `getcpu`, `getrandom`).

Root: `core/kernel/src/task.rs`, `process.rs`, `kernel.rs` (except `kernel/boot`'s `INIT`,
`kernel/time`'s `stop_checks`/`resume_checks`, `kernel/bug`'s `Hold*`/`Entry`/`Doing`/`doing`/
`done`, `kernel/pipe`'s fast-pipe sync/gate and watch mask), `cell.rs`, `syscall/proc.rs` (except
execve/unshare), `syscall/fast.rs` (except futex and pipe),
`machine.rs` (except `kernel/boot` lifecycle, `kernel/time`'s `timers`, `kernel/bug`'s
`take_kills`/`stall`), `syscall/sched.rs`, `syscall/mod.rs` dispatcher (except `kernel/signal`'s
restart/ENOSYS, `kernel/time` time helpers, `kernel/bug`'s `TEST_SYSCALL`), and `syscall/misc.rs`'s
process-wide calls (excluding `kernel/time`, `kernel/boot`, `kernel/signal`, `kernel/futex`,
`kernel/ns`; `membarrier`/`umask`/cap-seccomp prctls live in `kernel/mmu`/`kernel/vfs`/`kernel/cred`).

## Key types

### Tasks and processes

- `Task` — per-thread state: `tid` (`Cell`, changed by non-leader execve), `serial`/`tgid`/`start_ticks`/`cred`, signals (+ `saved_sigmask`), lifecycle/stop/exit/vfork/`no_new_privs`, `syscall` (`SYSCALLS` seq+nr), CPU/ctxt bases (+ `cpu_prev`, `host_tid`), scheduling/uclamp/timerslack/affinity, `robust_list`, ptrace/seccomp (+ `seccomp_on`/`seccomp_allow`), `event`/`sleeping`, `pid_ns_children`/`NsProxy`, `TaskRes` (procfs `mm`/`fds`/`fs` snapshot), private `TaskState` (`mm`, `fds`, `FsContext` [root, cwd, umask, `mnt_ns`], `group`, `vfs`, `altstack`, `clear_child_tid`, `vfork_done`, `restart`, `fast_sleep`, `sem_undo`).
- `TaskSync` — 64 B-aligned lock-free `in_guest`, engine `Kicker`, atomic `KernelEntry` (syscall nr or `u64::MAX`, x0–x5, sp, pc for `/proc/<pid>/syscall`; set on sleeping fast syscalls/BKL exits, skipped on non-sleeping fast syscalls).
- `ThreadGroup` — per-process state: `tgid`/`ppid`/`parent_thread` (`real_parent`)/`pgid`/`sid`, live `threads` (leader-first), `children` (incl. zombies), exit/zombie/leader metadata (`exit_signal`, retained main-thread `cred`), stop/freeze/report flags (`stop_signal`/`stop_report`/`cont_report`/`killable`), security/mm (`dumpable`/`dumpable_root`/`mm_user_ns`, `oom_score_adj`/`oom_score_adj_min`, `personality`/`execed`/`thp_disable`/`coredump_filter`/`core`), own/children CPU + max RSS (`rss_sampled`), `child_subreaper`, `rlimits`, `pid_ns`, `cgroup`, `leader_tracer`/`exit_tracer`/`leader_seccomp`, `aio`, `ctty`/`tty_old_pgrp`, `exe`, timers, `serial`.
- Default rlimits: stack 8 MB/unlim, core 0/unlim, nofile 1024/4096, memlock 8 MB, nproc half default `threads-max`, sigpending 16384, msgqueue 819200 (charged by `kernel/ipc`), nice/rtprio 0, rest unlimited.
- `ExitStatus` (`Exited(i32)` | `Signaled { signal, pc, fault_addr, core_dumped }`), `CpuTime` (monotonic total/sys ns via `cpu_adjust`), `Rusage`, `task::pool` (<= 8 idle host threads, 5 s linger; BKL-queued jobs notify on BKL release).

### Global state, locking, waiting and the fast path

- `Kernel` — BKL globals: `tasks`, `groups`, `pid_nss`, `held_reapers`, `waiters`, limits (`pid_max`/`next_tid`/`threads_max`/`nr_open`/`mount_max`/`pipe_max_size`), `watched`, `init_ns`, `ipcs`/`ipc_dead`, `net_nss`, `cgroups`, `epoll_watches`, cached `pipe_watch_cache` + shared `pipe_watch_dirty`, `unsharing`, `host_routes`, `kills` (`kernel/bug`), shared `fast` epoch/`consoles_out`/`console_meta_epoch`/`shutting_down_flag` handles, subsystem tables.
- `Shared` — BKL `Mutex<Kernel>`, `Hold`/spinners/`stall` (`kernel/bug`), `fast` epoch, lock-free `consoles_out` (`RwLock<BTreeMap<u32, Arc<TtyOutput>>>`), `console_meta_epoch`, `shutting_down`, sharded `Futexes` (`FutexesRef`), `timers` event, `dns_answers`, `checks_idle`.
- `Bkl` (`Drop` runs release hooks), `Cx` (kernel-entry context), `cell::RefCell` (per-thread borrow-counted), `HostPoll` (re-exported from `appine_kernel`: periodic host-poll snapshot `{ listens, kills, power, processes, cpu_time_ns, changed_dirs, stats }` returned by `Machine::poll`).
- `wake`: channels `FILE`/`OTHER`/`CHILD`/`WATCHED`/`EXITED`/`LOCK`/`SIGNAL` (+ internal `OBJECTS`); `wake::Object` = addr (`wake::of`/`of_value`); `Waiter` = `(Arc<Event>, interest, Wanted)` in `Kernel::waiters`, where `Wanted` is `Any | Inline([wake::Object; 2], u8) | Many(Box<[wake::Object]>)` (0–2 objects inline without heap allocation or sorting; 3+ sorted for binary search).
- `fast::Fast` — per-thread no-BKL snapshot: `epoch`, `traced`, `paths` (`Cached`, root/cwd inos, `eaccess_cred`/`access_cred`), `tid`, global `pgid`, soft `nofile_soft`, translated `ns_tgid`/`ns_ppid`/`ns_tid`/`uid`/`euid`/`gid`/`egid`, `FastPipeFd`/`FastTtyFd`/`FastInetFd` (sharing `FdTable::pipe_epoch`), `cpu_clock`, `mm` id, `shared_maps`, `vdso` `(addr, svc)`, time-ns offsets.

## Public entry points

### Syscalls

- Lifecycle: `clone` (220), `clone3` (435), `exit` (93), `exit_group` (94), `set_tid_address` (96),
  `wait4` (260), `waitid` (95), `setsid` (157), `setpgid` (154), `getpgid` (155), `getsid` (156),
  `getpid`/`getppid`/`gettid` (172/173/178), `pidfd_open`/`getfd` (434/438), `kcmp` (272).
- Scheduling: `getpriority`/`setpriority` (141/140), `ioprio_set`/`get` (30/31),
  `sched_setparam`/`getparam` (118/121), `sched_setscheduler`/`getscheduler` (119/120),
  `sched_setaffinity`/`getaffinity` (122/123), `sched_yield` (124), `sched_get_priority_max`/`min`
  (125/126), `sched_rr_get_interval` (127), `sched_setattr`/`getattr` (274/275).
- Misc: `times` (153), `getrusage` (165), `getrlimit`/`setrlimit`/`prlimit64` (163/164/261), `prctl` (167: name, pdeathsig, child_subreaper, dumpable, no_new_privs, timerslack, timing, thp_disable, speculation_ctrl, MDWE, AUXV, memory merge, anon VMA naming; `PR_SET_MDWE` sticky per-mm once exec gain refused; `PR_GET_AUXV` copies bounded prefix returning full byte count; 3 arm64 shadow-stack status prctls return `EINVAL` without stub hit), `personality` (92), `sethostname`/`setdomainname` (161/162), `getcpu` (168), `sysinfo` (179), `getrandom` (278).

### Internal and host entry points

- Core API: `task::{start, release_mm, current}`, `process::{finish_group, finish_reported,
  tracer_released}`, `Shared::{lock, fast_changed}`, `Kernel::{open_files, open_files_matching,
  fast_changed}`, `block`/`block_for`, `Cx::{wait*, unlocked, install_fd, reserve_fd, grow_stack*}`,
  `request_wake*`, `signal_later`/`flush_signals`, `syscall::{dispatch, copy_result,
  retry_user_pages, tl_sweep}`.
- Host `Machine`: `poll`, `processes`, `cpu_time_ns`, `rootfs_stats`, `dbt_stats`, `signal`,
  `wait`/`try_wait`/`wait_or_power`, `set_routes`, `trim_memory`, `sync`, `port_mappings`, `take_listens`,
  `set_track_changed_dirs`, `take_changed_dirs`, `restore_kills`, console ops (`open`/`read`/`read_run*`/`write`/`resize`/`close`/
  `foreground*`/`cwd`/`password_input`), crate-internal `store_changed` and `truncate_host_object`.
- Sysctls/procfs: `threads-max`, `pid_max`, `ns_last_pid`, `/proc/<pid>/task/<tid>/children`.

## Data flow / lifecycle

### Tasks and host threads

- Guest threads run 1:1 on host pthreads; exited threads return to `task::pool` (<= 8 idle, 5 s) and engine `Cpu`s to spare list (<= 8).
- `thread_main` wraps `run` in `catch_unwind` (calling `kernel::done()` after; uncaught panics abort). Under BKL at start, `run` sets `CURRENT`, records `clock`/`cpu_base`/`host_tid`/`ctxt_base`, runs `sched::host_started` (re-applying nice, ioprio with reset on reuse, cgroup-clamped affinity if restricted/reused), builds `Fast`, and attaches Tier 1 `Dbt` unlocked.
- `Machine::cpu_time_ns` (`guest_cpu_time_ns`) saturating-adds `Kernel.cpu.total_ns` and live tasks' `cpu_ns` under BKL without `/proc` (excludes UI/timer CPU; exit panics may skip credit, so compare deltas).
- `Machine::rootfs_stats` (`sample_rootfs_stats`) resolves paths under one BKL via `resolve_mountpoint` (`Offline::HostStat`, keeping mount expiry): `Some(Stat)` for store/overlay, `None` for `ENOENT`/`ENOTDIR`, `EOPNOTSUPP` for guest-only nodes.
- `Machine::set_track_changed_dirs(track)` enables or disables (and clears) store changed-directory recording under BKL. `Machine::poll(track_changed_dirs, stat_paths) -> Option<HostPoll>` samples under one BKL hold (`bug::host_call`): drains `changed_dirs` when `track_changed_dirs` (else disables/clears tracking), optionally runs `sample_rootfs_stats`, reads `live_processes` and `guest_cpu_time_ns`, and drains destructive event queues (`listens`, `kills`, `power`) last so a contained panic in VFS/store work does not lose queued events. `Machine::restore_kills` prepends a drained kill batch back onto `Kernel::kills` so failed JNI conversion does not drop kills.
- `truncate_host_object` locks kernels sharing a store in `RUNNING` order (scoped threads keep TLS `HELD` distinct per kernel), runs `Mm::file_truncated` + `Mm::sync_except(None)` on affected `Mm`s, then `file.set_len(0)` before unlock.

### clone and clone3

- Global TIDs (`alloc_tid`): sequential `< Kernel::pid_max` (default `PID_MAX = 4 << 20`, writable `pid_max_min()..=PID_MAX`, `pid_max_min() = (RESERVED_PIDS + 1).max(host_cpus().len() * 8)`), wrapping to `RESERVED_PIDS` (300, or `INIT + 1` if `pid_max <= 300`). `ns_last_pid` clamps `next_tid` to `(INIT + 1)..=pid_max`. `choose_pid` validates `clone3` `set_tid` levels (`1..pid_max`, 1 for empty child pidns, `CAP_SYS_ADMIN`/`CAP_CHECKPOINT_RESTORE` in level owner, `EEXIST` if taken).
- `clone`: low 32 flag bits (`CLONE_PIDFD | CLONE_PARENT_SETTID` -> `EINVAL`). `clone3`: `64 <= size <= PAGE_SIZE` (`EINVAL` < 64, `E2BIG` > page or non-zero past 88 B), rejecting unknown flags, `CLONE_DETACHED`, `exit_signal` > 64 or with `CLONE_THREAD`/`CLONE_PARENT`, `CLONE_SIGHAND | CLONE_CLEAR_SIGHAND`, mismatched `stack`/`stack_size`, `set_tid_size > MAX_PID_NS_LEVEL`, `CLONE_PIDFD | CLONE_PARENT_SETTID` if `pidfd == ptid`, bad `CLONE_INTO_CGROUP` (`size < 88` -> `EINVAL`, non-cgroup2-dir fd -> `EBADF`). No `fork`/`vfork` on aarch64.
- Invalid combos (`EINVAL`): `CLONE_THREAD` w/o `CLONE_SIGHAND`, `CLONE_SIGHAND` w/o `CLONE_VM`, `CLONE_PIDFD | CLONE_DETACHED`, `CLONE_PARENT` from pidns init, `CLONE_THREAD` with `CLONE_NEWPID` or differing `pid_ns_children`, `CLONE_NEWIPC | CLONE_SYSVSEM`, `CLONE_NEWNS`/`CLONE_NEWUSER` with `CLONE_FS`, `CLONE_NEWUSER | CLONE_THREAD`. Cross-cgroup `CLONE_INTO_CGROUP | CLONE_THREAD` -> `EOPNOTSUPP`.
- Limits: `RLIMIT_NPROC` counts live tasks/kernel real uid across user namespaces (exempt: `ruid == 0`, `CAP_SYS_RESOURCE`, `CAP_SYS_ADMIN`); `threads_max` binds all incl. root (`EAGAIN`; default: RAM MB capped at half host fd limit, min 20, 4096 unknown; writable `20..=0x3fffffff`); cgroup `pids.max`/freezer checked pre-`choose_pid`. `Machine::spawn` skips limits.
- Address space shared (`CLONE_VM`) or quiesced/forked (`kernel/cow`); `fds`/`fs` shared or copied (`fds` capped at `nr_open`). New groups copy `ppid`/`parent_thread`/`exit_signal` from caller (caller's parent on `CLONE_PARENT`). Child CPU copies regs (`x[0] = 0`), opt stack/TLS; `CLONE_VM` w/o `CLONE_VFORK` clears `altstack`. Inherits `sigmask`, `comm`, creator `cred`, sched/uclamp/timerslack/ioprio/affinity, `no_new_privs`, `seccomp` (atomic cache), ptrace options.
- Registration: `register_pid` across pidns levels, writes `ptid`/`ctid`, installs CLOEXEC `pidfd` (`PIDFD_THREAD` on `CLONE_PIDFD | CLONE_THREAD`). `task::start` spawns/queues host thread, joins `group.threads` (plus active `group.stopped`/`stop_pending` + kick), calls `mm.add_user`, registers leader in `k.groups` and task in `k.tasks` before `cgroup::task_changed` (failure releases pid + closes pidfd). Frozen children wake to stop on entry; non-thread children join parent `children`.
- Ptrace reports `PTRACE_EVENT_FORK`/`VFORK`/`CLONE`. For `CLONE_VFORK`, parent calls `cgroup::enter_frozen`, waits via `wait_alone` (`TASK_KILLABLE`) until `vfork_done`/`killed`, clears `Task::frozen` unless group freezing, reports `PTRACE_EVENT_VFORK_DONE`; child keeps `Task::vfork` until `release_mm` so OOM skips it.

### Run loop

- Entering guest: `shared.resume_checks()`, `entry.leave()`, `in_guest = true` (`Relaxed`), `fence(SeqCst)`, `Relaxed` generation loads (pairing with `Mm::sync`/`shootdown` `SeqCst` bump-then-read; `fence(Acquire)` before `tlb_flush` on TLB change), re-attaches `Dbt` on `space` change, flushes TLB on `tlb` change, invalidates missed DBT code ranges on `code` change (once/shared `CodeSpace`).
- Non-sleeping fast syscalls stay in guest mode, skipping header and polling only `generations.code` for un-kicked Tier 1 code-only invalidations (TLB/space changes kick via `cpu->pending`).
- Execution: `PTRACE_SINGLESTEP` runs `Cpu::step` (or reports in place when `step_again` set; completed step calls `clear_exclusive()` before `ptrace::step_done`); else Tier 1 `Dbt::run` (unless HW breakpoints active) or Tier 0 `Cpu::run`.
- `Exit::Svc` tries `Fast::syscall` unlocked under `bug::catch`: `InGuest` continues; `LeftGuest` clears local `in_guest` and re-enters via header; `Fallback` sets `KernelEntry` (unless set by fast sleep), clears `in_guest` (`Release`), records `kernel::doing`, locks BKL, calls `handle`. Fast-path panics clear `in_guest`/`sleeping`, call `bug::kill`, exit.
- `handle`: checks `killed`, drains `ivau_page` (`invalidate_code` takes page 0 directly; only `ivau_page` treats 0 as unset), handles `Svc` (clearing `fast_sleep` after), `Kick` (signals), `Undefined` (`SIGILL`), `Breakpoint`/`Watchpoint`/`HwBreakpoint` (`SIGTRAP`), `Alignment`/`StackAlignment` (`SIGBUS`), `HostFault` (`bug::kill`), and `Page` faults (`kernel/mm`: CoW break, already mapped, `try_fault_in`, FUSE `fill`, past-EOF `SIGBUS`/remap, stack growth, else `page_fault_signal` `SIGSEGV`/`SIGBUS` with synthesized ESR).
- `Flow::Exec` refreshes `generations` and re-attaches `Dbt` outside BKL. `Flow::Exit` calls `ptrace::exit` if `!exit_started && !k.stopping` (sibling `PTRACE_EVENT_EXIT`) and `syscall::flush_at_exit` under BKL. `Fast::refresh` checks each handled exit (global epoch change rebuilds snapshot; fd-table epoch/identity change refreshes pipe/TTY/inet descriptors only).
- Before Tier 1 attach and on `Flow::Continue` with queued sources, `load_disk` reads candidate images unlocked, takes BKL to verify same `CodeSpace` + `DiskSource` before prewarming, then unlocks before `finish_load` drops image buffers and refreshes mtimes for validated hits past lazy-LRU interval.

### Syscall dispatch and sweeps

- Under BKL: saves `orig_x0`, `cx.grow_stack_to(sp)`, `ptrace::syscall_start`/`syscall_entry` (`NO_SYSCALL = u64::MAX` pre-sets `ENOSYS` if traced/filtered), `seccomp::check` (`Run`/`Skip`/`Restart`/`Exit`; skipped calls run `syscall_exit`, `syscall_stepped`, `forget_syscall` unless `Restart`, `signal::deliver`).
- Translates pid args (`pid_args`: invisible -> `NO_PID = 0x3fff_ffff`, negative pgids negated, `fcntl(F_SETOWN, -1)` -> `-ns.find(1)`), starts fresh FUSE token, prefaults read/write/pread/pwrite/vectored buffers into FUSE mappings, clears `mm::take_wanted`, enters `InSyscall` (`Task::syscall = (SYSCALLS seq, nr)`).
- Handler loop retries `FUSE_RETRY` from start up to 16384× (`EIO` past limit): serves `mm::take_wanted()` via `fuse::fill` (`EINTR` -> `ERESTARTSYS`, else `EFAULT`) or `vfs::fuse::serve` (recording FUSE opens in `exec_opens` + `exec_opens.retry()`). Ptrace/seccomp see one syscall. `exit`/`exit_group` (calling `ptrace::exit`) and `rt_sigreturn` return before sweeps/`Mm::sync`. Failed exec closes `exec_opens`.
- `post_syscall_sweeps` checks `tl_sweep` (`FUSE_RELEASED`/`UNIX_DEFERRED`/`VFS_RELEASED`/`EPHEMERAL_CLOSED`), `Vfs::has_sweep_work`, `Kernel::ipc_dead`, `cgroups.has_pending`, `fuse::SWEEP`, `mm::has_unmapped_fills` in one branch; when dirty, runs in order: (1) `fuse::flush_released`, (2) `unix::collect_deferred`, (3) `fuse::sweep`, (4) `mount::collect_released` (detached mounts, unlinked tmpfs, store releases, ephemeral memfd reclamation with `Kernel::seals` cleanup, closed sparse memfd sizes), (5) `Kernel::collect_ipc`, (6) `mount::sweep_overlays`, (7) `cgroup::notify_changes`.
- Drops `InSyscall`. Successful exec runs `mm.sync(&sync)` unconditionally then `exec_done` (`ptrace::exec_hw_flush`, doomed -> `signal::deliver`, else `ptrace::exec`, `syscall_exit`, `syscall_stepped`, `signal::deliver`). Normal syscalls translate result pids (`96|155|156|157|172|173|178`, `fcntl(F_GETOWN)`), call `poll::drained` on `EAGAIN`/short `read`/`write`/`sendto`/`recvfrom`, write `x[0]`, run `mm.sync(&sync)` if `mm.needs_sync()`, then `ptrace::syscall_exit` (if `exit_stop`), `syscall_stepped`, `signal::deliver`.
- `copy_result`/`retry_user_pages` fills cold FUSE output pages post-consumption without re-running (`EFAULT` on failure).

### Exit, reparenting and reaping

- `exit` sets `exit_status` (+ `leader_status` for leader); `exit_group`/fatal signals set `ThreadGroup::exiting` once, mark all threads `killed`, wake them. Idempotent `begin_exit` runs before any `PTRACE_EVENT_EXIT`, letting last live thread entering exit set `g.exiting` + `g.single_exit = true`.
- `task::exit` runs in `bug::catch`-contained stages under BKL:
  - Stage 1: core regs, `dbt_stats` (`add_stats` incl. `fast_loops`), `cpu_self` -> `k.cpu`/`group.cpu`, `leader_exit` + `leader_serial` (if leader), last-thread `sample_rss`, `release_mm` (robust list, shared-mm `clear_child_tid` zero+wake, `vfork_done` + clear `Task::vfork` + `signal_later`, `mm.remove_user`), `ptrace::tracee_exited`, `seccomp::exited` (saves `leader_no_new_privs`/`leader_seccomp`). Panic salvage `bug::catch` completes `vfork_done`/`remove_user` before `bug::kill`.
  - If `mm.has_fills()`: runs `syscall::flush_mappings` (unlock/relock BKL) so final robust/`clear_child_tid` writes hit FUSE before exit is visible.
  - Removes from `k.tasks`, `release_pid(tid)`, `futex::pi_owners_exited`, `ipc::reap_shm`, removes from `g.threads`, `cgroup::task_changed`.
  - Non-last thread: hands `parent_thread == tid` children to `alive_thread` (spliced to tail), sends `pdeathsig`, `signal::retarget`, `signal::participate_group_stop`, releases `sem_undo` if last sharer (`Rc::strong_count == 1`).
  - Last thread runs `finish_group` (each step contained): (1) release `aio`; (2) if pidns init, set `ns.dead` (`ENOMEM` future regs) + `SIGKILL` others; reparent children to nearest `child_subreaper` in same pidns level with live threads (mid-exit eligible), else non-dead pidns init, else `INIT` (`exit_signal = SIGCHLD`; bumps `fast_changed` if live child `ppid` changed; `INIT` frees zombies immediately; adopting `exit_tracer` clears it + drops dupe `trace_exits`; other non-tracer-held zombies call `hand_to_parent`); (3) `pdeathsig`; (4) `sem_undo` if last sharer; (5) `release_ctty` (session leader drops PTY -> `SIGHUP` fg pgrp, or if hung up `SIGHUP`+`SIGCONT` `tty_old_pgrp`). Pidns init with live members defers `finish_reported` via `hold_reaper` until `release_pid` sees all others reaped.
  - `finish_reported` (6–9): records `k.watched`, calls `ptrace::group_finished` (non-parent tracer holds zombie via `exit_tracer` until collected and `tracer_released` calls `hand_to_parent`), else `hand_to_parent`, `ptrace::tracer_exited`, `SIGHUP`+`SIGCONT` to newly orphaned stopped pgrps, requests `wake::CHILD` (+ `wake::WATCHED`).
  - `hand_to_parent`: missing parent/`INIT` reaps immediately; untraced `SIGCHLD` with explicit `SIG_IGN` reaps silently, `SA_NOCLDWAIT` notifies+reaps; else `zombie = Some(status)` and notifies if `exit_signal != 0`.
  - Final cleanup: `mqueue_closed` (`Rc::strong_count(&fds) <= 3` sets `fds_gone`), `task.ns = k.init_ns`, drops `(group, task)` under BKL, `fuse::flush_released`, `unix::collect` (`last || fds_gone || unix::take_deferred()` && `!unix_inflight.is_empty()`), `collect_unused`, `collect_ipc`, `cgroup::notify_changes`, `request_wake_on(wake::EXITED)`, clears `CURRENT` under BKL; `Cpu` frees unlocked.
- `wait4`/`waitid`: `wait4` rejects `pid == i32::MIN` (`ESRCH`); `waitid` supports `P_PIDFD` (leader pidfds incl. `PIDFD_THREAD`; `ECHILD` non-leader/reaped, `EAGAIN` nonblocking w/o `WNOHANG` and no event) and `WNOWAIT`. Scans `children` (target, `__WNOTHREAD`, `eligible_child` exit-signal check unless traced by caller; zombies need `want.exited`; `exit_tracer` zombies keep parent waiting), reaping zombies (adding CPU/maxrss to `child_*`, waking `wake::CHILD` for pidfd hangup), then stop/cont reports, `tracees` (ptrace-stops need no `WUNTRACED`/`__WALL`), `trace_exits`. No match -> `ECHILD`, else blocks on `wake::CHILD` (`ERESTARTSYS` on interrupt); writes via `copy_result` (`EFAULT` post-consumption).
- `pidfd_open` accepts non-leader TID with `PIDFD_THREAD` (`O_EXCL`), kept in status flags with optional `O_NONBLOCK`; `pidfd_getfd` reads named live task's fd table. Execing worker takes leader identity and retires its former thread pidfd.
- Exited leader keeps tgid registered until group reap; `leader_exit`/`leader_serial`/`leader_no_new_privs` back procfs and zombie CPU-clock reads until reap or non-leader execve.

### The BKL

- Single `Mutex<Kernel>` protecting non-atomic `Rc`/`RefCell` objects. Held for BKL exits, timer
  thread, and `Machine` calls; never held in guest code.
- Released mid-syscall only by waits and `Cx::unlocked` (`Send` closure; `Relock` re-locks BKL and
  clears `sleeping` on return/unwind). `unlocked` uses: host fd/stdio I/O, regular-file
  non-`O_APPEND` I/O (`f_pos_lock`), `fsync`/`sync`/`syncfs`/`O_SYNC`/`O_DSYNC`, regular-file and
  loop-device `sync_file_range`, `MS_SYNC` `msync`, `madvise` (`NORMAL`/`RANDOM`/`SEQUENTIAL`/
  `WILLNEED`/`POPULATE_READ`/`POPULATE_WRITE`), regular-file `copy_file_range`/`sendfile`,
  `make_private` store copy, `execve` image build, GPU render-node ops, BKL-path `sched_yield`,
  test hook.
- Acquisition: `try_lock`, else `<= (host_cpus / 2).clamp(1, 4)` spinners spin `<= 30 µs` (clock every 64 iters) reading only `Hold::held` (64 B cache-line isolated before 64 B `HoldInfo`), else `Mutex::lock` (poison accepted). Once held, `Bkl::new` closes fast-pipe admission, waits for entrants to leave, sets `held`, writes `HoldInfo` (relaxed, no clock), sets `HELD = Shared::id()`, calls `mm::defer_unmaps()`.
- Release (`Bkl::drop`): (1) `tty::has_closed()` -> `bug::catch(hang_up_closed)`; (2) `k.ipc_dead` -> `bug::catch(collect_ipc)` until clear; (3) `has_pending_wakeups()` -> `bug::catch(flush_wakeups)` (notifies `epoll_watches`, matches waiters, caps cleared `PENDING` at 1024; on panic wakes all waiters directly); (4) publishes pipe watcher mask, reopens admission, clears `held`, unlocks, clears `HELD`, calls `pool::notify_pending()`, `flush_signals()`, `mm::release_unmapped()`, `mm::spare::refill()`.
- Borrow checks: `cell::RefCell` counts per-thread borrows; `block_for` and `Cx::unlocked` assert 0 in debug and release+`borrow-check`; store also checks `bkl_holder()`.

### Fast path (`syscall::fast`)

- Runs unlocked when `!traced`, `ivau_page == 0`, `!syscall_traced`, `!stepping`, and seccomp allows (off, vDSO clock stub, or `seccomp::always_allowed`):
  - `futex`: `WAIT`/`WAKE`/`WAIT_BITSET`/`WAKE_BITSET` (non-zero bitset, `FUTEX_CLOCK_REALTIME` on `WAIT_BITSET` only, 4 B-aligned writable page; `FUTEX_PRIVATE_FLAG` skips `shared_maps` lookup, non-private requires `!in_shared_map`).
  - Scalar `read`/`write` on anon pipe (valid fd snapshot, 1 translated page), plus scalar `write` (64) and `writev` (66, `<= 8` iovecs, total `<= 4096` B copied into `MaybeUninit<u8>` stack scratch pre-gate) on writable fg PTY slave (`FastTtyFd`) when `fast_epoch`/`pipe_epoch` match, `!pipe_watched(watch_bit)`, `!stopped`, `!echoes_pending`, `!OLCUC`, `born == slave_vhangup`, `masters > 0`, and expanded output fits `OUTPUT_MAX` (signaling console `host_wake` only post-`FastPipeGate`). Kernel gate excludes BKL; per-pipe/per-`TtyOutput` try-lock serializes transfers. Edge waiters, exclusive gates, fasync, AIO polls, and wildcard `FILE` waits disable for all pipes/PTYs (`u64::MAX`); object-specific `FILE` waits (incl. `terminal::bridge`) and watched epoll objects (`EpollWatches::{by_object, exclusive_objects}`) set hashed Bloom bits so unrelated epoll fds keep fast pipe/TTY I/O enabled while watched objects and collisions fall back.
  - `ppoll` (73): no `sigmask`, `nfds <= 64` and `<= nofile_soft`, matching `fast_epoch`/`fd_epoch`, bounded non-negative timeout, and all non-negative fds in `Fast::inets` (`FastInet::poll_allowed()`) or `Fast::pipes` (`FastPipe::fast_readiness`); batches host fds via zero-timeout `appine_hal::poll` without `FastPipeGate`, returning immediately on `>= 1` ready fd or zero timeout (verifying finite timeout writability before writing `fds`) and falling back otherwise.
  - `recvfrom` (207): `len > 0`, `addr == 0`, flags subset of `MSG_DONTWAIT`, matching `fd_epoch`, and `FastInet::recv_eagain_allowed` (non-blocking or `MSG_DONTWAIT` `SOCK_STREAM`, not `O_ASYNC`/epoll-watched/`SO_RCVLOWAT`-modified/listening/`no_poll`); zero-timeout `POLLIN` host probe returns `EAGAIN` when `revents == 0`, else falls back without consuming host data or `SO_ERROR`.
  - `getpeername` (205): matching `fd_epoch` and `FastInet::getpeername_enotconn_allowed` (`SOCK_STREAM`); returns `ENOTCONN` when host `sockname(fd, true)` returns `ENOTCONN`, else falls back.
  - `nanosleep`, `clock_nanosleep` (`REALTIME`/`MONOTONIC`/`BOOTTIME`, flags `0 | TIMER_ABSTIME`; `read_timespec` uses a 16 B `MaybeUninit<u8>` stack buffer).
  - `clock_gettime` (host clocks + time-ns offsets, or own CPU clock by `ns_tid`), `clock_getres` (host clocks), `gettimeofday`.
  - `sched_yield` (clears `in_guest`, yields host thread, returns `LeftGuest`).
  - ID queries (`getpid`, `getppid`, `gettid`, `getuid`, `geteuid`, `getgid`, `getegid`) gated by `fast_epoch`.
  - `newfstatat`/`statx`/`readlinkat`/`faccessat`/`faccessat2` if `fast_epoch` matches, root is `ROOT_MOUNT` store dir, `Cached::usable`, non-empty abs or `AT_FDCWD`-rel path (read into `&mut [MaybeUninit<u8>; PATH_MAX]` without stack zero-fill; `readlinkat` tries a 256 B fast output buffer before falling back to `PATH_MAX`) staying in metadata cache across no other mount, and `cred.in_init_user_ns()`: stat/readlink enforce `CachedCred::can_search` with `eaccess_cred` on traversed dirs (falling back on non-owner ACLs/group-dependent modes); `faccessat*` use `eaccess_cred` (`AT_EACCESS`) else `access_cred = for_access()`, running for non-root credentials on owner and group-independent modes (falling back on non-owner ACLs or group-dependent modes).
- Rebuilt under BKL when `fast_epoch` advances via `fast_changed` (`chdir`/`fchdir`/`chroot`, `set_fs`, `set_cred`, mount/detach changes, `setns`, `unshare(CLONE_NEWNS)`, `execve`, `setsid`, `setpgid`, `prlimit` on `RLIMIT_NOFILE`, `uid_map`/`gid_map` writes, live child reparenting). Fallbacks leave written guest memory intact; panics kill process.
- Fast `futex` uses `Shared::futexes` sharded locks and flushes signals immediately. Early-woken timed waits (`futex` WAIT* with timeout, `nanosleep`, `clock_nanosleep`) pass `Expiry` via `TaskState::fast_sleep` to BKL fallback (untimed `futex` WAIT* omits it); `task::handle` clears `fast_sleep` unconditionally after `dispatch`.

### Waiting and waking

- Host-fd waits use `Event::poll_with` (`ppoll` on `Event` + host fds); fd-less waits use `Event::wait` (`FUTEX_WAIT_PRIVATE`). Wall-clock `Expiry` recomputes `Instant` per pass for clock jumps; relative `CLOCK_BOOTTIME` sleeps count suspend time.
- `block_for`: asserts 0 borrows, registers waiter if `interest != 0` (`Wanted::from_slice` keeps 0–2 objects inline and sorts 3+ into `Many`, setting `pipe_watch_dirty` on push and removal when `interest & wake::FILE != 0 && wanted.affects_pipe_watch_mask()`), drops BKL, waits/polls (`EINTR` -> wake), relocks BKL, clears `Event` if signaled/error/still signaled, deregisters. `Machine::wait_deadline` uses TLS `EVENT` and lazily resolves `<= 1` `Option<wake::Object>` under the existing BKL only when blocking.
- Wake requests buffer per thread in `PENDING` (ignored if `HELD == 0`). At BKL drop, `flush_wakeups` notifies `epoll_watches` and queues `signal_later` for matching channels or `FILE` waiters whose `Wanted` matches (`contains_any`, firing post-unlock). Clock jumps signal task events directly.
- Registered objects: pipes, PTYs, eventfd, timerfd, inotify, signalfd, epoll, socket queues, mqueues, seccomp notifs, klog, FUSE conns, host consoles, AIO polls. SysV IPC, group `SIGCONT`, console close, and teardown wake all channels. Signals kick `Kicker` + signal `Event`; signals blocked everywhere request `wake::SIGNAL`.
- `/proc/<pid>/stat` shows `S` while `Task::asleep()` (`sleeping && !event.is_signaled()`), turning `R` once signaled (pre-relock); host-fd/timeout wakes read `S` until relock; fast sleeps read `R` on return; `Cx::unlocked` reads `S` while unsignaled. Precedence: `Z` (incl. exited leader on process line), `t`, `T`, `S`/`R`.

### Scheduling, accounting and misc calls

- `nice`, `affinity` (<= 64 host CPUs, cgroup `cpuset.cpus`-clamped), `ioprio` (`CLONE_IO` shares `Rc<Cell<u16>>`) apply to host threads: raised nice floors at `-4` (Android UI), `SCHED_IDLE` -> nice 19, RT (`FIFO`/`RR`/`DEADLINE`) recorded only, RT I/O -> host BE. Raw guest I/O priority keeps all 10 hint bits; host calls pass class + 3-bit level. `SCHED_RESET_ON_FORK` resets RT children to `SCHED_OTHER`/0, clamps nice `>= 0`, resets `uclamp` `(0, 1024)`.
- Owner checks: `setpriority`/`sched_setaffinity` accept same euid (vs target euid/ruid) or `CAP_SYS_NICE` over target user ns; `sched_setscheduler`/`setparam`/`setattr`/`set_deadline` accept same owner or init-ns `CAP_SYS_NICE` (same to raise nice past `RLIMIT_NICE`); `ioprio_set` checks target ruid == caller euid/ruid or init-ns `CAP_SYS_NICE` (RT needs `CAP_SYS_ADMIN`/`CAP_SYS_NICE`). `PRIO_USER` translates uid in caller user ns, skipping invisible pids (`who == 0`: caller ruid for `PRIO_USER`/`ioprio_get`, root for `ioprio_set`).
- Disabled `SCHED_EXT` has priority 0–0; `sched_setscheduler`/`sched_setattr` return `EINVAL`.
- RT limits: w/o init-ns `CAP_SYS_NICE`, `set_policy` enforces target group soft `RLIMIT_RTPRIO` for `SCHED_FIFO`/`SCHED_RR` (`> 0` to change RT policy, `<= rlim` to raise; lowering allowed), checks `RLIMIT_NICE` leaving `SCHED_IDLE` for any policy (incl. RT), forbids clearing `SCHED_RESET_ON_FORK` (`EPERM`). `SCHED_DEADLINE` uses `set_deadline` (init-ns `CAP_SYS_NICE`, `1024 <= runtime <= deadline <= period`, period 0 -> deadline, no `apply_host`).
- `sched_setattr`: 48..=4096 B (`0` -> 48; out-of-range or non-zero past 56 writes 56 + `E2BIG`); `KEEP_POLICY`/`KEEP_PARAMS` match Linux 6.1; `SCHED_RESET_ON_FORK` in `policy` -> `EINVAL`; `uclamp` needs size >= 56, `<= 1024` or `u32::MAX`, `lo <= hi`. Non-deadline checks `set_policy(..., false)` before `setpriority` (`OTHER`/`BATCH` if `!keep_params`; `EACCES` -> `EPERM`), committing `t.sched` + `apply_host` only if both succeed (`keep_params` updates `SCHED_RESET_ON_FORK` only, skipping `apply_host`). `sched_getattr` always reports nice (deadline fields only for `SCHED_DEADLINE`). `sched_rr_get_interval`: 100 ms `SCHED_RR`, else 0. Guest `tpidr_el0` stays in `CpuState` (host `TPIDR_EL0` untouched).
- `getrusage` throttles RSS to 10 ms (`sample_rss_throttled`); `sample_rss_at_exec` skips anon mincore for freshly forked (`!execed && now <= start_ticks + 1`); exit unthrottled. `times`: boottime + self/children CPU ticks. `prlimit`: self, matching ruid/euid/suid & rgid/egid/sgid, or `CAP_SYS_RESOURCE` (`NOFILE` hard <= `nr_open`). `sethostname`/`setdomainname`: `CAP_SYS_ADMIN` in UTS owner, len `0..=64`. `getcpu`: lowest affinity bit (max 63), node 0. `sysinfo`: time-ns boottime (rounded up), loads, host meminfo, task count. `getrandom`: rejects `RANDOM | INSECURE`, copies 64 KiB chunks via `copy_result` (partial count on later fault). `kcmp`: `may_ptrace` both tids, compares `FILE`/`VM`/`FILES`/`FS`/`SIGHAND`/`IO`/`EPOLL_TFD` (`KCMP_SYSVSEM` always 0).

## Dependencies (inbound / outbound)

### Inbound

- `syscall/mod.rs`, `kernel/boot`, `kernel/time`, `kernel/bug`, CLI/Android hosts (`Machine`),
  `kernel/signal`, `kernel/ptrace`, `kernel/procfs`, blocking syscalls, `kernel/mmu` (`TaskSync`,
  `quiesce`), `kernel/mount` (`fast_changed`), `kernel/exec`, `kernel/ns`, `kernel/poll`,
  `kernel/tty` terminal bridge (`block_for`).

### Outbound

- `engine`/`engine/dbt` (`Cpu`, `Kicker`, `Dbt`, `DbtStats`); `kernel/bug` (`catch`, `host_call`,
  `kill*`, `report`, `fails`, `trap*`, `Hold`, `doing`/`done`); `kernel/mm`/`cow`/`hostmem`/`mmu`
  (`translate`, `fork`, `cow_break`, `file_truncated`, `defer_unmaps`/`release_unmapped`/
  `spare::refill`, `quiesce`, `sync*`, `generations`); `kernel/dbt-cache` (`read_for_load`,
  `install_loaded`, `finish_load` via `task::load_disk`); `kernel/exec`, `kernel/ns`, `kernel/futex`,
  `kernel/time`, `kernel/boot`, `kernel/vfs`, `kernel/mount`, `kernel/fuse`, `kernel/cred`
  (including dispatch of arm64 LSM syscalls 459–461),
  `kernel/cgroup`, `kernel/ipc`, `kernel/aio`, `kernel/oom`, `kernel/signal`, `kernel/ptrace`,
  `kernel/poll`, `kernel/tty`, `kernel/unix`, `appine_hal`, `std::thread`/`Mutex`.

## Invariants and gotchas

- Lock order: BKL → futex bucket lock(s) (ascending order for multi-key ops); never reverse.
  `truncate_host_object` locks kernels in `RUNNING` order on distinct host threads.
- Touch/clone/drop `Rc`/`RefCell` kernel objects (including `CURRENT` at exit) only under BKL; hold
  no `cell::RefCell` borrow across BKL release.
- Wake-ups fire post-BKL and `Event`s are level-triggered (cleared post-relock): waiters must loop
  and re-check. Zero-interest waits wake only on direct signals; `note_wake` ignores `HELD == 0`.
- Tasks leave `Kernel::tasks` and `Mm` users under BKL before freeing `Cpu` (kicks rely on this).
- `begin_exit` is idempotent before `PTRACE_EVENT_EXIT`; `exit_started` prevents duplicate
  `PTRACE_EVENT_EXIT` between `exit`/`exit_group` and `task::run`'s `Flow::Exit`.
- Fast path must never touch guest memory after clearing `in_guest` (`Mm::sync` waits only for
  in-guest threads). Single-stepped tasks must fall back (`Cpu::step` ignores `cpu->pending`).
- Mutators of creds, tids, live `ppid`, `RLIMIT_NOFILE`, mounts/cwd/root, or `uid_map`/`gid_map` must call
  `fast_changed()`; futex/clock fast paths rely on self-refresh instead of checking `fast_epoch`.
- BKL entries call `kernel::doing`/`done`; `Hold::held` stays cache-line isolated from `HoldInfo`;
  run loop calls `resume_checks` before guest code; guest times use `kernel/time`'s `timespec()`.
- `invalidate_code` accepts page 0 directly; never pass `0` as a no-op.
- Handlers may rerun on `FUSE_RETRY`: mutate nothing before last walk, prefault I/O buffers, or
  handle cold pages locally via `copy_result`/`retry_user_pages`.
- Sweep producers must set their dirty flag; no FUSE node may be held between syscalls outside
  `in_use`/handles/in-flight requests; `InSyscall` drops before stops so overlay nodes stay unpinned.
- Clear `Task::vfork` with `vfork_done`; clear `leader_serial`/`leader_no_new_privs` with
  `leader_exit` on non-leader execve.
- `sched_setattr` keeps `setpriority` independent of uncommitted `t.sched` and checks target group
  limits.

## Confirmed bugs / technical debt

- `kcmp(KCMP_SYSVSEM)` hardcodes `(0, 0)` (always 0) instead of comparing `TaskState::sem_undo`, so unrelated processes with distinct `SEM_UNDO` lists falsely compare equal.
- `syscall::sched::target` returns `Ok(None)` for zombies/leader-exited processes and `cred_of(None)` returns `Cred::root()`, so `sched_setscheduler`/`setparam`/`setattr`/`setaffinity` on a non-root user's own zombie/leader-exited process fail `EPERM` (and affinity falls back to `online_cpus()` instead of the cgroup mask).

## Open questions

- Is counting `RLIMIT_NPROC` by kernel uid across user namespaces intended?

## To verify

- Linux 6.1 comparisons from kernel knowledge rather than source (`eligible_child`, `copy_process`
  exit signals, `zap_pid_ns_processes`, `sched_setattr` keep/uclamp flags, `INIT_RLIMITS`; Starnix
  items also observed on native Linux 6.8).
