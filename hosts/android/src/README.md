# appine-android JNI surface (`lib.rs`)

## Overview
`lib.rs` exports `extern "system"` functions named `Java_io_github_mthli_appine_<object>_<method>`. Each one matches an `external fun` on one of the Kotlin `internal object`s `NativeLibrary`, `NativeStore`, `NativeBrowse`, `NativeConsole` and `NativeMachine` (`app/src/main/java/io/github/mthli/appine/Native*.kt` at the GuestPort repo root). The functions delegate to `appine_kernel`: the store helpers, `browse` / `browse_changing`, and `Machine`. Kernel results are converted to JNI strings, arrays and ints. The whole file is compiled only for `target_os = "android"` [lib.rs:crate attribute].

## Interface
Grouped by role. Each item is the Kotlin method name. The Kotlin object is named on each group; the Rust symbol is `Java_io_github_mthli_appine_<object>_<name>`.
- `NativeLibrary` process setup: `init(verbose)` sends stderr to logcat with tag `appine`, once per process. When `verbose` is set, it also sets `APPINE_LOG=1` [lib.rs:Java_io_github_mthli_appine_NativeLibrary_init] [lib.rs:redirect_stderr].
- `NativeStore`, no machine needed:
  - `importRootfs` [lib.rs:Java_io_github_mthli_appine_NativeStore_importRootfs]
  - `syncRootfs` [lib.rs:Java_io_github_mthli_appine_NativeStore_syncRootfs]
  - `writeFile(store, path, data, mode, overwrite)`; new files belong to root (Appine 1.3's owner arguments are not part of the Kotlin declaration) [lib.rs:Java_io_github_mthli_appine_NativeStore_writeFile]
  - `readFile` returns null when the file is missing (`ENOENT`) [lib.rs:Java_io_github_mthli_appine_NativeStore_readFile]
- `NativeBrowse` browsing helpers used by upstream Appine's DocumentsProvider; GuestPort does not expose a provider:
  - `browseStat` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseStat]
  - `browseList` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseList]
  - `browseOpen` returns a read-only host fd [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseOpen]
  - `browseSniff` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseSniff]
  - `browseSearch` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseSearch]
- `NativeBrowse` DocumentsProvider browsing, change side. Every call is confined to `top` [lib.rs:browse changes comment]:
  - `browseCreate` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseCreate]
  - `browseRemove` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseRemove]
  - `browseRename` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseRename]
  - `browseMove` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseMove]
  - `browseOpenWrite` returns a read-write host fd [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseOpenWrite]
  - `browseWritten` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseWritten]
- `NativeMachine` lifecycle:
  - `start(store, tier)` returns a `long` handle, where `tier == 1` selects the Dbt tier and anything else the interpreter [lib.rs:Java_io_github_mthli_appine_NativeMachine_start]
  - `boot` [lib.rs:Java_io_github_mthli_appine_NativeMachine_boot]
  - `shutdown` [lib.rs:Java_io_github_mthli_appine_NativeMachine_shutdown]
  - `stop` [lib.rs:Java_io_github_mthli_appine_NativeMachine_stop]
  - `trimMemory` [lib.rs:Java_io_github_mthli_appine_NativeMachine_trimMemory]
- `NativeConsole` consoles and processes:
  - `openConsole` [lib.rs:Java_io_github_mthli_appine_NativeConsole_openConsole]
  - `spawn`, where a negative console means host stdio [lib.rs:Java_io_github_mthli_appine_NativeConsole_spawn]
  - `read` [lib.rs:Java_io_github_mthli_appine_NativeConsole_read]
  - `write` [lib.rs:Java_io_github_mthli_appine_NativeConsole_write]
  - `resize` [lib.rs:Java_io_github_mthli_appine_NativeConsole_resize]
  - `closeConsole` [lib.rs:Java_io_github_mthli_appine_NativeConsole_closeConsole]
  - `waitFor` [lib.rs:Java_io_github_mthli_appine_NativeConsole_waitFor]
  - `consoleCwd` [lib.rs:Java_io_github_mthli_appine_NativeConsole_consoleCwd]
