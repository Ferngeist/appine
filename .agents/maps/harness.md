# harness Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/harness.md` for the paired decision history, including pre-split decisions for harness/cli and harness/diff.
>
> Verified: 2026-12-12 (full refresh: direct source inspection of `tests/{bench,survey,crash}/`, `scripts/{dev,dev.Dockerfile,bench-proot,build-ltp,ltp,survey}`, and `.github/workflows/`; 11 adversarial claims independently verified — 10 confirmed and 1 partial, corrected below)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: added WLCS conformance runner scripts/tests and wired Wayland real-client, extended fuzz, and WLCS suites into full.yml)

## Responsibilities

`harness` owns development-container and CI orchestration, benchmarks, LTP, WLCS conformance
harnessing, workload surveys, GPU driver probes/fixtures, and power-loss testing. Root:
`tests/bench/`, `tests/survey/`, `tests/crash/`, `tests/wlcs/`, `scripts/dev`,
`scripts/dev.Dockerfile`, `scripts/bench-proot`, `scripts/build-ltp`, `scripts/ltp`,
`scripts/build-wlcs`, `scripts/wlcs`, `scripts/survey`, and `.github/workflows/`.

Outside the module: CLI front end, cargo integration tests, and guest programs (`harness/cli`);
differential cases and Starnix/gVisor builders (`harness/diff`); instruction lockstep (`engine`);
crate unit tests (their modules); Android instrumentation (`android/tests`), builds
(`android/build`), rootfs fetching (`android/setup`), and host Vulkan probe C code
(`android/native`, `hosts/android/gpu/probe.c`); kernel run/console (`kernel/boot`/`kernel/tty`)
and bug containment/`TEST_SYSCALL` hooks (`kernel/bug`).

## Key types

- `appine_bench::Program` (`name`, `rounds`, `test_rounds`, `workload`), `PROGRAMS` (`sha256`,
  `lz`, `sort`, `crc32`, `vm`), freestanding `CFLAGS`, `build()` (`$CC`, default `cc`),
  `programs_dir()`, and `host_cpu()` (`/proc/cpuinfo` MIDR implementer/part).
- PRoot comparison helpers (`tests/bench/proot/`): `sysbench` (`getpid`, `clock`, `stat`,
  `open_close`, `pipe_rw`, `spawn`, `fork_cow`), `timed` (warm-session `CLOCK_MONOTONIC` timer with
  64-bit FNV-1a stdout hashing), `run.py` (`ALL_GROUPS`: `cold_start`, `compute`, `syscalls_spawn`,
  `filesystem`, `developer`, `resources`), and `target/proot-bench/results.json`.
- LTP artifacts (`target/ltp/`): `results.txt`
  (`<name> <PASS|CONF|FAIL|TIMEOUT|BUG|SKIP> <code> <secs>`, `- -` for `SKIP`), `logs/<name>.log`
  (previous run in `.prev.log`), `durations.txt`, `tests.txt`/`run.txt`, and `<store>/.ltp` stamp.
- Survey artifacts: `target/survey/<name>.{out,err}` (`.native.{out,err}`), `<store>.partial`
  marker, and per-workload report lines.
- GPU survey tools (`tests/survey/gpu/`): standalone Android instrumentation APK (`android/`,
  `Probe.java` + JNI `probe.c` over `hosts/android/gpu/probe.c`), `fixture` tarball builder,
  `compute.c` (`transform.comp`), and `lifetime.c`.
- Crash test tools (`tests/crash/`): `crash.sh`, `workload.sh`, `check.sh`, and `fsbench.c`.
- WLCS conformance suite (`tests/wlcs/`): standalone Rust `cdylib` crate `tests/wlcs/integration/`
  (`appine-wlcs`, implementing `wlcs_server_integration` over `appine-wayland` + `appine-kernel` +
  `libc` with `WlcsDisplayServer` v2, `WlcsPointer` v1, `WlcsTouch` v1, and a 4 ms virtual VSync
  pumper), curated filter manifest `tests/wlcs/wlcs.filters` (52 tests across 15 groups plus
  categorized exclusions for the remaining 1,173 runnable tests), and cached arm64 runner output
  `target/wlcs/wlcs-<commit12>/`.

