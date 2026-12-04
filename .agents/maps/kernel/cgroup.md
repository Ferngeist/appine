# kernel/cgroup Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/cgroup.md` for the paired decision history (pre-split decisions remain in `.agents/decisions/kernel/procfs.md`: D4–D6, D9, D24, D26, D37, D41 and the cgroup parts of D1–D3, D13, D25, D31 and D38).
>
> Verified: 2026-12-02 (full refresh verified against source across 15 adversarial claims: 8 confirmed including 4 source bugs, 7 partial patched, 0 refuted)
>
> Maintained: 2026-12-04 (targeted verification only since the full mapping; latest change: CGROUP_SKB probe load support and device-program type checks)

## Responsibilities

`core/kernel/src/cgroup.rs` owns cgroup v2 membership, controller policy, file lifetime and change observation.
`core/kernel/src/bpf.rs` verifies and runs device programs. `core/kernel/src/syscall/bpf.rs` exposes their guest ABI.

## Key types

- `Cgroups` holds the live ID map, allocator, observations and pending flag. A separate map retains the parent ID, name
  and enabled-controller mask of removed cgroups pinned by unreaped leaders. Each live `Cgroup` holds tree links, delegation
  mask/generations, creator and attributes, instantiated bits, values, events, peaks, freeze request and ordered device
  programs.
- `ThreadGroup::cgroup` stores membership and `ThreadGroup::frozen` the effective request. `Task::frozen` tracks
  freezer/vfork participation. `CgroupNs` holds ID, root and owner user namespace. `Writer` carries TID, PID namespace,
  visible root and current/opener credentials.
- `PseudoNode::Cgroup(id, name, generation)` denotes a file, or a directory with empty name and generation zero. `Observed`
  stores optional content, dirty/changed flags and a shared counter. `ProcEvent` records the seen and generated counts per
  open description.
- `Insn` is an eight-byte slot. `Prog` holds instructions, identity and verifier metadata. `Kernel::bpf` is a weak
  `Registry`. `FileKind::Bpf` and attachments hold strong references. `Env` supplies real UID/GID and current cgroup.

## Public entry points

| Caller’s operation | Module interface |
| --- | --- |
| Tree and attrs | `Cgroups::{get,files,has_file,mkdir,attrs_mut,file_looked_up}`, `Cgroup::attrs`, `file_mode`, `rmdir` |
| File and procfs I/O | `file`, `write`, `proc_cgroup`, `proc_cgroups`, `Cgroups::{path,is_within}` |
| Placement, affinity and freezer | `may_enter`, `pids_charge`, `effective_cpus`, `clamp_affinity`, `Cgroups::freezing`, `enter_frozen`, `task_changed` |
| Memory accounting | `memory_limits`, `memory_high_limits`, `measure_memory`, `note_memory_high_state`, `memory_event`, `oom_group` |
| Observation | `key`, `is_key`, `observe`, `observe_all`, `Cgroups::has_pending`, `notify_changes` |
| Device programs | `syscall::bpf::bpf`, `bpf::verify`, `hierarchy_allows_attach`, `effective_device_progs`, `syscall::bpf::check_device`, `bpf::{check_device,run}` |

## Data flow / lifecycle

### Tree, mounts and interface files

The real root (ID/inode 1, uid/gid 0, 0755) exposes all available controllers. Children expose their parent’s delegated set.
IDs increase without reuse. All nodes start with empty `subtree_control`. `CONTROLLERS` orders cpuset, cpu, io, memory,
hugetlb, pids, rdma, misc. Only cpuset, cpu, memory and pids are available.

Boot mounts cgroup2 read-write at `/sys/fs/cgroup` if sysfs exists. A new cgroup2 mount requires `CAP_SYS_ADMIN` over the
cgroup namespace owner, uses that namespace’s root and shares the global tree, device and initial-user-namespace superblock
owner. Mount reporting shows `nsdelegate,memory_recursiveprot`. Fsconfig accepts those flags plus `memory_localevents`,
`memory_hugetlb_accounting`, `favordynmods`. Controller handlers use fixed semantics.

#### Interface files

`FILES` defines 43 interfaces in name order. Modes below select the initial permissions and callbacks. Chmod only changes
permissions.

