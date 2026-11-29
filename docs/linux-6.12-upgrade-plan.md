# Linux 6.1 to 6.12 Engineering Upgrade Plan

This document synthesizes the codebase audit and authoritative Linux `v6.12` ABI analysis for upgrading Appine's guest-visible kernel contract from `6.1.0-appine` to `6.12.0-appine` on `aarch64` (`EM_AARCH64`), executing on Linux (`glibc`) and Android (`bionic`, `minSdk = 30`..`targetSdk = 37`) hosts.

---

## 1. Executive Summary & Target Contract

### 1.1 Scope and Architectural Premise

Appine emulates an `aarch64` Linux user-space ABI (`core/kernel/src/loader.rs:30`, `core/kernel/src/syscall/mod.rs:4`) on top of an arbitrary host kernel spanning Android 11 (`4.14`/`4.19`/`5.4` at `minSdk = 30`, `android/app/build.gradle.kts:41-42` for `minSdk = 30`..`targetSdk = 37`) through `android16-6.12` (4 KiB and 16 KiB host pages) and modern Linux `aarch64` CI/dev runners (`6.8`–`7.0`). Because the host kernel may be **older or newer** than `6.12`, two invariants govern the upgrade:

1. **Guest ABI is defined by `core/kernel` and `core/engine`, never assumed from the host.** `core/hal` primitives (`cachestat` via `mincore`, `sendfile` instead of `copy_file_range` on older Android seccomp, synthesized `adjtimex_query`) must continue working on 4.14+ hosts.
2. **Host hardening still affects `core/hal`.** Hardened Linux `6.12` and Android 15/16 hosts with `vm.memfd_noexec = 2` reject `memfd_create` calls lacking `MFD_EXEC` or `MFD_NOEXEC_SEAL`, making `core/hal/src/lib.rs:754-762` a blocking **P0** host fix.

### 1.2 Post-6.1 Behaviors Already Adopted in Appine

Several Linux `6.2`–`6.12` interfaces already exist in the tree and reduce migration scope:

- `cachestat` (`#451`, Linux 6.5): `core/kernel/src/syscall/mod.rs:579`, `core/kernel/src/syscall/fs.rs:7572-7594` (needs `ESPIPE` edge-case fix for pipes/sockets).
- `may_mount_on` `/proc/<pid>/fd` & `fdinfo` `ENOENT` (`mount08`, Linux 6.12): `core/kernel/src/syscall/mount.rs:1960-1971`.
- `vdso::hide_others` masking `__kernel_getrandom` (Linux 6.11/6.12): `core/kernel/src/vdso.rs:247-264`, paired with `hal::host_vdso` multi-`[vvar*` prefix loop (`core/hal/src/lib.rs:1783-1815`).
- `memfd_create` `MFD_NOEXEC_SEAL` / `MFD_EXEC` and `F_SEAL_EXEC` (Linux 6.3): `core/kernel/src/syscall/fs.rs:2261-2309, 2448-2450`.
- `AT_HANDLE_FID` (Linux 6.5): `core/kernel/src/syscall/fs.rs:253`, `RWF_NOAPPEND` (`0x20`, Linux 6.9): `core/kernel/src/syscall/fs.rs:3232-3252`.
- `setattr_should_drop_sgid` (Linux 6.2+): `core/kernel/src/vfs/store.rs:1755, 1781, 5222`.
- `NFT_MSG_DESTROY*` (Linux 6.3) and `6.8` `nft` / `nlctrl` `CTRL_CMD_GETPOLICY` formats: `core/kernel/src/nft.rs:6, 74, 1377, 2018`, `core/kernel/src/net.rs:2243-2427`.
- `recycled::MAX_DISCARD = 2 << 20` (prevents 6.18–7.x arm64 PMD minor page-fault livelock): `core/kernel/src/mm.rs:9671-9675`.
- TCP `SO_ATTACH_FILTER` `CAP_NET_ADMIN` check (`5d39580f68e6`): `core/kernel/src/syscall/net.rs:1950-1974, 2153-2210`.

### 1.3 Module Impact Summary Across All Registered Modules (`.agents/MODULES.md`)

`.agents/MODULES.md` registers **69 structural modules** (43 `core/kernel`, 2 `core/engine`, 1 `core/hal`, 19 `android/*`, 3 `harness*`, 1 `website`) plus 1 cross-cutting concern (`knowledge-loop`):

| Priority | Count | Modules | Primary Scope |
|---|---|---|---|
| **P0** (Blocking) | 15 | `hal`, `kernel/signal`, `kernel/vdso`, `kernel/process`, `kernel/vfs`, `kernel/files`, `kernel/cgroup`, `kernel/tty`, `kernel/procfs`, `kernel/sysctl`, `kernel/oom`, `kernel/fuse`, `kernel/loop`, `harness/cli`, `harness` | `hal::memfd` `MFD_NOEXEC_SEAL`, all 6 version-pinning sites (`/proc/version`, `osrelease`, `RELEASE`, `show_unhandled`, `vdso`), `#452..#462` dispatch, `fchmodat2`, `O_CREAT\|O_DIRECTORY`, `F_DUPFD_QUERY`/`F_CREATED_QUERY`, `bpf_attr` `144→152`, `memory.peak` writable + `Oom::peak` reset, `TIOCSTI` `dev.tty.legacy_tiocsti`, `FUSE_DEV_IOC_CLONE` `EPERM`, `loop` `512..=65536` block size, `rootfs_programs.rs`/`linux61.c`→`linux612.c`/`crashlog.c`/`tiocsti.c`, `ci.yml` Phase 1 gate |
| **P1** (High Parity) | 11 | `kernel/exec`, `kernel/ns`, `kernel/futex`, `kernel/fileio`, `kernel/mount`, `kernel/aio`, `kernel/netns`, `kernel/unix`, `kernel/poll`, `kernel/mm`, `harness/diff` | `PR_MDWE_NO_INHERIT` `execve` clear, `futex_{wake,wait,requeue}`, `PIDFD_THREAD`/`POLLHUP`/`PIDFD_GET_*_NAMESPACE`, `NS_GET_MNTNS_ID`, `timerfd`/`signalfd` `read_iter` + AIO, `statmount`/`listmount`/`MOVE_MOUNT_BENEATH`/`fsopen..fspick`, `SO_PEERPIDFD`/`SO_PASSPIDFD`/`SCM_PIDFD`, `netdev` live rename, `mseal`, `PR_SET_MDWE`/`PR_GET_AUXV`, `MAP_DROPPABLE`, `PROCMAP_QUERY`, `syslog` `CAP_SYS_ADMIN` removal, difftest migration |
| **P2** (Standard Parity) | 10 | `kernel/cred`, `kernel/overlay`, `kernel/inotify`, `kernel/sysfs`, `kernel/ipc`, `kernel/net`, `kernel/nft`, `kernel/netlink`, `kernel/cow`, `kernel/hostmem` | `lsm_*`, `overlay` options (`verity=`, `override_creds=`, `uuid=auto\|null` preserving `on\|off`, `lowerdir+`/`datadir+`), `inotify` FUSE `CREATE` order, `sysfs` `sched_ext` stubs, `ipc`/`mq` userns sysctl writes, `net` `MSG_SOCK_DEVMEM` rejection, `nft` `"inner"`/`PERSIST`, `netlink` `NLMSG_DONE` audit, `cow` `fork` `mdwe`/`fork` test, `hostmem` `MAP_DROPPABLE` probe |
| **P3** (Zero-Delta / Deferred) | 33 | `kernel/time`, `kernel/boot`, `kernel/bug`, `kernel/ptrace`, `kernel/store`, `kernel/locks`, `kernel/pipe`, `kernel/xattr`, `kernel/rawicmp`, `kernel/route`, `kernel/mmu`, `engine`, `engine/dbt`, all 19 `android/*`, `website` | Verified no-op or comment-only updates (`engine`, `android/*`, `route` `EXDEV`, `store`, `locks`, `pipe`, `xattr`, `time`, `boot`, `bug`, `ptrace`, `mmu`); optional P3 work (`store` `btime_ns`, `__kernel_getrandom` vDSO exposure) |

*(Note: Modules spanning multiple priority tiers — e.g., `kernel/process` [P0/P1/P2/P3], `kernel/procfs` [P0/P1/P2], `kernel/sysctl` [P0/P1/P2], `kernel/oom` [P0/P2], `kernel/fuse` [P0/P1/P2], `kernel/loop` [P0/P2], `kernel/exec` [P1/P3], `harness/cli` [P0/P1/P2], `harness` [P0/P1] — are counted once at their highest priority tier, totaling `15 + 11 + 10 + 33 = 69` structural modules plus `knowledge-loop`.)*

### 1.4 Strict Linux 6.12 vs. 6.13+ Boundary Table

Because Appine's CI runner (`ubuntu-24.04-arm`, ~7.0 kernel) runs post-6.12 kernels, differential test observations often mix 6.12 behavior with 6.13–7.0 changes. The following features **must NOT** be imported into the Linux 6.12 target contract:

| Feature / Symbol | Actual Merge Version | Required 6.12 Contract in Appine |
|---|---|---|
| `STATMOUNT_FS_SUBTYPE` (`0x100`), `STATMOUNT_SB_SOURCE` (`0x200`), `STATMOUNT_OPT_ARRAY` (`0x400`), `STATMOUNT_OPT_SEC_ARRAY` (`0x800`) | **Linux 6.13** | Exclude from `v6.12` `statmount`; `v6.12` defines ONLY bits `0x01..0x80` (`STATMOUNT_SB_BASIC`..`STATMOUNT_MNT_OPTS`). |
| `STATMOUNT_SUPPORTED_MASK` (`0x1000`) | **Linux 6.15** | Exclude from `v6.12` `statmount` mask validation. |
| `struct mnt_id_req.mnt_ns_fd` (**Linux 6.18**) & `STATMOUNT_BY_FD` / `mnt_fd` union (**Linux 7.0**) | **Linux 6.18 / 7.0** | Exclude both; `v6.12` `struct mnt_id_req` (`MNT_ID_REQ_SIZE_VER0 = 24`, `MNT_ID_REQ_SIZE_VER1 = 32`) has `__u32 spare` at offset 4 (**must be `0`, returning `-EINVAL` if non-zero**), `__u64 mnt_id`, `__u64 param`, and `__u64 mnt_ns_id` (foreign mount-ns queries use `__u64 mnt_ns_id`). |
| `FUTEX2_NUMA` (`0x04`) | **Linux 6.16** | Exclude from `v6.12` `futex2` scope; `v6.12` `FUTEX2_VALID_MASK` is `FUTEX2_SIZE_MASK \| FUTEX2_PRIVATE` (`0x83`), so bit `0x04` returns `-EINVAL`. |
| `bpf_attr` `fd_array_cnt` (> 152 B) & SHA-256 `bpf_prog_calc_tag` | **Linux 6.14+ / 2025** | `v6.12` `ATTR_SIZE` is `152` bytes; `INFO_SIZE` stays `232`; `bpf_prog_calc_tag` remains **SHA-1** (`core/kernel/src/syscall/bpf.rs:148`). |
| `epoll_pwait` `fdget` (`EBADF`) before `access_ok` (`EFAULT`) | **Linux 6.13+** | Keep `EFAULT` before `EBADF` (`core/kernel/src/syscall/poll.rs:1976-1986`) — matches `v6.12` `fs/eventpoll.c`. |
| `ip_route_input_rcu` `EXDEV` → `EINVAL` on down/unaddressed `iif` | **Linux 6.13** | Keep `Err(EXDEV)` at `core/kernel/src/route.rs:646` — matches `v6.12` `net/ipv4/route.c`. |
| `RTNLGRP_IPV4_MCADDR` (`37`) / `RTNLGRP_IPV6_MCADDR` (`38`) | **Linux 6.13 / 6.14** | Keep `RTM_MAX = 123`, `RTNLGRP_MAX = 36` (`ngroups() == 36`), `AF_MAX = 46` (`core/kernel/src/net.rs:903, 2195, 2526`). |
| `setxattrat` (`463`), `getxattrat` (`464`), `listxattrat` (`465`), `removexattrat` (`466`) | **Linux 6.13** | Keep `-ENOSYS`; `v6.12` `asm-generic/unistd.h` ends at `#462` (`mseal`). |
| ARM64 GCS (`CONFIG_ARM64_GCS`, `PR_*_SHADOW_STACK_STATUS`, `map_shadow_stack` `#453` on arm64) | **Linux 6.13** | `#453` is x86_64-only in `6.6`–`6.12`; return `-ENOSYS` on `6.12` `aarch64` (`PR_*_SHADOW_STACK_STATUS` `74..76` → `-EINVAL`). |
| `AT_HWCAP3` / `AT_HWCAP4` (`HWCAP3_MTE_FAR`, etc.) | **Linux 6.13+** | `HWCAP2_POE` (`1UL << 63`) filled `AT_HWCAP2` in `6.12`; do not emit `AT_HWCAP3`/`4`. |
| `MADV_GUARD_INSTALL`, `MADV_GUARD_REMOVE` | **Linux 6.13** | Keep rejected with `EINVAL` in `syscall/mem.rs:550`. |
| `PIDFD_GET_INFO` ioctl / `NS_GET_ID` (`0xb70d`) | **Linux 6.13+** | Keep `PIDFD_GET_*_NAMESPACE` (`6.11`), `NS_GET_MNTNS_ID` (`6.11`), `NS_GET_*_PIDNS` & `NS_MNT_GET_*` (`6.12`); exclude `PIDFD_GET_INFO` and `NS_GET_ID`. |
| `tmpfs` `casefold` mount option | **Linux 6.13** | Keep rejected (`EINVAL`); `starnix-fs.sh:32` skip remains valid against CI. |
| `FAN_MNT_ATTACH` / `FAN_MNT_DETACH` / `FAN_PRE_ACCESS` | **Linux 6.14** | Excluded (`fanotify` stays `ENOSYS`). |
| `SECBIT_EXEC_RESTRICT_FILE` / `SECBIT_EXEC_DENY_INTERACTIVE` | **Linux 6.14** | Excluded from `cred.rs` `secbit`. |
| `FUSE_OVER_IO_URING` (minor `7.42`) | **Linux 6.14** | Target `FUSE` minor `7.41` (`v6.12`), not `7.42`. |
| `PTRACE_SET_SYSCALL_INFO` (`0x4212`) | **Linux 6.16** | Excluded (`core/kernel/src/syscall/ptrace.rs:50` stops at `PTRACE_GET_SYSCALL_INFO = 0x420e`; note `0x420f` in `v6.12` is `PTRACE_GET_RSEQ_CONFIGURATION`). |
| `uretprobe` syscall (`#335`) | **Linux 6.11 (x86_64 only)** | Absent from `aarch64` / `asm-generic/unistd.h` in `v6.12`. |

---

## 2. Version Identity, ABI Contract & Cross-Cutting Interfaces

### 2.1 All Runtime Version-Pinning Sites

Six distinct locations in `core/kernel` expose the emulated kernel release or `LINUX_VERSION_CODE` and **must be updated atomically** in Phase 1:

| # | File & Line | Symbol / Path | Current Value | Target `6.12` Value | Module |
|---|---|---|---|---|---|
| 1 | `core/kernel/src/syscall/misc.rs:81, 1142-1159` | `RELEASE` (`uname(2)` `#160`) | `b"6.1.0-appine"` | `b"6.12.0-appine"` | `kernel/signal` |
| 2 | `core/kernel/src/signal.rs:987` | `show_unhandled` (`arm64_show_signal` klog) | `" {} 6.1.0-appine #1\n"` | `" {} 6.12.0-appine #1\n"` | `kernel/signal` |
| 3 | `core/kernel/src/vdso.rs:269-270, 860-865` | `VERSION_CODE` in `set_version_note` (`PT_NOTE` `"Linux"`) | `6 << 16 \| 1 << 8` (`0x0006_0100`) | `6 << 16 \| 12 << 8` (`0x0006_0c00`) | `kernel/vdso` |
| 4 | `core/kernel/src/pseudo.rs:2880-2882` | `Global::Version` (`/proc/version`) | `"Linux version 6.1.0-appine ..."` | `"Linux version 6.12.0-appine ..."` | `kernel/procfs` |
| 5 | `core/kernel/src/pseudo.rs:3059` | `Static(b"sys/kernel/osrelease")` (`/proc/sys/kernel/osrelease`) | `"6.1.0-appine\n"` | `"6.12.0-appine\n"` | `kernel/sysctl` |
| 6 | `core/kernel/src/pseudo.rs:3089` | `Static(b"sys/kernel/version")` (`/proc/sys/kernel/version`) | `"#1 SMP PREEMPT appine\n"` | Keep `"#1 SMP PREEMPT appine\n"` | `kernel/sysctl` |

Updating `uname` (`RELEASE`) without updating `vdso.rs:270` (`VERSION_CODE`) creates an ABI mismatch inside glibc's `_dl_discover_osversion()`.

### 2.2 `auxv`, `AT_HWCAP*`, and `/proc/cpuinfo` Coordination

`core/kernel/src/loader.rs:722-744` (`load_prepared`) emits 20 `auxv` entries using `appine_engine::guest_hwcap()` (`AT_HWCAP`) and `appine_engine::guest_hwcap2()` (`AT_HWCAP2`).

- **Engine masking (`core/engine/src/c/features.c:57-83`):** `detect()` intersects host `getauxval(AT_HWCAP)` / `getauxval(AT_HWCAP2)` strictly against `IMPLEMENTED | INTEGER` (`features.c:19-34`, `IMPLEMENTED2 = I8MM | BF16 | FRINT`, `INTEGER2 = FLAGM2 | DCPODP | ECV`). Every Linux `6.2`–`6.12` `AT_HWCAP2` bit (`20..63`, from `AFP`/`SME`/`CSSC`/`MOPS`/`HBC` through `FPMR`/`LUT`/`POE` at bit `63`) is masked to `0`, and `CRm=2..7` EL0 `MRS` ID registers outside `MIDR`/`MPIDR`/`REVIDR`/`PFR0`/`ISAR0`/`ISAR1` return `0` (RAZ, `features.c:126-207`).
- **`/proc/cpuinfo` (`core/kernel/src/pseudo.rs:4346-4399`):** `HWCAP2_NAMES` currently has only 20 entries (`"dcpodp"`..`"ecv"`). While masked by `features.c`, bits `20..63` are never set; however, `HWCAP2_NAMES` should be extended to all 64 entries matching `v6.12` `arch/arm64/kernel/cpuinfo.c` (`hwcap_str`) so any future feature added to `features.c` automatically formats in `/proc/cpuinfo`.
- **Optional `auxv` tags:** `AT_RSEQ_FEATURE_SIZE` (`27`) and `AT_RSEQ_ALIGN` (`28`, Linux 6.3) are emitted on Linux only when `CONFIG_RSEQ` is active; since `rseq` (`#293`) remains `-ENOSYS`, omitting them matches `!CONFIG_RSEQ`. `AT_HWCAP3`/`AT_HWCAP4` are 6.13+ and excluded.

### 2.3 vDSO Contract (`core/kernel/src/vdso.rs` & `core/hal/src/lib.rs`)

- **Hiding `__kernel_getrandom`:** Linux 6.12 enabled `__kernel_getrandom` on `aarch64`, backed by a vvar RNG state page and `MAP_DROPPABLE`. `vdso.rs:247-264` (`hide_others`) already marks all host vDSO symbols other than `__kernel_rt_sigreturn`, `__kernel_clock_gettime`, `__kernel_gettimeofday`, and `__kernel_clock_getres` as `SHN_UNDEF` (`0`). Because `glibc 2.41+` and `Go 1.24+` dynamically probe for `__kernel_getrandom` and transparently fall back to `SYS_getrandom` (`#278`), keeping `__kernel_getrandom` hidden in Phase 1 has zero compatibility risk while avoiding coupling vDSO adoption to `MAP_DROPPABLE` and host vvar RNG page layouts.
- **Host `[vvar*` discovery:** `core/hal/src/lib.rs:1783-1815` (`host_vdso`) walks backwards across `[vvar*` segments. Retaining `hide_others` ensures `vdso.rs:179-225` (`Vvar`) only maps the clock data page(s) with `VDSO_CLOCKMODE_TIMENS` (`vdso.rs:209-214`).
- **Symbol version:** `LINUX_2.6.39` (`vdso.rs:65`) remains standard on `v6.12` `aarch64`.

### 2.4 Syscall Dispatch Table (`#451..#462` and Key Unimplemented Slots)

In `core/kernel/src/syscall/mod.rs:200-587`, the highest wired generic syscall is `cachestat` (`451`, line 579). All unhandled syscalls record `Stub::Syscall(nr)` and return `Err(Errno::ENOSYS)` (`mod.rs:580-586`).

| Syscall Nr | Name (`aarch64` `v6.12`) | Linux Version | Owning Module | Planned 6.12 Action & Priority |
|---|---|---|---|---|
| `425..427` | `io_uring_{setup,enter,register}` | 5.1 | `kernel/process` / `kernel/sysctl` | Keep `-ENOSYS` (`!CONFIG_IO_URING`, `P3`). Optionally expose `kernel.io_uring_disabled = 2` + `kernel.io_uring_group` (`6.6`, `P2`) if unskipping `tests/diff/starnix-proc.sh:20-21`. |
| `430..433` | `fsopen`, `fsconfig`, `fsmount`, `fspick` | 5.2 | `kernel/mount` | Implement `FileKind::FsContext` wrapper (**P1**) — needed by `util-linux` `mount(8)`, `systemd`, and `overlay` `lowerdir+`/`datadir+`. |
| `451` | `cachestat` | 6.5 | `kernel/fileio` | Already implemented (`fs.rs:7572`); return `ESPIPE` on pipe/FIFO/socket + `off+len` overflow check (**P1**). |
| `452` | `fchmodat2` | 6.6 | `kernel/vfs` | Implement `AT_SYMLINK_NOFOLLOW`, `AT_EMPTY_PATH` (**P0**). |
| `453` | `map_shadow_stack` | 6.6 (x86) / 6.13 (arm64) | `kernel/process` / `kernel/mm` | Wire explicit `453 => Err(Errno::ENOSYS)` without `Stub::Syscall` noise (ARM64 GCS is 6.13) (**P1**). |
| `454..456` | `futex_wake`, `futex_wait`, `futex_requeue` | 6.7 | `kernel/futex` | Implement via shared `Futexes` + `FUTEX2_SIZE_{U8,U16,U32,U64}` / `FUTEX2_PRIVATE` (**P1**). |
| `457..458` | `statmount`, `listmount` | 6.8–6.11 | `kernel/mount` | Implement `v6.12` `struct mnt_id_req` (`MNT_ID_REQ_SIZE_VER0 = 24`, `MNT_ID_REQ_SIZE_VER1 = 32`, `__u32 spare == 0` / `-EINVAL` if non-zero, `__u64 mnt_id`, `__u64 param`, `__u64 mnt_ns_id`; `LSMT_ROOT`) + `STATMOUNT_*` `0x01..0x80` ONLY (**P1**). |
| `459..461` | `lsm_get_self_attr`, `lsm_set_self_attr`, `lsm_list_modules` | 6.8 | `kernel/cred` | Implement capability-only LSM (`[LSM_ID_CAPABILITY = 100]` from `lsm_list_modules`; `EOPNOTSUPP` on get/set) (**P2**). |
| `462` | `mseal` | 6.10 | `kernel/mm` | Implement `Vma::sealed` (`VM_SEALED`), `can_modify` checks, and `smaps` `"sl"` flag (**P1**). |
| `463..466` | `*xattrat` | **6.13** | `kernel/xattr` | **Excluded** — keep `-ENOSYS` for `v6.12`. |

### 2.5 Nuanced Cross-Workstream Reconciliations

1. **`TIOCSTI` (`dev.tty.legacy_tiocsti`, Linux 6.2+):** Commit `83efeeeb3d04` introduced `CONFIG_LEGACY_TIOCSTI` and `/proc/sys/dev/tty/legacy_tiocsti`. Mainstream distros and CI kernels ship `CONFIG_LEGACY_TIOCSTI=n` / `legacy_tiocsti=0`, returning `-EIO` on unprivileged `TIOCSTI` even on the caller's own controlling terminal (documented in `core/kernel/src/syscall/tty.rs:713-714` and `tests/diff/pty.sh:450`). **Plan:** Add `/proc/sys/dev/tty/legacy_tiocsti` defaulting to `0` (`false`) for modern `6.12` hardening and CI parity, return `Errno::EIO` when `!legacy_tiocsti && !capable(CAP_SYS_ADMIN)` (preserving `EPERM` when enabled on master/non-ctty), and update `tests/guest/tiocsti.c:74` (`P0`).
2. **`hal::memfd` (`core/hal/src/lib.rs:754-762`):** Call `libc::memfd_create(name, libc::MFD_CLOEXEC | MFD_NOEXEC_SEAL)` (`0x0008`), falling back to `libc::MFD_CLOEXEC` only on `EINVAL` (pre-6.3 hosts). Appine never natively `fexecve`s or `PROT_EXEC`-maps host memfds, so `MFD_NOEXEC_SEAL` fixes `EACCES` on Linux 6.12 / Android 16 hosts with `vm.memfd_noexec = 2` (**P0**).
3. **`io_uring` (`425..427`):** Remains `-ENOSYS` (`!CONFIG_IO_URING`). Adding `/proc/sys/kernel/io_uring_disabled = 2` (`6.6`) is a **P2** optional sysctl parity item only if unskipping `tests/diff/starnix-proc.sh:20-21`; on Linux with `!CONFIG_IO_URING`, omitting those sysctls is consistent with `ENOSYS`.

---

## 3. Complete Module-by-Module Gap Analysis & Engineering Plan

### 3.1 `core/kernel`: Core Process, Time, Boot, Bug, Exec, NS, Futex, Signal, Ptrace, vDSO, Cred (11 Modules)

#### 1. `kernel/process` (**P0/P1**, High Compat Risk)
- **Sources:** `task.rs`, `process.rs`, `kernel.rs`, `cell.rs`, `machine.rs`, `syscall/{mod.rs, proc.rs, fast.rs, sched.rs, misc.rs}`.
- **Baseline:** `syscall/mod.rs:579-586` stops at `451`; `prctl` (`misc.rs:1263-1417`) lacks `PR_{SET,GET}_MDWE`, `PR_{SET,GET}_MEMORY_MERGE`, `PR_GET_AUXV`, `PR_*_SHADOW_STACK_STATUS`; `pidfd_open` (`proc.rs:1770-1780`) rejects `PIDFD_THREAD` (`O_EXCL`) and non-leader TIDs; `sched.rs:30-35` stops at `SCHED_DEADLINE (6)`; `ioprio_check` (`sched.rs:210-229`) rejects `IOPRIO_PRIO_HINT` bits `3..12`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Wire `#452..#462` dispatch arms in `syscall/mod.rs:579-586`, with `453 => Err(Errno::ENOSYS)` explicit (`P0/P1`).
  - Add `PR_GET_AUXV` (`0x41555856`, 6.4), `PR_SET_MDWE`/`PR_GET_MDWE` (`65`/`66`, 6.3/6.6 with `PR_MDWE_REFUSE_EXEC_GAIN=1`, `PR_MDWE_NO_INHERIT=2`), `PR_SET_MEMORY_MERGE`/`PR_GET_MEMORY_MERGE` (`67`/`68`, 6.4, no-op recorded bool), and add `74..=76` (`PR_*_SHADOW_STACK_STATUS`, 6.6) to the guarded `EINVAL` arm in `misc.rs:1410` (`P1`/`P3`).
  - Support `PIDFD_THREAD` (`O_EXCL` = `0o200`, Linux 6.9) in `pidfd_open` (`proc.rs:1770-1780`, tracking task `Weak<Task>` alongside `ThreadGroup`), plus `FileKind::Pidfd` `PIDFD_GET_*_NAMESPACE` ioctl dispatch in `syscall/fs.rs` (`P1`).
  - Update `ioprio_check` (`sched.rs:210-229`) to accept 10-bit `IOPRIO_PRIO_HINT` (`(ioprio >> 3) & 0x3ff`, Linux 6.5) (`P2`), and add `SCHED_EXT = 7` (`sched.rs:36`, `sched_priority_range` → `0`, `sched_setscheduler` → `EINVAL` when disabled) (`P2`).
  - Verify `setresuid`/`setresgid` no-op preserves `fsuid`/`fsgid` (`tests/diff/starnix-process.sh:26-29`, Linux 6.3) (`P1`).

#### 2. `kernel/time` (**P3**, No Compat Risk)
- **Sources:** `itimer.rs`, `syscall/posix_timer.rs`, `loadavg.rs`, `machine.rs` (`timers`), `kernel.rs`, `syscall/{mod.rs, misc.rs}`.
- **Baseline & Assessment:** Verified `v6.12` `include/uapi/linux/time.h` and `kernel/time/posix-timers.c` introduce **zero** new `CLOCK_*` IDs or `timer_*`/`itimer`/`nanosleep` UAPI changes (`timerfd` `read_iter` belongs to `kernel/poll` / `kernel/aio`). **No changes required.**

#### 3. `kernel/boot` (**P3**, No Compat Risk)
- **Sources:** `inittab.rs`, `kernel.rs` (`INIT`), `syscall/misc.rs` (`reboot`), `machine.rs` (lifecycle).
- **Baseline & Assessment:** `include/uapi/linux/reboot.h` in `v6.12` is identical to `6.1`. **No changes required.**

#### 4. `kernel/bug` (**P3**, No Compat Risk)
- **Sources:** `bug.rs`, `watchdog.rs`, `kernel.rs` (`Hold*`), `machine.rs` (`take_kills`/`stall`), `syscall/mod.rs` (`0xa991`).
- **Baseline & Assessment:** Appine-internal panic containment, `KillReport`, BKL watchdog, and `test-hooks` fault injector with no guest Linux UAPI surface. **No changes required.**