## Public entry points

- `appine-bench [--runs N] [--quick] [--skip-tier0] [--only NAME] [--stats]`
- `scripts/bench-proot [--rebuild] [--quick] [--setup-only] [--only GROUP]... [--output PATH]`
  (env: `PROOT_BENCH_BASE`, `BENCH_STAMP`)
- `scripts/dev [command…]` (forwards `APPINE_DBT_REGS` when set)
- `scripts/build-ltp`; `scripts/ltp [-a] [-j jobs] [-t tier] [regex]` (env: `APPINE_RUN`,
  `LTP_STORE`)
- `scripts/build-wlcs`; `scripts/wlcs [--all | --list | --filter <expr> | <expr>]`
- `scripts/survey [-t tier] [-s store] [-n image] [names…]` (env: `APPINE_RUN`, `SURVEY_TIMEOUT`,
  `SURVEY_DOCKER_OPTS`)
- `tests/survey/gpu/fixture <alpine|debian> <output.tgz>`
- `tests/crash/crash.sh <appine|native> <power|kill> [runs] [binary]` (root in Linux VM; env `STOP`)
- CI: `ci.yml` (push/PR quick checks), `android.yml` (Android inputs + `workflow_dispatch`),
  `full.yml` (nightly on `develop`, push to `master`, `gh workflow run full.yml --ref <branch>`).

## Data flow / lifecycle

### Benchmarks

- `appine-bench` (Linux aarch64 only) expects `appine-run` next to its own binary, builds selected
  programs into `<exe_dir>/bench-programs`, runs native and Tier 1 `runs` times (default 5, taking
  min time) and Tier 0 once (unless `--skip-tier0`), fails on stdout drift or native mismatch, and
  prints times, ratios, and geometric means. `--quick` uses `(rounds / 20).max(1)`; `--stats` adds
  a Tier 1 `--stats` run printing stderr. `bench` (`harness/cli`) checks outputs with
  `test_rounds` in `cargo test`.
- `scripts/bench-proot` builds `appine-proot-bench` (`tests/bench/proot/Dockerfile`: Alpine 3.24's
  static `proot-static` 5.4.0 with `seccomp_filter` and `process_vm` copied into
  `debian:trixie-slim` for glibc compatibility with release `appine-run`), forwarding Docker daemon
  proxy env vars to `docker build` only. When `BENCH_STAMP` (`/bench/.ready-v2`) is missing on the
  VM-local `appine-proot-bench` volume or `--rebuild` is given, it exports `PROOT_BENCH_BASE`
  (`appine-difftest:latest`) to `target/proot-bench/rootfs-base.tar`, then runs `run.py` in a
  `--privileged --ulimit nice=40:40` ARM64 container. Setup requires prebuilt
  `target/linux-arm64/release/appine-run`; builds freestanding `sha256`/`lz`/`sort`/`crc32`/`vm`
  (with 4-byte initialized `proot_data_pad.c` and `-Wl,-z,max-page-size=4096`) and static musl
  `fsbench`/`sysbench`/`timed`; stages `core/engine/src/c` + `engine.h`, a git repo copy (`core`,
  `hosts`, `tests`, `docs`, `.agents`), Python/Lua/Node/SQLite/Go/Java inputs, and a deterministic
  16 MiB blob into `/bench/rootfs/benchdata`; precompiles `Hello.java` in `chroot`; packs
  `target/proot-bench/rootfs-full.tar.gz` to import into `/bench/appine`; removes both temporary
  tarballs; and smoke-tests all four engines. Runs six groups (`cold_start` alternating, `compute`,
  `syscalls_spawn` adding `proot-noseccomp` with `PROOT_NO_SECCOMP=1` on `sysbench`, `filesystem`
  with alternating `fsbench` rounds, `developer`, `resources` via GNU `/usr/bin/time -v`) across
  `native` (`chroot`), `appine` (Tier 1), `proot` (`-0`), and `proot-l` (`-0 -l`), verifies stdout
  hashes against `native`, prints category geometric means (excluding `resources`), and writes JSON
  (default `target/proot-bench/results.json`). Baseline results live in `docs/proot-benchmark.md`.