| Visibility | 0444 | 0644 | 0200 |
| --- | --- | --- | --- |
| Core (12) | `cgroup.controllers`, `cgroup.events`, `cgroup.stat`, `cpu.stat` | `cgroup.freeze`, `cgroup.max.depth`, `cgroup.max.descendants`, `cgroup.procs`, `cgroup.subtree_control`, `cgroup.threads`, `cgroup.type` | `cgroup.kill` |
| cpu (5) | — | `cpu.idle`, `cpu.max`, `cpu.max.burst`, `cpu.weight`, `cpu.weight.nice` | — |
| cpuset (6) | `cpuset.cpus.effective`, `cpuset.mems.effective` | `cpuset.cpus`, `cpuset.cpus.exclusive`, `cpuset.cpus.partition`, `cpuset.mems` | — |
| memory (15) | `memory.current`, `memory.events`, `memory.events.local`, `memory.stat`, `memory.swap.current`, `memory.swap.events` | `memory.high`, `memory.low`, `memory.max`, `memory.min`, `memory.oom.group`, `memory.peak`, `memory.swap.high`, `memory.swap.max`, `memory.swap.peak` | — |
| pids (5) | `pids.current`, `pids.events`, `pids.events.local`, `pids.peak` | `pids.max` | — |

#### Directory and controller lifetime

- Mkdir checks parent search, rejects `.`, `..`, child or visible interface names (`EEXIST`), then checks mount writability
  (`EROFS`) and parent write/search DAC. A newline gives `EINVAL`. New depth and descendant count must fit **every
  ancestor’s** limits (`EAGAIN`). `cgroup.max.depth` and `cgroup.max.descendants` accept `max` (default) or nonnegative i32,
  with `ERANGE` for negative and `EINVAL` for invalid/overflow. Existing children survive a reduction.
- Directories get `mode & 01777 & !umask`, initial files and directory get creator fsuid/fsgid and creation timestamps.
  Size/link count are 0/2 for a directory, 4096/1 for a file. Stat takes `attrs` before generic `owner_of`. The inode hashes
  node identity except at the real root. Traversal checks directory search. Chmod/chown check mount and caller access,
  change only the named override and ctime, and preserve node type. Reading `cgroup.kill` through a DAC-permitted read fd
  gives `EINVAL`.
- Rmdir under a cgroup directory checks mount writability and parent write/search. `cgroup::rmdir` returns `EBUSY` for the
  real root or a node with children or live members. Ordinary `rmdir("/sys/fs/cgroup")` resolves `/sys/fs` as its parent
  and returns `EACCES` on writable boot sysfs or `EROFS` on read-only sysfs. Zombies alone permit immediate removal.
  Removal marks observations dirty, drops attachments and unlinks the directory immediately. An unreaped leader keeps
  the removed links on its path available for PID accounting, statistics and procfs.
  Rmdir(file) gives `ENOTDIR`, unlink(directory) `EISDIR`, unlink(file) `EPERM`. Plain-file creation by open on a writable
  mount gives `EACCES`. An actual rename gives `EPERM` after path/flag checks.
- Controller lists use space-separated bit order. Empty `cgroup.controllers` reads a newline, empty `cgroup.subtree_control`
  zero bytes. The latter accepts ASCII-whitespace-separated `+name`/`-name` tokens, last sign per name wins.
  Unknown/malformed tokens give `EINVAL`. After stripping no-ops, unavailable enables give `ENOENT`, enabling on a non-root
  with direct live members or disabling a controller a child delegates gives `EBUSY`. The handler checks every token in
  its buffer before applying any changes.
- Enable increments the parent generation per controller and assigns newly visible files in existing children to the
  writer’s fsuid/fsgid. Later children use their creator. Core and real-root files have generation zero. Disable removes
  children’s attributes, values and instantiated bits for that controller, clears its pids or memory counters and
  watermarks, and re-clamps tasks on cpuset disable.
- `cgroup.stat` prints
  `nr_descendants nr_subsys_cpuset nr_subsys_cpu nr_subsys_memory nr_subsys_pids nr_dying_descendants nr_dying_subsys_cpuset nr_dying_subsys_cpu nr_dying_subsys_memory nr_dying_subsys_pids`
  in order. Live descendants exclude self. Live subsystem counts include self when enabled. Dying descendants count
  removed links retained for zombies. Each contributes to the dying subsystem rows for controllers enabled at removal.