- `NativeMachine` host events and polling:
  - `setRoutes` [lib.rs:Java_io_github_mthli_appine_NativeMachine_setRoutes]
  - `takeListens` [lib.rs:Java_io_github_mthli_appine_NativeMachine_takeListens]
  - `takeKills` [lib.rs:Java_io_github_mthli_appine_NativeMachine_takeKills]
  - `bklStall` [lib.rs:Java_io_github_mthli_appine_NativeMachine_bklStall]
  - `takePower` [lib.rs:Java_io_github_mthli_appine_NativeMachine_takePower]
  - `processes` [lib.rs:Java_io_github_mthli_appine_NativeMachine_processes]
  - `guestCpuTime` [lib.rs:Java_io_github_mthli_appine_NativeMachine_guestCpuTime]
  - `takeChangedDirs` [lib.rs:Java_io_github_mthli_appine_NativeMachine_takeChangedDirs]
- Upstream Appine 1.3's own `Java_io_github_mthli_appine_Native_*` exports (rootfs export and import with cancel flags, store sessions, backups, port mappings, login rules, document generations) are still compiled in, but no GuestPort Kotlin object is named `Native`, so nothing calls them.
- Wire formats Kotlin parses:
  - Stat fields are `<d|f>\t<size>\t<mtime ms>\t<perm bits>`. `browseList` and `browseSearch` prefix each entry with the encoded name or path and a tab [lib.rs:stat_fields].
  - Document IDs and names come from `browse::encode_path` / `decode_path`, which store `%`, control bytes and non-UTF-8 bytes as `%XX`. New names passed to create or rename are used as raw UTF-8 and are not decoded [lib.rs:browse section comment].
  - `setRoutes` takes routes in the form `<dst hex>/<prefix> <gateway hex|-> <iface>`. Null restores the synthesised routing table. A line that fails to parse is dropped [lib.rs:parse_route].
  - `takeListens` returns `<comm>\t<port>\t<host port>` [lib.rs:Java_io_github_mthli_appine_NativeMachine_takeListens].
  - `takeKills` returns `<console|-1>\t<pid>\t<comm>\t<bug|oom>\t<a>\t<b>\t<c>`, with U+001E separating lines within a field [lib.rs:Java_io_github_mthli_appine_NativeMachine_takeKills].
  - `bklStall` returns `<id>\t<secs>\t<report>\t<ended log|empty>` [lib.rs:Java_io_github_mthli_appine_NativeMachine_bklStall].
  - `takePower` returns 0 for none, 1 for reboot, 2 for halt and 3 for power off [lib.rs:Java_io_github_mthli_appine_NativeMachine_takePower].

## Invariants
- Handles:
  - Handles map to `Arc<Machine>` in the `MACHINES` table and are allocated from 1 upward by `NEXT_HANDLE`. Each call clones its own `Arc`, so `stop` is safe while another thread is blocked in a call [lib.rs:machine].
  - After `stop` or `shutdown`, a handle reads as absent. Reads and writes then return -1, `waitFor` returns -9, `openConsole` throws, and getters return null, 0 or -1 [lib.rs:Java_io_github_mthli_appine_NativeConsole_waitFor] [lib.rs:Java_io_github_mthli_appine_NativeConsole_openConsole].
  - Table lock poisoning is ignored (`PoisonError::into_inner`) [lib.rs:machines].