#### 5. `kernel/exec` (**P1/P3**, Low Compat Risk)
- **Sources:** `loader.rs`, `syscall/proc.rs` (`execve`/`execveat`).
- **Baseline & Assessment:** `loader.rs:722-744` populates 20 `auxv` entries and caches `mm.auxv` (`loader.rs:753`), ready for `PR_GET_AUXV`. `execveat` flags (`AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW`) and `fs/binfmt_elf.c` segment alignment (`exec.md:131`) already match `v6.12` (**P3**). Clear `mm.mdwe` on `execve` (`syscall/proc.rs`) when `PR_MDWE_NO_INHERIT` is set, coupled with Phase 1 `PR_SET_MDWE` (**P1**). Leave `AT_RSEQ_*` omitted while `rseq` is `-ENOSYS`.

#### 6. `kernel/ns` (**P1**, Medium Compat Risk)
- **Sources:** `nsproxy.rs`, `pidns.rs`, `syscall/ns.rs`, `syscall/proc.rs` (`unshare`), `syscall/misc.rs` (timens), `cred.rs` (`UserNs`).
- **Baseline:** `syscall/ns.rs:475-520` implements only `NS_GET_USERNS` (`0xb701`)..`NS_GET_OWNER_UID` (`0xb704`), explicitly omitting `NS_GET_MNTNS_ID` (`ns.rs:483`).
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Implement `NS_GET_MNTNS_ID` (`_IOR(0xb7, 5, __u64)`, Linux 6.11) returning 64-bit `MntNs::unique_ns_id` (`-EINVAL` on non-mnt nsfd) (**P1**).
  - Export `open_ns_fd` for `FileKind::Pidfd`'s `PIDFD_GET_*_NAMESPACE` (`_IO(0xFF, 1..=10)`, Linux 6.11) with `may_ptrace` check (**P1**).
  - Implement `NS_GET_{PID,TGID}_{FROM,IN}_PIDNS` (`_IOR(0xb7, 6..=9, int)`) and `NS_MNT_GET_{INFO,NEXT,PREV}` (`_IOR(0xb7, 10..=12, struct mnt_ns_info)`, `MNT_NS_INFO_SIZE_VER0 = 16`, Linux 6.12) (**P2**). Exclude `NS_GET_ID` (`13`, post-6.12).

#### 7. `kernel/futex` (**P1**, Medium–High Compat Risk)
- **Sources:** `futex.rs`, `syscall/{misc.rs, fast.rs}`.
- **Baseline:** `futex(98)` and `futex_waitv(449)` (`misc.rs:453-524`) support `FUTEX_32` (`2`) and `FUTEX_PRIVATE_FLAG` (`128`); `454..=456` return `-ENOSYS`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Implement `#454` `futex_wake`, `#455` `futex_wait`, `#456` `futex_requeue` (Linux 6.7) in `futex.rs` / `syscall/misc.rs` and wire in `syscall/mod.rs`, supporting only `v6.12` `FUTEX2_VALID_MASK` (`FUTEX2_SIZE_MASK | FUTEX2_PRIVATE` = `0x83`: `FUTEX2_SIZE_{U8,U16,U32,U64}` `0..3` and `FUTEX2_PRIVATE` `0x80`, rejecting `FUTEX2_NUMA` `0x04` [Linux 6.16] with `-EINVAL`) (**P1**).
  - Extend `futex_waitv` (`misc.rs:478`) to share `futex_parse_waitv` size/range checks (**P1**).

#### 8. `kernel/signal` (**P0**, High Compat Risk)
- **Sources:** `signal.rs`, `syscall/sig.rs`, `coredump.rs`, `klog.rs`, `stub.rs`, `errno.rs`, `debug.rs`, `fd.rs` (`SignalFd`), `syscall/{mod.rs, misc.rs}`, `task.rs`.
- **Baseline:** `RELEASE` (`misc.rs:81`) and `show_unhandled` (`signal.rs:987`) hardcode `6.1.0-appine`; `tainted_text` (`signal.rs:1064`) has 19 flags; `pidfd_send_signal` (`sig.rs:147`) rejects `flags != 0`; `check_syslog_permissions` (`misc.rs:1047-1067`) allows `CAP_SYS_ADMIN` fallback; `coredump.rs:160-198` lacks `%C`; `klog.rs:43` caps `LOG_LINE_MAX` at `992`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Update `RELEASE` (`misc.rs:81`) and `signal.rs:987` to `6.12.0-appine` (**P0**).
  - Support `PIDFD_SIGNAL_THREAD` (`1`), `PIDFD_SIGNAL_THREAD_GROUP` (`2`), `PIDFD_SIGNAL_PROCESS_GROUP` (`4`) in `pidfd_send_signal` (`sig.rs:140-208`, Linux 6.9) (**P1**).
  - Remove `CAP_SYS_ADMIN` fallback + `sys_admin_warned` in `check_syslog_permissions` (`misc.rs:1047-1067`, `klog.rs:145`, Linux 6.8/6.9) so `!CAP_SYSLOG` returns `EPERM` (**P1**).
  - Raise `klog::LOG_LINE_MAX` (`klog.rs:43`, `fs.rs:3891, 6528`) to `1024` (`PRINTKRB_RECORD_MAX`, Linux 6.2) (**P2**).
  - Add `%C` (CPU ID) in `coredump.rs:160-198` (Linux 6.2) (**P2**), and `TAINT_FWCTL` (`('J', ' ')` at bit 19) in `signal.rs:1064` (Linux 6.12) (**P3**).

#### 9. `kernel/ptrace` (**P3**, No Compat Risk)
- **Sources:** `ptrace.rs`, `syscall/ptrace.rs`.
- **Baseline & Assessment:** `regset_shape` (`syscall/ptrace.rs:425-438`) returns `EINVAL` for unadvertised `NT_ARM_*` regsets. Since `core/engine` does not advertise SME2 (`NT_ARM_ZT` `0x40d`, 6.3), FPMR (`NT_ARM_FPMR` `0x40e`, 6.9), or POE (`NT_ARM_POE` `0x40f`, 6.12), returning `EINVAL` already matches Linux `v6.12`. (`PTRACE_SET_SYSCALL_INFO` `0x4212` is Linux 6.16, excluded; `0x420f` in `v6.12` is `PTRACE_GET_RSEQ_CONFIGURATION`, and `syscall/ptrace.rs:50` stops at `PTRACE_GET_SYSCALL_INFO = 0x420e`.) **No changes required.**

#### 10. `kernel/vdso` (**P0**, High Compat Risk)
- **Sources:** `vdso.rs`.
- **Baseline & Concrete Changes:**
  - Update `const VERSION_CODE: u32 = 6 << 16 | 12 << 8;` (`0x0006_0c00`) at `vdso.rs:270` and its unit test at `vdso.rs:860-865` (**P0**).
  - Retain `hide_others` (`vdso.rs:247-264`) hiding `__kernel_getrandom` (**P0** baseline; exposing `__kernel_getrandom` with `vvar` RNG page + `MAP_DROPPABLE` is deferred to **P3**).

#### 11. `kernel/cred` (**P2**, Low–Medium Compat Risk)
- **Sources:** `cred.rs` (excluding `UserNs`), `syscall/cred.rs`, `seccomp.rs`.
- **Baseline & Assessment:** `CAP_LAST_CAP` (`cred.rs:64-65`, `misc.rs:74`) remains `40` in `v6.12`. `seccomp::CACHED_NRS = 512` (`seccomp.rs:100`) already covers `#451..#462`.
- **Concrete Changes:** Implement `#459` `lsm_get_self_attr`, `#460` `lsm_set_self_attr`, `#461` `lsm_list_modules` (Linux 6.8, `include/uapi/linux/lsm.h`: returning `[LSM_ID_CAPABILITY = 100]` from `lsm_list_modules`, `EOPNOTSUPP` for get/set after attr/flags checks) in `syscall/cred.rs` + `syscall/mod.rs` (**P2**).

---

### 3.2 `core/kernel`: VFS, File I/O, Mounts, Overlay, FUSE, Locks, Pipes, Xattr, Inotify, AIO, Loop & Store (13 Modules)

#### 12. `kernel/vfs` (**P0**, High Compat Risk)
- **Sources:** `vfs/{mod.rs, dev.rs}`, `syscall/fs.rs` (VFS), `syscall/mount.rs` (`parse_tmpfs`).
- **Baseline:** `openat`/`openat2` (`fs.rs:255-356, 1789`) do not reject `O_CREAT | O_DIRECTORY` with `EINVAL`; `openat2` `RESOLVE_CACHED` (`fs.rs:347`) rejects `O_DIRECTORY` with `EAGAIN`; `fchmodat2` (`#452`) is `ENOSYS`; `open_store_with`/`open_tmpfile` (`fs.rs:897, 1764-1775`) reject `O_DIRECT` on `Fs::Tmpfs`; `statx` (`fs.rs:7958-8027`) emits only `STATX_BASIC_STATS | STATX_MNT_ID`; `parse_tmpfs` (`mount.rs:840-913`) lacks `noswap`/`quota`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Implement `fchmodat2` (`#452`, Linux 6.6) supporting `AT_SYMLINK_NOFOLLOW` (`EOPNOTSUPP` on store symlinks) and `AT_EMPTY_PATH` (**P0**).
  - Reject `O_CREAT | O_DIRECTORY` with `Errno::EINVAL` in `openat`/`openat2` (Linux 6.4), and remove plain `O_DIRECTORY` from `openat2` `RESOLVE_CACHED` `busy` mask (`fs.rs:347`, keeping `O_TMPFILE_BIT`) (**P0**).
  - Permit `O_DIRECT` on `Fs::Tmpfs` regular files in `open_store_with` (`fs.rs:1769`) and `open_tmpfile` (`fs.rs:897`, Linux 6.6) (**P1**).
  - Accept `noswap` (Linux 6.4) and `quota`/`usrquota`/`grpquota` (Linux 6.6, or stub/record cleanly) in `parse_tmpfs` (`mount.rs:853-913`) (**P1**).
  - Support `STATX_MNT_ID_UNIQUE` (`0x4000`, Linux 6.8) in `encode_statx_attrs` (`fs.rs:7991-8027`) using 64-bit `Mount::unique_id`; leave `STATX_SUBVOL` (`0x8000`, 6.10) and `STATX_WRITE_ATOMIC` (`0x10000`, 6.11) clear in `stx_mask` (**P1**).

#### 13. `kernel/files` (**P0**, High Compat Risk)
- **Sources:** `fd.rs`, `gpu.rs`, `syscall/gpu.rs`, `syscall/fs.rs` (`open*`/`close*`/`dup*`/`fcntl`/`ioctl`/`memfd_create`/`name_to_handle_at`).
- **Baseline:** `OpenFile` (`fd.rs:251-335`) has no `created: bool` (`FMODE_CREATED`); `fcntl` (`fs.rs:2311-2463`) lacks `F_DUPFD_QUERY` (`1027`) and `F_CREATED_QUERY` (`1028`); `name_to_handle_at` (`fs.rs:1540-1583`) lacks `AT_HANDLE_MNT_ID_UNIQUE` (`0x001`); `memfd_create` (`fs.rs:2261-2309`) ignores `vm.memfd_noexec`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Implement `F_DUPFD_QUERY` (`1027`, Linux 6.10) in `fcntl` (including the `O_PATH` allowlist at `fs.rs:2315`) comparing `Rc::ptr_eq` (**P0**).
  - Add `pub created: bool` on `OpenFile` (`fd.rs:251`), populate on `O_CREAT` file creation (`fs.rs:677`), and implement `F_CREATED_QUERY` (`1028`, Linux 6.12) in `fcntl` (**P0**).
  - Support `AT_HANDLE_MNT_ID_UNIQUE` (`0x001`, Linux 6.12) in `name_to_handle_at` (`fs.rs:1548, 1580`) writing 64-bit `unique_id` (**P1**).
  - Wire `memfd_create` (`fs.rs:2279-2291`) to PID-namespace `vm.memfd_noexec` (`0`/`1`/`2`, Linux 6.3) (**P1**).
  - Keep `syscall/gpu.rs` Venus DRM render-node ioctls unchanged (`VIRTGPU_*` core ABI unchanged in `v6.12`).

#### 14. `kernel/fileio` (**P1**, Medium Compat Risk)
- **Sources:** `syscall/fs.rs` (I/O, seek, clone, truncate, fallocate, sync, `cachestat`). *(Note: `.agents/MODULES.md:22` omits `cachestat` even though `.agents/maps/kernel/fileio.md:21,60` documents it.)*
- **Baseline:** `vectored_inner` (`fs.rs:3942-3955`) invokes per-iovec `read_file_inner` on `TimerFd`/`SignalFd` (breaking split `readv`); `cachestat` (`fs.rs:7572-7594`) returns `[0; 5]` instead of `ESPIPE` on pipes/sockets; `pvectored` (`fs.rs:3232-3252`) already handles `RWF_NOAPPEND` (`0x20`).
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Add `read_iter`-style scatter across iovecs for `IoPath::TimerFd` and `IoPath::SignalFd` in `fs.rs` (`vectored_inner`, Linux 6.10) (**P1**).
  - Return `Err(Errno::ESPIPE)` for `FileKind::Pipe(_)`, `FileKind::Socket(_)`, and non-seekable streams in `cachestat` (`fs.rs:7583-7588`) plus `off.checked_add(len)` validation (**P1**).
  - Optionally recognize `RWF_ATOMIC` (`0x40`, Linux 6.11) returning `EOPNOTSUPP` (already covered by `RWF_SUPPORTED` mask at `fs.rs:3241`) (**P3**).

#### 15. `kernel/mount` (**P1**, High Compat Risk)
- **Sources:** `syscall/mount.rs`, `vfs/mod.rs` (mount table, `Mount`, `MntNs`).
- **Baseline:** `statmount` (`457`), `listmount` (`458`), `fsopen`..`fspick` (`430..433`) are `ENOSYS`; `move_flags` (`mount.rs:968-976`) lacks `MOVE_MOUNT_BENEATH` (`0x200`); `may_mount_on` (`mount.rs:1960-1971`) already implements `6.12` `mount08` `/proc/<pid>/fd{,info}` `ENOENT`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Add 64-bit monotonic `unique_id: u64` on `Mount` and `unique_ns_id: u64` on `MntNs` (`vfs/mod.rs`) (**P1**).
  - Implement `statmount` (`457`) and `listmount` (`458`) in `syscall/mount.rs` strictly per `v6.12` `include/uapi/linux/mount.h`: `struct mnt_id_req` (`MNT_ID_REQ_SIZE_VER0 = 24`, `MNT_ID_REQ_SIZE_VER1 = 32`, `__u32 spare` at offset 4 which **must be `0`, returning `-EINVAL` if non-zero**, `__u64 mnt_id`, `__u64 param`, `__u64 mnt_ns_id` for foreign mount-ns queries; **NO** `mnt_ns_fd` [6.18] or `mnt_fd`/`STATMOUNT_BY_FD` [7.0]), `LSMT_ROOT` (`!0u64`), and `STATMOUNT_*` bits **`0x01..0x80` ONLY** (**P1**).
  - Implement `MOVE_MOUNT_BENEATH` (`0x200`, Linux 6.5) in `move_flags` / `move_tree` (**P1**).
  - Implement `fsopen` (`430`), `fsconfig` (`431`), `fsmount` (`432`), `fspick` (`433`) (`FileKind::FsContext`) wrapping existing filesystems (**P1**).

