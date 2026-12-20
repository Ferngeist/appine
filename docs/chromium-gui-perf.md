# Chromium Wayland GUI Performance Testing Survey & Plan

> **Date**: 2026-12-20
> **Status**: Phase 0 Complete (Bring-Up, Compatibility Fix & 2×2 + Native Smoke Verified; ready for Phase 1 Baseline Profiling)
> **Baseline / Revision**: `develop` (`fabeedc9`, includes Firefox GUI Waves 1–9 in `docs/firefox-gui-perf.md`, DBT Cold-Translation Waves 1–4a in `docs/dbt-cold-translation-perf.md`, and DBT next-gen D4-a 256 MiB cache, D4-b cold-stub separation + D5-lite, D7 quiescent live `.dbt` persist/hot-swap, D9-a canonical Build-ID `.so` slots, and 1 GiB `.dbt` eviction budget in `docs/dbt-cold-start-directions.md`)
> **Target Workloads**: Primary — Alpine 3.24 `aarch64`, `chromium-158.0.8127.107-r0` (`--ozone-platform=wayland`); Secondary — Debian 13 (trixie) `arm64`, `chromium 156.0.8078.159-1~deb13u1`
> **Goal**: Establish a reproducible, unbiased performance testing methodology for Chromium on Appine (headless ARM64 Linux vs. native baseline, plus Android `DisplayActivity` / physical devices), identify Chromium-specific compatibility and architectural stress points ahead of execution, and plan phased bring-up and bottleneck profiling.

---

## 1. Executive Summary

Our Firefox 160.0 investigation (`docs/firefox-gui-perf.md`) drove interactive `SMALL_ANIM` and `SCROLL` to 60 fps native parity, `FULL_ANIM` to ~85–86% of native SWGL (`28.5–29.2 fps` vs. `33.9 fps`), `WARM_STARTUP` from `3.25–3.40 s` down to `~1.23–1.28 s`, and empty-`.dbt` startup down to `~1.78 s` on Colima ARM64 Linux. However, Firefox exercises only one point in the desktop browser design space.

Auditing the actual Alpine 3.24 `chromium-158.0.8127.107-r0` package against Appine's kernel, Wayland compositor, and Tier 1 DBT engine shows that **Chromium stresses six distinct dimensions that Firefox did not**:

| Dimension | Firefox 160.0 (Alpine 3.24) | Chromium 158.0 (Alpine 3.24) | Expected Appine Impact |
|---|---|---|---|
| **Code layout & size** | Tiny launcher + `libxul.so` (`~105 MiB`, `.text ~80 MiB`) via `dlopen` | Monolithic PIE `/usr/lib/chromium/chromium` (`265.0 MiB`, **`.text 223.05 MiB`**, `.rodata 21.75 MiB`) at `ET_DYN_BASE` | **~2.8× larger `.text`**: stresses `APPINE_DBT_DISK_MAX_BYTES` (`256 MiB`), `KEEP_MAX_BLOCKS` (`524,288`), `CODE_CACHE_BYTES` (`256 MiB`), and `TEMPLATE_BYTES` (`512 MiB`) |
| **Shared libraries** | ~90–124 `.so`s (GTK3) | **141 `DT_NEEDED` `.so`s** before runtime `dlopen` (GTK4, Mesa, NSS, codecs) | Approaches `CodeGroup::MAX_RANGES = 256` and `APPINE_DBT_SOURCES = 256` once `dlopen`s land |
| **Startup `.dbt` race** | `libxul.so` loaded via `dlopen` (`~13–42 ms` in), leaving ~200+ ms before heavy execution | Main PIE binary starts executing immediately after `ld-musl` relocates 141 `.so`s | `"appine-dbt-load"` + `"appine-dbt-prewarm"` (`80 MiB` cap) races directly against `ld-musl` startup |
| **Multi-process & sandbox** | Parent + `forkserver` + Content; lighter Linux sandbox | Browser + Zygote(s) + Renderer + Network/Utility + GPU; userns/SUID `chrome-sandbox` + **`seccomp(TSYNC)`** | Arg-inspecting seccomp-BPF filters can **disable `syscall::fast`** (forcing BKL fallback on hot syscalls); all processes share one `exe` inode in `CodeGroup` |
| **IPC & rendering** | SWGL (`MOZ_ACCELERATED=0`) over `wl_shm`; `Socket Thread` TCP spin | **Mojo IPC** (`AF_UNIX` + `SCM_RIGHTS` + `memfd` + `epoll` + `eventfd`); **Viz + Skia CPU** (or **ANGLE/SwiftShader** GPU process) | `AF_UNIX`/`epoll`/`eventfd` are BKL-serialized (not in `syscall::fast`); default GPU fallback may accidentally launch SwiftShader/llvmpipe unless controlled |
| **JS engine & memory** | SpiderMonkey W^X JIT | **V8** (1 TiB `PROT_NONE` sandbox + 4 GiB cage + Sparkplug/Maglev/TurboFan W^X + PartitionAlloc) | Tests `HostRegion::reserved()` on 39-bit Android hosts, `ExecChanges` (#8), `flushed_page_index` (#14), and `mseal` |

**Core recommendation**: Build a Chromium headless harness (`cr-bench`) mirroring `ff-bench` on VM-local ext4 (`/ltp`) using the **exact same `gui-bench.html` workload** (for 1:1 Firefox comparison) augmented with Chromium's built-in **`--trace-startup` (Perfetto/Chrome Trace Event)** telemetry, and enforce two strict experimental controls from day one:
1. **Rendering backend control**: Primary baseline uses `--ozone-platform=wayland --disable-gpu --disable-gpu-compositing` (pure Skia CPU -> `wl_shm`, apples-to-apples with Firefox SWGL), with a separate secondary probe of default/ANGLE SwiftShader behavior.
2. **Sandbox A/B control**: Measure **both** default sandboxed execution and `--no-sandbox` to isolate seccomp-BPF's effect on Appine's `syscall::fast` BKL bypass.

---

## 2. Package & Binary Anatomy (Verified)

We inspected the current ARM64 distribution packages directly (`alpine:3.24` and `debian:trixie`):

### 2.1 Alpine 3.24 `aarch64` (`chromium-158.0.8127.107-r0`) — Primary Target

- **Installed size**: `305 MiB` (`chromium`) + `1.28 MiB` (`chromium-common`); depends on `gtk4.0`, `mesa-dri-gallium`, `icu-data-full`, `font-opensans`, `musl`, `libudev`, `libdbus-1`, `libasound`, `libpulse`, `libgbm`, `libdrm`, `libavcodec`, `libxkbcommon`, etc.
- **Launcher wrapper** (`/usr/bin/chromium` / `/usr/bin/chromium-browser` -> `/usr/lib/chromium/chromium-launcher.sh`):
  - Sources `/etc/chromium/*.conf`, appends `$CHROMIUM_USER_FLAGS`, auto-adds `--user-data-dir` if running as root, and `exec`s `/usr/lib/chromium/chromium`.
  - Benchmarks should `exec` `/usr/lib/chromium/chromium` directly (matching `ff-bench`'s direct `/usr/lib/firefox/firefox` invocation) to avoid shell startup noise and implicit `/etc/chromium/*.conf` drift.
- **Files in `/usr/lib/chromium/` (`307 MiB` total)**:
  - `chromium`: **`265.0 MiB`** monolithic PIE executable (`ET_DYN`, `AArch64`, `INTERP = /lib/ld-musl-aarch64.so.1`, entry `0x1da0000`)
  - `chrome-sandbox`: `15.5 KiB` (`-rwsr-xr-x`, setuid-root SUID sandbox helper)
  - `chrome_crashpad_handler`: `1.4 MiB` (crash reporter daemon — should be disabled in perf runs)
  - `libEGL.so` (`224.9 KiB`), `libGLESv2.so` (`224.9 KiB`), `libvulkan.so.1` (`710.3 KiB`): bundled graphics shims
  - `resources.pak` (`25.1 MiB`), `icudtl.dat` (`10.3 MiB`), `v8_context_snapshot.bin` (`692.9 KiB`), `snapshot_blob.bin` (`347.6 KiB`), `chrome_{100,200}_percent.pak` (`1.44 MiB`)
- **Exact ELF `PT_LOAD` and section layout of `/usr/lib/chromium/chromium`**:

| Segment / Section | File Offset | VirtAddr | Size | Flags | Align | Appine Kernel / DBT Interaction |
|---|---:|---:|---:|---|---:|---|
| `LOAD 0` (incl. `.rodata` `21.75 MiB`) | `0x000000` | `0x00000000` | **`29.52 MiB`** (`0x1d856f0`) | `R` | `64 KiB` | Eligible for Wave 7c `.rodata` folding (`> EAGER_MAX`, eagerly 2 MiB-superpage-prefilled by `Mm::prefill_ro_sources`) |
| `LOAD 1` (incl. `.text` `223.05 MiB`, `.plt` `30.5 KiB`) | `0x1d856f0` | `0x01d956f0` | **`223.09 MiB`** (`0xdf17b70`) | `R E` | `64 KiB` | Mapped at `ET_DYN_BASE + 0x1d95000`; `ro_gap_pages = 16` (`0x10000 >> 12`), fits 8-bit `HEADER_FLAG_RO_GAP` (`0..255`) |
| `LOAD 2` (`GNU_RELRO`, `.got` `167.4 KiB`) | `0xfc9d260` | `0x0fcbd260` | **`11.20 MiB`** (`0xb32da0`) | `RW -> R` | `64 KiB` | `11.2 MiB` RELRO relocated at startup by `ld-musl`, then `mprotect(PROT_READ)` |
| `LOAD 3` (`.data` `803 KiB`, `.bss` `1.17 MiB`) | `0x107d0000` | `0x10800000` | `1.19 MiB` file / `2.36 MiB` mem | `RW` | `64 KiB` | Standard data/bss |

- **Dynamic linking**: `ldd /usr/lib/chromium/chromium` resolves **141 shared libraries** up front (before GTK4, Mesa/DRI, NSS/PK11, and fontconfig runtime `dlopen`s).

### 2.2 Debian 13 (trixie) `arm64` (`chromium 156.0.8078.159-1~deb13u1`) — Secondary Target

- **Installed size**: `~295 MiB` (`Installed-Size: 301874 KiB`, `79.5 MiB` `.deb`), `glibc >= 2.38`, `libgtk-3-0t64 | xdg-desktop-portal-backend`, `libgbm1`, `libasound2t64`, `libpulse0`, `libdbus-1-3`.
- **Why keep Alpine primary and Debian secondary**:
  - Alpine 3.24 matches `docs/firefox-gui-perf.md`, `hosts/cli/tests/wayland_apps.rs`, and Android's default Alpine rootfs, enabling direct Firefox-vs.-Chromium comparisons on identical OS/musl/font stacks.
  - Debian 13 provides an important secondary validation point for glibc `ld-linux` relocation behavior, PartitionAlloc (Alpine musl builds sometimes patch allocator/thread-stack behavior), and GTK3 vs. GTK4 integration.

---

## 3. Architectural Compatibility & Pre-Benchmark Risk Analysis

Before collecting performance numbers, six technical areas must be checked against Appine's current implementation.

### 3.1 Wayland Ozone Protocol Coverage (`core/wayland`)

Scanning `/usr/lib/chromium/chromium` (`158.0.8127.107-r0`) for Wayland interface strings and comparing against `GLOBALS` in `core/wayland/src/protocol.rs` (`.agents/maps/wayland.md`):

| Protocol Group | Status in `core/wayland` | Notes & Risk for Chromium Ozone/Wayland |
|---|---|---|
| `wl_compositor` v5, `wl_subcompositor` v1, `wl_shm` v1 (`ARGB8888`/`XRGB8888`), `wl_output` v4, `wl_seat` v8 | **Supported** | Core windowing, subsurfaces, zero-copy `MAP_SHARED` `wl_shm`, pointer/keyboard/touch, `axis_value120` & `axis_stop` |
| `xdg_wm_base` v6, `zxdg_decoration_manager_v1` v1 (`MODE_SERVER_SIDE`), `wp_viewporter` v1, `wp_fractional_scale_manager_v1` v1 | **Supported** | Maximized fullscreen toplevel, SSD titlebar suppression (avoids CSD shadow margins), fractional HiDPI scaling |
| `wl_data_device_manager` v3 | **Supported** | Bidirectional clipboard (1 MiB UTF-8); drag-and-drop stubbed (`EVT_CANCELLED`) |
| `zwp_text_input_manager_v3` v1 | **Supported** | **Watch out**: Chromium embeds both `zwp_text_input_manager_v1` and `v3`. Verify in Phase 0 whether Chromium 158 enables `v3` automatically or requires `--enable-wayland-ime --wayland-text-input-version=3` |
| `zwp_linux_dmabuf_v1`, `wp_linux_drm_syncobj_manager_v1` | **Not supported** | Forces software `wl_shm` output until Direction B (Venus + dmabuf) lands |
| `wp_presentation`, `wp_single_pixel_buffer_manager_v1`, `xdg_activation_v1`, `zxdg_output_manager_v1`, `wp_cursor_shape_manager_v1`, `wp_color_manager_v1`, `zwp_primary_selection_device_manager_v1`, `zwp_pointer_gestures_v1`, `zwp_idle_inhibit_manager_v1`, `wl_fixes` | **Not supported** (optional) | Must verify Ozone degrades cleanly without fatal errors, frame-pacing stalls (absence of `wp_presentation` -> `wl_surface.frame` fallback), or solid-color overlay failures (absence of `wp_single_pixel_buffer_manager_v1`) |

Additional compositor/environment gaps to check in Phase 0:
1. **`wl_surface.offset` (confirmed bug in `.agents/maps/wayland.md`)**: `apply_surface_state_depth` currently ignores `pending.offset`. Verify whether Chromium Ozone relies on surface attach offsets for subsurfaces/popups.
2. **Wayland auto-selection (`/etc/profile.d/appine.sh`)**: `android/app/src/main/assets/profile.sh` exports `MOZ_ENABLE_WAYLAND=1` and `ELECTRON_OZONE_PLATFORM_HINT=auto`, but sets no Chromium-specific flag. Verify whether Alpine Chromium 158 auto-selects Wayland when `WAYLAND_DISPLAY=wayland-0` and `DISPLAY` is unset, or requires `--ozone-platform=wayland` / `--ozone-platform-hint=auto`.
3. **Window title propagation (`xdg_toplevel.set_title`)**: `ff-bench` synchronizes phases via `document.title` -> `xdg_toplevel.set_title` -> `DisplaySink::on_windows_changed`. Chromium formats titles as `"<document.title> - Chromium"` and may coalesce rapid title updates; verify immediate delivery for `PHASE:READY` and `RESULT:*` (and pair with `--trace-startup` / CDP where needed).

### 3.2 Rendering Backend Selection (Critical Experimental Control)

Because Alpine's `chromium` package depends on `mesa-dri-gallium` (`llvmpipe`) and bundles `libEGL.so` / `libGLESv2.so` / `libvulkan.so.1`, launching Chromium without explicit GPU flags can silently trigger **ANGLE/SwiftShader** (running a Subzero/LLVM JIT inside a separate GPU process and copying frames back to `wl_shm`) or **Mesa `llvmpipe`** — completely confounding software-rendering comparisons against Firefox's `MOZ_ACCELERATED=0` SWGL.

Therefore, benchmarks must separate two explicit rendering modes:

- **Mode SW (Primary — Apples-to-Apples vs. Firefox SWGL)**:
  `--ozone-platform=wayland --disable-gpu --disable-gpu-compositing`
  Forces Viz's `SoftwareOutputDevice` + Skia CPU rasterization directly to `wl_shm` buffers with no GPU process or software-GL shader JIT.
- **Mode Auto / SwiftShader (Secondary — Out-of-the-Box User Experience)**:
  `--ozone-platform=wayland` (default fallback) and/or `--use-gl=angle --use-angle=swiftshader`
  Captures what a user actually gets if they run `chromium` without flags, quantifying any GPU-process crash-loop, `llvmpipe` probe timeout, or SwiftShader JIT cost (which would also inform whether Appine should document or set default Chromium flags).

### 3.3 Sandbox, Seccomp-BPF, and `syscall::fast` BKL Contention

Appine implements all primitives Chromium's Linux sandbox uses: `CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET` (`kernel/ns`), setuid `chrome-sandbox` (`kernel/cred`), and `seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC)` (`kernel/cred`).

However, there is a **critical performance interaction unique to Chromium**:
- In `core/kernel/src/syscall/fast.rs`, a thread with an active seccomp filter can bypass the global BKL **only** for (a) vDSO clock stubs and (b) syscalls whose number is set in `Task::seccomp_allow` (`always_allowed` bitmap — syscalls for which the cBPF filter unconditionally returns `SECCOMP_RET_ALLOW` regardless of arguments).
- Chromium's seccomp-BPF baseline policy inspects arguments on several high-frequency syscalls (e.g., `futex` opcodes, `mmap`/`mprotect` flags/prot, `madvise` advice, `prctl`, `ioctl`, `fcntl`, `clone`). Any hot syscall whose filter inspects arguments drops out of `always_allowed` and **acquires the global BKL** on every invocation!
- **Experimental requirement**: Every headless benchmark phase should include a paired **`SANDBOXED` (default)** vs. **`NO_SANDBOX` (`--no-sandbox`)** comparison (plus `APPINE_STRACE`/BKL lock-rate instrumentation) to measure exact seccomp-induced BKL overhead separately from Browser/Blink/V8/Skia CPU cost.

### 3.4 Tier 1 DBT Engine & `.dbt` Cache Scaling Pressure Points

Comparing `/usr/lib/chromium/chromium` (`223.05 MiB` `.text`) against Firefox's `libxul.so` (`~80 MiB` `.text`) against current engine/kernel limits (`core/engine/include/appine/engine.h`, `core/engine/src/c/dbt_internal.h`, `core/kernel/src/dbt_cache.rs`, `core/kernel/src/mm.rs`):

| Limit / Constant | Current Value | Firefox 160.0 Observed | Chromium 158.0 Risk & What to Measure |
|---|---:|---:|---|
| `APPINE_DBT_DISK_MAX_BYTES` / `MAPPED_SLOT_OFF_BITS` | `256 MiB` (`26` bits × 4 B) | `libxul.so.dbt` = `171–222 MiB` | **HIGH RISK**: `223 MiB` `.text` (Browser ∪ Renderer ∪ Network ∪ Utility) may hit `256 MiB` and truncate `.dbt` exports, causing live re-translation on every warm launch |
| `KEEP_MAX_BLOCKS` | `524,288` blocks/image | `libxul.so.dbt` = `363k–381k` blocks | **HIGH RISK**: Multi-process union could exceed `524,288` blocks -> truncated `.dbt` merge |
| `CODE_CACHE_BYTES` (Arena A + B) | `256 MiB` (`252 MiB` usable) | `~105–125 MiB` live | **MEDIUM-HIGH RISK**: All Chromium processes share the same `exe` inode at `ET_DYN_BASE` (`0x5555_5555_0000`) -> `CodeGroup` may merge Browser + Zygote + Renderer + Network into **one** `256 MiB` `DbtSpace` (`TABLE_LIMIT = 786,432`, `WORDS_LIMIT = 96 MiB`), testing Arena B veneers, `WORDS_LIMIT`, and `d->lock` contention |
| `CodeGroup::MAX_RANGES` / `APPINE_DBT_SOURCES` | `256` ranges | `92–124` `.so`s | **MEDIUM-HIGH RISK**: `141` `DT_NEEDED` `.so`s + `chromium` + `ld-musl` + `vdso` + runtime `dlopen`s (GTK4/Mesa/NSS/fonts) could approach or exceed `256`, causing range demotions or warm-pool truncation |
| `BG_PREWARM_MAX_HOST_BYTES` | `80 MiB` per `DbtSpace` | `~72.5 MiB` staged in ~106–119 ms | **MEDIUM RISK**: `chromium` executes at `t = 0 ms` (right after `ld-musl` relocates 141 `.so`s, no late `dlopen` grace window); measure whether `"appine-dbt-load"` finishes before `entry` (`0x1da0000`) and what fraction of Browser+Renderer startup fits in `80 MiB` |
| `TEMPLATE_BYTES` (global anon arena) | `512 MiB` | `~180–230 MiB` cold before D7 hot-swap | **MEDIUM RISK**: Pass 1 empty-`.dbt` multi-process startup could fill `512 MiB` and reset templates before quiescent D7 export |
| `MAX_CACHE_BYTES` (on-disk eviction) | `1 GiB` (`3870be97`) | `~253–273 MiB` total | Comfortable for Chromium alone (`~300–450 MiB`), even alongside Firefox |
| `HEADER_FLAG_RO_GAP` (`.rodata` folding) | 8-bit (`0..255` pages) | `libxul.so` gap = `16` pages | **Compatible**: verified `chromium` `LOAD 0 (R)` at offset 0 (`29.52 MiB`), `LOAD 1 (R E)` gap = `16` pages (`0x10000`) |

### 3.5 Mojo IPC, `/dev/shm`, and V8 Memory Model

1. **Mojo IPC (`AF_UNIX` + `SCM_RIGHTS` + `memfd` + `epoll` + `eventfd`)**:
   - Firefox's main BKL bottleneck (#1) was `Socket Thread` spinning on TCP `ppoll`/`recvfrom`/`getpeername`.
   - Chromium's inter-process architecture (Browser <-> Renderer <-> Network <-> Viz) drives high-frequency `AF_UNIX` `sendmsg`/`recvmsg` (with `SCM_RIGHTS` fd passing), `eventfd` writes/reads, and `epoll_wait` across 4–6 processes. None of `AF_UNIX`, `epoll`, or `eventfd` currently has a BKL-free fast path in `core/kernel/src/syscall/fast.rs` — making Mojo IPC the #1 suspected kernel BKL hotspot for Chromium interactive workloads (`SMALL_ANIM`, `SCROLL`, `TYPING`).
2. **V8 memory reservations & W^X JIT**:
   - V8 reserves a `1 TiB` `PROT_NONE` sandbox plus `4 GiB` pointer-compression cage and `8 GiB` Wasm guard regions. Appine's `HostRegion::reserved()` (`core/kernel/src/mm.rs`) consumes **0 host VA** until `mprotect` backs pages, so this is safe even on 39-bit (`512 GiB` VA) Android devices, while `STACK_TOP = 1 << 47` (`128 TiB`) leaves ample guest VA.
   - Wave 4 #8 (`ExecChanges`) and Wave 6 #14 (`flushed_page_index`) already protect against SpiderMonkey-style anonymous W^X `mprotect` scans and O(N) `flushed_items` invalidation freezes; Chromium's V8 (Sparkplug + Maglev + TurboFan) and `mseal` (Linux 6.12 syscall `462`, already implemented in Appine) will stress-test both mechanisms under heavier JS/DOM workloads.
3. **Startup noise & environment traps**:
   - Check `/dev/shm` tmpfs capacity (boot-mounted in `core/kernel/src/vfs/mod.rs`), `RLIMIT_NOFILE`, D-Bus `/etc/machine-id` / `xdg-desktop-portal` blocking timeouts, NSS/keyring prompts, and `chrome_crashpad_handler` spawns during Phase 0 bring-up.

---

## 4. Testbeds & Benchmark Harness Design

### 4.1 Testbed A: Headless ARM64 Linux (`cr-bench` vs. `appine-cr-native`)

Mirror the proven Firefox setup on VM-local ext4 (`/ltp`, never `/work` virtiofs):

- **Host**: Colima ARM64 Linux VM (`aarch64`, 8 vCPUs on Apple Silicon), VM-local ext4 volume `/ltp`.
- **Appine store**: `/ltp/cr-prof/store` — Alpine 3.24 minirootfs + `chromium`, `font-dejavu`, `adwaita-icon-theme`, `procps-ng`.
- **Native baseline image**: `appine-cr-native` Docker image built from the exact same Alpine 3.24 minirootfs + `chromium` + `font-dejavu` + `adwaita-icon-theme`, bridged over a real Linux `AF_UNIX` socket into the **exact same `appine_wayland::Compositor` instance** (`1080×2340` physical, `scale_120 = 240`, `540×1170` logical, 60 Hz VSync loop).
- **Build hygiene**: Clean `--release --no-default-features` binary (no `borrow-check`, matching Android release kernel behavior) for wall-clock/FPS numbers; separate frame-pointer + debuginfo build (`-C force-frame-pointers=yes -C debuginfo=2`, `-fno-omit-frame-pointer -g`) for `perf record -F 999 -e cpu-clock -g --call-graph fp`.

### 4.2 Dual Telemetry Design (`gui-bench.html` + Chromium Native Tracing)

1. **Shared `gui-bench.html` (direct Firefox parity)**:
   - Reuse the exact `ff-bench.html` DOM/CSS/JS workload (fixed HUD, 140×140 animated box, `<textarea>`, 160 styled gradient/shadow cards, `requestAnimationFrame` p50/p95/p99/max/j33/j50 reporting via `document.title` -> `xdg_toplevel.set_title`).
   - Allows direct side-by-side comparison of Chromium vs. Firefox on identical rendering work and identical `appine-wayland` compositor logic.
   - Note on `wait_title`: match `.contains("PHASE:READY")` and `.contains("RESULT:...")` (tolerating Chromium's `" - Chromium"` window title suffix).
2. **Chromium-native deep tracing (`--trace-startup`)**:
   - Unlike Firefox, Chromium ships a built-in microsecond profiler:
     `--trace-startup=toplevel,benchmark,blink,cc,viz,v8,gpu,mojom,startup --trace-startup-duration=8 --trace-startup-file=/tmp/cr-trace.json`
   - Run in a **dedicated trace pass** (never mixed into uninstrumented A/B wall-clock passes) to dissect Browser main thread startup milestones (`BrowserMain`, `FirstContentfulPaint`, `FirstMeaningfulPaint`), Renderer Blink/V8/cc timing, Viz `BeginMainFrame -> Draw -> SwapBuffers` pipeline latency, and Mojo message wait times.
3. **Optional CDP automation (`--remote-debugging-port=0` / `--remote-debugging-pipe`)**:
   - Useful in Phase 1/2 for deterministic multi-tab navigation, V8/DOM microbenchmarks, and reading `Performance.getMetrics` without relying solely on keyboard shortcuts.

### 4.3 Deterministic Launch Flags

To eliminate network, first-run wizard, crashpad, and portal variance while keeping real browser execution intact, benchmark runs should use an explicit, documented flag set:

```sh
/usr/lib/chromium/chromium \
  --ozone-platform=wayland \
  --disable-gpu --disable-gpu-compositing \
  --user-data-dir=/tmp/cr-prof \
  --no-first-run \
  --no-default-browser-check \
  --disable-background-networking \
  --disable-component-update \
  --disable-sync \
  --disable-breakpad \
  --disable-crash-reporter \
  --disable-dev-shm-usage=false \
  --password-store=basic \
  --use-mock-keychain \
  --metrics-recording-only \
  --enable-wayland-ime --wayland-text-input-version=3 \
  file:///tmp/gui-bench.html
```

*(Note: verify `--disable-dev-shm-usage` is NOT needed in Phase 0 — keeping `/dev/shm` enabled tests real shared-memory performance; add `--no-sandbox` only in the explicit `NO_SANDBOX` A/B arm; drop `--disable-gpu --disable-gpu-compositing` only in the explicit `AUTO_GPU`/`SWIFTSHADER` secondary probe.)*

### 4.4 Benchmark Scenario Matrix (8 Scenarios)

| # | Scenario | Configuration | Key Metrics Collected | Primary Subsystem Stressed |
|---|---|---|---|---|
| 1 | **`COLD_EMPTY_DBT`** | Fresh `--user-data-dir`, empty `dbt-cache/` | `window` ms, `PHASE:READY` ms, `VmRSS`/`RssAnon`/`RssFile`/`RssShmem`, converged `chromium.dbt` size & entry count, `flushes`, `POST_TRIM` RSS | Cold Tier 1 translation of `223 MiB` `.text`, `TEMPLATE_BYTES` (`512 MiB`), `256 MiB` / `524k` `.dbt` ceiling |
| 2 | **`COLD_WARM_DBT`** | Fresh `--user-data-dir`, converged `dbt-cache/` | `window` ms, `PHASE:READY` ms, live-translated blocks vs. shared/prewarmed, `VmRSS` | First-run profile creation + `.dbt` template hit rate |
| 3 | **`WARM_STARTUP`** | Warm `--user-data-dir`, converged `dbt-cache/` | `window` ms, `PHASE:READY` ms, `"appine-dbt-load"` / `"appine-dbt-prewarm"` overlap timeline, `exits_chain`, `flushes`, `POST_TRIM` | Background prewarm race vs. 141-`.so` `ld-musl` relocations, Browser+Renderer `CodeGroup` sharing |
| 4 | **`SMALL_ANIM`** | 3.5 s, 140×140 box (`key '1'`) | `fps`, `p50`/`p95`/`max` ms, `j33`, `j50`, dirty-rect ratio, `wl_shm` zero-copy % | Partial-damage Skia software compositing, Mojo IPC + `wl_shm` pacing, BKL lock rate |
| 5 | **`FULL_ANIM`** | 3.5 s × 2 (warmup + steady), full-viewport repaint + scroll (`key '2'`) | `fps`, `p50`/`p95`/`p99`/`max` ms, `j33`, `j50`, `flushes`, per-thread CPU | Skia CPU rasterization ceiling (compare vs. Firefox SWGL `28.5–29.2 fps`), NEON loop promotion, VSync shelf |
| 6 | **`SCROLL`** | 3.5 s, 190× `pointer_axis_frame(0, 18.0)` + `pointer_axis_stop` (`key '3'`) | `fps`, `p50`/`p95`/`max` ms, `j33`, `scrollY` | Compositor-thread (`cc`) scrolling, `MADV_DONTNEED`/`munmap` shootdowns, Mojo IPC |
| 7 | **`TYPING`** | 22–23× `KEY_A` @ 100 ms spacing (`key '4'`) | Host `key()` -> `request_frame()` commit latency `p50`/`p95`/`max` + VSync-aligned latency | Input pipeline, `zwp_text_input_v3` vs. `wl_keyboard`, BKL tail-latency spikes |
| 8 | **`MULTITAB_V8`** | 4 tabs + offline JS/DOM burst (e.g. heavy DOM/JSON/Canvas loop) | `VmRSS`/`RssAnon`/`RssShmem`, `POST_TRIM`, JS runtime ms, `CodeGroup` members/demotions, `flushes` | Zygote multi-process CoW/RAM, `CodeGroup` 256 MiB cache & `MAX_RANGES`, V8 TurboFan/Sparkplug W^X `mprotect` + `ic ivau` |

**Mandatory A/B controls on Testbed A**:
- **Native vs. Appine Tier 1** across Scenarios 1–8.
- **Sandboxed (default) vs. `--no-sandbox`** on Scenarios 3, 4, 5, 6, 7 to isolate seccomp-BPF BKL impact.
- **Software (`--disable-gpu --disable-gpu-compositing`) vs. Auto/SwiftShader** on Scenarios 3, 4, 5 to quantify out-of-the-box GPU-fallback cost.

### 4.5 Testbed B: Android Emulator & Physical Mobile Verification

- **Instrumentation test (`DisplayTest#alpineChromiumWayland`)**: Mirror `DisplayTest#alpineFirefoxWayland` in `android/app/src/androidTest/java/io/github/mthli/appine/DisplayTest.kt`:
  - Launch Chromium as `guiuser` (UID 1000), await `DisplayActivity`, verify non-black colorful `PixelCopy` output and fullscreen height (`> 65%` of screen height), inject touchpad scroll + `axis_stop` + right-click `xdg_popup`, verify `zwp_text_input_v3` CJK IME commit, close cleanly, and assert zero BKL stalls / zero kernel kills.
- **Physical device profiling**:
  - **Samsung Galaxy S23 (`SM-S9110`, Adreno 740, Android 16, 120 Hz)** — direct comparison with Firefox S23 numbers (`docs/firefox-gui-perf.md`: warm ready `4.58–4.79 s`, `FULL_ANIM 6.5–10.9 fps`, `appine-gles present p50 0.60 ms`).
  - **Google Pixel 8 (`Mali-G715`, Android API 37)** — verifies Chromium and simultaneously closes the pending physical Mali verification of `appine-gles` Wave 1 #2.

---

## 5. Profiling & Measurement Protocol

Carry over every discipline validated during Firefox Waves 1–9 and DBT Cold-Translation Waves 1–4a:

1. **Unbiased `perf` first (NO `APPINE_PERF_MAP=1`)**:
   - Capture `perf record -F 999 -e cpu-clock -g --call-graph fp` scoped strictly to `[spawn, PHASE:READY]` (for startup) and `[FULL_ANIM_2 start, end]` (for steady-state rendering).
   - `APPINE_PERF_MAP=1` inflated Firefox startup by `~350 ms` (`8.1%` of main-thread samples); only enable it in a **separate** attribution pass to map `g_<pc>` blocks onto `/usr/lib/chromium/chromium` symbols (`nm`/`objdump`/`addr2line`).
2. **Stub & Compatibility Audit (`APPINE_LOG=1`)**:
   - On the first smoke run, record every `appine: unimplemented ...` hit from `core/kernel/src/stub.rs` (unimplemented syscalls, `prctl`, `fcntl`, `ioctl`, `madvise`, `futex`, missing `/proc`/`/sys`/`/dev` paths) to catch silent fallback loops or broken features early.
3. **BKL & Syscall Breakdown**:
   - Measure total BKL lock acquisitions/s, BKL hold % wall time, cumulative BKL wait, and top BKL-holding syscalls per phase — paying special attention to `AF_UNIX` `sendmsg`/`recvmsg`, `epoll_pwait`, `eventfd` `read`/`write`, `madvise`/`munmap` shootdowns, and any syscall demoted off `syscall::fast` by seccomp-BPF.
4. **DBT & `.dbt` Telemetry**:
   - Record `DbtStats` (`blocks`, `shared`, `fast_loops`, `traces`, `flushes`, `invalidated`, `exits_chain`, `exits_lookup`, `exits_interp`, `insns`, `mem`, `grouped`), per-library `.dbt` file size & entry count (specifically checking whether `chromium.dbt` hits `256 MiB` or `524,288` entries), `CodeGroup` member/demotion counts, and `POST_TRIM` `VmRSS`/`RssAnon`/`RssFile`.
5. **Statistical Hygiene for Future Optimizations**:
   - Use clean `--release --no-default-features` builds, VM-local ext4 `/ltp`, warm OS page cache (discarding or separating cold-disk pass #1), and **alternating ABBA A/B pairs** (`>= 4–6` pairs for startup, `>= 4` windows for `FULL_ANIM`), plus non-GUI guardrails (`appine-bench`, `appine-lockstep`, `cargo test --workspace`).

---

## 6. Phased Execution Plan

| Phase | Objective | Deliverables / Exit Criteria |
|---|---|---|
| **Phase 0: Bring-Up & Compatibility Smoke** | **DONE** — Verify Alpine 3.24 `chromium-158` runs cleanly on Appine Tier 1 + `appine-wayland` | 1. Built `/ltp/cr-prof/store` and byte-identical `appine-cr-native:latest` (Alpine 3.24 + `chromium 158.0.8127.107-r0`).<br>2. Fixed blocking `appine-wayland` odd-width cursor `buffer_scale` disconnect (`core/wayland/src/state/commit.rs`), verified `36/36` `appine-wayland` tests + `52/52` WLCS.<br>3. Verified all 4 Appine control arms (`SW`/`AUTO_GPU` × `SANDBOXED + --disable-gpu-sandbox` / `--no-sandbox`) and 3 `appine-cr-native` arms: `xdg_toplevel` map, `100.0%` zero-copy `wl_shm`, `document.title` propagation, out-of-the-box Wayland & `zwp_text_input_v3` CJK IME, right-click `xdg_popup`, `Exited(0)`, `0` flushes, `0` BKL stalls (see §8). |
| **Phase 1: Baseline Measurement & Unbiased Profiling** | Quantify Appine Tier 1 vs. Native Alpine across all 8 scenarios + control arms | 1. Build `cr-bench` headless harness (reusing `gui-bench.html` + optional `--trace-startup`).<br>2. Fill baseline comparison table (Native vs. Appine Tier 1, Sandboxed vs. `--no-sandbox`, SW vs. SwiftShader).<br>3. Capture unbiased `perf`, mapped `g_<pc>` hotspots, BKL/syscall profile, and `chromium.dbt` / `CodeGroup` diagnostics. |
| **Phase 2: Bottleneck Triage & Pareto Optimization Waves** | Address measured Chromium bottlenecks without regressing Firefox or non-GUI workloads | Likely candidates to verify against Phase 1 data:<br>• **DBT `.dbt` / cache scaling**: lifting `256 MiB` / `524k` `.dbt` cap (`MAPPED_SLOT_OFF_BITS`) or `CodeGroup::MAX_RANGES` if Chromium saturates them; tuning `BG_PREWARM` for main-PIE binaries.<br>• **Seccomp fast-path**: extending `seccomp::always_allowed` or targeted fast-path evaluation if Chromium's BPF policy forces hot `futex`/`clock`/socket syscalls onto the BKL.<br>• **Mojo IPC BKL contention**: BKL-free fast paths for unwatched `eventfd` / `AF_UNIX` / `epoll` if Phase 1 proves high BKL wait.<br>• **Skia CPU hot loops**: Tier 1 codegen inspection of top Skia NEON rasterizer blocks in `FULL_ANIM`.<br>• **Wayland/UX polish**: `profile.sh` Chromium flags, `wl_surface.offset` if needed, `zwp_text_input_v3` defaults. |
| **Phase 3: Android End-to-End & Physical Device Validation** | Verify real mobile UX & `appine-gles` performance | Add `DisplayTest#alpineChromiumWayland`, verify on emulator + Galaxy S23 (Adreno 740) + Pixel 8 (Mali-G715), and record results in this document. |

---

## 7. Open Questions & Decisions (Updated Post-Phase 0)

1. **Harness location**: Decided for Phase 0–1 — standalone crate `/ltp/cr-bench-crate` (matching `/ltp/ff-bench-crate`), supporting both Appine Tier 1 and the native `AF_UNIX` Wayland bridge (`--mode native-smoke`).
2. **Distro scope for Phase 0–1**: Decided — Alpine 3.24 (`chromium-158.0.8127.107-r0`) first for 1:1 comparison with `docs/firefox-gui-perf.md`; Debian 13 deferred to secondary validation.
3. **Rendering & sandbox scope**: Phase 0 proved Alpine 3.24's `musl` `pwrite()` -> `pwritev2` (syscall `287`) crashes Chromium's GPU-process seccomp filter identically on native Linux 6.8 and Appine; therefore the sandboxed Phase 1 arms use **`--disable-gpu-sandbox`** (which keeps Zygote + Renderer + Network userns/pidns/netns/seccomp sandboxes fully active) alongside `--no-sandbox` and `AUTO_GPU` controls.
4. **Out-of-the-box user config (`android/app/src/main/assets/profile.sh`)**: Phase 0 proved Chromium 158 auto-selects Wayland and `zwp_text_input_v3` IME with **zero** flags, and Alpine's `/etc/chromium/chromium.conf` already sets `--ozone-platform-hint=auto`. However, running `chromium` on Alpine 3.24 without `--disable-gpu-sandbox` crashes fatally (`GPU process isn't usable. Goodbye.`) on both native Linux 6.8 and Appine — decide in Phase 2/3 whether `profile.sh` should default `CHROMIUM_USER_FLAGS="--disable-gpu-sandbox"` (and/or `--disable-gpu --disable-gpu-compositing` until Venus/dmabuf lands).

---

## 8. Phase 0 Bring-Up & Compatibility Smoke Results

### 8.1 Environment & Artifacts Prepared

- **Appine store**: `/ltp/cr-prof/store` (`872 MiB` on VM-local ext4 `appine-ltp`, Alpine 3.24.3 `aarch64`, `260` packages including `chromium 158.0.8127.107-r0`, `font-dejavu`, `adwaita-icon-theme`, `procps-ng`; `/usr/lib/chromium/chrome-sandbox` preserved `-rwsr-xr-x`; non-root `guiuser` UID 1000; exact copy of `ff-bench.html` at `/tmp/gui-bench.html`).
- **Native baseline image**: `appine-cr-native:latest` committed from the exact same container before exporting to `/ltp/cr-prof/store`, bridged over a real Linux `AF_UNIX` socket (`/ltp/cr-native/wayland-0`, `SCM_RIGHTS`) into the identical `appine_wayland::Compositor` (`1080×2340`, `scale_120 = 240`, 60 Hz VSync).
- **Harness**: `/ltp/cr-bench-crate` (`/ltp/cr-bench`, clean `--release --no-default-features`). Because Appine mounts a fresh tmpfs on `/run` at boot (`1.5 GiB`; `/dev/shm` is `3.9 GiB` tmpfs, `ulimit -Sn = 1024`, `ulimit -Hn = 4096`), `cr-bench` creates `/run/user/1000` (`0700`) and symlinks `wayland-0 -> /run/appine/wayland-0` before `exec su -s /bin/sh guiuser`.

### 8.2 Compatibility Issues Found & Root-Caused

1. **Blocking Appine `appine-wayland` bug (FIXED)**:
   - **Symptom**: On both Appine Tier 1 and native Linux 6.8 (`appine-cr-native`), moving the pointer into the Chromium window immediately killed the client with:
     `libwayland: wl_surface#19: error 2: buffer size is not a multiple of buffer_scale`
   - **Root cause (`WAYLAND_DEBUG=1`)**: Because `appine-wayland` does not advertise `wp_cursor_shape_manager_v1`, Chromium Ozone loads `adwaita-icon-theme` XCursor bitmaps. Hovering over page text switches from the `10×16` arrow cursor to Adwaita's odd-width `9×16` I-beam cursor while calling `wl_surface.set_buffer_scale(2)` without a `wp_viewport`. `core/wayland/src/state/commit.rs` enforced `bw % scale == 0` with fatal `wl_surface::ERR_INVALID_SIZE`.
   - **Fix**: Relaxed `core/wayland/src/state/commit.rs` to compute logical dimensions via `((bw as u32).div_ceil(scale as u32) as i32, (bh as u32).div_ceil(scale as u32) as i32)` when `wp_viewport` is unset (matching Weston, Mutter, KWin, and wlroots, and ensuring `surface_damage_to_buffer` covers trailing odd pixels). Added regression test `odd_sized_buffer_with_buffer_scale_is_tolerated` in `core/wayland/tests/compositor.rs`; verified **`36/36`** `appine-wayland` tests (incl. 4 fuzzers) and **`52/52`** curated WLCS conformance tests pass.
2. **Upstream Alpine 3.24 `musl` vs. Chromium 158 GPU seccomp policy (NOT an Appine bug)**:
   - **Symptom**: Launching Chromium sandboxed without `--disable-gpu-sandbox` crashes the GPU process 3× with `seccomp-bpf failure in syscall nr=0x11f arg1=0x1b ...` followed by `FATAL: GPU process isn't usable. Goodbye.`.
   - **Root cause**: Verified byte-for-byte identical crash on **native Linux 6.8** (`appine-cr-native --cap-add SYS_ADMIN --security-opt seccomp=unconfined`). Alpine 3.24's `musl` implements `pwrite()` via `pwritev2` (aarch64 syscall `287` = `0x11f` with `RWF_NOAPPEND = 0x20`), which Chromium 158's GPU-process seccomp-BPF filter rejects.
   - **Resolution**: Passing `--disable-gpu-sandbox` eliminates the crash on both native Linux 6.8 and Appine while keeping the Zygote, Renderer, and Network sandboxes (userns/pidns/netns/seccomp) fully active.
3. **Minor non-blocking `kernel/procfs` observation (deferred)**:
   - When `chrome_crashpad_handler` runs (it still spawns even with `--disable-crash-reporter --disable-breakpad`), it logs `process_info_linux.cc:141 format error: unrecognized Groups format` on Appine (absent on native Linux 6.8). Linux `fs/proc/array.c` appends a trailing space after each gid (`Groups:\t1000 \n`), whereas `core/kernel/src/pseudo.rs` prints `Groups:\t1000\n` via `groups.join(" ")`. Non-blocking; deferred.

### 8.3 Smoke Verification Matrix (All 4 Appine Arms + 3 Native Arms Passing)

All passing runs verified: `93` distinct colors (`1089` non-black samples) on `Toplevel(dst=540x1170@0,0, buf=1080x2340, opaque=true)`, immediate `document.title` propagation (`"PHASE:READY - Chromium"`, `"RESULT:* - Chromium"`, `8` title transitions), `zwp_text_input_v3` CJK IME activation + commit (`"你好世界测试输入法十"` + `cursor_rect=(297,206,0,19)` -> `RESULT:typing:len=23:events=14`), right-click `xdg_popup` (`dst=482x428@82,489, buf=964x856`) + `9×16`/`10×16` cursor (`dst=5x8, scale=2`), `100.0%` zero-copy `wl_shm` (`0` pread fallbacks, `0` SHM errors), `0` code-cache flushes, `0` BKL stalls, and clean `Exited(0)`.

| Configuration | Startup (`win` / `ready`) | `SMALL_ANIM` (3.5 s) | Smoke `SCROLL` (80 ticks) | `wl_shm` Zero-Copy | `VmRSS` / `POST_TRIM` | Exit |
|---|---:|---|---|---:|---:|---|
| **Appine Arm 1a**: `SW + SANDBOXED` (`--disable-gpu-sandbox`) | `1489` / `1530 ms` | `60.2 fps` (`p50 16.7, j33=0`) | `31.0 fps` (`p50 33.3, scrollY 12681`) | `396/396` (`100.0%`) | `1191` / `51.6 MiB` | `Exited(0)` |
| **Appine Arm 2**: `SW + --no-sandbox` | `1301` / `1352 ms` | `60.5 fps` (`p50 16.7, j33=0`) | `32.2 fps` (`p50 32.1, scrollY 12681`) | `401/401` (`100.0%`) | `1181` / `51.2 MiB` | `Exited(0)` |
| **Appine Arm 3**: `AUTO_GPU + SANDBOXED` (`--disable-gpu-sandbox`)\* | `2312` / `2427 ms` | `59.9 fps` (`p50 16.7, j33=0`) | `30.4 fps` (`p50 33.3, scrollY 12681`) | `384/384` (`100.0%`) | `1342` / `52.7 MiB` | `Exited(0)` |
| **Appine Arm 4**: `AUTO_GPU + --no-sandbox` | `1276` / `1424 ms` | `60.1 fps` (`p50 16.7, j33=0`) | `30.4 fps` (`p50 32.4, scrollY 12679`) | `401/401` (`100.0%`) | `1297` / `54.6 MiB` | `Exited(0)` |
| **Native**: `SW + SANDBOXED` (`--disable-gpu-sandbox`)\*\* | `1460` / `1593 ms`\*\* | `60.0 fps` (`p50 16.7, j33=1`) | `43.4 fps` (`p50 23.8, scrollY 12681`) | *(native)* | *(client in ctr)* | `0` |
| **Native**: `SW + --no-sandbox`\*\* | `1334` / `1469 ms`\*\* | `59.0 fps` (`p50 16.7, j33=0`) | `43.6 fps` (`p50 23.6, scrollY 12681`) | *(native)* | *(client in ctr)* | `0` |
| **Native**: `AUTO_GPU + --no-sandbox`\*\* | `1345` / `1484 ms`\*\* | `60.4 fps` (`p50 16.7, j33=0`) | `43.4 fps` (`p50 23.8, scrollY 12681`) | *(native)* | *(client in ctr)* | `0` |

*\*Arm 3 was the first `AUTO_GPU` run and cold-translated `libLLVM-22.so` into a `23 MiB` `.dbt` cache; Arm 4 reused it. \*\*Native smoke startup times include the 1 s harness container-launch sleep before client connect and are NOT Phase 1 startup baselines.*

### 8.4 Protocol, Environment, Stub & DBT Audit Findings (Key Inputs to Phase 1–2)

1. **Wayland & IME auto-configuration**:
   - **Wayland auto-selection**: Both `--ozone none` (no Ozone flags, `WAYLAND_DISPLAY=wayland-0`, `DISPLAY` unset) and `--ozone-platform-hint=auto` auto-select Wayland cleanly (`1313 ms` and `1271 ms` ready).
   - **IME auto-enable**: Omitting `--enable-wayland-ime --wayland-text-input-version=3` (`--ime none`) still binds `zwp_text_input_manager_v3` v1 and commits CJK text + cursor rect out of the box (`IME_CHECK sink_active=true comp_active=true`, `RESULT:typing:len=23:events=14`).
   - **Protocol coverage (`WAYLAND_DEBUG=1`)**: Chromium bound all 11 globals advertised by `appine-wayland` and degraded cleanly without `wp_presentation`, `wp_single_pixel_buffer_manager_v1`, `xdg_activation_v1`, or `wp_cursor_shape_manager_v1`. Emitted **`0`** `wl_surface.offset` calls and **`0`** non-zero `wl_surface.attach(x, y)` offsets across startup, animation, scroll, IME, and popup flows.
   - **D-Bus & `/dev/shm`**: No `/etc/machine-id` or D-Bus daemon exists in the store; Chromium logs immediate non-blocking D-Bus connection errors with no startup hang. `/dev/shm` (`3.9 GiB` tmpfs) works cleanly without `--disable-dev-shm-usage`.
2. **Kernel `APPINE_LOG=1` unimplemented stub audit (all benign / non-blocking)**:
   - Syscalls: `444` (`landlock_create_ruleset`), `236` (`mbind`).
   - `prctl`: options `64` (`PR_GET_MDWE` / `PR_SET_MDWE`), `51` (`PR_GET_SPECULATION_CTRL` / `PR_SET_SPECULATION_CTRL`).
   - `madvise`: advice `-1` (probing unknown advice).
   - `ioctl`: `0x8b1b`, `0x8b01`, `0x8946` (wireless/ethtool socket probes), `0x8004f50c` (regular file).
   - Missing `/proc`/`/sys`/`/dev` paths: `/dev/dri`, `/dev/udmabuf` (`AUTO_GPU` only), `/dev/log`, `/proc/sys/kernel/yama`, `/proc/<pid>/clear_refs`, `/sys/devices/system/node`, `/sys/devices/system/cpu/{kernel_max,cpu<n>/cpufreq,cpu<n>/cache/index2/size,cpu<n>/tsc_freq_khz,cpu<n>/cpu_capacity}`, `/sys/devices/virtual`, `/sys/class/tty`, `/sys/bus`, `/sys/subsystem`.
3. **CRITICAL DBT / `.dbt` Discovery — V8 `mremap(MREMAP_DONTUNMAP)` Splits `chromium` `.text` & Upper Slice Already Hits `KEEP_MAX_BLOCKS = 524,288`**:
   - **Observed via `APPINE_STRACE`**: Every Renderer process executes `mremap(0x55555a320000, 0x22f000, 0x22f000, MREMAP_MAYMOVE|MREMAP_FIXED|MREMAP_DONTUNMAP, 0x5555f7dc0000)` (V8's `RemapBuiltins` short-calls optimization moving its `2.18 MiB` embedded builtins blob closer to the V8 code range).
   - **Consequences for Appine Tier 1**:
     1. Splits `/usr/lib/chromium/chromium`'s `223.09 MiB` `.text` into two file-backed `DbtSource`s (`0x5555572e5000..0x55555a320000` [`48.2 MiB`] and `0x55555a54f000..0x5555651fe000` [`172.7 MiB`]) plus the remapped `2.18 MiB` builtins VMA, triggering `Tier 1: demoted 1 conflicting range(s) in code group of inode 915 (9–10 members, 156–167 ranges remain)`.
     2. Produces two `.dbt` files for `chromium` (`d974502f...dbt`: `43 MiB`, `113,930` entries; `48f6411f...dbt`: `172 MiB`, **`524,288` entries — ALREADY SATURATING `KEEP_MAX_BLOCKS = 524,288`** before Phase 1 multi-tab workloads!) plus `3438c304...dbt` (`23 MiB`, `47,899` entries for `libLLVM-22.so` under `AUTO_GPU`), totaling `252 MiB` across `dbt-cache/`.
     3. Browser (which does not run V8 `RemapBuiltins`) maps one contiguous `223 MiB` `.text` VMA, whereas Renderers map the split VMAs — Phase 1 must verify whether `.dbt` key mismatch or `524,288`-block truncation causes live re-translation on warm startup.
