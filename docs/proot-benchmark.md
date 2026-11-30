# Appine vs. PRoot Performance Benchmark (Route A: ARM64 Linux)

> **Date**: 2026-11-30
> **Branch / Appine revision**: `proot` (branched from `develop` at `35c0736b`, release build)
> **Harness**: `scripts/bench-proot` + `tests/bench/proot/{Dockerfile,run.py,sysbench.c,timed.c}`
> **Raw data**: `target/proot-bench/results.json`

## Executive Summary

Appine (same-ISA Tier 1 DBT + in-process user-space kernel + SQLite-backed inode store) and PRoot 5.4.0 (native CPU execution + `seccomp mode 2` / `ptrace` syscall interception) sit on **opposite sides of the compute vs. syscall/filesystem trade-off**:

| Workload Category | Native | Appine (Tier 1) | PRoot 5.4.0 (seccomp) | PRoot 5.4.0 (`-l`, link2symlink) | Winner |
|---|---:|---:|---:|---:|---|
| **Pure CPU & Compute** (9 tests, geomean) | 1.00× | 1.82× | **1.06×** | 1.06× | **PRoot (~1.7× faster)** |
| **Syscalls & Process Spawning** (9 tests, geomean) | 1.00× | **0.93×** | 4.85× | 4.87× | **Appine (~5.2× faster)** |
| **Filesystem, Trees & Git** (8 tests, geomean) | 1.00× | **1.70×** | 6.85× | 7.51× | **Appine (~4.0× faster; 11–36× on `tar`/`git`/`find`)** |
| **Compute-Heavy Dev Builds** (7 tests, geomean) | 1.00× | 2.63× | **1.14×** | 1.14× | **PRoot (~2.3× faster)** |
| **Cold Process Startup** (3 tests, geomean) | 1.00× | 16.80× | **2.32×** | 2.06× | **PRoot (~7.2× faster)** |

**Key takeaways:**
1. **PRoot wins on pure CPU and compute-dominated compilation (`gcc`, `sqlite`, `lua`, `gzip`, `node`, `java`)** by **1.7×–2.9×**, because guest instructions execute natively on the ARM64 CPU while `seccomp mode 2` bypasses non-path syscalls.
2. **Appine wins decisively on syscall-heavy, path-heavy, shell-spawning, and file-tree workloads** — often by **4× to 260×** (`sys-stat` **263×**, `find /usr` **35.7×**, `git status` **23.8×**, `sys-open-close` **22.8×**, `tar + cp -r + rm -rf` **11.1×**, shell spawning **4.7×**). Even with `seccomp mode 2`, PRoot must trap every path-bearing syscall via `ptrace`, causing tens to hundreds of thousands of voluntary context switches.
3. **Appine beats native Linux on fast-path syscalls and in-session process spawning** (`sys-getpid` **0.34×**, `sys-clock` **0.44×**, `sys-stat` **0.64×**, `sh-spawn-100` **0.83×**, `sys-spawn` **0.92×**), because fast-path syscalls and lock-free `stat` cache hits never cross the EL0→EL1 kernel boundary.
4. **Compatibility advantages observed**: Upstream PRoot 5.4.0 failed `go build` (Go 1.26.9 `vfork` + `exec` returned `ENOENT` on `compile`/`asm`) and crashed with `SIGBUS` on freestanding ELF binaries containing a `FileSiz=0` `.bss`-only `PT_LOAD` segment; Appine ran both cleanly.

---

## Testbed & Methodology

- **Host VM**: Linux `6.8.0-117-generic` `aarch64`, 8 vCPUs (Apple Silicon host, `CPU implementer: 0x61`), Docker container with `--privileged --ulimit nice=40:40`.
- **Storage**: Dedicated VM-local Docker volume `appine-proot-bench` (`/bench`, ext4 — not macOS virtiofs).
- **Identical Rootfs**: Exported once from `appine-difftest:latest` (Alpine 3.24 with `gcc`, `musl-dev`, `git`, `python3`, `lua5.4`, `nodejs`, `go 1.26.9`, `openjdk21-jdk`, `sqlite3`, `busybox`) plus `/benchdata` (static benchmark binaries, 14 real C source files from `core/engine/src/c/` totaling 16,231 LOC, an 890-file git repository, a 16 MiB semi-compressible binary blob, and benchmark scripts). Imported into `/bench/appine` and extracted to `/bench/rootfs` from the exact same tarball.
- **Four Measured Configurations**:
  - `native`: `chroot /bench/rootfs` (1.00× baseline on the same kernel and filesystem).
  - `appine`: `target/linux-arm64/release/appine-run --tier 1 --rootfs /bench/appine`.
  - `proot`: Static Alpine PRoot `5.4.0` (`process_vm = yes, seccomp_filter = yes`, verified `ptrace acceleration (seccomp mode 2) enabled`), invoked with `-r /bench/rootfs -0 -b /dev -b /proc -b /sys -w /`.
  - `proot-l`: Same as `proot` plus `-l` (`--link2symlink`), reflecting Android/Termux `proot-distro` requirements where hard links are forbidden.
  - `proot-noseccomp`: Same as `proot` with `PROOT_NO_SECCOMP=1` (measured on `sysbench` to quantify the impact of seccomp filtering).