#### 16. `kernel/aio` (**P1**, Medium Compat Risk)
- **Sources:** `syscall/aio.rs`.
- **Baseline & Concrete Changes:** `has_iter` (`aio.rs:242-263`) explicitly returns `false` for `FileKind::TimerFd(_)` and `FileKind::SignalFd(_)`. Update `aio.rs:246-247` to return `!write` (`true` for reads, `false` for writes) matching Linux 6.10 `.read_iter()` + `FMODE_NOWAIT`, and verify non-blocking/poll semantics in `aio::read_write` (**P1**).

#### 17. `kernel/fuse` (**P0/P1/P2**, Medium Compat Risk)
- **Sources:** `vfs/fuse.rs`, `syscall/fuse.rs`.
- **Baseline:** `KERNEL_MAJOR = 7`, `KERNEL_MINOR = 37` (`vfs/fuse.rs:71-72`); `dev_ioctl` (`syscall/fuse.rs:1277`) returns `EINVAL` on `FUSE_DEV_IOC_CLONE` from an unattached `/dev/fuse`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Return `Errno::EPERM` when `d.conn.is_none()` on `FUSE_DEV_IOC_CLONE` (`syscall/fuse.rs:1277`) (**P0**, Phase 1 — unblocks `tests/guest/linux612.c` cutover).
  - Bump `KERNEL_MINOR` (`vfs/fuse.rs:72`) from `37` to **`41`** (`v6.12`; `7.42` `FUSE_OVER_IO_URING` is 6.14, excluded) and parse `flags2` in `fuse_init_in`/`out` while leaving unimplemented `flags2` bits (`FUSE_ALLOW_IDMAP`, `FUSE_CREATE_SUPP_GROUP`, etc.) unadvertised (**P1**, Phase 2).
  - Implement `FUSE_HAS_EXPIRE_ONLY` (`7.38`) and evaluate `FUSE_STATX` (`7.39`) / `FUSE_PASSTHROUGH` (`7.40`, `FUSE_DEV_IOC_BACKING_OPEN`/`CLOSE`) (**P2**, Phase 2).

#### 18. `kernel/overlay` (**P2**, Medium Compat Risk)
- **Sources:** `vfs/overlay.rs`, `vfs/mod.rs`, `syscall/{fs.rs, mount.rs}`.
- **6.1 → 6.12 Deltas & Concrete Changes:** Support `verity=` (`off` vs `on`/`require` `EOPNOTSUPP`, Linux 6.6), `override_creds=on|off`, and `uuid=auto|null` (`overlay.rs:371-503`; note `overlay.rs:400` already supports `uuid=on|off`, which must be preserved alongside `auto|null`) (**P2**); support `lowerdir+` / `datadir+` (Linux 6.7–6.8) once `fsopen`/`fsconfig` lands in `kernel/mount` (**P2**). Note upstream `6.12` default remains `redirect_dir=off`/`follow` (CI `ubuntu-24.04-arm` sets `CONFIG_OVERLAY_FS_REDIRECT_DIR=y`).

#### 19. `kernel/loop` (**P0/P2**, Low–Medium Compat Risk)
- **Sources:** `syscall/loopdev.rs`.
- **6.1 → 6.12 Deltas & Concrete Changes:** Update `valid_block_size` (`loopdev.rs:1067-1073`) from `512..=4096` to `512..=65536` (`BLK_MAX_BLOCK_SIZE = 64 KiB` with THP, Linux 6.10+) (**P0**, Phase 1 — unblocks `tests/guest/linux612.c` cutover). Decide whether to keep synchronous `LOOP_CLR_FD` unbind at `opens == 1` or emulate deferred `lo_release` unbind (`tests/guest/linux61.c:158-163`, `tests/diff/loop.sh:10-12`) (**P2**, Phase 2).

#### 20. `kernel/inotify` (**P2**, Low Compat Risk)
- **Sources:** `syscall/inotify.rs`.
- **Assessment:** `inotify` UAPI is unchanged across `6.1`–`6.12` (`fanotify` `262..263` stays `ENOSYS`; `FAN_MNT_*` is 6.14). Optional **P2** alignment: reorder FUSE atomic `CREATE` notifications (`IN_OPEN` before `IN_CREATE` as in `6.8+`, `tests/diff/fuse-tools.sh:97`).

#### 21. `kernel/store` (**P3**, Low Compat Risk)
- **Sources:** `vfs/{store.rs, import.rs, browse.rs}`, `lib.rs`.
- **Assessment:** `setattr_should_drop_sgid` (6.2+) is already present (`store.rs:1755, 1781, 5222`), and `tmpfs` `O_DIRECT` needs no `store.rs` schema change (zero P2 work items). Optional `btime_ns` column if `STATX_BTIME` is prioritized (**P3**).

#### 22. `kernel/locks` (**P3**, Low Compat Risk)
- **Sources:** `locks.rs`, `syscall/lease.rs`, `syscall/fs.rs` (`flock`/fcntl locks).
- **Assessment:** No `6.1` → `6.12` UAPI, flag, or `/proc/locks` format changes in `fs/locks.c`. **No changes required.**

#### 23. `kernel/pipe` (**P3**, Low Compat Risk)
- **Sources:** `pipe.rs`, `syscall/fs.rs` (`pipe2`, `splice`, `tee`, `vmsplice`, FIFO).
- **Assessment:** No `6.1` → `6.12` UAPI changes (`/dev/zero` and `/dev/full` splice already match `6.8+`, `kernel/pipe.md` D2). **No changes required.**

#### 24. `kernel/xattr` (**P3**, Low Compat Risk)
- **Sources:** `syscall/xattr.rs`, `vfs/acl.rs`.
- **Assessment:** No `6.1` → `6.12` UAPI changes (`*xattrat` `#463..#466` are **6.13** and must remain `-ENOSYS`). **No changes required.**

---

### 3.3 `core/kernel`: Procfs, Sysctl, Sysfs, Cgroups, TTY & IPC (6 Modules)

#### 25. `kernel/procfs` (**P0/P1/P2**, High Compat Risk)
- **Sources:** `pseudo.rs` (excluding sysctl/sysfs sections).
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Update `/proc/version` (`pseudo.rs:2881`) to `6.12.0-appine` (**P0**).
  - Extend `HWCAP2_NAMES` (`pseudo.rs:4353-4374`) from 20 to 64 entries matching `v6.12` `arch/arm64/kernel/cpuinfo.c` (**P1**).
  - Support `PROCMAP_QUERY` (`_IOWR('f', 17, struct procmap_query)`, 6.11) on `Entry::Maps` and `PAGEMAP_SCAN` (`_IOWR('f', 16, struct pm_scan_arg)`, 6.7) on `Entry::Pagemap` via `syscall/fs.rs::ioctl` (**P1**/**P2**).
  - Emit `Zswap: 0 kB`, `Zswapped: 0 kB`, `SecPageTables: 0 kB` in `/proc/meminfo` (`pseudo.rs:4404-4428`) and `KSM: 0 kB` (Linux 6.6) + `sl`/`dp` `VmFlags` (`pseudo.rs:3924-3951`) in `smaps`/`smaps_rollup` (**P2**).

#### 26. `kernel/sysctl` (**P0/P1/P2**, Medium–High Compat Risk)
- **Sources:** `pseudo.rs` (`STATIC`, `RECORDED`, `NetConf`, `NetSysctl`, `IpcSysctl`, `UtsSysctl`, `PidSysctl`). *(Discrepancy: `.agents/MODULES.md:33` omits `NetStatic`, `IpcSysctl`, `UtsSysctl`, `PidSysctl`, which exist at `pseudo.rs:2962-3006`.)*
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Update `sys/kernel/osrelease` (`pseudo.rs:3059`) to `"6.12.0-appine\n"` (**P0**). (`CAP_LAST_CAP` stays `40`.)
  - Add `sys/dev/tty/legacy_tiocsti` (Linux 6.2, default `0`) (**P0**) and `sys/vm/memfd_noexec` (Linux 6.3, default `0`) (**P1**) to `STATIC`/`RECORDED`, plus optional `sys/kernel/io_uring_disabled` (`2`) / `io_uring_group` (`6.6`) (**P2**).
  - Update `sysctl_kind` / `owner_of` (`pseudo.rs:2233-2308`, `syscall/fs.rs:1092-1116`) so `IpcSysctl` grants write access to `cred.ns_capable(&ipc.0.owner, cap::SYS_RESOURCE)` (Linux 6.9 `ipc_sysctl.c`/`mq_sysctl.c`) (**P2**).

#### 27. `kernel/sysfs` (**P2**, Medium Compat Risk)
- **Sources:** `pseudo.rs` (`SYS_*`, `BLOCK_FILES`, `NET_FILES`, `CPU_FILES`, `HOST_CPU_FILES`). *(Discrepancy: `.agents/MODULES.md:34` omits `SYS_DEV_BLOCK_DIR`, `ROOT_BLOCK_DEV`, `ROOT_PART_START`, `SysDevBlock` at `pseudo.rs:582-652`.)*
- **6.1 → 6.12 Deltas & Concrete Changes:** Add `/sys/kernel/sched_ext/{state,enable_seq}` (`"disabled\n"`, `"0\n"`, Linux 6.12) to `SYS_STATIC` (`pseudo.rs:592-642`) (**P2**); optionally add `/sys/devices/system/cpu/vulnerabilities/*` stubs (**P3**).

#### 28. `kernel/cgroup` (**P0**, High Compat Risk)
- **Sources:** `cgroup.rs`, `bpf.rs`, `syscall/bpf.rs`.
- **Baseline:** `cgroup.rs:110` registers `memory.peak` as `0o444`; lacks `pids.peak` / `pids.events.local`; `cgroup.stat` (`763-766`) omits `nr_subsys_*`; `memory.stat` (`886-951`) stops at 6.1 fields; `syscall/bpf.rs:29, 31, 148` uses `ATTR_SIZE = 144`, `INFO_SIZE = 232`, `bpf::sha1`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Change `memory.peak` (`cgroup.rs:110`) from `0o444` to `0o644` and implement write-to-reset (`memory_peak_write`, Linux 6.12) (**P0**).
  - Bump `ATTR_SIZE` (`syscall/bpf.rs:29`) from `144` to **`152`** (`log_true_size` 6.4, `prog_token_fd` 6.9) so `tail_zero` accepts `v6.12` `union bpf_attr`; keep `INFO_SIZE = 232` and `bpf::sha1` (6.12 still uses SHA-1; `fd_array_cnt` and SHA-256 are 6.14+) (**P0**). Handle `log_true_size` / reject `BPF_TOKEN_CREATE` cleanly (`EOPNOTSUPP`).
  - Add `pids.peak` (`6.11`), `pids.events.local` + hierarchical `pids.events`, `cgroup.stat` `nr_subsys_<name>` / `nr_dying_subsys_<name>`, `memory.swap.peak` (`0o644`), `memory.events` `oom_group_kill`, `cpu.stat` `core_sched.force_idle_usec`, `cpuset.cpus.exclusive` (`6.7`), and `memory.stat` `zswap`/`zswapped`/`file_thp`/`anon_thp` (**P1**/**P2**).

#### 29. `kernel/tty` (**P0**, High Compat Risk)
- **Sources:** `tty.rs`, `syscall/tty.rs`, `terminal.rs`.
- **6.1 → 6.12 Deltas & Concrete Changes:** Add `Kernel::legacy_tiocsti: bool` (default `false` = `0`) backed by `/proc/sys/dev/tty/legacy_tiocsti` (Linux 6.2 `83efeeeb3d04`), and update `TIOCSTI` (`syscall/tty.rs:715-731`) to return `Err(Errno::EIO)` when `!legacy_tiocsti && !capable(CAP_SYS_ADMIN)` regardless of `is_ctty` (**P0**). `termios2` and `n_tty` are unchanged in `v6.12`.

#### 30. `kernel/ipc` (**P2**, Low–Medium Compat Risk)
- **Sources:** `ipc.rs`, `syscall/{ipc.rs, mqueue.rs}`.
- **6.1 → 6.12 Deltas & Concrete Changes:** Core SysV IPC and POSIX mqueue syscalls, limits, and `/proc/sysvipc/*` formats are unchanged in `6.1`–`6.12`. Coordinate with `kernel/sysctl` so `IpcSysctl` permits `ns_capable(&ipc.owner, cap::SYS_RESOURCE)` writes inside child `user_ns` + `ipc_ns` (Linux 6.9) (**P2**).

---

### 3.4 `core/kernel`: Networking & Multiplexing (8 Modules)

#### 31. `kernel/net` (**P2**, Low–Medium Compat Risk)
- **Sources:** `net.rs`, `syscall/net.rs`, `portmap.rs`, `traffic.rs`, `origdst.rs`.
- **6.1 → 6.12 Deltas & Concrete Changes:** Host passthrough (`syscall/net.rs:2053, 2621`) already inherits `SO_BUSY_POLL` unprivileged behavior (6.4) and returns `ENOPROTOOPT` for `SO_PEERPIDFD` on `AF_INET` and `TCP_AO_*` (`6.5`–`6.7`) when absent on host. Explicitly reject `MSG_SOCK_DEVMEM` (`0x2000000`) / `SO_DEVMEM_DONTNEED` (`80`, Linux 6.12) with `EOPNOTSUPP`/`ENOPROTOOPT` (`syscall/net.rs:1874, 4136`), and review the 256 B `setsockopt`/`getsockopt` cap if `TCP_AO_*` passthrough is desired (**P2**). Optionally add `TCPAO*` counters to `NETSTAT_TCP` (`net.rs:2996-3020`) (**P3**). `SOCK_MIN_SNDBUF` (`4608`) / `SOCK_MIN_RCVBUF` (`2304`) are unchanged in `v6.12`.

#### 32. `kernel/rawicmp` (**P3**, No Compat Risk)
- **Sources:** `rawicmp.rs`, `syscall/net.rs` (`raw_recv`, `take_errors`).
- **Assessment:** `net/ipv4/ping.c`, `ICMP_FILTER`, `ICMPV6_FILTER`, and `IP_RECVERR` saw no UAPI changes in `6.2`–`6.12`. **No changes required.**

#### 33. `kernel/route` (**P3**, Low Compat Risk)
- **Sources:** `route.rs`.
- **Assessment:** `get_input` (`route.rs:645-647`) returns `EXDEV` on down/unaddressed `iif`, which **still matches Linux `v6.12`** (`EXDEV → EINVAL` landed in **6.13**). Do **not** alter `route.rs:646`. **No changes required.**