- Locking: `stop` and `shutdown` remove the handle first and drop or kill the `Machine` only after the table lock is released. Never hold the `MACHINES` lock across a blocking `Machine` call [lib.rs:Java_io_github_mthli_appine_NativeMachine_stop] [lib.rs:Java_io_github_mthli_appine_NativeMachine_shutdown].
- Panics: every JNI body runs inside `guarded!`, which uses `catch_unwind`, so a panic never unwinds across the JNI boundary. A function Kotlin declares `@Throws` throws `IOException("internal error in …")` unless an exception is already pending. Any other function returns its fallback value [lib.rs:guarded] [lib.rs:panicked].
- Errors:
  - Store and machine errors throw `java.io.IOException` [lib.rs:throw].
  - Browse errors throw `java.io.FileNotFoundException` (`ENOENT`, `ENOTDIR`), `java.nio.file.FileAlreadyExistsException` (`EEXIST`), `java.nio.file.AccessDeniedException` (`EACCES`), or `java.io.IOException`; all are `IOException`s [lib.rs:browse_error].
  - A JNI string or array conversion failure returns early with the fallback value, leaving any pending JVM exception in place [lib.rs:string] [lib.rs:strings].
- Bounds:
  - Console sizes are clamped to 1..=0xffff [lib.rs:Java_io_github_mthli_appine_NativeConsole_openConsole].
  - `browseSniff` checks at most 1000 paths [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseSniff].
  - `browseSearch` visits at most `SEARCH_BUDGET` = 50,000 entries [lib.rs:SEARCH_BUDGET].
  - `guestCpuTime` saturates at `jlong::MAX` and returns -1 when unavailable [lib.rs:Java_io_github_mthli_appine_NativeMachine_guestCpuTime].
- `waitFor` returns the exit code for a normal exit, or `-signal` when a signal killed the process [lib.rs:Java_io_github_mthli_appine_NativeConsole_waitFor].
- Machines are started with `exception_trace: true`, with `memory_limit` and `low_port_offset` set to `None` and `always_map_low_ports: false` [lib.rs:Java_io_github_mthli_appine_NativeMachine_start].
- Blocking calls (`boot`, `read`, `write`, `waitFor`, `shutdown`) must run on background threads. This is a caller contract declared in the `Native*` Kotlin files and is not enforced here [lib.rs:module docs].

## Side Effects
- `init`:
  - Calls `dup2` to point fd 2 at a pipe and starts the `stderr-log` thread, which writes each line to `__android_log_write` [lib.rs:redirect_stderr].
  - May set `APPINE_LOG` in the process environment [lib.rs:Java_io_github_mthli_appine_NativeLibrary_init].
- Store functions write to the on-disk inode store [lib.rs:Java_io_github_mthli_appine_NativeStore_writeFile] [lib.rs:Java_io_github_mthli_appine_NativeStore_syncRootfs].
- `browseOpen` and `browseOpenWrite` hand host fd ownership to the caller (`ParcelFileDescriptor.adoptFd`) [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseOpen].
- `browseWritten` tells the running kernel that a file changed, which raises guest `IN_MODIFY` / `IN_CLOSE_WRITE` [lib.rs:Java_io_github_mthli_appine_NativeBrowse_browseWritten].
- Shutting down a machine:
  - `shutdown` runs the inittab shutdown commands and uses `Power::PowerOff` with `SHUTDOWN_TIMEOUT` [lib.rs:Java_io_github_mthli_appine_NativeMachine_shutdown].
  - `stop` kills every guest process [lib.rs:Java_io_github_mthli_appine_NativeMachine_stop].
  - Dropping the last `Arc<Machine>` syncs the store and joins threads [lib.rs:Java_io_github_mthli_appine_NativeMachine_shutdown].
- The `take*` functions drain kernel queues, so each event is returned once [lib.rs:Java_io_github_mthli_appine_NativeMachine_takeKills].

## Verification
- Run from `vendor/appine` (needs `cargo-ndk` and an NDK): `cargo +1.90.0 ndk -t arm64-v8a --platform 30 check --locked -p appine-android --features test-hooks,borrow-check`.
- Check JNI library packaging and absence of the terminal JNI exports in a built APK (from the repo root): `scripts/verify-spike-apk [apk]`.
- This crate has no Rust unit tests.
