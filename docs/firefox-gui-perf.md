# Firefox Wayland GUI Performance Investigation

> **Date**: 2026-12-14
> **Branch / Revision**: `gui` at `ac392ed7` (includes `5c5ec746`: zero-copy `wl_shm`, multi-rect damage upload, `eglSwapInterval(0)`, visible-only `on_vsync`)
> **Guest Workload**: Alpine 3.24 `aarch64`, Mozilla Firefox `160.0-r0` (`MOZ_ENABLE_WAYLAND=1`, `GDK_BACKEND=wayland`, Software WebRender over `wl_shm`)
> **Virtual Output**: `1080x2340` physical, `2.0x` scale (`scale_120 = 240`, `540x1170` logical), 60 Hz VSync
> **Goal**: Locate real runtime bottlenecks across startup, animation, scrolling, and typing to plan Pareto improvements with no regressions in visual sharpness, correctness, or non-GUI workloads.

---

## Executive Summary

We profiled Firefox 160.0 across six interactive scenarios on two testbeds: a headless ARM64 Linux harness connecting both **Native Alpine** and **Appine Tier 1** to the same `appine-wayland` compositor, and an **Android arm64 emulator** (`Pixel_4a_API_34`, host Metal/GLES 3.0) running `DisplayActivity` and `appine-gles`.

| Scenario | Native ARM64 (ext4) | Appine Tier 1 (`/work` virtiofs) | Ratio / Gap | Primary Cause of Gap |
|---|---:|---:|---|---|
| **Cold startup** (`PHASE:READY`) | **0.78 s** (window 0.63 s) | **4.69-4.82 s** (window 3.6-3.8 s) | 6.1x slower | `CodeGroup` evictions + `Socket Thread` spin + virtiofs store |
| **Warm startup** (`PHASE:READY`) | **0.56 s** (window 0.47 s) | **3.25-3.40 s** (window 2.2-2.6 s) | 5.9x slower | `CodeGroup` evictions + `Socket Thread` spin (206k locks/s) + virtiofs |
| **Small animation** (140x140 box) | **59.8 fps** (p50 16.7 ms, p95 22.7 ms, j33=0) | **42-45 fps** (p50 18.6 ms, p95 53.5 ms, j33=24) | -28% fps, heavy jank | BKL contention (`bkl_wait=9.1 s`, `Socket Thread` spin + `madvise` kicks) |
| **Full-viewport repaint** | **33.9 fps** (p50 33.1 ms, p95 37.3 ms, max 50.5 ms) | **21.3-22.4 fps** (p50 48.6 ms, p95 77.8 ms, max 91.5 ms) | 1.54x slower | `Renderer` thread CPU-bound (86% of 1 core in DBT SWGL) + BKL noise |
| **Continuous scrolling** (60 Hz axis) | **60.0 fps** (p50 16.7 ms, p95 20.3 ms, j33=0) | **56.6-59.1 fps** (p50 16.8 ms, p95 23.6 ms, j33=1-5) | Near-native | Tail stalls from `munmap` BKL shootdowns (487 ms hold) + `Socket Thread` |
| **Keyboard typing** (23 keys) | **p50 15.3 ms**, p95 16.9 ms, max 18.2 ms | **p50 15.6 ms**, p95 17-48 ms, max 18-69 ms | Equal p50, tail spikes | BKL contention during `Socket Thread` spin and `madvise` bursts |

**Core conclusions:**

1. **Software WebRender compute throughput is already close to native.** On full-viewport software rasterization (`FULL_ANIM`), native Firefox caps at 33.9 fps and Appine reaches 21.3-22.4 fps (65% of native). On smooth scrolling (`SCROLL`), Appine reaches 57-59 fps vs. 60.0 fps native.
2. **Stutter, startup latency, and tail jank come from avoidable kernel and display overhead.** Four specific mechanisms dominate the measurable gap: a 200k-locks/s `Socket Thread` busy loop in `kernel/net`+`kernel/poll`, redundant no-op `eglSwapBuffers` and post-VSync 11-24 ms `glTexSubImage2D` uploads in `hosts/android/src/display.rs`, full-process BKL TLB shootdowns on `madvise(MADV_DONTNEED)`/`munmap` in `kernel/mm`, and `CodeGroup` evicting every Firefox child process on `.so` address overlap.
3. **Two suspected Wayland issues turned out to be Firefox behavior.** Native Firefox produces the same 99-100% damage area during `SMALL_ANIM`/`FULL_ANIM` and the same 45-80% no-op frame-callback commits during `FULL_ANIM`/`TYPING`. Appine cannot shrink Firefox's damage rects in the compositor, but it can stop running full GLES redraws on no-op commits.

---

## Testbeds and Methodology

### Testbed A: Headless ARM64 Linux (Appine Tier 1 vs. Native Baseline)