#### 34. `kernel/netlink` (**P2**, Low Compat Risk)
- **Sources:** `net.rs` & `syscall/net.rs` (netlink sections).
- **Assessment:** `RTM_MAX = 123`, `ngroups() = 36` (`RTNLGRP_MAX`), and `AF_MAX = 46` (`net.rs:903, 2195, 2526`) match `v6.12` (`RTNLGRP_IPV4_MCADDR` is 6.13/6.14); `nlctrl` already implements 6.8 `CTRL_CMD_GETPOLICY`. Audit `DumpMessages::next_datagram` (`net.rs:685-715`) if 6.12 difftests expect `NLMSG_DONE` coalescing (**P2**).

#### 35. `kernel/netns` (**P1**/**P2**, Medium Compat Risk)
- **Sources:** `netns.rs`, `netdev.rs`, `forward.rs`, `netconf.rs`.
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Remove `if dev.borrow().up { return Err(Errno::EBUSY.into()); }` in `netdev.rs:1142-1144` to allow live renaming of `IFF_UP` virtual devices (Linux 6.2) (**P1**).
  - Update `netconf.rs` `V6` (`70-129`) and `SYSCTLS` (`359-522`) with `6.2`–`6.12` sysctls (`accept_ra_min_lft` 6.5, `ra_honor_pio_{life,pflag}`, `ipv4/tcp_shrink_window`, `ipv4/tcp_rto_min_us`, `ipv4/tcp_plb_*` 6.2, `tcp_rmem[0] >= 4096`) after diffing `v6.12` `sysctl_net_ipv4.c` / `addrconf.c` (**P2**).

#### 36. `kernel/nft` (**P2**, Low Compat Risk)
- **Sources:** `nft.rs`.
- **Baseline & Concrete Changes:** Already implements `6.3` `NFT_MSG_DESTROY*` and `6.8` dumps. Add `"inner"` expression (`nft.rs:1161-1201`, Linux 6.2) and handle `NFT_TABLE_F_PERSIST` (`0x2`, `nft.rs:1305`, Linux 6.9) (**P2**).

#### 37. `kernel/unix` (**P1**, High Compat Risk)
- **Sources:** `unix.rs`, `syscall/unix.rs`.
- **Baseline:** `syscall/unix.rs:987-1060` lacks `SO_PASSPIDFD` (`76`), `SO_PEERPIDFD` (`77`), and `SCM_PIDFD` (Linux 6.5). Worse, `SockOpts::set` (`net.rs:4627-4629`) causes `setsockopt(SOL_SOCKET, SO_PASSPIDFD, ...)` to **silently succeed as a no-op** (`unix.rs:1001`) while `recvmsg` never attaches `SCM_PIDFD`!
- **Concrete Changes:** Capture peer `Weak<RefCell<ThreadGroup>>` at `pair`/`listen`/`connect`; implement `SO_PASSPIDFD` (`76`), `SO_PEERPIDFD` (`77`, requiring `&mut Cx` on `unix::getsockopt`), and `SCM_PIDFD` delivery in `deliver()` (`syscall/unix.rs:902-971`), and reject `setsockopt(SO_PEERPIDFD)` with `ENOPROTOOPT` (**P1**). (`collect_once` cycle GC already satisfies 6.10 SCC semantics.)

#### 38. `kernel/poll` (**P1**, High Compat Risk)
- **Sources:** `syscall/{poll.rs, timerfd.rs}` (+ `syscall/{fs.rs, aio.rs}` touchpoints).
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Emit `POLLIN | POLLRDNORM | POLLHUP` on reaped `FileKind::Pidfd` in `readiness()` (`poll.rs:2826-2827`, Linux 6.9) (**P1**).
  - Support `read_iter` vectored `readv` on `TimerFd` (coordinate with `kernel/fileio` / `kernel/aio`, Linux 6.10) (**P1**).
  - Add `EPIOCSPARAMS` (`_IOW(0x8A, 0x01, struct epoll_params)`) and `EPIOCGPARAMS` (`_IOR(0x8A, 0x02, struct epoll_params)`) in `syscall/fs.rs::ioctl` (Linux 6.9) (**P2**).
  - Keep `epoll_pwait` `access_ok` (`EFAULT`) before `fdget` (`EBADF`) at `poll.rs:1976-1986` — matches `v6.12`!

---

### 3.5 `core/kernel`: Memory Management (5 Modules)

#### 39. `kernel/mm` (**P1**, Medium–High Compat Risk)
- **Sources:** `mm.rs`, `syscall/mem.rs`, `uaccess.rs`, `task.rs` (page fault).
- **6.1 → 6.12 Deltas & Concrete Changes:**
  - Implement `mseal` (`#462`, Linux 6.10): add `sealed: bool` to `Vma` (`mm.rs:1139`), preserve across split/clone/mremap/fork, enforce `can_modify` (`EPERM`) across `munmap` (atomic pre-check), `MAP_FIXED` overwrite, `mprotect`, `mremap`, `brk` shrink, and destructive `madvise` on non-writable anon VMAs, and emit `"sl"` in `smaps` `VmFlags` (`pseudo.rs:3924`) (**P1**).
  - Enforce `PR_SET_MDWE` / `PR_GET_MDWE` (`65`/`66`, Linux 6.3/6.6) in `mmap` (`PROT_WRITE | PROT_EXEC` → `EACCES`), `Mm::protect`, and `shmat` (**P1**).
  - Implement `MAP_DROPPABLE` (`0x08`, Linux 6.11) in `MAP_VALIDATE_KNOWN` (`syscall/mem.rs:28-42`) and `Mm::map` (require `MAP_ANONYMOUS`, reject `MAP_LOCKED`, force `noreserve` + `wipeonfork` + `droppable`, skip `mlock*`, emit `"dp"` in `smaps`) (**P1**).
  - Implement `PROCMAP_QUERY` (`_IOWR('f', 17, struct procmap_query)`, 6.11) on `/proc/<pid>/maps` (**P1**) and `PAGEMAP_SCAN` (`_IOWR('f', 16, struct pm_scan_arg)`, 6.7) on `/proc/<pid>/pagemap` (**P2**).
  - Add `MEMBARRIER_CMD_GET_REGISTRATIONS` (`1 << 9`, 6.3) to `syscall/misc.rs:1520` (**P2**).
  - Keep `userfaultfd` (`#282`), `process_madvise` (`#440`), `pkey_*` (`#288..#290`), and `MADV_COLLAPSE` (`25`) as `ENOSYS`/`EINVAL` (**P3**); exclude `MADV_GUARD_*` (6.13).

#### 40. `kernel/cow` (**P2**, Low Compat Risk)
- **Sources:** `mm.rs` (`fork` & `Copy-on-write` sections).
- **Concrete Changes:** `Vma::clone` (`mm.rs:6323`) propagates `sealed` and `droppable`; because `MAP_DROPPABLE` sets `wipeonfork` and `noreserve`, `Mm::fork` automatically zeroes child mappings and skips `lend()` / `commit_too_big`. Copy `mm.mdwe` on `fork` unless `PR_MDWE_NO_INHERIT` is set (**P2**).

#### 41. `kernel/hostmem` (**P2**, Low Compat Risk)
- **Sources:** `mm.rs` (`Host backing` section & `mmap_gpu`).
- **Concrete Changes:** Allocate `MAP_DROPPABLE` VMAs via `Self::new_anonymous(len, false)` (`MAP_NORESERVE`), expose `discard_host` helper for OOM reclaim, and optionally probe host `MAP_DROPPABLE` on 6.11+ hosts with `MAP_NORESERVE` fallback (**P2**). Existing `MAX_DISCARD = 2 MiB` and 16 KiB host alignment remain valid.

#### 42. `kernel/mmu` (**P3**, Low Compat Risk)
- **Sources:** `core/engine/src/c/{mmu.c, cpu.c, internal.h}`, `core/engine/tests/mmu.rs`, `mm.rs` (`Consistency and code`).
- **Assessment:** Keep `HWCAP2_POE` unadvertised (`features.c`) and `pkey_*` (`#288..#290`) as `-ENOSYS` (`!CONFIG_ARM64_POE`). `TCR_EL1.TBI0=1, TBID0=0` (`internal.h:164`) is unchanged in `v6.12`. **No changes required.**

#### 43. `kernel/oom` (**P0/P2**, Low–Medium Compat Risk)
- **Sources:** `oom.rs`, `mm.rs` (`resident_*`, `Mm::release`), `syscall/mem.rs` (`process_mrelease`).
- **Concrete Changes:** Support writable `memory.peak` reset (`Oom::peak` in `oom.rs:64`, read at `cgroup.rs:790-793`, coordinated with `kernel/cgroup` `memory_peak_write` in Phase 1) (**P0**), and discard `v.droppable` pages in `oom::check` (`oom.rs:157-185`) before selecting an OOM victim (**P2**, Phase 2). `oom_badness`, `task_will_free_mem`, and `process_mrelease` UAPI are unchanged in `v6.12`.

---

### 3.6 `core/engine` & `core/hal` (3 Modules)

1. **`engine`** (`core/engine/` except `mmu.c` and `dbt*`, **P3**): `features.c:57-83` masks `AT_HWCAP`/`AT_HWCAP2` strictly via `IMPLEMENTED | INTEGER`, blocking all 6.2–6.12 `AT_HWCAP2` bits `20..63`, and `appine_id_register` (`features.c:126-207`) cleanly returns RAZ for newer `CRm=2..7` ID registers. Only editorial updates to `"Linux 6.1"` comments (`features.c:120`, `internal.h:164`, `tests/interp.rs:554, 568`) are needed.
2. **`engine/dbt`** (`core/engine/src/c/dbt*.c`, `emit.h`, **P3**): `TBI0=1, TBID0=0` (`dbt_routines.c:324`) is invariant in `v6.12`; update comment only.
3. **`hal`** (`core/hal/src/{lib.rs, net.rs}`, **P0**): Update `memfd()` (`lib.rs:754-762`) to pass `libc::MFD_CLOEXEC | MFD_NOEXEC_SEAL` (`0x0008`) with `EINVAL` fallback to `libc::MFD_CLOEXEC` so Linux 6.12 / Android 16 hosts with `vm.memfd_noexec = 2` do not fail with `EACCES`. All other HAL wrappers (`cachestat`, `pagemap`, `copy_file`, `host_vdso`, `ClockWatch`, `Event`, `adjtimex_query`, `net.rs`) already work across `4.14`–`7.x` hosts.

---

### 3.7 `hosts/`, `android/*`, `website`, and `knowledge-loop`

- **`hosts/cli` (`harness/cli`)**: `hosts/cli/src/main.rs` has zero `6.1` dependencies; test updates are tracked in §3.8.
- **`android/setup`, `android/native`, `android/build`, and 16 other `android/*` modules** (`android/service`, `android/reports`, `android/settings`, `android/documents`, `android/terminal`, `android/tabbar`, `android/keys`, `android/file-import`, `android/privacy`, `android/licenses`, `android/vt`, `android/vtcore`, `android/vtview`, `android/vtgestures`, `android/vtrender`, `android/tests`): **No code changes required** for the guest 6.1 → 6.12 upgrade (`Rootfs.kt`, `build.gradle.kts`, `open-url.c`, `Native.kt`, `androidTest/` have zero `6.1.0-appine` assumptions; Android 16 `vm.memfd_noexec = 2` is handled by `hal::memfd`).
- **`website`**: Static homepage/privacy policy; **zero impact** (**P3**).
- **`knowledge-loop` (`AGENTS.md`, `.agents/MODULES.md`, `.agents/maps/`)**: After implementation changes land, refresh affected module maps via `map-module`, record `MODULE:` Decision blocks, and fix the three `.agents/MODULES.md` inventory omissions observed during Step 0 (`kernel/sysctl` omitting `NetStatic`/`IpcSysctl`/`UtsSysctl`/`PidSysctl` at `pseudo.rs:2962-3006`; `kernel/sysfs` omitting `SYS_DEV_BLOCK_DIR`/`ROOT_BLOCK_DEV`/`ROOT_PART_START`/`SysDevBlock` at `pseudo.rs:582-652`; `kernel/fileio` omitting `cachestat` at `fs.rs:7572`).

---

### 3.8 `tests/`, `scripts/` & CI Migration (`harness` [**P0/P1**], `harness/cli` [**P0/P1/P2**], `harness/diff` [**P1**])

- **Module tier attribution:** `harness/cli` owns `hosts/cli/tests/rootfs_programs.rs` and `tests/guest/` (**P0** version-cutover tests, **P1** zombie `ESRCH`, **P2** comment updates); `harness` owns `.github/workflows/ci.yml` (the blocking Phase 1 `cargo test --workspace` gate, **P0**) plus `scripts/dev` and `scripts/ltp` (**P1**); `harness/diff` owns `scripts/difftest` and `tests/diff/*.sh` / `starnix-*` / `gvisor-*` (**P1**).

#### A. Direct Verification of `hosts/cli/tests/` and `tests/guest/` (`harness/cli`)
Direct inspection of `hosts/cli/tests/rootfs_programs.rs:238-259` confirms that `"core.sh.6.1"` at line 259 comes from `core_pattern = 'core.%e.%s.%d'` on `kill -ABRT $$` (`%e = sh`, `%s = SIGABRT = 6`, `%d = dumpable = 1`) — **it is NOT a Linux 6.1 version string and must NOT be modified**.

The actual 6.1-pinned tests requiring updates are:

| File & Location | Test / Check | Current 6.1 Expectation | 6.12 Migration Action | Priority |
|---|---|---|---|---|
| `hosts/cli/tests/rootfs_programs.rs:69-74` | `uname_reports_the_abi_contract` | `"Linux 6.1.0-appine aarch64\n"` | Update to `"Linux 6.12.0-appine aarch64\n"` | **P0** |
| `tests/guest/crashlog.c:229` | `reported()` dmesg scan | `"CPU: %d PID: %d Comm: crashlog Not tainted 6.1.0-appine #1%n"` | Update to `6.12.0-appine` | **P0** |
| `tests/guest/linux61.c:1-178` & `rootfs_programs.rs:313-333` | `answers_of_linux_6_1_that_newer_kernels_changed` | 5 behaviors: (1) `timerfd` split `readv` `EINVAL`; (2) AIO `timerfd`/`signalfd` `EINVAL`; (3) `epoll_pwait` `EFAULT` before `EBADF`; (4) `FUSE_DEV_IOC_CLONE` unattached `EINVAL`; (5) `LOOP_SET_BLOCK_SIZE` `8192` `EINVAL` | Update/rename to `linux612.c`: invert (1)+(2) to success (`read_iter`), invert (4) to `EPERM`, invert (5) to allow `8192`, and **retain (3) `EFAULT` before `EBADF`** (still `6.12`!) | **P0** |
| `tests/guest/tiocsti.c:74` & `rootfs_programs.rs:291-310` | `tiocsti_needs_the_controlling_terminal_or_cap_sys_admin` | Unprivileged `TIOCSTI` on own ctty returns `0` | Update for `dev.tty.legacy_tiocsti = 0` (`EIO` unprivileged, `0` with `CAP_SYS_ADMIN` or when sysctl set to `1`) | **P0** |
| `tests/guest/mm_mount_pseudo.c:544-560` | `test_proc_pid_net_zombie_leader` | Zombie leader `/proc/<pid>/mem` & `pagemap` return `0` (EOF) | Update if adopting `6.8+` `mm_access` `ESRCH` semantics (coordinated with `starnix-process.sh:16-18`) | **P1** |
| `rootfs_programs.rs:362`, `tests/guest/{posix.c:464, stability.c:453,576, mount_api.c:2, fs_io_regressions.c, net_regressions.c:2319}` | Version comments & `net_regressions.c:1800` | `"Linux 6.1"` comments; `EXDEV` route check (`net_regressions.c:1800`) | Update comments to `6.12`; **keep `EXDEV`** at `net_regressions.c:1800` (still `6.12`) | **P2** |