#### Synthetic file I/O

Lookup tries child names first, then visible files, marking the matching file instantiated and capturing its generation.
Readdir lists visible files in table order then children in name order, without instantiation. For a file, `pseudo::gone`
checks the captured (name, generation) against `Cgroups::files`. Regeneration, writes and stat on a retired file give
`ENODEV` even after recreation. Missing directory stat gives `ENOENT`. Upstream v6.1 kernfs returns `ENODEV` when a read or
write cannot activate the node.

Open saves generated bytes (empty for `cgroup.kill`), opener credentials, freshness and poll state. At offset zero a
readable file can serve its fresh open-time bytes once if still live and its counter matches the snapshot. Later reads from
zero regenerate with opener credentials and the current reader’s namespaces. Nonzero offsets consume cached bytes, including
after retirement.

On an otherwise writable cgroup fd, a zero-length write or pwrite returns zero before cgroup dispatch and preserves
freshness. After ordinary fd/mount checks, nonempty writes check generation, visibility, root restrictions, then callback.
At the real root or the **writer’s** namespace root only `cgroup.procs`, `cgroup.threads` and `cgroup.subtree_control` accept writes. Others
give `EPERM` there. Below both roots a missing write callback gives `EINVAL`. Peak resets take raw bytes, other handlers
parse UTF-8. Scalar writes larger than 64 KiB reach `pseudo::write` in chunks of at most 64 KiB. Each invocation parses
and checks its own buffer independently of position. If a later chunk fails, earlier chunks stay committed and the syscall
returns a short count. A successful positive write clears freshness, advances the shared offset only for sequential I/O,
and emits `IN_MODIFY` on the file and its directory.

### Membership, namespaces and freezer

New thread groups default to real root. Clone ordinarily inherits membership. `clone3(CLONE_INTO_CGROUP)` requires at least
88 bytes (`EINVAL`) and a cgroup2 directory fd, including `O_PATH` (missing/wrong kind `EBADF`). `may_enter` checks target
liveness (`ENODEV`), current-credential write DAC on destination and common ancestor `cgroup.procs` (`EACCES`), then both
endpoints inside the caller’s namespace root (`ENOENT`). A non-real-root target delegating controllers gives `EBUSY`.
After `may_enter` succeeds, clone returns `EOPNOTSUPP` for a thread placed outside its group. After checking user/kernel
thread limits, clone charges the destination and samples its freezer state before allocating the PID. A freezing child is
kicked to stop before guest execution. Once host-thread creation succeeds, `task::start` publishes each new leader’s
group and registers the task before sampling PID peaks and population. A cloned thread joins its existing group. Machine
spawn uses the same publication path. The big kernel lock (BKL) serializes charge through registration with subtree kill.

`cgroup.procs` lists direct live groups, `cgroup.threads` direct tasks, excluding kernel init. Both translate into reader
PID namespace (invisible ID 0), sort after translation and terminate with a newline, even if empty. Writes parse an i32.
Zero selects the writer, negative/malformed input gives `EINVAL`, missing PID mapping/task `ESRCH`. A TID selects its group
for `cgroup.procs`. Moving init gives `EINVAL`.

Migration uses destination DAC from open, **opener** credentials for common ancestor `cgroup.procs` and **writer**
namespaces for PID lookup and containment. Same-group thread writes succeed, cross-domain moves give `EOPNOTSUPP`. A process
move rejects a non-root destination delegating controllers (`EBUSY`), sets membership, re-clamps affinity, reapplies
freezing and samples both ancestor chains. Migration can exceed `pids.max`. `cgroup.type` reads `domain`. Below both roots,
a nonempty `cgroup.type` write gives `EOPNOTSUPP` for trimmed `threaded` and `EINVAL` for other values. An otherwise
valid zero-length write returns zero before dispatch.

