# Android build and packaging (android/build) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/build"`
>
> Last distilled: 2026-12-02 (HEAD = 44857822)
>
> Decisions on android/build made before it was split from android/native keep their `android/native` tags and live in `.agents/decisions/android/native.md`: D2–D7, D10, D12–D14, D20–D22, D24–D26, D28 and the dependency portion of D32.

## Active

### D1: Android packaging is separate from runtime JNI

- **What**: android/build owns build configuration, dependencies, packaged assets and release sources, while runtime JNI remains in android/native. Distribution signing remains unspecified in the build map.
- **Why**: The extracted subsystem needs a focused architecture reference with explicit integration boundaries.
- **Tradeoffs**: Pre-split decisions remain in the parent snapshot and related changes may require several maps.
- **Watch out**: The split preserves inherited verification and open issues; it is not a fresh full audit.
- **Source**: 60790c14; 39e55b4b, 71790fde

### D2: The manifest explicitly exposes supported app languages

- **What**: The application references locale_config for en, zh-CN, zh-Hant, ko and ja, enabling the Android 13+ picker while Android 11–12 follow the system language.
- **Why**: System language choices must match the translations the app ships.
- **Tradeoffs**: The explicit list and build map require manual synchronization, with UnusedAttribute suppressed for the application declaration.
- **Watch out**: Vendor picker behavior remains unverified and the application-level suppression also covers later unused attributes on that element.
- **Source**: e406fc21, 5bd37526; 39e55b4b

### D3: The exemption request starts with a user tap

- **What**: Declare REQUEST_IGNORE_BATTERY_OPTIMIZATIONS for the package-specific system confirmation opened from the terminal banner.
- **Why**: Android requires the permission declaration for this direct request.
- **Tradeoffs**: The APK carries an additional permission for an optional prompt.
- **Watch out**: The effect on long-running commands still needs physical-device measurement.
- **Source**: 7a931d97

### D4: Both Gradle native build paths resolve the same Zig executable

- **What**: Browser and Cargo tasks use the nonblank local.properties zig.path first, then ZIG, then zig on PATH, through a shared provider.
- **Why**: An IDE Gradle daemon can lack the shell environment that locates Zig.
- **Tradeoffs**: Developers maintain a machine-local override, and direct Cargo invocations still use ZIG or PATH.
- **Watch out**: An invalid nonblank local path must fail without silently selecting a different compiler.
- **Source**: 757b91c8

### D5: Release APKs shrink Java, resources and native code

- **What**: Use R8 and resource shrinking with JNI method and VtSession.on* keep rules, build native release code with full LTO and one codegen unit in android-release, and build debug APKs with release plus test-hooks and borrow-check.
- **Why**: The measured arm64 APK shrank from 27.54 to 16.01 MiB while debug rebuilds kept their faster profile.
- **Tradeoffs**: On the recorded M2 Pro a warm-cache JNI edit took 31.12 s with android-release versus 1.29 s with release.
- **Watch out**: Keep new native callbacks explicitly when they fall outside the pattern, and archive the matching R8 mapping.
- **Source**: 7b3e57c5; f674e98c

### D6: Cargo and Android use the same release version

- **What**: Keep Cargo.toml, Cargo.lock and Gradle aligned at Appine 1.2.0 (`versionCode 4` on Android), and keep local `android/app/release` exports out of Git.
- **Why**: SQLite WAL support on FUSE and nftables monitoring warranted a minor release with the same version in the APK and native packages.
- **Tradeoffs**: Cargo and Gradle still declare versions separately and require manual synchronization.
- **Watch out**: Check both declarations and the lockfile when preparing a release.
- **Source**: 295fbe95, 3a7019eb, 09645b4f, c1ec39df

### D7: The pinned virglrenderer Venus decoder is verified, patched separately and built with CMake

- **What**: `scripts/fetch-virglrenderer` verifies the pinned virglrenderer 1.3.0 archive and re-extracts after clearing stale directories whenever `src/venus/vkr_renderer.c` is missing, CMake applies `android-blob.patch` and `venus-teardown.patch` as separate ordered inputs for debug and release APKs, and static notices and release sources include it.
- **Why**: Debug and release APKs need reproducible Venus builds, independent patch tracking for blob allocation versus teardown, and recovery from partial trees left by `rust-cache` target cleaning.
- **Tradeoffs**: Adds build prerequisites, tracks two separate patches tied to virglrenderer 1.3.0, and relies on `src/venus/vkr_renderer.c` rather than verifying every extracted file.
- **Watch out**: Upgrading virglrenderer requires checking patch compatibility, attribution and the `vkr_renderer.c` layout check, and a partially corrupted tree containing that file will not trigger re-extraction.
- **Source**: 87c7d9db, e94c49df, 87f1094f

### D8: New Alpine installs package pinned offline OpenRC packages

- **What**: Pin four Alpine OpenRC packages, share the staged `libcap2` package with bubblewrap, and include their licenses and source origins in the Alpine notice.
- **Why**: First launch must set up OpenRC offline with verifiable packages and matching distribution attribution.
- **Tradeoffs**: The four package downloads add 460,050 bytes to the bundled assets.
- **Watch out**: Package revisions removed from Alpine mirrors require refreshed pins and updated notices.
- **Source**: d0ff9a31