- **Host**: Colima ARM64 Linux VM (`6.8.0-117-generic aarch64`, 8 vCPUs on Apple Silicon).
- **Appine build**: `cargo test --release --no-default-features` (Tier 1 DBT, no `borrow-check`, matching Android release kernel behavior). Rootfs store (`704 MiB`, Alpine 3.24 + `firefox 160.0-r0`, `font-dejavu`, `adwaita-icon-theme`) lived at `target/ff-prof/store` on `/work` (macOS virtiofs).
- **Native baseline**: Identical Alpine 3.24 + `firefox 160.0-r0` image (`appine-ff-native`) on VM-local ext4, bridged over a real Linux `AF_UNIX` socket (`/ltp/ff-native/wayland-0`, `recvmsg`/`sendmsg` + `SCM_RIGHTS`) into the exact same `appine_wayland::Compositor` instance and 60 Hz VSync driver.
- **Compositor loop**: A 60 Hz (`16.667 ms`) loop drains `request_frame()`, calls `compositor.snapshot()`, reads damaged rows via `try_with_mapped_bytes()` (falling back to `read_rect_bgra()` if unmapped), and calls `compositor.finish_frame_upload(&uploaded, Some(vsync_ms))`.

### Testbed B: Android ARM64 Emulator (End-to-End `DisplayActivity` + `appine-gles`)

- **Device**: `Pixel_4a_API_34` (`arm64-v8a`, 4 vCPUs, `1080x2340`, 440 dpi, 1.5 GiB RAM) booted headless with `-gpu host` (`Android Emulator OpenGL ES Translator (Apple M2 Pro)`, OpenGL ES 3.0 over Metal).
- **App build**: Debug APK (`--profile release --features test-hooks,borrow-check`) running `DisplayTest#alpineFirefoxWayland` with temporary per-frame stage timing in `hosts/android/src/display.rs`.

### Benchmark Scenarios (`file:///tmp/ff-bench.html`)

All runs render a single page containing a fixed HUD bar, a 140x140 animated box, a `<textarea>`, and 160 styled article cards (gradients, borders, shadows, text). JavaScript reports `performance.now()` `requestAnimationFrame` distributions via `document.title` (`xdg_toplevel.set_title`):

1. `COLD_STARTUP`: Fresh profile (`/tmp/ff-prof`), spawn to first `xdg_toplevel` map and `PHASE:READY` (2 rAF ticks after load).
2. `SMALL_ANIM` (3.5 s): Translate and update text inside the 140x140 box each rAF.
3. `FULL_ANIM` (3.5 s): Change `document.body.style.background`, scroll programmatically (`window.scrollTo`), and update HUD text each rAF, forcing full-viewport SWGL rasterization.
4. `SCROLL` (3.5 s): Inject 190 vertical `wl_pointer.axis` events (`value = 18.0`, `AXIS_SOURCE_FINGER`, 16 ms spacing) over the 160-card list.
5. `TYPING` (~2.2 s): Focus `<textarea>` and inject 22 `KEY_A` press/release pairs spaced ~100 ms apart, measuring host `key()` to next Wayland commit latency.
6. `WARM_STARTUP`: Close Firefox cleanly and relaunch with the existing profile and persisted `dbt-cache/`.

### Measurement Caveats

- **Startup storage asymmetry**: Testbed A placed Appine's store on `/work` (virtiofs) while native Firefox ran on VM-local ext4. Future startup A/B runs should move the Appine store onto `/ltp` (VM-local ext4) to isolate kernel/DBT startup cost from virtiofs overhead.
- **Emulator GPU forwarding**: Host-translated Metal GLES timings on `Pixel_4a_API_34` expose CPU-GPU synchronization stalls and redundant swap calls, but absolute `glTexSubImage2D` bandwidth differs from physical Adreno and Mali mobile GPUs.
- **Live `DbtStats` visibility**: `Machine::dbt_stats()` aggregates exited threads and spaces, so per-phase `DbtStats` deltas exclude live long-running threads (`Renderer`, `firefox` main thread). Per-thread CPU ticks were sampled directly from `/proc/self/task/*/stat` and mapped to guest `/proc/<pid>/task/<tid>/comm`.

---

## Bottleneck Analysis

### 1. Kernel / Networking: `Socket Thread` 200k-locks/s Busy Loop

**Severity**: Critical (startup, small-animation jank, typing tail latency, power)
**Status**: Resolved in `a956e6b7` (BKL-free `ppoll`/`recvfrom`/`getpeername` fast paths)
**Modules**: `kernel/process`, `kernel/net`, `kernel/pipe`, `kernel/files`, `kernel/poll` (`core/kernel/src/syscall/fast.rs`, `core/kernel/src/net.rs`, `core/kernel/src/pipe.rs`, `core/kernel/src/fd.rs`, `core/kernel/src/syscall/poll.rs`)

During every phase, Firefox's `Socket Thread` (`tid=27` in cold run, `tid=1335` in warm run) entered a tight non-blocking spin executing `ppoll(73)` -> `recvfrom(207, len=5)` -> `getpeername(205)`:

```text
[SAMPLE recvfrom #1000..1005]    tid=27   fd=63 len=5 res=-11  (EAGAIN)
[SAMPLE getpeername #1000..1005] tid=1335 fd=63       res=-107 (ENOTCONN)
[SAMPLE getpeername #1001]       tid=1335 fd=80       res=-107 (ENOTCONN)
```

Measured syscall counts per phase:

