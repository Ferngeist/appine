# syscall

## Overview
This module implements the guest system-call ABI. When a guest executes `svc #0`, the task run loop calls `dispatch`. The syscall number is in `x8`, the arguments are in `x0`–`x5`, and the result is written back to `x0`. Numbers and argument layouts follow aarch64 Linux (asm-generic). [mod.rs:dispatch] [../task.rs:run loop]

Handlers are grouped into one file per subsystem. File syscalls are in `fs.rs`. The other files are `fuse`, `mount`, `xattr`, `inotify`, `lease`, `loopdev`, `net`, `unix`, `poll`, `timerfd`, `aio`, `proc`, `ns`, `ptrace`, `sig`, `cred`, `sched`, `mem`, `misc`, `ipc`, `mqueue`, `posix_timer`, `tty`, and `bpf`. Kernel objects live in the crate-level modules, for example `crate::ipc` and `crate::unix`. [mod.rs:mod declarations]

## Interface
- `dispatch(cx, cpu) -> Flow` (crate-internal) is the single BKL syscall entry. `Flow::Continue` resumes the guest. `Flow::Exec` flushes translations after execve. `Flow::Exit` ends the thread. [mod.rs:dispatch] [mod.rs:Flow]
- `fast::Fast::syscall` is the BKL-free path, run before `dispatch`. It handles:
  - cached-path stat calls (`lstat`/`newfstatat`/`statx`) when the whole path is in the store's metadata cache;
  - clock reads;
  - private-memory futex wait/wake, nanosleep, and `sched_yield`.

  A `false` result falls through to `dispatch`; a sleep interrupted by a signal can be retried under the BKL. [fast.rs:syscall] [fast.rs:fast_sleep]
- Crate-internal re-exports used by other kernel modules:
  - AIO, inotify `Registry`, `host_change`;
  - mqueue types;
  - epoll/fasync helpers, `Restart`;
  - loop devices, TTY hang-up;
  - `NR_RESTART_SYSCALL` and `NO_PID`.

  [mod.rs:pub(crate) use] [mod.rs:NR_RESTART_SYSCALL] [mod.rs:NO_PID]

## Invariants
- Unimplemented syscall numbers return `-ENOSYS` and are recorded through `stub::hit`, except for `-1` from the program itself. [mod.rs:dispatch] [mod.rs:stub::hit]
- Handlers run holding the BKL. Only `Cx` waits release it. [mod.rs:module docs] [../kernel.rs:module docs]
- Entry order follows arm64 Linux:
  1. ptrace syscall-entry stop, where the tracer may rewrite the number or arguments;
  2. seccomp;
  3. pid-namespace argument translation;
  4. the handler;
  5. return-value pid translation;
  6. the exit stop;
  7. signal delivery and restart.

  A number of `-1` (`NO_SYSCALL`) under tracing or seccomp skips the call. [mod.rs:dispatch] [mod.rs:pid_args]
- FUSE retry: when a walk misses the FUSE cache, it returns `Errno::FUSE_RETRY`. The dispatcher then serves the request with the BKL released and reruns the whole syscall, up to `FUSE_RETRIES` times; after that it fails with `EIO`. Handlers that mutate state must not need a retry after they mutate. [mod.rs:FUSE_RETRIES] [../vfs/fuse.rs:module docs]
- Guest/host copy sizes are bounded: `IO_CHUNK` is 64 KiB, `FUSE_CHUNK` is 8 MiB, `MAX_COPY` matches Linux `MAX_RW_COUNT`, and `PATH_MAX` is 4096. Never allocate by a guest-supplied length. [mod.rs:IO_CHUNK] [mod.rs:MAX_COPY] [mod.rs:PATH_MAX]
- The fast path avoids the BKL; private futexes use a separate queue lock. The `fast_epoch` invalidates cached root, cwd and credentials. Under seccomp, only always-allow numbers and vDSO clock stubs use this path. [fast.rs:fast_epoch] [fast.rs:always_allowed] [fast.rs:syscall]
- `InSyscall` marks the task while the BKL handler is active and clears the marker on drop. Overlay sweeping uses it to detect live references. [mod.rs:InSyscall] [mod.rs:sweep_overlays]

## Side Effects
- On the normal BKL handler return path, `dispatch`:
  - flushes released FUSE handles;
  - sweeps unused FUSE and overlay nodes;
  - collects released detached mounts;
  - notifies watchers of cgroup file changes;
  - updates EPOLLET drain state when relevant I/O is short or returns `EAGAIN`;
  - synchronizes the shared address space before resuming guest execution.

  [mod.rs:dispatch]
- `APPINE_STRACE=1` disables the BKL-free path and enables stderr traces at the dispatcher’s normal return path. [../debug.rs:APPINE_STRACE] [fast.rs:traced] [mod.rs:trace_syscall]
- Handlers act on real host resources. Sockets go through `net.rs`/`unix.rs`, and store writes go through `crate::vfs`. Blocking calls release the BKL and wait on host fds. [net.rs:module docs] [poll.rs:module docs]

## Verification
- From `vendor/appine`: `cargo test -p appine-kernel syscall::`
- Coverage caveat: `mod.rs` dispatch and helpers, the `fast.rs` header, and the module docs of every handler file were read. Handler bodies and the full syscall number table were not audited, notably `fs.rs` (8.4k lines), `net.rs` (4.5k), `poll.rs`, `proc.rs`, and `mount.rs`. This contract describes only the integration seams, not individual syscall semantics.