#### B. Version-Guarded Differential Tests (`tests/diff/*.sh`, `gvisor.filters`) & `uname`-Gated Upstream Suites
1. **⚠️ Auto-enabling upstream gtest cases at `uname` = `6.12.x`:**
   - `tests/diff/starnix-process.sh:26-29`: `PrctlTest.SetresuidAndSetresgidNoopPreservesFsIds` skips itself when `uname < 6.3`. At `6.12`, it runs automatically — verify `fsuid`/`fsgid` preservation and unskip.
   - `tests/diff/gvisor-process.sh:16-19`: `PidfdTest.PidfdThread*` self-skips in the upstream test binary when `uname < 6.9` **and** is already listed in `SKIP` at `tests/diff/gvisor-process.sh:19`, so it will not unexpectedly run or fail on cutover; once `PIDFD_THREAD` (`kernel/process`) lands, unskip `PidfdTest.PidfdThread*` in `gvisor-process.sh:19` (when tested against a `>= 6.9` native reference kernel).
2. **Differential cases converging with CI (`~7.0` runner) once `6.12` features land:**
   - `openat2.sh:5-7` & `gvisor-fs.sh:20-22` (`O_CREAT|O_DIRECTORY` `EINVAL` in 6.4); `kmsg.sh:167` (`1024` B in 6.2); `netdev.sh:14-15` (live rename in 6.2); `pty.sh:450-452` (`legacy_tiocsti=0` `EIO` in 6.2); `starnix-proc.sh:20-21` (`io_uring` sysctls in 6.6 if added); `compat5.sh:635` (`tmpfs O_DIRECT` in 6.6); `starnix-process.sh:16-19` & `compat4.sh:640-642` (zombie `ESRCH` in 6.8); `starnix-signal.sh:18-20` (`syslog` dropping `CAP_SYS_ADMIN` in 6.8/6.9); `compat.sh:80-82` & `starnix-process.sh:30-34` (`pidfd` `POLLHUP` & `PIDFD_SIGNAL_THREAD` in 6.9); `aio.sh:325-326` & `vectored-io.sh:6-8` (`timerfd`/`signalfd` `read_iter` in 6.10); `fuse.sh:691-692` (`FUSE_DEV_IOC_CLONE` `EPERM`); `loop.sh:297-298` (`8192` block size); `cgroup.sh:24-26,45-54` & `cgroup-limits.sh:22-24` (`memory.peak` `0644`, `pids.events.local`, `cgroup.stat` `nr_subsys_*`); `mount.sh:154-155` (`mount08` `ENOENT` in 6.12); `ioprio-klog.sh:100-101` (`IOPRIO_PRIO_HINT` in 6.5).
3. **Differential cases remaining `6.12` (do NOT change to match CI `~7.0`):**
   - `starnix-fs.sh:32` (`FsCasefold/*/tmpfs` — 6.13), `compat6.sh:293-294` (`epoll_wait` order — 6.13+), `net-fixes.sh:100-101` (`EXDEV` — 6.13), `compat.sh:1569` (`SECBIT_EXEC_*` — 6.14), `bpf-devices.sh:199-200` (SHA-1 tag / 152 B `bpf_attr`), `starnix-mm.sh:25-26` (`Mremap` ≥ 6.17), `gvisor-net.sh:33` (`VethAddRefusedPeerNetnsLeavesNothing` ≥ 7.0), `mlock-future.sh:152-155` (`MREMAP_FIXED` 6.17+).

#### C. The `6.8` Dev-VM vs. `6.12` Appine vs. `~7.0` CI Inversion (`scripts/difftest` & `scripts/ltp`)
Currently, `Appine (6.1) < Dev VM (6.8) < CI (~7.0)`. Upgrading Appine to `6.12` puts Appine **ahead of the `6.8` dev VM** (`Dev VM 6.8 < Appine 6.12 < CI ~7.0`), causing local `scripts/difftest` runs on `6.8` VMs to fail on `6.9`–`6.12` features (`aio.sh`, `vectored-io.sh`, `mount.sh` `mount08`, `starnix-signal.sh` `syslog`, `gvisor-process.sh` `PidfdThread`, `starnix-process.sh` `PIDFD_SIGNAL_THREAD`, `compat.sh` `POLLHUP`, `cgroup.sh` `memory.peak`, `starnix-fs.sh` `RWF_NOAPPEND`). **Resolution (`P1`, done):** Keep the default `6.8` Colima VM (`colima` context) untouched for `6.1` branches, and run `6.12` branch tests/difftests against a dedicated Debian 13 `trixie` (`6.12` LTS, `debian-13-generic-arm64`) rootful-Docker Lima instance via `DOCKER_CONTEXT=lima-linux612 scripts/dev ...` and `DOCKER_CONTEXT=lima-linux612 scripts/difftest ...` (giving an exact `6.12` native reference kernel without `6.13+` drift).
- **`scripts/ltp:117-146` (`P1`):** Re-run LTP `20260930` once `uname -r` reports `6.12.0-appine` to triage tests with `.min_kver` between `6.2` and `6.12` (`fchmodat2`, `statmount`, `listmount`, `mseal`, `mount08`, `cachestat`, `lsm_*`, `map_droppable`, `pidfd_*`) that transition from `TCONF` to active execution.

---

### 3.9 Guest Rootfs & Userspace Compatibility (`uname -r` = `6.12.x`)

| Guest Distro / Runtime | Relevant `6.2`–`6.12` Probes & Behavior | Verdict at `6.12.0-appine` |
|---|---|---|
| **Alpine 3.24.3** (`musl 1.2.5+`, `openrc 0.63.2`, `bubblewrap 0.12.0`, `procps-ng 4.0.6`, `bash 5.3.9`, `doas 6.8.2`) | `musl` probes syscalls directly via `ENOSYS` fallback (uses `RWF_NOAPPEND` from 6.9, already in `fs.rs:3239`). `openrc`, `bubblewrap`, `procps-ng`, `bash`, `doas` have no `6.12`-exclusive dependencies. | **Safe** (`RWF_NOAPPEND` already handled). |
| **Debian 13 `trixie` (`glibc 2.41+`)** & **Ubuntu 24.04 (`glibc 2.39`)** | `_dl_discover_osversion()` validates `uname()` + vDSO `PT_NOTE` (`vdso.rs:270`). `glibc 2.41+` probes `__kernel_getrandom` in vDSO (and `MAP_DROPPABLE`); with `hide_others`, falls back cleanly to `SYS_getrandom`. | **Safe** once `vdso.rs:270` (`0x0006_0c00`) matches `uname`. |
| **Ubuntu 26.04 (`glibc 2.43`, Rust coreutils)** | Same vDSO `getrandom` fallback; uses `TCGETS2` (`tests/survey/glibc/ubuntu26-tools.sh:85` passes); probes `fchmodat2` (`#452`) and `mseal` (`#462`). | **Safe** once `#452` and `#462` are implemented. |
| **Go 1.24+** (`tests/survey/glibc/debian-delve.sh`) | Probes `__kernel_getrandom` in vDSO; falls back cleanly to `SYS_getrandom` when hidden. | **Safe**. |
| **Rust `std`** (`tests/survey/glibc/debian-rust.sh`) | Probes `statx`, `getrandom`, `close_range`, `pidfd_open`; handles `ENOSYS` cleanly. | **Safe**. |
| **Python 3.13+** (`tests/survey/glibc/debian-py.sh`) | Exposes `os.close_range`, `os.pidfd_open`, `fcntl.F_DUPFD_QUERY` (`1027`, 6.10). | **Safe** (`F_DUPFD_QUERY` planned at **P0**). |
| **Chromium / V8** (`tests/survey/glibc/debian-chromium.sh`) | Probes `mseal` (`#462`, 6.10) in PartitionAlloc/V8 CFI and `PR_SET_MDWE` (`65`). | **Safe** (`mseal` & `PR_SET_MDWE` planned at **P1**). |
| **`systemd` 255–257+** | Uses `statmount`/`listmount` (`457`/`458`), `PIDFD_THREAD`, `PIDFD_SIGNAL_THREAD`, `F_DUPFD_QUERY`, `F_CREATED_QUERY`, `SO_PEERPIDFD`/`SO_PASSPIDFD`, `fchmodat2`, `PR_SET_MDWE`, `cgroup.kill`, `memory.peak` write. | **Safe** after Phase 1 lands those P0/P1 interfaces. |
| **Container Runtimes** (`dockerd`, `runc`, `crun`, `podman`) | `libseccomp >= 2.6.0` covers `#451..#462`; `runc`/`crun` use `memfd_create`, `statmount`/`mount_setattr`, `openat2`, `PIDFD_*`, `cgroup` `memory.peak`/`pids.events.local`. | **Safe** after Phase 1/2 (`vm.memfd_noexec` defaults `0` inside guest). |

---

## 4. Interface-by-Interface Delta Reference Tables

### 4.1 Syscalls (`aarch64` / `asm-generic/unistd.h`)

| Syscall (Nr) | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change | Priority |
|---|---|---|---|---|---|---|
| `rseq` (`293`) | 4.18 / 6.3 (`node_id`, `mm_cid`) | `syscall/mod.rs:580`, `stub.rs:265` (`Stub::Syscall(293)`) | `v6.12` `include/uapi/linux/rseq.h` | `kernel/process`, `kernel/exec` | Keep `-ENOSYS`; glibc/run-times fall back cleanly. | **P3** |
| `pkey_mprotect`/`alloc`/`free` (`288..290`) | 4.9 / 6.12 (`arm64` POE) | `syscall/mod.rs:580`, `features.c:70` | `v6.12` `arch/arm64/mm/pkey.c` | `kernel/mmu`, `kernel/mm` | Keep `-ENOSYS` while `HWCAP2_POE` is unadvertised. | **P3** |
| `io_uring_{setup,enter,register}` (`425..427`) | 5.1 (6.6–6.12 ops) | `syscall/mod.rs:580` | `v6.12` `include/uapi/linux/io_uring.h` | `kernel/process` | Keep `-ENOSYS` (`!CONFIG_IO_URING`). | **P3** |
| `fsopen`/`fsconfig`/`fsmount`/`fspick` (`430..433`) | 5.2 (used by 6.12 `mount`/`overlay`) | `syscall/mod.rs:580` | `v6.12` `fs/fsopen.c`, `man2/fsopen.2` | `kernel/mount` | Implement `FileKind::FsContext` wrapping existing FS mounts. | **P1** |
| `process_madvise` (`440`) | 5.10 | `syscall/mod.rs:580` | `v6.12` `mm/madvise.c` | `kernel/mm` | Keep `-ENOSYS`. | **P3** |
| `cachestat` (`451`) | 6.5 | `syscall/mod.rs:579`, `syscall/fs.rs:7572` (`cachestat`) | `v6.12` `mm/filemap.c`, `man2/cachestat.2` | `kernel/fileio` | Return `ESPIPE` on pipe/FIFO/socket; validate `off+len` overflow. | **P1** |
| `fchmodat2` (`452`) | 6.6 | `syscall/mod.rs:580` (`ENOSYS`) | `v6.12` `fs/open.c`, `man2/fchmodat.2` | `kernel/vfs`, `kernel/process` | Dispatch `452`; validate `AT_SYMLINK_NOFOLLOW \| AT_EMPTY_PATH`. | **P0** |
| `map_shadow_stack` (`453`) | 6.6 (x86) / **6.13** (arm64) | `syscall/mod.rs:580` | `v6.12` `scripts/syscall.tbl` | `kernel/process` | Explicit `453 => Err(Errno::ENOSYS)` (no stub noise; arm64 GCS is 6.13). | **P1** |
| `futex_wake` (`454`), `futex_wait` (`455`), `futex_requeue` (`456`) | 6.7 | `syscall/mod.rs:580`, `futex.rs`, `syscall/misc.rs:453` | `v6.12` `kernel/futex/syscalls.c`, `uapi/linux/futex.h` | `kernel/futex`, `kernel/process` | Implement futex2 syscalls + `FUTEX2_VALID_MASK` (`FUTEX2_SIZE_* \| FUTEX2_PRIVATE` = `0x83`; reject `0x04` `EINVAL`). | **P1** |
| `statmount` (`457`), `listmount` (`458`) | 6.8–6.11 | `syscall/mod.rs:580`, `syscall/mount.rs` | `v6.12` `include/uapi/linux/mount.h`, `man2/statmount.2` | `kernel/mount`, `kernel/process` | Implement `v6.12` `mnt_id_req` + `STATMOUNT_*` `0x01..0x80` ONLY. | **P1** |
| `lsm_get_self_attr` (`459`), `lsm_set_self_attr` (`460`), `lsm_list_modules` (`461`) | 6.8 | `syscall/mod.rs:580`, `syscall/cred.rs` | `v6.12` `include/uapi/linux/lsm.h`, `security/lsm_syscalls.c` | `kernel/cred`, `kernel/process` | Return `[LSM_ID_CAPABILITY = 100]` on list; `EOPNOTSUPP` on get/set. | **P2** |
| `mseal` (`462`) | 6.10 | `syscall/mod.rs:580`, `mm.rs:1139` (`Vma`) | `v6.12` `mm/mseal.c`, `man2/mseal.2` | `kernel/mm`, `kernel/process` | Add `Vma::sealed`, `can_modify` (`EPERM`), `smaps` `"sl"`. | **P1** |
| `*xattrat` (`463..466`), `uretprobe` (`335` x86) | **6.13** / **6.11 (x86)** | `syscall/mod.rs:580` | `v6.12` `include/uapi/asm-generic/unistd.h` | `kernel/xattr`, `kernel/process` | **Excluded** from `v6.12` contract; remain `-ENOSYS`. | **P3** |

### 4.2 `ioctl` Interfaces