| Phase | Wall Time | Total BKL Locks | BKL Hold (% Wall) | Total BKL Wait | `ppoll(73)` | `recvfrom(207)` | `getpeername(205)` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `COLD_STARTUP` (run 1) | 4.82 s | 948,258 (196.6k/s) | 2010 ms (41.7%) | 2586 ms | 296,961 | 289,433 | 289,374 |
| `COLD_STARTUP` (run 2, before spin) | 4.69 s | 80,973 (17.3k/s) | 1425 ms (30.4%) | 2288 ms | 8,875 | < 2,600 | < 2,600 |
| `SMALL_ANIM` | 3.67 s | 181,011 (49.3k/s) | 2403 ms (65.5%) | **9139 ms** | 31,414 | 26,044 | 34,279 |
| `FULL_ANIM` | 3.56 s | 194,375 (54.6k/s) | 834 ms (23.4%) | 1628 ms | 56,558 | 49,757 | 44,564 |
| `SCROLL` | 3.58 s | 248,103 (69.4k/s) | 1239 ms (34.7%) | 1995 ms | 69,278 | 50,318 | 33,530 |
| `TYPING` | 2.17 s | 195,077 (90.0k/s) | 431 ms (19.9%) | 359 ms | 50,406 | 78,247 | 39,292 |
| `WARM_STARTUP` | 3.27 s | 674,302 (206.3k/s) | 1278 ms (39.1%) | 946 ms | 258,715 | 362,230 | - |

In `SMALL_ANIM`, cumulative `bkl_wait` hit **9.14 s** over 3.67 s of wall time (an average of 2.5 threads stalled on the BKL simultaneously), dropping frame rate from 59.8 fps (native) to 42-45 fps.

**Resolution (`a956e6b7`):** Comparing `APPINE_STRACE=1` against native Linux 6.8 `strace` on Firefox 160.0 showed that the `ppoll` -> `recvfrom(EAGAIN)` -> `getpeername(ENOTCONN)` TLS handshake spin occurs identically on native Linux—it was not an Appine `poll` revents bug, and the contention came from serializing those non-blocking calls on the global BKL. `a956e6b7` added lock-free `FastInet` and `FastPipe::poll_state` mirrors plus BKL-free fast paths for `ppoll(73)`, TCP `recvfrom(207)` (`EAGAIN`), and stream `getpeername(205)` (`ENOTCONN`):
- **Synthetic BKL contention** (20k `fcntl(F_GETFL)` vs. spinning socket thread): dropped from **5.88x slowdown** (`2.71 ms -> 15.96 ms`) to **1.00x** (`2.52 ms -> 2.49-2.53 ms`).
- **Headless Firefox 160.0 benchmark (22.7 s)**: recorded **3.52M** fast `ppoll`, **3.55M** fast `recvfrom`, and **750k+** fast `getpeername` hits, cutting total BKL syscalls from **~2.5M+** to **~250k** and improving `TYPING` latency from `p50=15.6 ms` (`p95=17-48 ms`, `max=18-69 ms`) to **`p50=6.1-9.0 ms`** (`p95=11.9-13.2 ms`, `max=12.9-17.4 ms`).

---

### 2. Android Display Pipeline: Redundant No-Op Swaps, 2x Overdraw, and Post-VSync Texture Upload Stalls

**Severity**: High (all Wayland GUI apps on Android)
**Status**: Resolved on emulator (`Pixel_4a_API_34`, `-gpu host`; physical Adreno/Mali verification pending)
**Modules**: `wayland`, `android/native` (`core/wayland/src/state/commit.rs`, `core/wayland/src/scene.rs`, `hosts/android/src/display.rs`)

Live `appine-gles` stage timings on `Pixel_4a_API_34` (`-gpu host`, Apple M2 Pro Metal GLES 3.0) during `DisplayTest#alpineFirefoxWayland`:

```text
uploaded=true  layers=2 req2vs=11087us wake=242us snap=4us up=21263us fin=8us  draw=1434us swap=410us  total=23119us
uploaded=true  layers=2 req2vs=2109us  wake=35us  snap=3us up=23585us fin=48us draw=1527us swap=524us  total=25687us
uploaded=true  layers=3 req2vs=13346us wake=52us  snap=4us up=19855us fin=24us draw=1359us swap=471us  total=21713us
uploaded=false layers=2 req2vs=17041us wake=22us  snap=4us up=0us     fin=3us  draw=178us  swap=448us  total=633us
uploaded=false layers=2 req2vs=2075us  wake=65us  snap=5us up=1us     fin=4us  draw=422us  swap=3270us total=3702us
```

Three independent inefficiencies appear in this trace:

1. **No-op `eglSwapBuffers` on frame-callback-only commits**: `commit.rs` sets `effects.request_frame = true` whenever `changed_visuals || has_frame_cbs`. `AndroidDisplaySink::request_frame()` unconditionally sets `st.dirty = true`, so `render_thread_main` executes `eglQuerySurface`, `glClear`, fullscreen quad draws, and `eglSwapBuffers` even when zero surfaces changed pixels:
   - `FULL_ANIM`: **122 / 211 (58%)** VSync wakes had no visual change (native: 96 / 212 = 45%).
   - `TYPING`: **93-112 / 121-140 (77-80%)** VSync wakes had no visual change (native: 108 / 134 = 81%).
   - Android emulator test: **~37%** of draws logged `uploaded=false`, spending 0.5-3.7 ms and churning the SurfaceFlinger buffer queue needlessly.
   - **Pareto fix**: Split `DisplaySink` signaling into visual-dirty (`request_frame`) vs. callback-only (`request_vsync`), or skip `glClear`/draw/`eglSwapBuffers` in `render_snapshot()` when no surface uploaded, no layer geometry/cursor changed, and no surface reattach occurred.