### D9: The Venus renderer target optimizes independently for size

- **What**: Set `-Oz` and `-flto=full` as private compile options on `appine_venus` in `hosts/android/gpu/CMakeLists.txt`.
- **Why**: The Venus decoder can shrink independently of the CPU engine and kernel without penalizing their build flags.
- **Tradeoffs**: Full LTO shifts GPU code generation into the final link.
- **Watch out**: Device performance with the size-optimized renderer has not been measured.
- **Source**: b37ad74a

### D10: Debug APKs coexist with release via a `.debug` ID and soft yellow icon outline

- **What**: Set `applicationIdSuffix = ".debug"` in `buildTypes.debug` (keeping `namespace` at `io.github.mthli.appine`, provider authorities on `${applicationId}` and the shared `Appine` label) and override `ic_foreground_stroke_color` to `#F5DF4D` in debug resources.
- **Why**: Debug builds need a separate package ID and a harmonious visual cue so they can be installed alongside release builds.
- **Tradeoffs**: The softer yellow has slightly less contrast against the white icon body, and Android themed/monochrome icons render without the colored stroke while sharing the `Appine` label.
- **Watch out**: Side-by-side device installation, instrumentation under `io.github.mthli.appine.debug` and launcher icon rendering remain unverified on device.
- **Source**: 1afcffbc, 8ab3b92b

### D11: `libghostty-vt`'s Zig build is isolated from Appine's Git repository

- **What**: `hosts/android/build.rs` clears `GIT_DIR` and `GIT_WORK_TREE` and sets `GIT_CEILING_DIRECTORIES` to the canonical parent of `libghostty-vt`'s source tree when invoking `zig build`.
- **Why**: `libghostty-vt`'s `Config.zig` invokes `git` even under `-Demit-lib-vt`, walking up from `target/ghostty/` into Appine's `.git` and panicking on Appine release tags like `v1.1.0-3`.
- **Tradeoffs**: Relies on standard Git ceiling-directory handling and `fs::canonicalize` succeeding while still allowing an explicit `APPINE_GHOSTTY_SRC` Git checkout to report its own metadata.
- **Watch out**: Future `libghostty-vt` releases that change how `GitVersion.detect` handles `error.GitNotRepository` or require an explicit version flag will need `build.rs` updated.
- **Source**: 166dd6ee

### D12: Offline Alpine assets come from a verified inventory

- **What**: Gradle derives the branch and task inputs from the pinned inventory and verifies every asset before replacing the generated bundle.
- **Why**: A cache can hold several Alpine versions.
- **Tradeoffs**: Inventory changes invalidate the generation task.
- **Watch out**: Each independent bundle needs all its shared libraries.
- **Source**: d10f2973

### D13: Local Android tests use JUnit 4

- **What**: Gradle provides JUnit 4.13.2 to local unit tests.
- **Why**: Pure Kotlin policy tests can run off-device.
- **Tradeoffs**: The dependency belongs to the test configuration.
- **Watch out**: Adding it to the app configuration would affect packaging and notices.
- **Source**: 19e8be6f

### D14: Release sources resolve Alpine packages in main and community

- **What**: The release script uses the first matching APKBUILD in main or community and vendors the complete locked Cargo workspace.
- **Why**: Some shipped Alpine packages originate in community.
- **Tradeoffs**: Community origins require a second lookup.
- **Watch out**: Archive extraction depends on the upstream directory layout.
- **Source**: 5fed6c24

### D15: Address-copy actions use the existing non-exported components

- **What**: Target ordinary notification address copies at `Notifications.ReportReceiver` and authenticated copies at `NotificationActivity`.
- **Why**: Explicit component targets route each copy action through its intended privacy path.
- **Tradeoffs**: The receiver keeps its report-specific name while handling address copies too.
- **Watch out**: Both components must remain non-exported.
- **Source**: 118e3d96

### D16: The manifest declares local-network access for guest connections

- **What**: Declare `ACCESS_LOCAL_NETWORK` in the app manifest for API 37.
- **Why**: Guest sockets use the app’s permissions, and targeting SDK 37 requires this declaration for LAN access.
- **Tradeoffs**: The permission adds a Nearby devices runtime grant.
- **Watch out**: Denying the grant leaves guest LAN connections blocked until the user grants access.
- **Source**: 43a93c0a

### D17: MainActivity handles night-mode changes under the selected terminal theme

- **What**: Keep `uiMode` in `MainActivity`’s `configChanges` so a system night-mode toggle recreates the activity only when the terminal follows the system.
- **Why**: A user who selected a fixed light or dark theme should keep the current activity across system night-mode changes.
- **Tradeoffs**: The activity owns the recreation check.
- **Watch out**: Other `uiMode` changes need their own handling if they should affect the terminal.
- **Source**: 3ddcc3bb

## Superseded

- ~~One --release Cargo profile for every APK in android/native D2~~ → replaced by **D5** in 7b3e57c5 (2026-11-17).
- ~~Material Yellow A700 (`#FFD600`) debug icon stroke in 1afcffbc~~ → replaced by **D10** in 8ab3b92b (2026-11-21).
- ~~Choosing APK inputs by the newest version in the cache (android/native D12)~~ → replaced by **D12** in d10f2973 (2026-11-24)