| Ioctl / Magic | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change | Priority |
|---|---|---|---|---|---|---|
| `TIOCSTI` (`0x5412`) | 6.2 (`legacy_tiocsti`) | `syscall/tty.rs:713-731` | `v6.12` `drivers/tty/tty_io.c`, `man2/TIOCSTI.2const` | `kernel/tty`, `kernel/sysctl` | Return `EIO` without `CAP_SYS_ADMIN` when `dev.tty.legacy_tiocsti == 0`. | **P0** |
| `PIDFD_GET_*_NAMESPACE` (`_IO(0xFF, 1..=10)`) | 6.11 | `syscall/fs.rs:2812-2978`, `syscall/ns.rs` | `v6.12` `include/uapi/linux/pidfd.h` | `kernel/ns`, `kernel/files`, `kernel/process` | Return `O_RDONLY \| O_CLOEXEC` `nsfs` fd after `may_ptrace` check. | **P1** |
| `NS_GET_MNTNS_ID` (`_IOR(0xb7, 5, __u64)`) | 6.11 | `syscall/ns.rs:475-520` | `v6.12` `include/uapi/linux/nsfs.h` | `kernel/ns` | Return 64-bit `MntNs::unique_ns_id` (`EINVAL` if not mnt nsfd). | **P1** |
| `NS_GET_{PID,TGID}_{FROM,IN}_PIDNS` (`0xb7, 6..9`) | 6.12 | `syscall/ns.rs:475-520` | `v6.12` `include/uapi/linux/nsfs.h` | `kernel/ns` | Translate PID/TGID between caller & target `PidNs`. | **P2** |
| `NS_MNT_GET_{INFO,NEXT,PREV}` (`0xb7, 10..12`) | 6.12 | `syscall/ns.rs:475-520` | `v6.12` `include/uapi/linux/nsfs.h` | `kernel/ns` | Populate 16-byte `struct mnt_ns_info` and walk `Vfs` mount namespaces. | **P2** |
| `PROCMAP_QUERY` (`_IOWR('f', 17, struct procmap_query)`) | 6.11 | `syscall/fs.rs:2894, 2975`, `pseudo.rs` (`Entry::Maps`) | `v6.12` `include/uapi/linux/fs.h`, `fs/proc/task_mmu.c` | `kernel/mm`, `kernel/procfs`, `kernel/files` | Binary VMA query on `/proc/<pid>/maps` (`ENOENT` if no match). | **P1** |
| `PAGEMAP_SCAN` (`_IOWR('f', 16, struct pm_scan_arg)`) | 6.7 | `syscall/fs.rs:2975`, `pseudo.rs` (`Entry::Pagemap`) | `v6.12` `include/uapi/linux/fs.h`, `man2/ioctl_pagemap_scan.2` | `kernel/mm`, `kernel/procfs` | Scan `mm.pagemap()` into `struct page_region` (`EINVAL` on WP). | **P2** |
| `EPIOCSPARAMS` (`0x40088a01`), `EPIOCGPARAMS` (`0x80088a02`) | 6.9 | `syscall/fs.rs:2975`, `syscall/poll.rs` | `v6.12` `include/uapi/linux/eventpoll.h`, `man2/ioctl_eventpoll.2` | `kernel/poll`, `kernel/files` | Validate/store `struct epoll_params` (`__pad == 0` check). | **P2** |
| `FUSE_DEV_IOC_CLONE` (`0x8004e500`) | post-6.1 | `syscall/fuse.rs:1277` | `v6.12` `fs/fuse/dev.c` | `kernel/fuse` | Return `EPERM` (was `EINVAL`) on unattached source `/dev/fuse`. | **P0** |
| `FUSE_DEV_IOC_BACKING_{OPEN,CLOSE}` (`_IOW(229, 1..2, ...)`) | 6.9 (`7.40`) | `syscall/fuse.rs:1259-1287` | `v6.12` `include/uapi/linux/fuse.h` | `kernel/fuse` | Implement with `FUSE_PASSTHROUGH` (**P2**; `ENOTTY` while unoffered). | **P2** |
| `LOOP_SET_BLOCK_SIZE` (`0x4C09`) | 6.10+ | `syscall/loopdev.rs:1067-1073` (`valid_block_size`) | `v6.12` `drivers/block/loop.c`, `include/linux/blkdev.h` | `kernel/loop` | Allow `512..=65536` powers of two (`BLK_MAX_BLOCK_SIZE`). | **P0** |
| `LOOP_CLR_FD` (`0x4C01`) | 6.2–6.12 | `syscall/loopdev.rs:445-460` | `v6.12` `drivers/block/loop.c` | `kernel/loop` | Decide whether to keep sync unbind or emulate deferred `lo_release`. | **P2** |

### 4.3 `fcntl`, `prctl`, `mmap`, `statx`, `socket`, `futex2` & `bpf` UAPI Constants / Structs

