# appine-kernel/src

## Overview
This directory holds the crate root and the kernel-layer modules. Every guest thread runs on its own host thread. The kernel layer is protected by a single big kernel lock (BKL). The host drives the guest through `Machine`, which starts processes and opens PTY consoles. The root filesystem is the inode store. [lib.rs:crate docs] [kernel.rs:module docs] [task.rs:module docs]

Most modules are private, such as process/task, mm, signal, net, tty, pseudo (procfs/sysfs/devpts/cgroup2), seccomp, ptrace, and the namespaces. Only `errno` and `vfs` are public modules. [lib.rs:mod declarations]

## Interface
- `Machine` / `MachineOptions` / `Stdio`: one kernel instance per `Machine`. [machine.rs:Machine] [machine.rs:MachineOptions] [machine.rs:Stdio]
  - `start` opens the store and creates the built-in init (pid 1). `boot` runs `/etc/inittab`. `spawn` starts a child of init using either `Stdio::Host` or `Stdio::Console(id)`. [machine.rs:Machine::start] [machine.rs:Machine::boot] [machine.rs:Machine::spawn]
  - Console methods are `open_console`, `read_console`, `write_console`, `resize_console`, and `close_console`. [machine.rs:open_console] [machine.rs:read_console] [machine.rs:write_console] [machine.rs:resize_console] [machine.rs:close_console]
  - Process-control methods are `wait`, `try_wait`, `signal`, `kill_all`, and `shutdown`. [machine.rs:wait] [machine.rs:try_wait] [machine.rs:signal] [machine.rs:kill_all] [machine.rs:shutdown]
  - Host hooks are `sync`, `trim_memory`, `set_routes`, `take_listens`, `take_kills`, `take_changed_dirs`, `stall`, and `dbt_stats`. [machine.rs:impl Machine]
- `run(program, argv, envp, &RunOptions)` provides one-shot execution for `appine-run`. It starts a `Machine`, runs the program, then ends every other process. [machine.rs:run]
- Store helpers that work without a running kernel:
  - `import_rootfs`: create a store and import a rootfs tar.gz.
  - `sync_store`: run `syncfs` on the store directory.
  - `write_file` / `read_file`: access guest-path config files.
  - `browse` / `browse_changing`: DocumentsProvider access through a second store connection.

  [lib.rs:import_rootfs] [lib.rs:sync_store] [lib.rs:write_file] [lib.rs:read_file] [lib.rs:browse] [lib.rs:browse_changing]
- Public result and report types: `ExitStatus`, `RunError`, `RunOptions`, `RunReport`, `Signal`, `Tier`, `KillReport`/`KillReason`, `Power`, `ListenEvent`, `Stall`, `LoadError`, `Terminal`, `HostRoute`, `DbtStats`. [lib.rs:pub use]
- `errno::Errno` holds guest Linux errno numbers; for example, the store helpers return it on error. Machine startup and one-shot runs instead report `RunError`. [errno.rs:Errno] [lib.rs:import_rootfs] [machine.rs:start] [machine.rs:run]
- Subdirectories:
  - [syscall/README.md](./syscall/README.md): the guest syscall ABI, BKL dispatch, and the lock-free fast path.
  - [vfs/README.md](./vfs/README.md): the mount tree, the inode store, overlay, FUSE, device nodes, rootfs import, and host browsing.

## Invariants
- Kernel objects are `Rc`/`RefCell`. Only a thread holding the BKL may touch them, including clone and drop. A thread's own `TaskState` is the only exception. [kernel.rs:module docs]
- The BKL is released mid-syscall only by `Cx` waits and `Cx::unlocked`. A `Cx::unlocked` closure must be `Send` and must not touch kernel objects. [kernel.rs:module docs]
- No kernel `RefCell` may be borrowed when the BKL is released. Debug builds and `borrow-check` builds assert this. [cell.rs:assert_none_held]
- Every wait goes through host `poll()` on a per-thread eventfd. A change that can satisfy another thread's wait must request a wake (`request_wake_on`, `request_wake_object`, or `request_wake`). Futexes wait with `Cx::wait_alone` and are woken directly. [kernel.rs:module docs]
- Every host entry point is wrapped in `bug::host_call`. A kernel-layer panic fails only that call, with `EIO` or `RunError::Internal`. A failure on a console also hangs up that console. [bug.rs:host_call] [machine.rs:module docs]
- A panic during a guest thread's kernel entry ends only that thread group, with SIGSEGV. Debug builds abort the host instead unless `APPINE_ON_BUG=kill` is set. [bug.rs:module docs]
- A separate store connection via `browse` or `browse_changing` first flushes deferred writes, then prevents deferral while that connection is open. Keep the connection scoped to the operation. [lib.rs:browse] [lib.rs:browse_changing]
- After `browse_changing` returns, its `Change`s are handed to the running kernel that uses the same store, and the kernel emits guest inotify events. This happens even when `f` failed partway. [lib.rs:browse_changing] [machine.rs:store_changed]

## Side Effects
- Host threads: one per guest thread, one interval-timer thread, and a BKL watchdog. The watchdog is controlled by `APPINE_BKL_WATCHDOG`, defaults to 10 s, and `0` disables it. [task.rs:module docs] [machine.rs:Machine] [watchdog.rs:module docs]
- Store directory I/O:
  - `meta.db` (SQLite WAL), `objects/<ino>` host files, and a shared `lock` counter. [vfs/store.rs:module docs]
  - `sync_store` calls `appine_hal::syncfs`, which flushes the whole host filesystem. [lib.rs:sync_store]
- Process-global registry: `RUNNING` maps canonical store paths to live kernels. [machine.rs:RUNNING]
- Logging to host stderr (logcat on Android): debug logs (`APPINE_LOG=1`), strace-style lines (`APPINE_STRACE=1`), bug reports, and watchdog stall reports. [debug.rs:module docs] [bug.rs:module docs] [watchdog.rs:module docs]
- Memory: a guest process is killed when the app's anonymous memory exceeds `MachineOptions::memory_limit`. The default limit is half of host RAM. [machine.rs:MachineOptions::memory_limit]
- Network: guest sockets use host resources. Low-port fallback uses `low_port_offset` (default 10000); `always_map_low_ports` also remaps ports the host would let the guest bind directly. [machine.rs:low_port_offset] [machine.rs:always_map_low_ports] [portmap.rs:DEFAULT_OFFSET]

## Verification
- From `vendor/appine`:
  - `cargo test -p appine-kernel`
  - Narrower: `cargo test -p appine-kernel vfs::` or `cargo test -p appine-kernel syscall::`
- Coverage caveat: this contract is based on `lib.rs`, the module docs of every top-level file, and the public items of `machine.rs`. The large module bodies were not fully read: `mm.rs`, `net*.rs`, `nft.rs`, `pseudo.rs`, `signal.rs`, `cgroup.rs`, `seccomp.rs`, `tty.rs`, `process.rs`, and `task.rs`.