### LTP

- `scripts/build-ltp` downloads pinned LTP `20260930` (sha256-verified) in `alpine:3.24` (with
  daemon proxy vars), builds `lib` and `libs` (failures abort), then builds/installs each
  `testcases/kernel/syscalls/*/` with `make -k` (reporting skipped dirs), copies `runtest`, strips
  `/opt/ltp/testcases/bin`, and atomically writes `target/ltp/ltp-<ver>.tar` via `.part`.
- `scripts/ltp` (GNU tools, so run via `scripts/dev` on macOS) builds release `appine-run` into
  `target/linux-arm64/release/appine-run` unless `APPINE_RUN` is set. It stores the rootfs at
  `/ltp/store` when `/ltp` exists, else `target/ltp/store` (`LTP_STORE` overrides), recreating it
  whenever `stat -c '%n %s %Y'` of the latest `ltp-*.tar` and `sort -V`-latest Alpine minirootfs
  differs from `<store>/.ltp` (not when `appine-run` changes). Every run rewrites
  `/opt/ltp/appine.config` (`KCONFIG_PATH`).
- Device tests get an Appine loop device over a file in `/tmp` with `LTP_DEV_FS_TYPE=tmpfs` (LTP
  skips `mkfs` and mounts tmpfs; disk-FS-specific tests report `TCONF`, and block-persistence or
  read-only-device tests fail on Linux's tmpfs too).
- Matching `runtest/syscalls` tests (excluding `sigtimedwait01`/`sigwaitinfo01` unless `-a`) run
  `-j` at a time (default 8, tier 1), sorted slowest-first by `durations.txt` (default 1 s), on the
  shared store, each in a fresh `appine-run` under `timeout 900` with `LTP_TIMEOUT_MUL=5`,
  `LTP_RUNTIME_MUL=0.1`, `LTP_COLORIZE_OUTPUT=0`. Exit 0 `PASS`, 32 `CONF`, 124 `TIMEOUT`, else
  `FAIL`; any `^appine: internal error` line makes it `BUG`.

### WLCS Wayland conformance suite

- `scripts/build-wlcs` builds pinned `canonical/wlcs` v1.8.1 (`2b385328366d`) in `debian:trixie-slim`
  arm64 with `-O2` (without `-DNDEBUG` so side-effecting `assert(...)` checks execute) into
  `target/wlcs/wlcs-<commit12>/`, bundling non-base shared libraries (`libwayland-*`, `libffi`)
  with `$ORIGIN/../lib` RPATH while keeping host `glibc`/`libstdc++`/`libgcc_s`, and records
  `VERSION` and GPL notices. It exits early when `bin/wlcs` and `VERSION` already match.
- `scripts/wlcs` re-execs through `scripts/dev` off aarch64 Linux (after building the runner on
  the host), compiles `tests/wlcs/integration/Cargo.toml` (`--locked --release` into
  `${CARGO_TARGET_DIR:-target/wlcs-adapter}`) to `libappine_wlcs.so`, and by default executes every
  group in `tests/wlcs/wlcs.filters`, requiring exact pass counts and zero failures or skips
  (52/52 across 15 groups). `--all`, `--list`, and positional/`--filter` modes forward directly to
  `wlcs`.

### Survey, GPU fixtures, and crash tests

- `tests/survey/gpu/` includes a standalone Android instrumentation APK (`android/`) testing five
  host Vulkan sharing paths (`dma-buf`, `opaque-fd`, `dedicated-control`, `android-blob`,
  `cpu-export-blob`), plus `fixture`, which builds disposable ARM64 Alpine 3.24 or Debian Trixie
  tarballs with Mesa/Vulkan packages and two guest probes built against
  `scripts/fetch-virglrenderer`'s `drm-uapi` headers: `compute.c` (checks 65,536 words from
  `transform.comp`, prints nanosecond stage timings, supports `--software-control` and
  `--kill-in-flight` 64-dispatch `SIGKILL`) and `lifetime.c` (checks `/dev/dri/renderD128` Venus
  capset-4 shared mapping across `GEM_CLOSE`, fd close, and `fork`).