- **Warm vs. Cold**: Group 0 alternates fresh host invocations (`5` runs). Groups 1–4 run inside a single session (`1` warmup + `3` or `5` measured runs) via a static C `CLOCK_MONOTONIC` harness (`/benchdata/bin/timed` or internal clocks in `sysbench`/`fsbench`), verifying byte-for-byte identical stdout hashes against `native`. Medians are reported.

---

## Detailed Results

### Group 0: Cold Start (Fresh Host Process per Run)

| Benchmark | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Comparison |
|---|---:|---:|---:|---:|---|
| `cold-true` (`/bin/true`) | 0.6 ms | 16.4 ms (26.44×) | 1.8 ms (2.89×) | 1.5 ms (2.45×) | PRoot 9.2× faster |
| `cold-sh` (`/bin/sh -c 'echo ok'`) | 0.6 ms | 18.5 ms (30.22×) | 2.0 ms (3.24×) | 1.6 ms (2.60×) | PRoot 9.3× faster |
| `cold-node` (`node -e 'console.log(1+1)'`) | 33.1 ms | 196.3 ms (5.93×) | 43.9 ms (1.33×) | 45.4 ms (1.37×) | PRoot 4.5× faster |
| **Geomean** | **1.00×** | **16.80×** | **2.32×** | **2.06×** | **PRoot 7.2× faster** |

*Note*: Appine's ~16 ms cold floor is paid once per `appine-run` startup (opening the SQLite store and initializing the kernel and Tier 1 cache). On Android, the app is a single persistent process, so in-session latency (Groups 1–4) reflects normal usage.

---

### Group 1: Pure CPU & Compute (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Comparison |
|---|---|---:|---:|---:|---:|---|
| `bench-sha256` | 32-bit ALU (`4000` rounds) | 295.2 ms | 305.3 ms (1.03×) | 292.0 ms (0.99×) | 291.7 ms (0.99×) | PRoot 1.05× faster |
| `bench-lz` | Loads, stores, branches (`160`) | 247.1 ms | 478.9 ms (1.94×) | 247.0 ms (1.00×) | 247.6 ms (1.00×) | PRoot 1.94× faster |
| `bench-sort` | Unpredictable branches (`24`) | 322.4 ms | 487.3 ms (1.51×) | 328.9 ms (1.02×) | 323.5 ms (1.00×) | PRoot 1.48× faster |
| `bench-crc32` | Table lookups (`2000`) | 314.1 ms | 696.6 ms (2.22×) | 318.9 ms (1.02×) | 314.9 ms (1.00×) | PRoot 2.18× faster |
| `bench-vm` | Indirect branches (`8M`) | 298.5 ms | 530.6 ms (1.78×) | 299.4 ms (1.00×) | 295.2 ms (0.99×) | PRoot 1.77× faster |
| `gzip-16m` | `busybox gzip -c` (16 MiB) | 119.5 ms | 216.8 ms (1.81×) | 120.1 ms (1.00×) | 120.4 ms (1.01×) | PRoot 1.81× faster |
| `python-loop` | Python 3 sieve + JSON | 29.6 ms | 77.9 ms (2.63×) | 43.9 ms (1.48×) | 45.2 ms (1.53×) | PRoot 1.77× faster |
| `lua-loop` | Lua 5.4 sieve + `table.sort` | 72.1 ms | 142.8 ms (1.98×) | 72.6 ms (1.01×) | 73.2 ms (1.02×) | PRoot 1.97× faster |
| `node-compute` | V8 JIT sieve + JSON | 61.4 ms | 117.3 ms (1.91×) | 69.5 ms (1.13×) | 68.7 ms (1.12×) | PRoot 1.69× faster |
| **Geomean** | | **1.00×** | **1.82×** | **1.06×** | **1.06×** | **PRoot 1.70× faster** |