`CLONE_NEWCGROUP` in clone/unshare roots the namespace at the creator’s cgroup, even with separate child placement.
`/proc/<pid>/cgroup` prints `0::<path>` and a newline relative to the reader’s namespace root, using `/` there and `..`
through a common ancestor outside it. A zombie retains its relative path with a trailing ` (deleted)` after removal, even
if another cgroup takes the old name. `/proc/cgroups` reports tab-separated subsystem name, hierarchy, num_cgroups and
enabled. Rows cpuset, cpu, cpuacct, memory and pids each report 0, global tree size and 1.

`cgroup.freeze` reads the local request. Writing 0/1 recomputes effective freezing and wakes groups’ threads when the
inherited request changes. `cgroup.events` prints `populated` then `frozen`. Population needs a live non-init group anywhere
below or at the node. Frozen needs a local/ancestral request and every relevant task stopped for freezing or killed. An
empty requested subtree qualifies immediately. Signal delivery parks traced threads too. Interruptible waits follow normal
restart handling on thaw. A vfork parent counts while waiting for child exec/exit and through its freezer stop if still
freezing. `cgroup.kill` accepts only 1 and sends kernel-originated `SIGKILL` to all live subtree groups. For freeze and
kill, other values representable as `i32` give `ERANGE`. Malformed input and `i32` overflow give `EINVAL`.

### Controller accounting and enforcement

#### PID limits and watermarks

`pids.current` sums live threads of non-init subtree groups plus one for each absent leader. Surviving ancestors keep
counting a zombie across successive removals. Reaping removes its charge with its entry in `Kernel::groups`. A consuming
exit wait and last-thread exit prune links no remaining group references, including after indirect reaps. `pids.max`
accepts `max` (default) or 0–2²² inclusive (`EINVAL` otherwise). Charge walks enabled nodes bottom-up, testing current plus
one. Passing nodes immediately raise their peak. The first rejecting node returns `EAGAIN` before raising its peak or
checking higher limits. Lower tentative peaks survive ancestor rejection or a later clone failure.

Each rejection increments `pids.events.local` at the limiting node and `pids.events` from there through root. Both print
`max <count>`. The first local rejection logs the real-root-relative limiting path at INFO. Current/peak reads and
`task_changed` sample peaks even without observers. Disable clears both child counters and peak. Re-enable seeds peak from
current subtree usage and restarts first-rejection logging.

#### Memory measurement and limits

Root `memory.max` shows the OOM limit (default half known host RAM, unlimited prints `max`). Root current/peak sample host
anon + swap + shmem adjusted for writable code aliases. If the host sample fails, root `memory.current` returns zero and
root `memory.peak` returns the previously recorded peak. Child RSS sums resident 4 KiB pages across unique subtree address
spaces using `mm::Usage`, combining fixed counts, file-piece accounting and overlapping host spans. Page-table bytes are
measured separately per unique `Mm`.

Child current/peak reads and `measure_memory` raise the sampled peak. Nonempty `memory.peak` writes reset to current usage,
even non-UTF-8. Empty writes preserve it. Internal root reset uses `Oom::reset_peak`. Both peak files reject resets at
real/writer namespace root (`EPERM`). Child swap peak accepts any payload. Swap current/peak read 0. Swap max defaults to 0
at real root and `max` below. Swap high defaults to `max`. Swap events print `high 0`, `max 0`, `fail 0` in order.

Max/high, low/min and swap max/high accept `max` or unsigned decimal sizes with optional case-insensitive binary K/M/G/T/P/E
suffix. Multiplication saturates, then rounds down to 4096 bytes. Child max/high default to `max`, low/min to 0. Low/min and
swap thresholds are stored. `memory.oom.group` accepts 0/1, default 0.

- `memory_limits` and `memory_high_limits` return enabled non-root groups with numeric settings. Periodic `oom::check`
  samples the app and child limits under the BKL, reuses samples across max/high and suspends when all tasks sleep. It can
  discard droppable subtree pages and remeasure, and trim DBT memory for root. A persistent max excess charges `max` at the
  limiting domain unless unmapping or waiting for a victim.
- A numeric `memory.max` write immediately calls `out_of_memory` if over, without charging `max`. Waiting for a prior
  victim, successful droppable reclaim or lack of an eligible victim can avert a kill. A successful max write wakes the
  timer.