2. **2x fullscreen opaque overdraw**: Firefox presents two identical opaque layers covering the entire screen:
   ```text
   layer[0]: uid=6 kind=Toplevel   dst=(0,0,552,1170) buf=1104x2340 scale=2 opaque=true
   layer[1]: uid=3 kind=Subsurface dst=(0,0,552,1170) buf=1104x2340 scale=1 opaque=true
   ```
   `render_snapshot()` runs `glClear` and draws both layers back-to-front even though `layer[1]` completely occludes `layer[0]`. Skipping occluded layers beneath an opaque fullscreen layer (and skipping `glClear` when an opaque layer covers the viewport) cuts fragment shader fill-rate in half.
3. **Post-VSync `glTexSubImage2D` stall (11-24 ms) + idle pre-VSync wait (10-17 ms)**:
   - `appine-gles` sleeps until Android `Choreographer` fires VSync (`req2vs = 10-17 ms` idle after guest commit), then starts uploading a `1104x2340` (10.3 MiB) `RGBA8` texture onto the same `tex_id` still in flight from the previous `eglSwapBuffers`.
   - Uploading onto an in-flight texture forces the GLES driver to stall on the previous frame or allocate a driver-side shadow copy, pushing `up` to **11.5-23.6 ms** and blowing the 16.7 ms budget on every full-frame update.
   - **Pareto fix**: Decouple eager/pre-VSync texture upload from VSync presentation (start uploading as soon as a surface commits, releasing `wl_buffer` early) and use double-buffered textures or PBOs (`GL_PIXEL_UNPACK_BUFFER` / texture ring) to eliminate in-flight GPU-CPU stalls; benchmark both on emulator and physical Adreno/Mali.

**Resolution:** Implemented all three optimizations plus an additional driver unpack bottleneck discovered during `Pixel_4a_API_34` profiling (`GL_UNPACK_ROW_LENGTH != 0` / `GL_UNPACK_SKIP_ROWS != 0` caused 8.0–18.6 ms stalls even on `1024x512` and `6x859` partial updates):
- Split `DisplaySink::request_frame()` (visual changes) vs. `DisplaySink::request_vsync()` (frame-callback-only commits) in `core/wayland`, and added `PresentedScene` deduplication in `GlRenderer` so no-op VSync ticks skip `snapshot()`, GL draw, and `eglSwapBuffers`.
- Added `SceneSnapshot::draw_plan()` / `draw_plan_with()` opaque occlusion culling and replaced `glClear` with `glInvalidateFramebuffer(GL_FRAMEBUFFER, [GL_COLOR])` when an opaque layer covers the viewport.
- Added eager pre-VSync texture upload (`prepare_snapshot` on `request_frame()` wakeup), lazy 2-slot texture ping-pong for large/full updates (`>= 75%` area) when the active slot was sampled by the previous swap, and always-`GL_UNPACK_ROW_LENGTH = 0` mapped uploads (horizontal full-width expansion for `>= 75%`-width tight-stride rects, L1-cached tight packing into `scratch` for narrow/padded rects).
- **Measured on `Pixel_4a_API_34` (`-gpu host`, `DisplayTest#alpineFirefoxWayland`)**:
  - Full-frame upload (`1104x2138`): dropped from **19.9–23.6 ms (post-VSync)** to **0.83–1.45 ms (pre-VSync)**.
  - Partial upload (`1024x512`, `6x859`): dropped from **8.0–18.6 ms** to **0.20–0.46 ms (pre-VSync)**.
  - Post-VSync `present` total: dropped from **21.7–25.7 ms** to **0.89–3.5 ms** (`drawn=1` for Firefox main view, `drawn=2` with popup, `glGetError() == 0` on every frame).
  - Callback-only VSync (`vsync_only`): dropped from **0.63–3.70 ms + wasted `eglSwapBuffers`** to **3–20 us** with **0 swaps**.

---

### 3. Kernel / Memory: `madvise(MADV_DONTNEED)` and `munmap` BKL Shootdowns

**Severity**: High (scrolling/animation jank, typing latency, BKL contention)
**Modules**: `kernel/mm`, `kernel/mmu` (`core/kernel/src/mm.rs`, `core/kernel/src/syscall/mem.rs`)

Firefox's allocator (`scudo-malloc` / `mozjemalloc`) and IPC shared-memory buffers issue high-frequency small `MADV_DONTNEED` (`advice = 4`, 4-24 KiB ranges) and `munmap` (4 KiB-2 MiB ranges) calls:

| Phase | `madvise(233)` Calls | `munmap(215)` Calls (Total Time) | `mmap(222)` Calls | `Exit::Kick` Count |
|---|---:|---:|---:|---:|
| `SMALL_ANIM` (3.67 s) | **29,262** (8.0k/s) | - | 2,690 (89 ms) | **5,487** |
| `FULL_ANIM` (3.55 s) | 4,631-7,440 | - | 1,161-1,299 | 1,794-3,538 |
| `SCROLL` (3.57 s) | **5,505-28,729** | **993 (486.6 ms)** | 1,170-2,558 | **3,446-5,115** |
| `TYPING` (2.26 s) | **8,838-52,370** (up to 23k/s) | 3,582 (10 ms) | 3,757 (24 ms) | 543-3,023 |