*Compatibility note*: The freestanding `bench-*` programs originally failed under PRoot 5.4.0 with `SIGBUS` due to PRoot's ELF loader mishandling a `FileSiz=0` `.bss`-only `PT_LOAD` segment; adding a 4-byte initialized `.data` pad and `-Wl,-z,max-page-size=4096` resolved the PRoot crash without making `.text` writable.

---

### Group 2: Syscalls & Process Spawning (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | PRoot (no seccomp) | Appine vs. PRoot |
|---|---|---:|---:|---:|---:|---:|---|
| `sys-getpid` | 200k raw `SYS_getpid` | 25.7 ms | **8.8 ms (0.34×)** | 30.0 ms (1.17×) | 30.0 ms (1.17×) | 9457.6 ms (368.4×) | **Appine 3.41× faster** |
| `sys-clock` | 200k raw `clock_gettime` | 33.1 ms | **14.6 ms (0.44×)** | 37.2 ms (1.12×) | 37.3 ms (1.13×) | 9363.4 ms (282.9×) | **Appine 2.55× faster** |
| `sys-stat` | 50k `fstatat` | 18.7 ms | **12.0 ms (0.64×)** | 3148.1 ms (168.0×) | 3388.6 ms (180.8×) | 3290.7 ms (175.6×) | **Appine 262.9× faster** |
| `sys-open-close` | 20k `openat` + `close` | 12.9 ms | **32.1 ms (2.48×)** | 730.8 ms (56.6×) | 715.8 ms (55.4×) | 2145.9 ms (166.1×) | **Appine 22.8× faster** |
| `sys-pipe-rw` | 50k 64 B pipe write+read | 18.9 ms | 26.2 ms (1.38×) | **22.3 ms (1.18×)** | 21.1 ms (1.11×) | 4747.4 ms (251.0×) | PRoot 1.17× faster |
| `sys-spawn` | 200× `posix_spawn(/bin/true)` | 29.1 ms | **26.7 ms (0.92×)** | 129.7 ms (4.45×) | 134.9 ms (4.63×) | 302.3 ms (10.4×) | **Appine 4.85× faster** |
| `sys-fork-cow` | 100× `fork` (16 MiB dirty) | 19.5 ms | 37.1 ms (1.90×) | **29.6 ms (1.52×)** | 28.7 ms (1.47×) | 58.9 ms (3.0×) | PRoot 1.25× faster |
| `sh-spawn-100` | 100× `/bin/true` in `sh` | 19.4 ms | **16.2 ms (0.83×)** | 75.3 ms (3.88×) | 77.0 ms (3.97×) | — | **Appine 4.66× faster** |
| `sh-pipe-50` | 50× `cat /etc/services \| wc -l` | 20.2 ms | **22.0 ms (1.09×)** | 78.1 ms (3.86×) | 78.6 ms (3.89×) | — | **Appine 3.55× faster** |
| **Geomean** | | **1.00×** | **0.93×** | **4.85×** | **4.87×** | — | **Appine 5.22× faster** |

---

### Group 3: Filesystem, Directory Trees & Git (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Appine vs. PRoot |
|---|---|---:|---:|---:|---:|---|
| `fsbench-create` | Create 500× 4 KiB files | 5.0 ms | **13.0 ms (2.60×)** | 26.0 ms (5.20×) | 26.0 ms (5.20×) | **Appine 2.00× faster** |
| `fsbench-replace` | 500× temp write + `rename` | 12.0 ms | **29.0 ms (2.42×)** | 79.0 ms (6.58×) | 74.0 ms (6.17×) | **Appine 2.72× faster** |
| `fsbench-fsync`* | 500× write + `fsync` | 322.0 ms* | 879.0 ms (2.73×) | 128.0 ms* (0.40×) | 129.0 ms* (0.40×) | PRoot ~2–2.5× faster* |
| `fsbench-rm` | Unlink 1000 files | 6.0 ms | **7.0 ms (1.17×)** | 35.0 ms (5.83×) | 61.0 ms (10.17×) | **Appine 5.00× faster** (8.7× vs `-l`) |
| `find-usr` | `find /usr -type f \| wc -l` | 25.4 ms | **26.7 ms (1.05×)** | 952.9 ms (37.50×) | 1029.4 ms (40.51×) | **Appine 35.7× faster** |
| `tar-cp-rm` | `tar cf+xf`, `cp -r`, `rm -rf` (890 files) | 138.3 ms | **303.1 ms (2.19×)** | 3368.0 ms (24.36×) | 3564.7 ms (25.78×) | **Appine 11.1× faster** |
| `git-status` | `git status` (890-file repo) | 2.8 ms | **3.7 ms (1.30×)** | 87.3 ms (31.03×) | 91.4 ms (32.48×) | **Appine 23.8× faster** |
| `git-grep` | `git grep -c "fn "` (890-file repo) | 21.9 ms | **26.0 ms (1.19×)** | 47.0 ms (2.15×) | 50.2 ms (2.30×) | **Appine 1.81× faster** |
| **Geomean** | | **1.00×** | **1.70×** | **6.85×** | **7.51×** | **Appine 4.02× faster** |