| Interface / Constant | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change | Priority |
|---|---|---|---|---|---|---|
| `F_DUPFD_QUERY` (`1027`) | 6.10 | `syscall/fs.rs:2315, 2458` | `v6.12` `include/uapi/linux/fcntl.h` | `kernel/files` | Compare `Rc::ptr_eq`; include in `O_PATH` allowlist. | **P0** |
| `F_CREATED_QUERY` (`1028`) | 6.12 | `fd.rs:251`, `syscall/fs.rs:677, 2458` | `v6.12` `include/uapi/linux/fcntl.h` | `kernel/files` | Track `OpenFile::created` (`FMODE_CREATED`); return `0`/`1`. | **P0** |
| `AT_HANDLE_MNT_ID_UNIQUE` (`0x001`) | 6.12 | `syscall/fs.rs:1540-1583` (`name_to_handle_at`) | `v6.12` `include/uapi/linux/fcntl.h` | `kernel/files` | Write 64-bit `Mount::unique_id` into `*mount_id`. | **P1** |
| `MOVE_MOUNT_BENEATH` (`0x200`) | 6.5 | `syscall/mount.rs:968-976` (`move_flags`) | `v6.12` `include/uapi/linux/mount.h`, `man2/move_mount.2` | `kernel/mount` | Support beneath-stack attachment + cycle/propagation checks. | **P1** |
| `STATX_MNT_ID_UNIQUE` (`0x4000`), `SUBVOL` (`0x8000`), `WRITE_ATOMIC` (`0x10000`) | 6.8 / 6.10 / 6.11 | `syscall/fs.rs:7958-8027` (`statx`) | `v6.12` `include/uapi/linux/stat.h`, `man2/statx.2` | `kernel/vfs` | Populate 64-bit `stx_mnt_id` for `STATX_MNT_ID_UNIQUE`; keep others clear. | **P1** |
| `PR_SET_MDWE` (`65`), `PR_GET_MDWE` (`66`) | 6.3 / 6.6 | `syscall/misc.rs:1263-1417`, `syscall/proc.rs`, `mm.rs` | `v6.12` `include/uapi/linux/prctl.h`, `man2/prctl.2` | `kernel/process`, `kernel/mm`, `kernel/exec` (`kernel/cow` `fork`: **P2**) | Enforce W^X refusal (`EACCES`), sticky (`EPERM`), `NO_INHERIT` clear on `execve`. | **P1** |
| `PR_GET_AUXV` (`0x41555856`), `PR_{SET,GET}_MEMORY_MERGE` (`67`/`68`) | 6.4 | `syscall/misc.rs:1263-1417`, `mm.rs:1504` | `v6.12` `include/uapi/linux/prctl.h`, `man2/prctl.2` | `kernel/process`, `kernel/mm` | Copy `mm.auxv`; record KSM bool (`74..=76` shadow stack → `EINVAL`). | **P1**/**P2** |
| `MAP_DROPPABLE` (`0x08`) | 6.11 | `syscall/mem.rs:28-42`, `mm.rs:1139, 7494` | `v6.12` `include/uapi/linux/mman.h` | `kernel/mm` (`kernel/hostmem` probe & `kernel/oom` discard: **P2**) | Anon-only, no `MAP_LOCKED`, `noreserve`+`wipeonfork`, `smaps` `"dp"`. | **P1** |
| `MEMBARRIER_CMD_GET_REGISTRATIONS` (`1 << 9`) | 6.3 | `syscall/misc.rs:1520` (`SUPPORTED`) | `v6.12` `include/uapi/linux/membarrier.h` | `kernel/mm` | Return `cx.mm().membarrier` bitmask. | **P2** |
| `SO_PASSPIDFD` (`76`), `SO_PEERPIDFD` (`77`), `SCM_PIDFD` | 6.5 | `unix.rs`, `syscall/unix.rs:977-1061`, `net.rs:4627` | `v6.12` `include/uapi/asm-generic/socket.h`, `man7/unix.7` | `kernel/unix` | Implement peer `pidfd` on `AF_UNIX`; stop silent no-op in `SockOpts::set`. | **P1** |
| `MSG_SOCK_DEVMEM` (`0x2000000`), `SO_DEVMEM_DONTNEED` (`80`), `TCP_AO_*` (`38..42`) | 6.5–6.12 | `syscall/net.rs:1874, 2053, 2621, 4136` | `v6.12` `uapi/linux/{socket,tcp}.h`, `networking/devmem.html` | `kernel/net` | Explicitly reject devmem flags (`EOPNOTSUPP`); guard `optlen` for `TCP_AO`. | **P2** |
| `PIDFD_THREAD` (`O_EXCL`), `PIDFD_SIGNAL_*` (`1`/`2`/`4`) | 6.9 | `syscall/proc.rs:1770`, `syscall/sig.rs:147` | `v6.12` `include/uapi/linux/pidfd.h` | `kernel/process`, `kernel/signal` | Support thread-scoped pidfds and signal scope flags. | **P1** |
| `union bpf_attr` (`ATTR_SIZE` `144→152`) | 6.4 (`log_true_size`), 6.9 (`prog_token_fd`) | `syscall/bpf.rs:29, 31, 148` | `v6.12` `include/uapi/linux/bpf.h` | `kernel/cgroup` | Bump `ATTR_SIZE = 152`; keep `INFO_SIZE = 232` and `bpf::sha1`. | **P0** |
| `FUSE_KERNEL_MINOR_VERSION` (`37 → 41`) | 6.2–6.12 | `vfs/fuse.rs:71-72` | `v6.12` `include/uapi/linux/fuse.h` | `kernel/fuse` | Bump to `41` (`flags2` parsing, unimplemented features unoffered). | **P1** |
| `IOPRIO_PRIO_HINT` (bits `3..12`), `SCHED_EXT` (`7`) | 6.5 / 6.12 | `syscall/sched.rs:30-36, 210-229` | `v6.12` `uapi/linux/{ioprio,sched}.h` | `kernel/process` | Accept 10-bit hint in `ioprio_check`; recognize `SCHED_EXT = 7`. | **P2** |

### 4.4 `/proc`, `/sys`, cgroup v2 & `sysctl` Interfaces

| Path / File | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change | Priority |
|---|---|---|---|---|---|---|
| `/proc/version`, `/proc/sys/kernel/osrelease` | 6.12 | `pseudo.rs:2881, 3059` | `v6.12` `UTS_RELEASE` | `kernel/procfs`, `kernel/sysctl` | Update to `6.12.0-appine`. | **P0** |
| `/proc/sys/dev/tty/legacy_tiocsti` | 6.2 | `pseudo.rs:308, 456`, `syscall/tty.rs:713` | `v6.12` `drivers/tty/tty_io.c` | `kernel/sysctl`, `kernel/tty` | Add sysctl defaulting to `0` (`false`). | **P0** |
| `/proc/sys/vm/memfd_noexec` | 6.3 | `pseudo.rs:308, 456`, `syscall/fs.rs:2261` | `v6.12` `mm/memfd.c`, `admin-guide/sysctl/vm.html` | `kernel/sysctl`, `kernel/files` | Add PID-ns sysctl (`0`/`1`/`2`, default `0`) wired into `memfd_create`. | **P1** |
| `/proc/sys/kernel/io_uring_{disabled,group}` | 6.6 | `pseudo.rs:308, 456`, `starnix-proc.sh:20-21` | `v6.12` `admin-guide/sysctl/kernel.html` | `kernel/sysctl` | Optional `io_uring_disabled = 2` stub if unskipping `starnix-proc.sh`. | **P2** |
| `/proc/sys/{fs/mqueue,kernel/{msg,sem,shm}}*` | 6.9 | `pseudo.rs:2300-2302`, `syscall/fs.rs:1092` | `v6.12` `ipc/{ipc,mq}_sysctl.c` | `kernel/sysctl`, `kernel/ipc` | Allow `ns_capable(&ipc.owner, cap::SYS_RESOURCE)` writes. | **P2** |
| `/proc/cpuinfo` (`HWCAP2_NAMES`) | 6.2–6.12 | `pseudo.rs:4353-4399` | `v6.12` `arch/arm64/kernel/cpuinfo.c` | `kernel/procfs` | Extend `HWCAP2_NAMES` from 20 to 64 entries. | **P1** |
| `/proc/meminfo` & `/proc/<pid>/smaps{,_rollup}` | 6.6–6.12 | `pseudo.rs:3826-3951, 4404-4428` | `v6.12` `fs/proc/{meminfo,task_mmu}.c` | `kernel/procfs`, `kernel/mm` | Add `Zswap`/`Zswapped`/`SecPageTables`, `KSM: 0 kB`, `sl`/`dp` `VmFlags`. | **P2** |
| `/proc/sys/net/*` (`V6`, `SYSCTLS`) | 6.2–6.12 | `netconf.rs:70-129, 359-522` | `v6.12` `net/{ipv4/sysctl_net_ipv4,ipv6/addrconf}.c` | `kernel/netns`, `kernel/sysctl` | Add `accept_ra_min_lft`, `ra_honor_pio_*`, `tcp_shrink_window`, `tcp_rto_min_us`, `tcp_plb_*`. | **P2** |
| `/sys/kernel/sched_ext/*` | 6.12 | `pseudo.rs:592-642` (`SYS_STATIC`) | `v6.12` `docs.kernel.org/scheduler/sched-ext.html` | `kernel/sysfs` | Add `state` (`disabled`), `enable_seq` (`0`). | **P2** |
| cgroup2 `memory.peak` (**P0**), `memory.swap.peak` (**P2**) | 6.12 | `cgroup.rs:110, 790-793` (`0o444`), `oom.rs:64` (`Oom::peak`) | `v6.12` `mm/memcontrol.c` (`memory_peak_write`) | `kernel/cgroup`, `kernel/oom` | Make `memory.peak` `0o644` and reset `Oom::peak`/`mem_peak` to current on write (**P0**); add `memory.swap.peak` (**P2**). | **P0**/**P2** |
| cgroup2 `pids.peak`, `pids.events.local`, `cgroup.stat`, `memory.stat` | 6.2–6.11 | `cgroup.rs:79-119, 763-766, 886-951` | `v6.12` `admin-guide/cgroup-v2.html`, `kernel/cgroup/cgroup.c` | `kernel/cgroup` | Add `pids.peak`, `pids.events.local`, `nr_subsys_*`, `zswap`/`*_thp`, `cpuset.cpus.exclusive`. | **P1**/**P2** |

### 4.5 Subsystem Behavioral Semantics

| Behavior | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change | Priority |
|---|---|---|---|---|---|---|
| `hal::memfd` under `vm.memfd_noexec = 2` | 6.3+ host | `core/hal/src/lib.rs:754-762` (`memfd`) | `v6.12` `mm/memfd.c` | `hal` | Use `MFD_CLOEXEC \| MFD_NOEXEC_SEAL` with `EINVAL` fallback. | **P0** |
| `openat`/`openat2` `O_CREAT \| O_DIRECTORY` | 6.4 | `syscall/fs.rs:347, 1789` | `v6.12` `fs/namei.c`, `man2/open.2` | `kernel/vfs` | Return `EINVAL` (and allow `RESOLVE_CACHED \| O_DIRECTORY`). | **P0** |
| `timerfd` / `signalfd` `read_iter` (`readv` & AIO) | 6.10 | `syscall/fs.rs:3942`, `syscall/aio.rs:246-247` | `v6.12` `fs/{timerfd,signalfd}.c` | `kernel/fileio`, `kernel/aio`, `kernel/poll` | Scatter across iovecs on `readv`; set `has_iter` `!write`. | **P1** |
| `pidfd` `POLLHUP` after process reap | 6.9 | `syscall/poll.rs:2826-2827` | `v6.12` `fs/pidfs.c` | `kernel/poll` | Emit `POLLIN \| POLLRDNORM \| POLLHUP` once reaped. | **P1** |
| `netdev` live rename while `IFF_UP` | 6.2 | `netdev.rs:1142-1144` (`rename`) | `v6.12` `net/core/dev.c` (`dev_change_name`) | `kernel/netns` | Remove `if dev.borrow().up { return Err(EBUSY); }`. | **P1** |
| `syslog(2)` drops `CAP_SYS_ADMIN` fallback | 6.8 / 6.9 | `syscall/misc.rs:1047-1067`, `klog.rs:145` | `v6.12` `kernel/printk/printk.c` | `kernel/signal` | Require `CAP_SYSLOG` only (else `EPERM`). | **P1** |
| `/dev/kmsg` record length `992 → 1024` | 6.2 | `klog.rs:43`, `syscall/fs.rs:3891, 6528` | `v6.12` `kernel/printk/printk.c` (`PRINTKRB_RECORD_MAX`) | `kernel/signal`, `kernel/procfs` | Raise `LOG_LINE_MAX` to `1024`. | **P2** |
| `tmpfs` `O_DIRECT`, `noswap`, `quota` | 6.4 / 6.6 | `syscall/fs.rs:897, 1769`, `syscall/mount.rs:853` | `v6.12` `mm/shmem.c`, `man5/tmpfs.5` | `kernel/vfs` | Allow `O_DIRECT` on `Fs::Tmpfs`; accept `noswap`/quota opts. | **P1** |
| Zombie leader `/proc/<pid>/{mem,pagemap}` `ESRCH` | 6.8 | `tests/guest/mm_mount_pseudo.c:544-560`, `starnix-process.sh:16` | `v6.12` `fs/proc/base.c` (`mm_access`) | `kernel/procfs`, `kernel/mm` | Return `ESRCH` on zombie leader `mem`/`pagemap` + update test. | **P1** |
| `/proc/<pid>/fd{,info}` mount `ENOENT` (`mount08`) | 6.12 | `syscall/mount.rs:1960-1971` (`may_mount_on`) | `v6.12` `fs/namespace.c` | `kernel/mount` | **Already matches `v6.12`** (keep). | **P3** |
| `epoll_pwait` `EFAULT` before `EBADF` & `route` `EXDEV` | 6.12 | `syscall/poll.rs:1976-1986`, `route.rs:646` | `v6.12` `fs/eventpoll.c`, `net/ipv4/route.c` | `kernel/poll`, `kernel/route` | **Already match `v6.12`** (6.13 changed both — do NOT change). | **P3** |

---

## 5. Prioritized & Sequenced Implementation Roadmap

### Phase 0: Host HAL & Prerequisite Infrastructure *(Done)*
1. **`hal::memfd` hardening (`P0`, done):** Updated `core/hal/src/lib.rs:753-780` to pass `MFD_CLOEXEC | MFD_NOEXEC_SEAL` with `EINVAL`-only fallback to `MFD_CLOEXEC`, added unit test `memfd_uses_noexec_seal_and_falls_back_on_einval` (verified on Linux `6.8` and `6.12.115` including `vm.memfd_noexec = 2`, plus Android clippy), and refreshed `.agents/maps/hal.md`.
2. **Difftest runner parity (`P1`, done):** Provisioned a separate Debian 13 `trixie` (`6.12.115+deb13.1-arm64`, `debian-13-generic-arm64`) rootful-Docker Lima VM registered as Docker context `lima-linux612` (`DOCKER_CONTEXT=lima-linux612 scripts/dev ...` / `scripts/difftest ...`), leaving the default `6.8` Colima VM intact for `6.1` branches.

### Phase 1: Version Identity & Blocking `P0`/`P1` ABI (Atomic Cutover)
Land all `P0` and `uname`-gated `P1` behaviors **before or in the same commit** as bumping the 6 version-pinning sites so `glibc`, `systemd`, `starnix-process.sh` (`SetresuidAndSetresgidNoopPreservesFsIds`), LTP, and `cargo test` never observe a `6.12` `uname` backed by `6.1` semantics (and once `PIDFD_THREAD` lands, unskip `PidfdTest.PidfdThread*` in `tests/diff/gvisor-process.sh:19` against a `>= 6.9` native reference kernel):
1. **Core ABI & dispatch:** `#452..#462` arms in `syscall/mod.rs` (`453 => ENOSYS`); `fchmodat2` (`452`); `O_CREAT | O_DIRECTORY` `EINVAL` + `RESOLVE_CACHED | O_DIRECTORY`; `F_DUPFD_QUERY` (`1027`) + `F_CREATED_QUERY` (`1028`); `AT_HANDLE_MNT_ID_UNIQUE`; `tmpfs` `O_DIRECT` + `noswap`; `STATX_MNT_ID_UNIQUE`.
2. **Process, signal, futex, poll, ns:** `PIDFD_THREAD`, `pidfd` `POLLHUP`, `PIDFD_SIGNAL_*`, `PIDFD_GET_*_NAMESPACE`, `NS_GET_MNTNS_ID`, `syslog` `CAP_SYS_ADMIN` removal, `timerfd`/`signalfd` `read_iter` (`readv` + AIO), `futex_{wake,wait,requeue}` (`454..456`), `setresuid`/`setresgid` `fsuid` check.
3. **MM, cgroup, BPF, TTY, UNIX, mount, netdev, FUSE/loop (`P0`/`P1`):** `mseal` (`462`), `PR_SET_MDWE` (+ `kernel/exec` `PR_MDWE_NO_INHERIT` clear on `execve`)/`PR_GET_AUXV`, `MAP_DROPPABLE`, `PROCMAP_QUERY`; `memory.peak` writable (`0o644`, `cgroup.rs:110` + `Oom::peak` reset in `oom.rs:64`/`cgroup.rs:790`) + `pids.peak`/`pids.events.local`/`cgroup.stat`; `bpf_attr` `ATTR_SIZE = 152`; `dev.tty.legacy_tiocsti` (default `0`, `EIO`); `SO_PEERPIDFD`/`SO_PASSPIDFD`/`SCM_PIDFD`; `netdev` live rename; `statmount`/`listmount` (`0x01..0x80` ONLY) + `MOVE_MOUNT_BENEATH` + `fsopen..fspick`; `FUSE_DEV_IOC_CLONE` unattached `EPERM` (`syscall/fuse.rs:1277`); `loop` `valid_block_size` `512..=65536` (`syscall/loopdev.rs:1067-1073`).
4. **Version cutover & `P0` tests:** Flip all 6 version-pinning sites (`misc.rs:81`, `signal.rs:987`, `vdso.rs:270` + test `860`, `pseudo.rs:2881, 3059`); update `rootfs_programs.rs:72`, `crashlog.c:229`, `tiocsti.c:74`, `linux61.c` → `linux612.c` (unblocked by Step 2 `timerfd`/`signalfd` `read_iter` and Step 3 `FUSE_DEV_IOC_CLONE` `EPERM` + `loop` `8192` block size), `mm_mount_pseudo.c:544-560` (with zombie `ESRCH`).

### Phase 2: `P1`/`P2` Feature Parity & Test Migration
1. **`kernel/*` parity:** `lsm_*` (`459..461`), `PAGEMAP_SCAN`, `MEMBARRIER_CMD_GET_REGISTRATIONS`, `MAP_DROPPABLE` OOM discard (`kernel/oom`/`kernel/hostmem`) + `fork` `mdwe`/CoW test (`kernel/cow`), `PR_SET_MEMORY_MERGE`, `NS_GET_*_PIDNS` & `NS_MNT_GET_*`, `EPIOC*PARAMS`, `FUSE` `7.41` (`flags2`) + `FUSE_PASSTHROUGH`, `overlay` (`verity=`, `override_creds=`, `uuid=auto|null` preserving `on|off`, `lowerdir+`/`datadir+`), `LOOP_CLR_FD` async-unbind evaluation, `/proc/cpuinfo` 64-entry `HWCAP2_NAMES`, `/dev/kmsg` `1024` B, `coredump` `%C`, `vm.memfd_noexec` sysctl, `IpcSysctl` userns write permission, `/sys/kernel/sched_ext/*`, `netconf` 6.2–6.12 sysctls, `nft` `"inner"`/`PERSIST`, `net` `MSG_SOCK_DEVMEM` rejection, `IOPRIO_PRIO_HINT` & `SCHED_EXT = 7`.
2. **Suite reconciliation:** Unskip converged CI cases in `tests/diff/*.sh`, `starnix-*.sh`, `gvisor-*.sh`; run `scripts/ltp` to triage newly enabled `.min_kver` `6.2`–`6.12` cases; refresh `.agents/maps/` and fix the 3 `.agents/MODULES.md` discrepancies.

### Phase 3: Optional/Deferred `P3` & 6.13+ Guardrails
- Optional future optimizations: expose `__kernel_getrandom` in `vdso.rs` + `vvar` RNG page (requires `MAP_DROPPABLE` first), `PR_SET_VMA_ANON_NAME`, editorial `"Linux 6.1"` → `"Linux 6.12"` comment updates in `core/engine` and `tests/guest/`.
- Keep all Table 1.4 `6.13+` items explicitly gated out (`-ENOSYS`/`EINVAL`) until a later kernel bump.

### Verification & Acceptance Gates
1. **Workspace Unit & Integration Suite (Tier 0 + Tier 1):**
   `APPINE_REQUIRE_ROOTFS=1 APPINE_REQUIRE_MUSL=1 cargo test --workspace` (must pass on both `aarch64` Linux and Android NDK cross-compile targets, including `rootfs_programs`, `guest_programs`, `appine-engine`, `appine-hal`, and `appine-kernel` unit tests).
2. **Differential Test Suite (`scripts/difftest`):**
   Run full `tests/diff/*.sh`, `starnix-*`, and `gvisor-*` against a `>= 6.12` native reference kernel (CI `ubuntu-24.04-arm` and updated dev VM), confirming zero regressions on unskipped `6.2`–`6.12` tests (`gvisor-process.sh`, `starnix-process.sh`, `aio.sh`, `vectored-io.sh`, `mount.sh`, `cgroup.sh`, `netdev.sh`, `pty.sh`).
3. **LTP Suite (`scripts/ltp`):**
   Run LTP `20260930` syscalls suite with `uname -r = 6.12.0-appine` and verify all newly enabled `.min_kver` `6.2`–`6.12` tests pass or have documented skips.
4. **Workload Surveys & Android Instrumentation:**
   Run `scripts/survey` (`glibc/debian-*.sh`, `ubuntu26-tools.sh`, `podman*.sh`, `docker*.sh`) and `connectedAndroidTest` (verifying `hal::memfd` on Android 15/16 / 16 KiB page devices where available).

---

## 6. Authoritative Linux 6.12 References

- **Release Changelogs (`6.2`–`6.12`):**
  - `https://kernelnewbies.org/Linux_6.2` through `https://kernelnewbies.org/Linux_6.12`
- **Linux `v6.12` Source & UAPI Headers (`elixir.bootlin.com/linux/v6.12`):**
  - Syscall numbers: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/asm-generic/unistd.h`
  - Mount & `statmount`/`listmount`: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/mount.h`
  - `fcntl`, `F_DUPFD_QUERY`, `F_CREATED_QUERY`, `AT_HANDLE_MNT_ID_UNIQUE`: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/fcntl.h`
  - `fs` ioctls (`PROCMAP_QUERY`, `PAGEMAP_SCAN`): `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/fs.h`
  - `nsfs` & `pidfd` ioctls/flags: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/nsfs.h`, `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/pidfd.h`, `https://elixir.bootlin.com/linux/v6.12/source/fs/pidfs.c`
  - `futex2`, `prctl`, `mman` (`MAP_DROPPABLE`), `eventpoll`, `stat`, `lsm`, `bpf`, `fuse`, `sched`, `ioprio`, `memfd`, `membarrier`: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/{futex,prctl,mman,eventpoll,stat,lsm,bpf,fuse,sched,ioprio,memfd,membarrier}.h`
  - Arm64 `hwcap` & `cpuinfo`: `https://elixir.bootlin.com/linux/v6.12/source/arch/arm64/include/uapi/asm/hwcap.h`, `https://elixir.bootlin.com/linux/v6.12/source/arch/arm64/kernel/cpuinfo.c`, `https://elixir.bootlin.com/linux/v6.12/source/arch/arm64/kernel/cpufeature.c`
  - Core subsystems (`v6.12`): `mm/{mseal,mmap,filemap,memcontrol,shmem,oom_kill}.c`, `fs/{eventpoll,timerfd,signalfd,proc/task_mmu,proc/meminfo,fuse/dev}.c`, `kernel/{panic,printk/printk,cgroup/cgroup}.c`, `ipc/{ipc_sysctl,mq_sysctl}.c`, `net/{core/dev,ipv4/route,ipv4/sysctl_net_ipv4,ipv6/addrconf}.c`, `drivers/{tty/tty_io,block/loop}.c`
- **Kernel Documentation & Man Pages:**
  - `https://www.kernel.org/doc/html/v6.12/arch/arm64/elf_hwcaps.html`
  - `https://www.kernel.org/doc/html/v6.12/admin-guide/cgroup-v2.html`
  - `https://docs.kernel.org/admin-guide/sysctl/vm.html`, `https://docs.kernel.org/scheduler/sched-ext.html`
  - `https://www.kernel.org/doc/html/v6.12/networking/{tcp_ao,devmem}.html`
  - `https://man7.org/linux/man-pages/man2/{statmount,listmount,mseal,cachestat,fchmodat,prctl,pidfd_open,move_mount,statx,ioctl_pagemap_scan,ioctl_eventpoll,TIOCSTI}.2.html` (and `.2const` / `.5` / `.7`: `tmpfs.5`, `core.5`, `unix.7`, `landlock.7`)
  - `https://landlock.io` (Landlock ABI v1–v6 reference) and `https://lwn.net` (`vgetrandom`, `mseal`, `F_CREATED_QUERY`, `syslog` `CAP_SYS_ADMIN` removal)
