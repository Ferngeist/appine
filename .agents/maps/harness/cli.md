# harness/cli Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/harness/cli.md` for the paired decision history (pre-split decisions D5, D6, D9, D11, D15, D20, D21, D25, D28, D32, D35 and the guest-test portions of D36, D40 and D41 stay in `.agents/decisions/harness.md`).
>
> Verified: 2026-11-15 (split out of the harness full mapping of 2026-11-10; the boundary was checked against the source at the split)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: added opt-in real Alpine Wayland and Xwayland headless E2E suite in hosts/cli/tests/wayland_apps.rs)

## Responsibilities

`harness/cli` owns `hosts/cli/` and `tests/guest/`: appine-run argument handling, host-terminal
setup, result reporting and the cargo integration/guest-test drivers. Kernel run/boot lifecycle
remains `kernel/boot`, console semantics `kernel/tty`, host terminal helpers `hal`;
benchmarks are `harness`, differential testing `harness/diff`.

## Key types

- `RunOptions` (tier, rootfs, terminal, memory limit, low-port offset, always-map-low-ports, init,
  stop pipe) and `Terminal` (input and output fds, the fd whose size is followed, the resize pipe)
  — what `appine-run` passes to the kernel's `run`; `RunReport` (status, Tier 1 statistics),
  `RunError` (I/O, rootfs, exec, load, console, Tier 1 unavailable, internal), `ExitStatus`
  (exited, or signalled with signal, pc, fault address and core dump).
- `Interactive` (in `rootfs.rs`) — a child `appine-run --pty /bin/sh -i` with a fixed
  prompt and `expect`/`send`/`exit` under 30 s deadlines, killed on drop, for PTY tests.

## Public entry points

- `appine-run [options] [--] <program> [args…]`: `--tier 0|1` (default 0), `--rootfs <dir>`,
  `--env N=V` (repeatable), `--pty`/`--no-pty`, `--memory-limit <n[KMG]|none>`,
  `--low-port-offset <n>`, `--always-map-low-ports`, `--init`, `--stats`, `-h`/`--help`,
  `--version`; `appine-run --rootfs <dir> --import <tar.gz>` makes a store, and
  `appine-run --rootfs <dir> --export <tar.gz>` streams a PAX `.tar.gz` backup.
- `cargo test --workspace` (the seven integration test files build only on aarch64 Linux).

## Data flow / lifecycle

### `appine-run`

- Options stop at the first argument that is not UTF-8, does not start with `-`, or is `--`; an
  option with a value takes it as the next argument or after `=`, and a flag given a value
  (`--pty=0`) is a usage error. argv is the program and its arguments as given; the environment is
  only the `--env` values. Usage errors (unknown options, bad values, no program) exit 2.
- `--import` and `--export` (mutually exclusive, both require `--rootfs`): `--import` imports and
  syncs the store, prints its counts and exits (1 on failure, "the inode store already exists" for
  an existing one); `--export` streams a backup tarball, removes the output file on failure, prints
  entry/byte counts and exits; anything after them is ignored.
- Without `--rootfs` the program is a host file and the guest has no filesystem (dynamically linked
  programs fail to load); with `--rootfs` the path is resolved in the store.
- A PTY is used by default when stdin and stdout are both terminals. `--pty` forces one and
  `--no-pty` gives the guest the host's stdio. With a PTY, terminal input goes raw and is
  restored on exit. A raw-mode error is reported and execution continues. `SIGWINCH` updates
  the guest's window size from the output terminal, falling back to the input terminal. With
  neither, it defaults to 24×80. Guest stdout and stderr both reach fd 1.
- On Android, a recognized interactive shell with a PTY starts the system DNS loader in a
  background thread (joined before exit). Command and script invocations load it on demand. Set
  `APPINE_PRELOAD_ANDROID_DNS=0` to disable preloading.
- The kernel's `run` starts a machine, opens the console, boots by inittab with `--init`, spawns
  the program and bridges the terminal; afterwards it shuts down by inittab (`--init`; a reboot
  request is only a shutdown) or kills everything, then joins the bridge.
- Exit status (after the host terminal is restored): the guest's code; 128 + signal (with a line
  naming the signal, and the pc and address when known); 127 when the program is not found; 1 when
  the store cannot be opened; 126 for every other error (cannot load or execute, the console, no
  Tier 1 on this host, internal errors). `--stats` prints Tier 1's statistics.
- `SIGINT`, `SIGTERM` and `SIGHUP` to `appine-run` (`timeout`, ^C with `--no-pty`, a closed
  terminal) are caught once a run starts (`appine_hal::stop_notifier`) and handed to the kernel's
  `run` (`RunOptions::stop`): the first is sent on to the program, one at least a second later
  ends every guest process (duplicates sent to the whole process group by `timeout` or a terminal
  arrive together); the run then ends as usual, so the inittab shutdown, the final store sync and
  the host terminal's restore still happen.
