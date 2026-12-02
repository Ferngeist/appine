# Host CLI and integration (harness/cli) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: harness/cli"`
>
> Last distilled: 2026-12-02 (HEAD = 44857822)
>
> Decisions on harness/cli made before it was split from harness keep their `harness` tags and live in `.agents/decisions/harness.md`: D5, D6, D9, D11, D15, D20, D21, D25, D28, D32, D35 and the guest-test portions of D36, D40 and D41.

## Active

### D1: CLI and cargo integration are separate from shared tooling

- **What**: harness/cli owns the host CLI and cargo integration checks, while shared development tooling remains in harness.
- **Why**: The extracted subsystem needs a focused architecture reference with explicit integration boundaries.
- **Tradeoffs**: Pre-split decisions remain in the parent snapshot and related changes may require several maps.
- **Watch out**: The split preserves inherited verification and open issues; it is not a fresh full audit.
- **Source**: 60790c14; 39e55b4b

### D2: Interactive Android CLI shells preload DNS on a joined background thread

- **What**: On Android, `appine-run` starts a background DNS preload thread for recognized interactive shells when `options.terminal.is_some()` (covering forced `--pty`), provides an opt-out, and joins the preload `JoinHandle` after restoring the terminal before `main()` returns.
- **Why**: Interactive shells can overlap `libandroid.so` DNS setup with startup and user input, while joining prevents a detached `dlopen` from racing `libc::exit()` on fast exits and relying on `options.terminal` avoids skipping forced `--pty`.
- **Tradeoffs**: Interactive shells may load `libandroid.so` without querying DNS, and fast failures or very short shells wait for an in-flight `dlopen` before exiting.
- **Watch out**: Unrecognized shell launch forms fall back to on-demand loading, and an unexpected hang inside Android's `dlopen` would delay CLI exit.
- **Source**: 86d7523c, 73394ffd

### D3: `appine-run --stats` reports compiled strip-mined fast loops

- **What**: `print_stats` in `hosts/cli/src/main.rs` prints the `fast loops` counter from `DbtStats::fast_loops`.
- **Why**: Profiling and benchmarking runs need visibility into how many strip-mined fast loops Tier 1 compiled.
- **Tradeoffs**: Adds one line to `--stats` stderr output.
- **Watch out**: Scripts that strictly check `--stats` line counts will see one additional line.
- **Source**: 49585f4e

### D4: End-to-end kernel regression suites run as static C binaries in per-test empty rootfs stores

- **What**: `hosts/cli/tests/guest_programs.rs` runs standalone static C regression suites (`stability`, `isolation`, `fs_mm`, `ipc_poll_unix`, `fs_io_regressions`, `sig_ptrace_tty`) across Tier 0 and Tier 1 in per-test empty stores via `run_guest_in_empty_rootfs` (alongside host-driven `doomed_elf_fails_to_spawn` and `sig_ptrace_tty_console_write_after_end`), with `isolation.c` calling `mount()` before `pthread_create()` for its FUSE daemon. Two-tier fixtures also cover auxv, locks, provider-backed mappings and truncation, FUSE faults, syscall copyout, namespace and signal lifetime, mount API pins and relatime, with an optional 10,000-read timing run.
- **Why**: Syscall, mount, VFS, FUSE, memory, signal, ptrace, tty, IPC, and Tier 0/Tier 1 boundaries need end-to-end guest verification beyond Rust unit tests, and starting `isolation.c`'s FUSE thread before `mount()` caused intermittent pre-mount `POLLERR` hangs.
- **Tradeoffs**: Each suite invokes `tar` to build a tiny temporary store and adds roughly 0.4–1 s per suite across both tiers plus dedicated guest C test code.
- **Watch out**: Run each tier against its own store, retain the FUSE and cgroup boot fixtures, and synchronize via pipes, waitpid or kernel state so slow CI runs exercise the intended sequence.
- **Source**: 849bf98a, b51818cf, 0e02d7cd, 15347732, ab694aab, 13dd5ae4, fc3d5c51, 021c7fc2, 523ae8a9, 68b70897, 568b6a48, d10f2973, f495f2cc, 1dab8c16, 4309ef58, f7ddba97, 68130f74, 11816722, 30e5002e, f985c1f8, 865d24c1, 6084b8af, 7a039c93, c5be5c77, 6fcaff37, 300b7146

### D5: Networking guest regressions are self-contained without rootfs or Linux UAPI headers