- A numeric `memory.high` write evaluates usage immediately. Periodic samples evaluate the threshold only while unmapping
  is idle. An evaluated sample above both the threshold and the last high-event usage records a `high` event and triggers
  reclaim. An evaluated sample at or below the threshold clears the watermark. Writing `max` clears it immediately.
  Reclaim trims the app-wide Tier 1 pool/writable code views and droppable subtree pages even for OOM-protected groups.
  High alone never selects a victim.
- `memory.events` and `memory.events.local` print `low high max oom oom_kill oom_group_kill` in order, one key/value per
  line, low always zero. `memory_event` updates local at origin and hierarchical there and above. Victim selection charges
  `oom` to the domain. `oom_group` chooses the highest marked group from victim through domain inclusive. Group OOM charges
  `oom_group_kill` there and includes eligible live subtree groups, excluding init and `oom_score_adj = -1000`. Each kill
  charges `oom_kill` to its target cgroup, including the selected victim again in a group scan.

#### Memory statistics

In `memory.stat`, root `anon` includes swap, `file` and `shmem` equal adjusted shmem, and `active_anon` sums anon and shmem.
Children report RSS as anon and active_anon, with file/shmem zero. Both report subtree `pagetables`. Remaining fields are
zero. Each key below starts its own output row, in the order shown.

```text
anon file kernel kernel_stack pagetables sec_pagetables percpu sock vmalloc
shmem zswap zswapped file_mapped file_dirty file_writeback swapcached
anon_thp file_thp shmem_thp inactive_anon active_anon inactive_file active_file
unevictable slab_reclaimable slab_unreclaimable slab
workingset_refault_anon workingset_refault_file workingset_activate_anon workingset_activate_file
workingset_restore_anon workingset_restore_file workingset_nodereclaim
pgscan pgsteal pgscan_kswapd pgscan_direct pgsteal_kswapd pgsteal_direct
pgfault pgmajfault pgrefill pgactivate pgdeactivate pglazyfree pglazyfreed
thp_fault_alloc thp_collapse_alloc
```

#### CPU and cpuset

Stored values take precedence over computed defaults. `cpu.max` stores quota/period in µs (default `max 100000`). Quota is
`max` or ≥1000, period 1000–1000000. Omitting the period preserves it. Weight defaults to 100 (1–10000), nice to 0 (−20 to
19). Both give `EINVAL` on `i64` conversion overflow and `ERANGE` for representable values outside their ranges.
Idle accepts 0/1 and burst a nonnegative i64, both default zero. These settings are stored independently.

`cpu.stat` prints
`usage_usec user_usec system_usec core_sched.force_idle_usec nr_periods nr_throttled throttled_usec nr_bursts burst_usec`.
Root sums `Kernel::cpu` and live tasks. A child sums current subtree tasks, so its times can fall on exit or migration. The
first three report CPU time in µs. The remaining six fields are zero.

CPU, exclusive CPU and mems lists start empty. Comma-separated indices/ranges ignore empty components. CPUs must fit guest
topology and 64 bits. Mems accepts node 0 only, effective mems is 0. Ordinary lists preserve trimmed spelling and map errors
to `EINVAL`. Exclusive lists merge and sort ranges. A malformed or reversed range, `usize` conversion overflow or an
overlapping sibling reservation gives `EINVAL`. A representable CPU index outside the allowed range gives `ERANGE`.
A nonempty write containing an empty CPU list releases the exclusive reservation. A zero-byte write preserves it.
Exclusive CPUs do not constrain affinity. Partition accepts only `member`.

`effective_cpus` descends from 1–64 online CPUs, narrowing at enabled nodes with a nonempty intersection. Empty/disjoint
configurations inherit the parent. Effective CPUs print canonically. `sched_setaffinity` rejects an empty permitted
intersection (`EINVAL`). For a saved mask, `clamp_affinity` falls back to the whole effective set if the intersection is
empty. Get-affinity, proc status and host thread startup use the clamp. Migration re-clamps the moved thread group.
Writing `cpuset.cpus` or disabling cpuset re-clamps the affected subtree. Both paths write the clamped affinity back to
tasks and known host TIDs. Widening need not restore discarded bits.

### Poll and inotify observation