*\*`fsbench-fsync` verification*: The single-batch `n=500` run exhibited virtual-disk `fsync` jitter between Native (322 ms) and PRoot (128 ms). A controlled 3-round alternating re-test (`n=200`) confirmed Native (`57–86 ms`) and PRoot (`52–84 ms`) are **~1.0× of each other** (seccomp bypasses `fsync`), while Appine (`112–183 ms`, **~2.0×–2.5×** native) flushes both the object file and SQLite WAL for crash consistency.

---

### Group 4: Real-World Mixed Developer Workloads (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Comparison |
|---|---|---:|---:|---:|---:|---|
| `gcc-compile-j1` | `gcc -O2 -c` 14 C files (16k LOC), serial | 6919.8 ms | 20847.0 ms (3.01×) | **7147.0 ms (1.03×)** | 7135.6 ms (1.03×) | PRoot 2.92× faster |
| `gcc-compile-j4` | Same, `xargs -P4` | 2026.9 ms | 5824.0 ms (2.87×) | **2046.1 ms (1.01×)** | 2020.9 ms (1.00×) | PRoot 2.85× faster |
| `gcc-compile-j8` | Same, `xargs -P8` | 1806.8 ms | 5418.6 ms (3.00×) | **1854.7 ms (1.03×)** | 1855.1 ms (1.03×) | PRoot 2.92× faster |
| `go-build` | Cold `go build` (`net/http`, `json`, `sha256`) | 3828.8 ms | **10296.4 ms (2.69×)** | **ERR** (`ENOENT`) | **ERR** (`ENOENT`) | **Appine only** |
| `node-startup` | `node -e 'console.log(1+1)'` | 28.9 ms | 63.1 ms (2.18×) | **38.1 ms (1.32×)** | 38.7 ms (1.34×) | PRoot 1.66× faster |
| `sqlite-mem` | SQLite 15k rows + index + queries (`:memory:`) | 14.5 ms | 36.4 ms (2.50×) | **16.0 ms (1.10×)** | 15.7 ms (1.08×) | PRoot 2.27× faster |
| `sqlite-file` | Same, file-backed DB | 19.2 ms | 43.4 ms (2.26×) | **22.8 ms (1.19×)** | 23.2 ms (1.21×) | PRoot 1.90× faster |
| `java-startup` | OpenJDK 21 `Hello` | 23.7 ms | 63.2 ms (2.67×) | **31.7 ms (1.34×)** | 31.7 ms (1.34×) | PRoot 1.99× faster |
| **Geomean (excl. `go-build`)** | | **1.00×** | **2.63×** | **1.14×** | **1.14×** | **PRoot 2.31× faster** |

*`go-build` failure analysis*: Under upstream PRoot 5.4.0 (both with and without seccomp), Go 1.26.9's `go build` fails when spawning `/usr/lib/go/pkg/tool/linux_arm64/compile` and `asm` (`no such file or directory`), even though invoking `compile -V` directly under PRoot succeeds. This stems from Go's `vfork` + child stack handling colliding with PRoot's stack-based path rewriting.

---

### Group 5: Host Resource Usage & Attribution (`GNU /usr/bin/time -v` + `--stats`)