- **What**: `tests/guest/net_regressions.c` (wired as `guest_programs::net_regressions`) exercises networking fixes across Tier 0 and Tier 1 without a rootfs or external network, embedding self-contained Linux UAPI structs so `musl-gcc` compiles cleanly. The network suite covers full 127/8 loopback, raw ICMP rebinding and receive-buffer sizing, and routing attribute lengths.
- **Why**: Networking fixes across `kernel/net`, `netns`, `netlink`, `rawicmp`, and `nft` need end-to-end Tier 0 and Tier 1 regression coverage without depending on the Alpine rootfs tarball or external connectivity.
- **Tradeoffs**: Duplicating Linux UAPI constants and structs inside `tests/guest/net_regressions.c` adds local boilerplate in exchange for header-free `musl-gcc` builds.
- **Watch out**: The dual-stack `AF_INET6` DNAT test skips gracefully when the host lacks a non-loopback IPv4 interface, whereas `scripts/dev` and CI containers provide `eth0` and run the full path.
- **Source**: a1fd0beb, 11cb85a0

### D6: C guest regression suites share `run_c_guest` and focused C setup and assertion helpers

- **What**: `hosts/cli/tests/guest_programs.rs` shares `run_c_guest` for rootfs-free C suites (`threads`, `net`, `net_regressions`), rejects internal-error stderr for every fixture and imports a fresh empty-rootfs store per tier, while C regression suites pass thread fd arguments by value and share focused assertion, setup and query helpers (`CHECK_ERR`, overlay/FUSE/netlink/nft/ptrace builders, `peek_siginfo`, `set_rlimit`, `check_deadline_eperm`, `tcp_sockstat`) alongside named UAPI fallback constants (`SCHED_DEADLINE`, `SCHED_FLAG_*`, `IPPROTO_MPTCP`).
- **Why**: Repeated build/run checks in `guest_programs.rs`, verbose syscall-error, parsing and protocol boilerplate, stale helper names and stack-lifetime thread arguments obscured test intent and risked lifetime bugs.
- **Tradeoffs**: Individual test cases read through small shared helper wrappers instead of raw inline syscalls.
- **Watch out**: Helper failure macros must continue reporting line numbers and `errno` clearly so regressions stay easy to diagnose.
- **Source**: 3a90a0ef, 300b7146, 8a839900, ee941aed, b15971ac

### D7: Interactive CLI mode reads raw stdin and follows the output terminal's size

- **What**: Set stdin raw and obtain the guest window size from stdout when possible, falling back to stdin.
- **Why**: The input and displayed output can be different terminals.
- **Tradeoffs**: A redirected stdout requires a fallback.
- **Watch out**: Restore the host terminal across exit paths.
- **Source**: aeaffd4b

### D8: The low-port integration test checks the complete listen event

- **What**: The rootfs test checks the guest and host ports, the IPv6 wildcard address, dual-stack mode and an unrestricted interface (index zero) when `nc` listens.
- **Why**: The public event tells host clients which endpoints can reach the mapped port.
- **Tradeoffs**: The fixture depends on the bundled `nc` listener’s default bind behavior.
- **Watch out**: Recheck that default when an `nc` update changes the observed address or interface.
- **Source**: 118e3d96

### D9: Guest fixtures pin the Linux 6.12 ABI on both tiers

- **What**: `linux612.c` checks timerfd/signalfd vectored reads and AIO, `EFAULT` precedence in `epoll_pwait`, and `EINVAL` for unattached FUSE clones and an 8192-byte loop block size.
- **Why**: The 6.12 cutover also requires checking both `legacy_tiocsti` settings, `ESRCH` on new zombie memory-file opens versus EOF on existing fds, and pidfd visibility and sender-PID translation across namespaces.
- **Tradeoffs**: The version-specific expectations are maintained in the guest and rootfs fixtures for both tiers.
- **Watch out**: The expected core filename `core.sh.6.1` encodes signal 6 and dump mode 1.
- **Source**: f4ad3cf3

### D10: Loop rundown tests distinguish clearing the device from its final close

- **What**: After single-opener `LOOP_CLR_FD`, the guest tests expect an unchanged disk sequence and `EBUSY` on unmount, then close and reopen the loop fd before checking release and rebinding.
- **Why**: Linux 6.12 retains the backing file and disk sequence during rundown until the last loop fd closes.
- **Tradeoffs**: Both filesystem fixtures need an extra close and reopen to observe the released device.
- **Watch out**: An fd held across the release checks keeps the device in rundown.
- **Source**: ef32d35f

## Superseded

- ~~Detached Android DNS preload thread and host `on_tty` shell check in 86d7523c~~ → replaced by **D2** in 73394ffd (2026-11-21, implicit refinement).