- `scripts/survey` keeps a store (`target/survey/store`) with 36 Alpine packages (network needed;
  `<store>.partial` marks failed creation for recreation; existing stores are never re-provisioned
  when `packages` changes). Off `Linux aarch64` it re-execs via `scripts/dev`; it uses `APPINE_RUN`
  else `target/linux-arm64/release/appine-run` else `target/release/appine-run`. Workloads run under
  `APPINE_LOG=1` and `timeout` (`SURVEY_TIMEOUT`, default 1500 s), reporting exit code, seconds,
  `INTERNAL ERRORS`, `ENOSYS:`, and `UNIMPLEMENTED:` (prctl, fcntl, ioctl, madvise, futex, missing
  `/proc`/`/sys`/`/dev` names, driverless devices from `appine: unimplemented <path>, first by ...`,
  capped at 128 distinct paths per kernel). `-n image` runs natively in Docker (`--init`,
  `--ulimit nice=40:40`, `SURVEY_DOCKER_OPTS`, daemon proxy). Without names, all 25 top-level
  `tests/survey/*.sh` scripts run (container-engine ones need separate stores); `glibc/`, `suites/`,
  and `ai/` run only by name. Nothing is judged automatically.
- `tests/crash/crash.sh` (root in VM; needs `dm-flakey`/`dmsetup`, `appine-dev`, `alpine:3.24.3`,
  hard-coded `alpine-minirootfs-3.24.3-aarch64.tar.gz`; defaults `runs=10`,
  `bin=/work/target/linux-arm64/release/appine-run`) puts a store copy on 4 GiB loop-backed ext4
  over `dm-flakey`, runs `workload.sh` (temp+rename `f1..f20` each round; `fsync` `s$v` + `.` every
  5 rounds with 0.3 s pause), sleeps 3–15 s, drops writes (`power`) or kills container (`kill`),
  unmounts/flushes/`drop_caches`, remounts, and runs `check.sh` to verify every `f1..f20` is a
  complete version and every logged `synced` `s$v` is intact (`STOP=1` halts on first failure;
  `native` runs in `alpine:3.24.3`). `fsbench.c` is a standalone 4 KiB create/replace/fsync/rm
  benchmark also reused by `bench-proot`.

### Development container and CI

- `scripts/dev` quietly rebuilds `appine-dev` from `scripts/dev.Dockerfile` (`rust:1.90.0-slim-trixie`,
  `rustfmt`, `clippy`, `rust-analyzer`, `llvm`, `clang`, `musl-tools`) on every call and runs as
  root (`--rm --platform linux/arm64 --ulimit nice=40:40`) with `/work`,
  `CARGO_TARGET_DIR=/work/target/linux-arm64`, named volumes `appine-cargo-registry` and
  `appine-ltp` (`/ltp`), daemon proxy vars, `-it` only when stdin/stdout are TTYs, default seccomp,
  and only `APPINE_DBT_REGS` forwarded when set.
- `ci.yml` (push/PR outside `docs/**`, `.agents/**`, `**.md`, `android/**`; cancels superseded runs;
  `ubuntu-24.04-arm`): installs `rust-toolchain.toml`, `llvm`, `musl-tools`; `Swatinem/rust-cache@v2`;
  `cargo fmt --all --check`; `cargo clippy --workspace --all-targets -- -D warnings`; caches
  `target/rootfs` and runs `scripts/fetch-rootfs`; opens `net.ipv4.ping_group_range="0 2147483647"`;
  runs `cargo test --workspace` with `APPINE_REQUIRE_ROOTFS=1` and `APPINE_REQUIRE_MUSL=1`.