- `NOTIFYING` consists of `cgroup.events`, `memory.events`, `memory.events.local`, `pids.events`, `pids.events.local`.
  `observe` marks a file instantiated. For these five it reuses the counter while another strong reference, direct watch or
  directory watch exists. Otherwise it initializes optional content, clear flags and counter 1. Directory watches use
  `observe_all` on visible notifying files without instantiation. Enabling memory/pids repeats registration on watched child
  directories.
- Every regular interface open gets `ProcEvent::kernfs` with `seen = 0`, `generated = counter`. Files outside `NOTIFYING`,
  including `cgroup.stat`, use constant counter 1. Readiness is `POLLIN|POLLRDNORM|POLLOUT|POLLWRNORM` plus
  `POLLERR|POLLPRI` while seen differs. A read with a nonempty destination buffer at offset zero on a readable interface
  acknowledges the current counter. A zero-byte read and polling preserve the pending change.
- After sampling PID peaks, `task_changed` compares observed ancestors’ `cgroup.events`. Hooks cover task start/exit, both
  sides of migration, group exit/exec marking tasks killed, freezer stop and vfork wait. Release mutable group borrows
  first. Freeze writes also compare observed descendants. PID rejection and memory events update their event files
  immediately. A readable transition latches `changed` even if the value returns to its baseline. Disappearance, disable and
  rmdir mark observations dirty.
- `Cgroups::pending` gates syscall cleanup and `notify_changes`. Other BKL checkpoints are task exit, freezer stop and the
  timer after OOM checking. Flush selects dirty/changed entries, prunes gone/unwatched files and refreshes dirty content.
  Changes coalesce per file into one increment and wake on the counter’s address. All counters refresh before inotify
  delivery can consume a one-shot watch. Stale snapshots can survive the last close until re-observation or the next
  relevant check.
- `key` encodes high bits `01`, cgroup ID shifted by eight, then zero for a directory or `FILES` index plus one. Store,
  overlay (`10`) and FUSE (`11`) keys are distinct. `kernfs_modified` emits `IN_MODIFY` on the file, adding the directory
  and child name only if instantiated. Lookup, regular open and direct watch set the bit. Disable clears it. A compile-time
  check fits the file table into the 64-bit mask.

### Device BPF

#### Syscall and program lifetime

Syscall 280 implements `BPF_PROG_LOAD`, `BPF_PROG_ATTACH`, `BPF_PROG_DETACH`, `BPF_PROG_QUERY`, `BPF_PROG_GET_FD_BY_ID` and
`BPF_OBJ_GET_INFO_BY_FD`. Unknown commands give `EINVAL` after common checks. A nonzero `unprivileged_bpf_disabled` (default
2) gates **every command** on effective `CAP_BPF` or `CAP_SYS_ADMIN` in the initial user namespace before input copy.
Setting the sysctl requires `CAP_SYS_ADMIN`, accepts 0–2, and 1 is irreversible.

- Linux 6.12 sizes are `ATTR_SIZE = 152`, `INFO_SIZE = 232`. Short inputs are zero-filled. Size >4096 or nonzero extension
  past the struct gives `E2BIG`. Nonzero bytes within the union after the command-specific fields give `EINVAL`, including
  four padding bytes after `prog_token_fd`. Load recognizes flag bits 0–7 and `BPF_F_TOKEN_FD`. With the token flag, missing
  fd gives `EBADF`, any open fd `EINVAL`. Otherwise the token fd is ignored. `BPF_TOKEN_CREATE` checks zero flags and zero
  tail after eight bytes, then returns `EOPNOTSUPP`.
- `BPF_PROG_TYPE_CGROUP_DEVICE` (15) and `BPF_PROG_TYPE_CGROUP_SKB` (8) load. Device programs always need initial
  `CAP_SYS_ADMIN`, or both `CAP_BPF` and `CAP_NET_ADMIN`; `CGROUP_SKB` programs require `expected_attach_type` to be
  `BPF_CGROUP_INET_INGRESS` (0) or `BPF_CGROUP_INET_EGRESS` (1) and are load-only for feature probes. Sleepable and
  offloaded programs give `EINVAL`, counts outside 1–1,000,000 slots `E2BIG`. License is capped at 127 bytes. Name is
  NUL-terminated within 16 bytes, with ASCII alphanumerics, `_` or `.` before NUL.