| Workload | Metric | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) |
|---|---|---:|---:|---:|---:|
| `bench-lz` | User / Sys CPU | 0.24s / 0.00s | 0.48s / 0.00s | 0.24s / 0.00s | 0.24s / 0.00s |
| | Voluntary CS / Max RSS* | 1 / 1.2 MB | 114 / 9.6 MB | 44 / 0.8 MB | 45 / 0.8 MB |
| `sys-stat` (50k) | User / Sys CPU | 0.00s / 0.01s | 0.01s / 0.00s | 0.28s / 1.55s | 0.36s / 1.64s |
| | Voluntary CS / Max RSS* | 2 / 1.2 MB | 92 / 9.8 MB | **199,983** / 0.8 MB | **199,975** / 0.8 MB |
| `tar-cp-rm` | User / Sys CPU | 0.01s / 0.13s | 0.22s / 0.15s | 0.37s / 1.74s | 0.37s / 1.97s |
| | Voluntary CS / Max RSS* | 13 / 1.2 MB | 242 / 17.9 MB | **162,182** / 1.1 MB | **174,953** / 1.0 MB |
| `gcc-compile-j4` | User / Sys CPU | 5.31s / 1.43s | 19.30s / 1.55s | 5.52s / 1.58s | 5.45s / 1.63s |
| | Voluntary CS / Max RSS* | 180 / 111.8 MB* | 39,075 / 355.5 MB* | 13,769 / 111.5 MB* | 13,730 / 111.8 MB* |
| `git-status` (20×) | User / Sys CPU | 0.01s / 0.03s | 0.06s / 0.01s | 0.20s / 0.84s | 0.20s / 0.89s |
| | Voluntary CS / Max RSS* | 41 / 3.4 MB | 188 / 22.7 MB | **93,402** / 3.4 MB | **93,437** / 3.2 MB |

*\*RSS caveat*: Linux `getrusage(RUSAGE_CHILDREN)` reports the maximum RSS of the **single largest child process**, not the aggregate across concurrent children. On `gcc-compile-j4`, Appine's `355.5 MB` is the **combined** peak RSS of all 4 parallel `gcc` processes plus Appine's code cache and SQLite store inside one host process, whereas Native (`111.8 MB`) and PRoot (`111.5 MB`) only report the peak of a single `gcc` worker. On single-process workloads (`bench-lz`), Appine carries an ~8–9 MB baseline overhead for the runtime, code cache, and store.

**Why each side behaves this way:**
- **PRoot's bottleneck**: Every path-bearing syscall triggers `ptrace` entry/exit stops (literally `~4` voluntary context switches per `stat()` → `199,983` switches for 50k `stat` calls, burning `1.55s` kernel + `0.28s` tracer user CPU vs `0.01s` total in Appine). Adding `-l` (`--link2symlink`) adds extra `lstat`/symlink checks on `unlink`/`stat`, worsening `fsbench-rm` from `5.8×` to `10.2×`.
- **Appine's bottleneck**: `appine-run --stats` shows `0.0%` Tier 0 fallback on `bench-lz` and `python-loop` (only `0.1%` on `git-status`), confirming the `1.8×–3.0×` compute slowdown comes almost entirely from **inline soft-MMU TLB checks** (`36.0%` of guest instructions in `python-loop` are memory operations, with `17.6%` sharing grouped checks) and branch/indirect-jump dispatch overhead.

---

## Implications for Real Android Devices (Route B)

Route A was measured on an Apple Silicon VM (`aarch64` Linux 6.8). On real Android phones, two opposing shifts apply:
1. **Narrower mobile cores (Cortex-A715/A720/X3/X4)** widen Appine's DBT/soft-MMU compute slowdown slightly compared to Apple Silicon (e.g., `appine-bench` was `1.85×` on Apple Silicon vs `2.37×` on Neoverse N2 in `docs/milestones.md`).
2. **Android kernel & runtime environment** hurts PRoot significantly more than Linux Docker:
   - Mandatory `--link2symlink` and SELinux path checks amplify PRoot's filesystem/package-manager penalty.
   - big.LITTLE scheduling frequently places PRoot's tracer and tracee on different clusters, magnifying every `ptrace` context-switch round trip.
   - Android's **Phantom Process Killer** (default 32 child-process cap) threatens multi-process workloads (`make -j8`, `npm`, `cargo`, Docker/Podman) under PRoot, whereas Appine remains a single host process.

---

## Reproducing

```sh
scripts/dev cargo build --release -p appine-run -p appine-bench
scripts/bench-proot                    # full suite (~10–15 min)
scripts/bench-proot --quick            # reduced iterations (~4–5 min)
scripts/bench-proot --only filesystem  # single category
```