During `SCROLL`, `munmap` alone accounted for **486.6 ms of 818.5 ms total BKL hold time (59.5%)**, with single 4 KiB unmaps taking **65-98 us** under the BKL because `Mm::sync()` -> `shootdown_users()` kicks all active guest threads in the 60-thread Firefox parent process and waits for them to exit guest code while holding the BKL.

**Pareto candidates investigated and resolved:**
- **Root cause of multi-millisecond `shootdown_users()` stalls (50–74% of all BKL hold time)**: Per-shootdown instrumentation revealed that `shootdown_users()` itself takes `<= 2 us` at p90, but p99 hit **5.4–9.1 ms** (max **15.3–19.2 ms**, burning 2.2M–6.5M `sched_yield`s under the BKL) whenever `Renderer` or `SwComposite` was inside `exec_memop(APPINE_MEMOP_MEMCPY)` writing into `[Shared /memfd:mozilla-ipc (deleted)]` while `in_guest == true`. `memfd_create` called `Store::create_anonymous()`, which ran a SQLite `persistent_transaction` and created+unlinked a disk-backed file under `<store>/objects/` (virtiofs / Android flash) rather than RAM (`appine_hal::memfd`), so host write faults into Firefox IPC shared memory stalled `memcpy` for **6–10 ms** per call!
- **Zero-PTE `munmap` / `mprotect` shootdowns**: 22–34% of `munmap` calls during startup (and 7–15% during interactive phases) unmapped `PROT_NONE` reservations or unfaulted `> EAGER_MAX` VMAs with zero soft-MMU PTEs, yet still pushed to `graveyard` and set `dirty = true`.
- **`MADV_NOHUGEPAGE` and `pagemap = false` (Android)**: `MADV_NOHUGEPAGE` accounted for only 108–216 calls (`< 0.2 ms`, kept `EINVAL` per `kernel/mm` D36). Simulating Android's unreadable `/proc/self/pagemap` (`discard_with_pagemap(..., false)`) confirmed that once `memfd` disk stalls are gone, `MADV_DONTNEED` soft-PTE zapping (required for sound `Mm::swappable_nonresident_pages()` swap attribution) adds only `0–10 ms` of shootdown hold time (`p99 = 4–19 us`) across 3.5 s phases.

**Resolution:**
- Added `Store::create_memfd` (`core/kernel/src/vfs/store.rs`) backing guest `memfd_create` with host RAM `appine_hal::memfd` + an `nlink = 0` `EphemeralInode` (zero SQLite writes, zero `<store>/objects/` files or `ephemeral_dir` creation; falls back to `create_anonymous` only if host `memfd_create` fails). Wired lazy ephemeral reclamation via `inotify::Registry::closed_ephemeral`, `Store::mapped_ephemeral` (deferred without arming `sweep_bits` while mapped), and `tl_sweep::EPHEMERAL_CLOSED` (noted on last ephemeral close, ephemeral `Mm::munmap`, and `Mm::drop`), cleaning up `Kernel::seals` on release.
- Updated `Mm::munmap` and `Mm::protect` (`core/kernel/src/mm.rs`) to check `mmu.next_present` so zero-PTE ranges skip `dirty = true`, `graveyard` pinning, and `shootdown_users()` (still invalidating page watches and deferring `HostRegion::drop` past the BKL), and skipped `graveyard` pushes for `vma.reserved()`.
- **Measured on headless Firefox 160.0 (`/work/target/ff-prof/store`, baseline `d6fe729e` -> optimized):**
  - **Shootdown BKL hold (instrumented A/B)**: `SMALL_ANIM` **1,087–1,516 ms -> 13.9 ms** (**78–109x faster**, `p99`: 8.3–9.1 ms -> 29 us), `FULL_ANIM` **533.8 ms -> 1.84 ms** (**290x faster**, `p99`: 5.39 ms -> 8 us), `SCROLL` **777.1 ms -> 2.27 ms** (**342x faster**, `p99`: 6.28 ms -> 11 us), `WARM_STARTUP` **17.4–41.5 ms -> 8.13 ms** (**2–5x faster**).
  - **Total BKL hold / wait (instrumented A/B)**: `SMALL_ANIM` hold **2,194–2,253 ms (61%) -> 917 ms (24.9%)**, wait **7,975–9,720 ms -> 2,075 ms (-77%)**; `SCROLL` hold **1,054 ms (30%) -> 203.5 ms (5.7%)**, wait **1,900 ms -> 102.2 ms (-95%)**.
  - **End-to-end uninstrumented Firefox results (2 runs)**: `WARM_STARTUP` window **2,598–2,675 ms -> 2,177–2,229 ms (-15%)**, ready **3,375–3,452 ms -> 2,937–3,058 ms (-12%)**; `SMALL_ANIM` **41.8–46.5 fps -> 50.3–56.1 fps (+21%)**, `p95` **45.7–50.8 ms -> 25.8–28.6 ms (-44%)**, `j33` **18–23 -> 6–7 (-67%)**; `FULL_ANIM` **19.6 fps -> 23.5–25.2 fps (+20–29%)**; `TYPING` `max` **26.5–94.4 ms -> 26.1–26.4 ms**.