- Logging takes all-zero fields or a nonnull buffer, size 128 through `UINT_MAX >> 2`, and a low-four-bit level with a
  low-three bit set. `BPF_LOG_FIXED` alone gives `EINVAL`. Logged rejection appends newline and NUL. Truncation returns a
  NUL-terminated prefix and `ENOSPC` regardless of FIXED. After verification, callers supplying ≥144 bytes get
  `log_true_size` at offset 140, including terminators, zero on success or disabled logging. Earlier validation failures
  skip writeback.
- Load tags raw instructions with the first eight SHA-1 bytes, allocates an ID from 1, registers weakly, then installs an
  `O_RDWR`, close-on-exec fd. Installation uses caller soft `RLIMIT_NOFILE` even on shared tables, with `nr_open` on growth.
  Failure can consume an ID. Next allocation prunes expired entries. Fds and attachments keep programs alive.
- Get-fd-by-ID requires initial `CAP_SYS_ADMIN`, returning `ENOENT` for expired/unknown IDs. Info-by-fd uses `EBADFD` for
  missing fd, `EINVAL` for wrong kind. It checks record sizes and returns the supported prefix/length, type, ID, name, tag,
  GPL status, load uptime, translated real loader UID and processed count. BPF-capable callers can read original
  instructions and one function tag. JIT length and map count are zero.

#### Verifier and interpreter

The verifier checks R0–R10 and paired literal `LD_IMM64` slots, then requires a forward-only graph with in-bounds
instruction targets, no jumps into a continuation, no fall-through past the end and every instruction structurally
reachable. Type propagation skips impossible branches, merges scalar intervals and makes incompatible register states
unreadable. `verified` counts processed instructions.

R1 starts as context, R10 as read-only frame pointer, others unreadable. ALU32/64 handle arithmetic, bitwise ops, shifts,
moves, negation and endian conversion. Unsigned immediate JMP/JMP32 comparisons can narrow scalar bounds. Pointers allow
constant 64-bit offset arithmetic. LDX reads context/stack. ST/STX allow only scalar stack stores. Stack accesses must be
aligned within the 512 bytes below R10. Unwritten stack reads yield unknown scalars. For `BPF_PROG_TYPE_CGROUP_DEVICE`,
the 12-byte context requires an unmodified base and aligned in-bounds access (reads starting at major/minor require four
bytes; eight bytes at offset zero also pass); `BPF_PROG_TYPE_CGROUP_SKB` rejects context reads with `EACCES`. No
maps/links, ABS/IND packet loads, atomics, pointer spills or BPF-to-BPF calls. Bad encodings/exit ranges give
`EINVAL`, illegal accesses generally `EACCES`. Every checked exit needs scalar R0 in [0,1].

Calls invalidate R1–R5 and return an unknown scalar in R0.

| ID | Helper | Result |
| --- | --- | --- |
| 5 | `ktime_get_ns` | HAL monotonic time in ns, zero on clock failure |
| 7 | `get_prandom_u32` | Asks the HAL to fill a zero-initialized four-byte buffer and returns its little-endian `u32` value. On HAL error, unfilled bytes remain zero. |
| 8 | `get_smp_processor_id` | Zero |
| 15 | `get_current_uid_gid` | Real GID in high 32 bits, real UID in low 32 |
| 42 | `get_numa_node_id` | Zero |
| 80 | `get_current_cgroup_id` | Current thread group’s cgroup ID |
| 125 | `ktime_get_boot_ns` | Guest uptime in ns |

`run` starts with zeroed registers and stack, then sets context and frame bases. Three little-endian u32 words hold
`(access << 16) | device_type`, major and minor. Block/char are 1/2, mknod/read/write 1/2/4. ALU32 zero-extends except
for `BPF_END` with `imm == 64`, which preserves all 64 bits for little-endian conversion and byte-swaps all 64 for
big-endian conversion. Register shifts mask to width, divide-by-zero returns zero, modulo-zero keeps the dividend.
Out-of-bounds memory/PC, unknown class or exhausting the slot-count step budget returns zero. `check_device` stops at the
first clear return low bit (`EPERM`). An empty list permits access.

#### Attachment, queries and enforcement sites