- `borrow-check` is a default feature, so every build, the release binaries used by difftest,
  LTP and the survey included, checks that no borrow is held across a BKL release.
- Environment knobs read by the kernel and engine: `APPINE_LOG` and `APPINE_STRACE` (on when set,
  not empty and not `0`; tracing also routes fast syscalls through the BKL), `APPINE_PERF_MAP`
  (any value; Tier 1 writes `/tmp/perf-<pid>.map`), `APPINE_ON_BUG` (`kill`/`abort`; by default release
  builds kill only the guest process), `APPINE_TEST_HOOKS` (exactly `1`, only in debug or
  `test-hooks` builds), `APPINE_DBT_REGS` (`go` or `default`), `APPINE_BKL_WATCHDOG` (the
  watchdog's threshold in whole seconds, 10 by default, 0 off; the tests set 1 with a test hook
  that holds the BKL).

### Integration tests and benchmarks

- Guest programs (`tests/guest`): assembly built with `$CC` or the host `cc` (`-nostdlib -static
  -no-pie`), C with `musl-gcc -static -O2 -Wall -Wextra -Werror -pthread`, both natively on the
  aarch64 host; most run as host paths, a few are copied into the store.
- `rootfs` imports the newest Alpine tarball by version under `target/rootfs/` (or
  `APPINE_ROOTFS_TARBALL`) into one shared store per test process, which tests running at the same
  time share; groups cover busybox and files, core dumps and the kernel log, shell semantics and
  job control, procfs/sysfs/net, the PTY (interactive shell, ^C/^Z, vi, end of input without a
  store), limits, OOM and cgroups, the Tier 1 code cache, the `Machine` API (low ports, several
  consoles, inittab with `appine-run --init`, the Files app's inotify and writes), importing into
  an existing store, user namespaces, both settings of `dev.tty.legacy_tiocsti` (`tiocsti.c`),
  and the Linux 6.12 contract for timerfd/signalfd readv and AIO, epoll_wait error order,
  FUSE clones and loop block sizes (`linux612.c`), and one network test (`apk add`, `git clone`, Python imports
  at Tier 1 in a store of its own, gated by `APPINE_NETWORK_TESTS=1`, run only by `full.yml`).
  Most cases run under both tiers. The standalone `mm_mount_pseudo.c` guest checks new zombie
  memory-file opens and the lifetime of descriptors opened while the leader was alive.
- In debug builds the host-refused TCP filter check runs `sockfilter` and the filtered DNAT
  variant of `net_regressions` on both tiers, using hook 14 to force the restricted-host path.
- `audio` runs end-to-end virtual ALSA guest tests through `Machine::start_with_devices`
  with a test-only wall-clock-paced `PacedNullAudioBackend` (leaving `appine-run` CLI options
  unchanged): offline Tier 0 and Tier 1 cases compile `tests/guest/audio.c` with `musl-gcc` to check
  device absence without a backend, `/dev/snd` + `/proc/asound` + `/sys/class/sound` discovery,
  control/mixer bounds (`EINVAL` on out-of-range volume/switch) and TLV/event subscriptions, all 6
  PCM formats via blocking `WRITEI_FRAMES` + `DRAIN`, `MMAP_INTERLEAVED` + `SYNC_PTR` +
  `poll`/`epoll` + `PAUSE`/`DROP`, `XRUN` recovery + freewheeling + `REWIND`/`FORWARD`, 16-stream
  concurrency + `fork`/`SIGKILL` cleanup, `/dev/snd/timer` (`TREAD64`), and host-verified gain/mute
  waveform scaling with zero stream leaks. A networked Tier 1 case (`APPINE_NETWORK_TESTS=1`) tests
  real Alpine `alsa-utils` (`aplay -l/-L/-M`, `amixer`, `speaker-test`) and a compiled `libasound`
  probe (`snd_ctl`, `snd_pcm` RW/MMAP/chmaps, `snd_timer`).
- `display` runs end-to-end host Wayland bridge tests through `Machine::start_with_devices` with a multi-threaded `TestDisplayBackend` compiling `tests/guest/display.c` with `musl-gcc` across Tier 0 and Tier 1: verifies `/run/appine/wayland-0` absence when disabled, `S_IFSOCK | 0666` permissions and UID 1000 connect via symlink, `SO_PEERCRED`/`getpeername`, guest→host zero-copy `memfd` `SCM_RIGHTS`, host→guest keymap `memfd` `mmap`/`fstat`/`read`, 128 KiB guest→host pipe external-source streaming with pre-registered `EPOLLET` and EOF, 128 KiB host→guest pipe blocking write and EOF, `ppoll`/`epoll` ET re-firing on `HostStream`, and `SIGKILL` cleanup.
- `wayland` runs end-to-end Wayland compositor tests through `Machine::start_with_devices` with `appine_wayland::Compositor` compiling `tests/guest/wayland_shm.c` with `musl-gcc` across Tier 0 and Tier 1: verifies UID 1000 connect via symlink, registry binding, `wl_keyboard.keymap` memfd `mmap`, `wp_fractional_scale_v1`, `zxdg_toplevel_decoration_v1` `SERVER_SIDE`, `xdg_toplevel` configure/ack, sealed `wl_shm` 4-quadrant RGBA rendering, `wl_buffer.release` + VSync `wl_surface.frame`, reused-buffer partial `damage_buffer`, dynamic output resize `configure` with unsealed `wl_shm`, and clean `xdg_toplevel.close` disconnect.
- `wayland_apps` runs opt-in (`APPINE_REQUIRE_WAYLAND_APPS=1`) headless real-client Alpine Wayland and Xwayland integration tests through `Machine::start_with_devices` and `appine_wayland::Compositor` using a cached stamped store (`target/wayland-apps/store` or `APPINE_WAYLAND_APPS_STORE`, serialized across tests) populated from `target/rootfs/` with `weston-clients`, `wl-clipboard`, `foot`, `font-dejavu`, `xwayland`, `mesa-egl`, `xkbcomp`, `xkeyboard-config`, `xsetroot`, `xrandr`, and `/usr/local/bin/appine-x11`: covers `weston-simple-shm` (Tier 0 and Tier 1 zero-copy `wl_shm` rendering, VSync animation, and `xdg_toplevel.close`), `wl-copy`/`wl-paste` (Tier 0 and Tier 1 host→guest, guest→host, and guest→guest UTF-8 clipboard round-trips plus `wl_data_source.cancelled` exit), `foot` (Tier 1 `xdg-shell`, SSD, fractional scale, `wl_keyboard` XKB + `zwp_text_input_v3` UTF-8 input, visible pixel updates, and `xdg_toplevel.close`), and rootful `Xwayland` + `xsetroot` + `xrandr` (Tier 1 solid-color fill verification, dynamic `set_output` RandR resize, and clean teardown with zero kernel kills or BKL stalls).
- Without a store or `musl-gcc` the tests skip with a message (each rootfs test that skips says
  so), unless `APPINE_REQUIRE_ROOTFS=1` / `APPINE_REQUIRE_MUSL=1` (set in CI); bug-injection and
  BKL-watchdog tests run only in debug builds and return silently otherwise. No cargo test sends
  `appine-run` a stop signal. The rootfs tests, difftest, LTP and the survey choose the newest
  Alpine tarball by version (`version_key`, `sort -V`).

## Dependencies (inbound / outbound)

### Inbound

- Developers, `harness` CI/benchmarks/LTP/survey/crash runners and `harness/diff` invoke appine-run.
- Cargo test runs the seven aarch64-Linux integration files.

### Outbound

- `appine_kernel` provides run/options/reports, Machine, store import and sync.
- `hal` provides RawMode, isatty, SIGWINCH and stop notifiers, and `net::preload_android_resolver`
  on Android.
- `harness` supplies `appine-bench` as a dev-dependency and development container/CI; `core/wayland` supplies `appine-wayland` as a dev-dependency for the `wayland` and `wayland_apps` integration tests.
- `android/setup` fetches rootfs artifacts; guest builds use cc/musl-gcc.

## Invariants and gotchas

- Each receive, signal-wait or child-wait output in `fs_mm_regressions` that needs a FUSE fault maps a distinct fixture
  inode. Private mappings of the same file page share the initial read, which can leave later
  calls without a daemon callback. `fs_io_regressions` checks FIFO close events across dup and unlink/reopen on store and overlay paths.
- Default builds enable borrow-check; runners detect kernel bugs on stderr via
  `appine: internal error`, even when guest exit status otherwise looks successful.
- Required-rootfs/musl switches make missing prerequisites fail rather than silently skip;
  bug-injection and BKL-watchdog cases only run in debug builds.
- RunOptions/Terminal/RunReport/RunError are kernel API types consumed here, not owned here.

## Open questions

- Should `--import` install the stop handlers (SIGINT now ends it by default)?

## To verify

- IPv6 availability in `harness`'s development containers: without it the two always-map
  low-port cases skip with a captured message.