---

### 4. Tier 1 DBT / Startup: `CodeGroup` Evicts Every Firefox Child Process

**Severity**: High (cold/warm startup, new tab latency, multi-process RAM)
**Status**: Resolved (`CodeGroup` bounded range demotion, re-joinable/re-foundable leaves, `DbtSpace::unshare`, and `APPINE_DBT_SOURCES = 256`)
**Modules**: `kernel/mmu`, `kernel/dbt-cache`, `engine/dbt` (`core/kernel/src/mm.rs`, `core/engine/src/c/{dbt.c,dbt_internal.h,dbt_trace.c}`, `core/engine/include/appine/engine.h`, `core/engine/src/lib.rs`)

Both headless Linux and Android emulator logs reproduced the same failure on every Firefox launch:

```text
Tier 1: an address space leaves the shared translations of inode 6000 (10 members): an executable mapping differs from theirs
[SAMPLE codegroup conflict #0] ranges=92 existing=(0x7fffbf70c000..0x7fffbf73d000 ino=525509 off=0x0) vs new=(0x7fffbf6ed000..0x7fffbf71c000 ino=527002 off=0xa000)
[SAMPLE codegroup conflict #2] ranges=96 existing=(0x7fff92b68000..0x7fff92bf9000 ino=525781 off=0x0) vs new=(0x7fff92b53000..0x7fff92b72000 ino=525797 off=0x0)
```

- **100% of rejections (36/36)** were `same_file` conflicts inside `CodeGroup::extend()` (`priv_overlap=0`, `claim_overlap=0`, `max_ranges=0`).
- **Root cause**: Three coupled issues caused Firefox to spin up 4–6 separate 128 MiB W^X `DbtSpace` instances for the same `firefox` binary and flush warm pooled spaces on relaunch:
  1. **Sticky `unshareable = true` on early layout divergence**: Exec'd child processes (`forkserver`, `Socket Process`) joined the parent's `CodeGroup` at 3 initial mappings (`firefox`, `ld-musl`, `vdso`), conflicted on their very first `.so` (`libmozsandbox.so`), were evicted, and latched `unshareable = true` forever—preventing `forkserver` from founding a shared group for its forked content/RDD/utility children.
  2. **Whole-process eviction on single late-`dlopen` conflicts**: Forked content/RDD/utility processes shared 89 identical `.so`s (**151 MiB**, including the 105 MiB `libxul.so`), yet a single late `dlopen` (`libsoftokn3.so.133` overlapping `libavcodec.so` or `ino=921386`) evicted the entire process out of the group into a fresh `DbtSpace`.
  3. **`APPINE_DBT_SOURCES = 64` warm-pool truncation**: `CodeGroup::file_sources()` / `Mm::code_sources()` truncated Firefox's 92–124 `.so` mappings at 64 entries (dropping `libxul.so` and upper libraries from `d->parkable`), so `dbt_recheck` hit `bad * 2 > live` (50%) and flushed warm pooled spaces on every relaunch.
- **Resolution:**
  - Added `DbtSpace::unshare` (`appine_dbt_unshare` returning `UnshareResult::{Ok, FlushPending, OutOfMemory}` plus `shared_ranges_contains` / `dbt_trace_retire_outside_ranges`) in `core/engine` to atomically publish shrunk `shared_ranges`, advance `inval_seq`, and retire every `tag == 0` block/trace outside the remaining ranges under a single `d->lock`.
  - Added `CodeGroup::demoted` and `CodeGroup::admit_or_demote` in `core/kernel/src/mm.rs`: when a live member conflicts on bounded ranges while still sharing the group's core (`>= 50%` of member bytes and `>= 50%` of group bytes or matched range count—immune to `ld-musl` pre-carve ELF spans—with cumulative demoted bytes `<= 25%` and `<= 64` intervals), only the conflicting registered ranges are demoted to per-member private tags (`unshare`) while pruning `group.disk_sources` and `group.memops`, filtering `record_disk_sources` / `accepts_disk_load` to `group.covers`, and keeping `ranges` strictly disjoint from `demoted` and `claims`.
  - Replaced immediate sticky `unshareable` on multi-member group leaves with a bounded `group_leaves` counter (`MAX_GROUP_LEAVES = 2`, plus `MAX_GROUPS_PER_KEY = 4` open groups per inode and tag allocation deferred until `admit_new` succeeds), allowing `forkserver` to found a shared group for all child processes.
  - Raised `APPINE_DBT_SOURCES` / `DbtSpace::SOURCES` from `64` to `256` (matching `CodeGroup::MAX_RANGES = 256`) so all Firefox libraries remain parkable across warm pool reuse.