Attach/detach/query take `BPF_CGROUP_DEVICE` (6) and a live cgroup2 directory fd including `O_PATH` (`EBADF` for missing,
stale or wrong target). Program-fd lookup requires `BPF_PROG_TYPE_CGROUP_DEVICE` and returns `EBADF` for missing and
`EINVAL` for wrong kind or program type. Attach/detach add no target DAC, capability or namespace-root check. Query
requires initial `CAP_NET_ADMIN`.

- The nearest ancestor with programs must have `BPF_F_ALLOW_OVERRIDE` or `BPF_F_ALLOW_MULTI`. A restrictive ancestor or
  mismatched saved local flags gives `EPERM`. Unknown flags, `OVERRIDE|MULTI`, or `BPF_F_REPLACE` without `MULTI` give
  `EINVAL`. Capacity (64 direct programs) is checked before slot selection, so even replacement at capacity gives `E2BIG`.
- Single attach replaces the sole slot. Multi appends a distinct program (duplicate `EINVAL`) or replaces the specified
  attachment in place (missing `ENOENT`). Single detach ignores the program fd, empty list `ENOENT`. Multi detach needs a
  program fd (`EINVAL` if unusable) and an attached match (`ENOENT` otherwise). Last detach clears flags.
- Effective order is the nearest nonempty list from self upwards, then each higher `MULTI` list, each in attachment order.
  Direct query returns local IDs, saved flags and optional per-entry flags. Effective query returns effective IDs, flags
  zero and rejects per-entry flag output. Both report full count. Zero room/null ID pointer succeeds as count-only. Short
  nonempty output gets a prefix and `ENOSPC`.
- The adapter decodes low-32-bit `rdev` into 12-bit major and 20-bit minor using caller real IDs and cgroup. Store/overlay
  and FUSE opens check nonzero character/block devices after mount/device and permission checks. Devpts slave and `ptmx`
  path opens also check read/write access. `O_PATH` yields a path reference. `TIOCGPTPEER` opens the matching slave
  directly.
- Ordinary and FUSE device mknod require initial `CAP_MKNOD` then check `ACC_MKNOD`. Character-device whiteouts (zero device
  number) skip both, block device zero requires both. Overlay separately restricts whiteouts.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/procfs` supplies node views, metadata and proc listings. `kernel/ns` and `kernel/mount` choose roots. File/VFS,
  file-I/O and FUSE paths perform DAC, directory operations, device checks and write notification.
- Process, signal and scheduler paths supply lifecycle hooks. OOM reads limits and charges events. Syscall, freezer, exit
  and timer paths flush observations for poll/inotify. The dispatcher routes `bpf(2)`.

### Outbound

- Task/group tables, namespace translation, credential DAC, signal/wake paths, kernel logging and host affinity. Memory uses
  `mm::Usage`, page-table accounting and OOM footprint, reclaim and victim handling.
- Inotify keys and `kernfs_modified`, counter-address wakeups, guest memory access, fd tables, synthetic target nodes, BPF
  sysctl, HAL time/randomness and boot uptime.

## Invariants and gotchas

- File generations track lifetime, poll counters track changes and inotify keys route events.
- PID lists use direct members, population/RSS use live subtrees and PID counts include unreaped leaders.
- Kill events recorded while memory is hidden can surface on enable. RSS accounting deduplicates exact file-piece keys per
  measurement. Differently bounded pieces can overlap.

## Confirmed bugs / technical debt

- A directory named for a hidden controller file survives enablement. Readdir lists both entries, lookup chooses the
  directory.
- Disable retires the controller file’s generation. Inotify delivery keys omit it. An old direct watch can receive a newly
  observed replacement’s events alongside a new watch.
- Child `memory.peak` resets a cgroup-wide watermark. Linux 6.12 scopes resets to the open description.
- Threaded cgroups, scheduler quota/weight enforcement and low/min memory protection are absent. High reclaims available
  pages without stalling guest allocation.
- Appine applies the unprivileged BPF gate to every command. Upstream v6.1 applies that gate to map creation and program
  load. Its device attach/detach paths rely on fd and hierarchy checks, subject to the common security hook.

## Open questions

Should `/proc/meminfo` and `sysinfo` reflect the caller’s cgroup limit? Both currently use host memory information (shared
with `kernel/procfs`).