- `android.yml` (push/PR on `core/**`, `hosts/android/**`, `android/**`, `Cargo.toml`, `Cargo.lock`,
  `rust-toolchain.toml`, `scripts/fetch-{rootfs,ghostty,virglrenderer}`,
  `.github/workflows/android.yml`, or `workflow_dispatch`; cancels superseded runs; `ubuntu-24.04`
  x86_64 for `aapt2`): Rust toolchain + `aarch64-linux-android`, `Swatinem/rust-cache@v2`,
  `cargo install cargo-ndk --locked` (unpinned), Temurin Java 21 (`actions/setup-java@v6` + Gradle
  cache), NDK `29.0.14206865` + SDK CMake `3.22.1`, Zig `0.17.0` (sha256-verified from ziglang.org),
  and separate `actions/cache@v6` steps by fetch-script hash for `target/rootfs`, `target/ghostty`
  only (Zig caches live inside `target/ghostty`, not `~/.cache/zig`), and `target/virglrenderer`;
  runs `cargo ndk -t arm64-v8a --platform 30 clippy --release -p appine-android -p appine-kernel -- -D warnings`
  (`CARGO_TARGET_DIR=target/android`), `./gradlew assembleDebug lintDebug --console=plain`, and
  uploads `appine-debug-apk`.
- `full.yml` (nightly `0 18 * * *` on `develop` when latest commit is `< 90000` s / 25 h old, push
  to `master`, `workflow_dispatch`; no concurrency group or timeouts). `changed` (`ubuntu-24.04`)
  gates three `ubuntu-24.04-arm` paths:
  - `build`: separate `actions/cache/restore@v6` + `save@v6` around `scripts/build-starnix-tests`
    (script + `tests/starnix/compat/**`) and `scripts/build-gvisor-tests` (script + `tests/gvisor/**`
    + `--list` hash), builds release `appine-run`, uploads `appine-run` artifact
    (`retention-days: 7`, `overwrite: true`).
  - `checks`: parallel network test (`apk_installs_packages_and_git_clones_over_https` with
    `APPINE_REQUIRE_ROOTFS=1`, `APPINE_NETWORK_TESTS=1`), cached `target/wayland-apps` real-client
    Wayland/Xwayland E2E (`APPINE_REQUIRE_ROOTFS=1`, `APPINE_REQUIRE_WAYLAND_APPS=1`,
    `cargo test -p appine-run --test wayland_apps -- --nocapture`), 3-seed extended Wayland fuzz
    (`APPINE_WAYLAND_FUZZ_STEPS=20000`, 60k steps total), cached `target/wlcs` restore/build/save
    + curated `scripts/wlcs` conformance run, 200,000-iteration release `appine-lockstep`, and
    `CC=clang CARGO_TARGET_DIR=target/clang cargo test -p appine-engine -p appine-lockstep`.
  - `difftest` (`needs: [changed, build]`, `fail-fast: false`): ten single-lane shards
    (`gvisor-process`, `gvisor`, `gvisor-fs-devices` for `gvisor-devices`+`gvisor-fs`,
    `gvisor-inet`, `gvisor-unix-address`, `gvisor-unix-pairs`, `gvisor-slow` for
    `gvisor-slow`+`gvisor-slow-process`, `starnix`, `core-1`, `core-2`) partitioning
    `tests/diff/*.sh` (`LC_ALL=C`) without Rust; downloads + `chmod +x`s `appine-run`, restores
    `target/rootfs` and needed suite cache (builder fallback), opens `ping_group_range`, runs
    `scripts/difftest -R` with 10 s `vmstat -t 10` (`target/vmstat.log`), and uploads
    `difftest-<shard>-attempt-<run_attempt>` (`*.appine.err`, `failed/`, `vmstat.log`) on `always()`.
- Not in CI: LTP, survey, Android instrumentation (no KVM), Tier 0 difftest, multi-lane difftest,
  `appine-bench`, `scripts/bench-proot`, and `tests/crash`.

## Dependencies (inbound / outbound)

### Inbound

- Developers, local scripts, GitHub Actions CI, and `harness/cli`'s `bench` dev-dependency
  on `appine-bench`.

### Outbound

- `harness/cli` (`appine-run`, `wayland_apps`), `harness/diff` (`scripts/difftest`, cases, Starnix/gVisor builders),
  `wayland` (`appine-wayland` for `tests/wlcs/integration/` and extended fuzz),
  `android/setup` (`scripts/fetch-rootfs`), `android/build` (`scripts/fetch-{ghostty,virglrenderer}`),
  `android/native` (`hosts/android/gpu/probe.c`), `kernel/signal` (`stub.rs` log format),
  `kernel/bug` (`appine: internal error` format).