- **Measured A/B on headless Firefox 160.0 (VM-local ext4 `/ltp/ff-prof/store`, 3-pass protocol: `COLD` + `WARM` + 4-tab `MULTITAB`, baseline `3a3fe189` -> optimized):**
  - **Late `CodeGroup` evictions**: 2–4 per launch -> **0** (all late `dlopen` conflicts demoted in place across 5-member `forkserver` group).
  - **4-tab `MULTITAB` multi-process memory**: `VmRSS` **1,463–1,818 MiB -> 1,339–1,371 MiB (-124 to -446 MiB, -9–25%)**, `RssShmem` **419–507 MiB -> 289–361 MiB (-58 to -218 MiB, -14–43%)**, `window` **1,920–2,318 ms -> 1,717–2,259 ms**.
  - **`COLD` startup (warm `.dbt` cache)**: `ready` **3,626–3,631 ms -> 3,408–3,469 ms (-162 to -218 ms, -5–6%)**, `VmRSS` **1,193–1,474 MiB -> 1,074–1,207 MiB**, `RssShmem` **450–556 MiB -> 364–411 MiB (-86 to -145 MiB)**.
  - **`WARM` startup**: `ready` **2,500–3,087 ms -> 2,401–3,014 ms**, `window` **1,895–2,241 ms -> 1,854–2,007 ms**, `VmRSS` **1,013–1,369 MiB -> 990–1,087 MiB**.
  - **DBT engine churn (across 3 launches)**: `flushes` **7 -> 5–6** (both warm `dbt_recheck` flushes eliminated), `invalidated` **83k–98k -> 45k–73k (-25–54%)**, true-cold `blocks` **3.83M -> 3.51M (-314k / -8.2%)**; `SMALL_ANIM` **47.3 -> 51.2 fps** (`p95` 35.4 -> 28.8 ms).

---

### 5. Android Input / Wayland Seat: Touchpad Scroll Protocol Gaps

**Severity**: Medium (scrolling feel and gesture smoothness)
**Status**: Resolved (atomic X/Y `wl_pointer.frame` and `wl_pointer.axis_stop` end-to-end across `wayland`, `android/native`, and `android/display`)
**Modules**: `android/display`, `wayland`, `android/native` (`DisplayInputView.kt`, `DisplayTouchpad.kt`, `Native.kt`, `hosts/android/src/{display,lib}.rs`, `core/wayland/src/{compositor.rs,state/seat.rs}`)

Code inspection revealed two Wayland pointer-axis gaps affecting Firefox APZ and GTK3 scrolling:

1. **Missing `wl_pointer.axis_stop`**: `DisplayTouchpad` stops emitting `scroll()` when fingers lift, but never notifies the compositor to emit `wl_pointer.axis_stop`. Without `axis_stop`, GTK3 and Firefox APZ cannot terminate a finger-scroll gesture cleanly or trigger kinetic fling deceleration.
2. **Split X/Y `wl_pointer.frame` packets**: `DisplayInputView.scroll()` issues two separate JNI calls (`Native.displayPointerAxis` for Y, then X) on every diagonal two-finger `ACTION_MOVE`, producing two `wl_pointer.frame` events per input sample instead of one atomic frame containing both axes.

**Resolution:**
- Added `Compositor::pointer_axis_frame` (with `pointer_axis` delegating for single-axis callers) and `Compositor::pointer_axis_stop` in `core/wayland` (`seat.rs`, `compositor.rs`): diagonal scroll frames emit `axis_source` once (v5+, validated), per-axis `axis_value120` (v8+) / `axis_discrete` (v5–7) and `axis` (skipping zero/non-finite axes), and a single `wl_pointer.frame`; `pointer_axis_stop` emits `axis_source` + `axis_stop` + `frame` on v5+ pointers without auto-entering when unfocused.
- Updated `AndroidDisplay::pointer_axis` / `Native.displayPointerAxis` to forward X and Y axes atomically in one JNI call and added `AndroidDisplay::pointer_axis_stop` / `Native.displayPointerAxisStop`.
- Updated `DisplayTouchpad` to track active X/Y scroll axes and emit `Sink.scrollStop` once when leaving 2-finger state (finger lift, 3rd finger down) or on `cancel()`, and updated `DisplayInputView` to forward both touchpad scroll and hardware `ACTION_SCROLL` atomically while allowing `scrollStop` during `resetInput()` even after Privacy lock.
- **Verified**: `appine-wayland` (35 tests + clippy), `appine-android` clippy, `appine-run --test wayland`, `DisplayInputUnitTest` (10 JVM tests), Android `lintDebug`, and `Pixel_4a_API_34` emulator `DisplayTest#alpineFootInputImeExtraKeysAndTouchpad` + `DisplayTest#alpineFirefoxWayland` (0 failures, 0 skipped).

---

### 6. Software WebRender Compute Ceiling (`Renderer` Thread & `Compositor`/`SwComposite` Sync)

**Severity**: Medium (full-viewport animation ceiling)
**Modules**: `engine/dbt`, `engine/dbt-opt`, `kernel/futex`

Per-thread CPU breakdown across the full headless benchmark run (10 ms host ticks, `user / sys`):

| Host Comm | Guest Process & Thread | User Ticks | Sys Ticks | Total | Share of Sys | Role |
|---|---|---:|---:|---:|---:|---|
| `guest-13` | `firefox` (Main Thread) | 719 | 99 | 818 | 12% | UI, GTK3, startup, DOM/IPC |
| `guest-78` | `firefox` (`Renderer`) | 475 | 71 | 546 | 13% | SWGL rasterization (298/8 = 86% of 1 core during `FULL_ANIM`) |
| `guest-27` | `firefox` (`Socket Thread`) | 167 | 43 | 210 | 20% | Busy-looping `ppoll`/`recvfrom`/`getpeername` (#1) |
| `guest-264` | `file:// Content` (Main) | 148 | 10 | 158 | 6% | JS rAF, layout, DOM updates |
| `guest-99` | `firefox` (`Compositor`) | 46 | **102** | 148 | **69%** | Frame sync / futex / Wayland commit |
| `guest-410` | `Privileged Cont` (Main) | 118 | 11 | 129 | 9% | Browser chrome content |
| `guest-280` | `firefox` (`SwComposite`) | 43 | **79** | 122 | **65%** | SWGL tile compositing + futex sync |
| `guest-220` | `firefox` (`DOM Worker`) | 77 | 41 | 118 | 35% | Background workers |

`appine-wayland` consumed less than 18 ticks (< 180 ms) across the entire 25 s run and did not appear in the top 25 threads.

Two follow-up questions remain after items #1-#4 land:
- Why `Compositor` and `SwComposite` spend 65-69% of their CPU in host `sys` time (likely `FUTEX_WAIT`/`FUTEX_WAKE` host `eventfd` + `poll` round-trips, `sched_yield` 16k-24k calls/phase, and BKL shootdown kicks).
- Whether `Renderer`'s SWGL inner pixel loops leave easy DBT wins (NEON/SIMD fast loops or indirect-branch overhead) once BKL noise is removed, using `APPINE_PERF_MAP=1` + `perf` inside `appine-perf`.

---

### Ruled-Out Hypotheses

- **Wayland `wl_shm` zero-copy fallback**: Zero fallback hits occurred on Appine (`zero_copy = 100%`, `fallback = 0` across every phase). `ShmGuard` / `PinnedMemfd` from `5c5ec746` is working as intended.
- **`appine-wayland` compositor CPU cost**: Average `snapshot()` took 4-7 us and `finish_frame_upload()` took 9-14 us; the compositor worker thread is negligible.
- **Large damage area on `SMALL_ANIM`**: Native Firefox also emitted 99.2% dirty pixels on `SMALL_ANIM` and 100.0% on `FULL_ANIM`. This is Firefox's SWGL Wayland backend behavior, not an `appine-wayland` damage bug.

---

## Prioritized Pareto Optimization Roadmap

Every item below targets a measured bottleneck without lowering rendering resolution, degrading visual sharpness, or regressing correctness.

| Wave | Item | Status | Target Modules | Primary Scenarios Improved | Verification Path |
|---|---|---|---|---|---|
| **Wave 1** | **1. Eliminate `Socket Thread` `ppoll`/`recvfrom`/`getpeername` BKL contention** | Done (`a956e6b7`) | `kernel/process`, `kernel/net`, `kernel/pipe`, `kernel/files`, `kernel/poll` | Cold/warm startup, `SMALL_ANIM` FPS & jank, `TYPING` tail latency, battery | Headless Firefox harness (`bkl_wait`, lock rate), `difftest`, `gvisor-inet-*`, `ltp` |
| **Wave 1** | **2. Fix `appine-gles` no-op swaps, 2x opaque overdraw, and post-VSync `glTexSubImage2D` stall** | Done (emulator verified) | `wayland`, `android/native` | All Android GUI apps (frame time, 60 fps pacing, GPU/SF load) | Emulator `appine-gles` stage timings + `DisplayTest` + physical device verification |
| **Wave 2** | **3. Reduce `madvise(MADV_DONTNEED)` / `munmap` BKL shootdowns** | Done | `kernel/store`, `kernel/files`, `kernel/mm`, `kernel/mmu` | `SCROLL`, `SMALL_ANIM`, `FULL_ANIM`, `TYPING`, `WARM_STARTUP` | Headless Firefox harness (`shootdown` 78–342x faster), `cargo test` (1,362 pass), `ltp` (43 pass) |
| **Wave 2** | **4. Prevent single-`.so` overlap from evicting whole processes out of `CodeGroup`** | Done | `kernel/mmu`, `kernel/dbt-cache`, `engine/dbt` | Cold/warm startup (on `/ltp` local ext4), new tab latency, multi-process RSS | Headless Firefox harness (4-tab `VmRSS` -124 to -446 MiB, `RssShmem` -14–43%, 0 late evictions), `cargo test --workspace` |
| **Wave 2** | **5. Add `wl_pointer.axis_stop` and atomic X/Y `wl_pointer.frame`** | Done | `android/display`, `wayland`, `android/native` | Touchpad scrolling smoothness & kinetic fling in Firefox/GTK/Qt | `DisplayInputUnitTest` (10 pass), `appine-wayland` (35 pass), emulator `DisplayTest` (`foot` touchpad + `firefox` pass) |
| **Wave 3** | **6. Profile `Renderer` (SWGL) DBT hot loops and `Compositor`/`SwComposite` futex `sys` overhead** | Open | `engine/dbt`, `engine/dbt-opt`, `kernel/futex` | `FULL_ANIM` FPS ceiling, heavy software-rendered apps | `APPINE_PERF_MAP=1` + `perf` after Waves 1-2 remove BKL noise |