- Docker/colima, `musl-tools`, `llvm`/`clang`, `dmsetup`/`dm-flakey`, `appine-difftest:latest`,
  Alpine `proot-static`, GitHub Actions runners, Android SDK manager, ziglang.org.

## Invariants and gotchas

- The bug detector everywhere is `^appine: internal error` on stderr; release builds kill only the
  guest process, so runs continue and only the grep notices.
- Survey and LTP stores persist across runs (`scripts/survey` does not re-provision when `packages`
  changes; `scripts/ltp` does not rebuild when only `appine-run` changes). Partial LTP runs
  overwrite `results.txt` while merging `durations.txt`.
- `scripts/dev.Dockerfile` must match `rust-toolchain.toml` (`1.90.0`, `rustfmt`, `clippy`,
  `rust-analyzer`) or rustup re-downloads missing components on every ephemeral container run.
- A guest holding the BKL in a long syscall ignores guest `timeout`; only killing `appine-run`
  stops it.
- Scheduled `full.yml` uses `master`'s workflow file while checking out `develop`. `build` is the
  only job building release `appine-run`, and shards must `chmod +x` the downloaded artifact.
- `full.yml`'s clang step uses the runner's preinstalled `clang`; CI installs only `llvm` and
  `musl-tools`.
- `Swatinem/rust-cache@v2` cleans non-Cargo files under `target/` before saving, leaving empty
  directories; fetched asset trees need their own `actions/cache` after `rust-cache` and
  sentinel-file checks rather than bare directory-existence checks.
- `scripts/bench-proot` shares `/bench/rootfs` across `native`/`proot`/`proot-l`, so workloads must
  write only under `/tmp` and clean up per run. Freestanding compute binaries link a 4-byte `.data`
  pad with `-Wl,-z,max-page-size=4096` to avoid a PRoot 5.4.0 loader `SIGBUS` on `FileSiz=0`
  `.bss`-only `PT_LOAD` segments; upstream PRoot 5.4.0 also fails `go build` (`vfork`+`exec`
  returning `ENOENT`), recorded as a per-engine error.
- `tests/crash/crash.sh` hard-codes `alpine:3.24.3` and `alpine-minirootfs-3.24.3-aarch64.tar.gz`
  rather than picking the latest tarball with `sort -V`.

## Confirmed bugs / technical debt

- On Pixel 11 Pro, Alpine llama.cpp b9564 selects incompatible matrix-multiply and Flash Attention
  tiles for the PowerVR GPU's 128-lane subgroups. Full offload with `-fa off -ub 16` passed both
  surveyed Qwen2.5 prompts. The native driver also signals zero-batch submission fences early. The
  [device survey](../../docs/mobile-gpu.md#powervr-correctness) records the independent controls.
- On Galaxy S23 firmware `S9110ZCS8FZJ1`, llama.cpp b9564 reproduces the Adreno 740 shader link
  failure during warm-up in both Alpine and native Android. Native runs identify `quantize_q8_1_x4`
  for both surveyed Qwen2.5 models. The guest logs do not name the shader. The
  [device survey](../../docs/mobile-gpu.md#llamacpp-on-alpine-324) records the CPU controls and
  alternative Vulkan settings.
- On Galaxy S25 Ultra firmware `S9380ZCS8BZA1`, llama.cpp b9564 reproduces both Adreno 830 failures
  in Alpine and native Android independently of Appine and Venus: full Vulkan offload completes with
  incorrect text for both surveyed Qwen2.5 prompts, and `-fa off -ub 16` aborts with a shader link
  failure on `mul_mat_vec_q4_0_q8_1_f32` (named in native logs). The
  [device survey](../../docs/mobile-gpu.md#llamacpp-on-alpine-324) records the CPU controls and
  alternative Vulkan settings.

## Open questions

- Should partial LTP runs merge into `results.txt` as `durations.txt` does?

## To verify

- Whether IPv6 is available inside `scripts/dev` containers (if not, the two always-map low-port
  cases skip with a message captured by the test harness); how much Docker's default seccomp in
  `scripts/dev` differs from the unconfined Linux difftest path.
