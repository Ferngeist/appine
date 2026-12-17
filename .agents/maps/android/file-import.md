# android/file-import Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/file-import.md` for the paired decision history (pre-split decisions D4 and D62 stay in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-17 (full refresh: 9 claims independently verified — 9 confirmed, 0 partial, 0 refuted)

## Responsibilities

`android/file-import` owns `TerminalFiles.kt` in `android/app/src/main/java/io/github/mthli/appine/`: process-local picker request state, retained copy worker/results, sanitized collision-safe home-file creation, and shell path escaping. Picker launching, privacy checks, result dialogs, and clipboard writes in `MainActivity` remain `android/terminal`; the import button belongs to `android/tabbar`; store/account resolution belongs to `android/setup`.

## Key types

- `TerminalFiles : AndroidViewModel` — holds one process-local picker request (`selecting`, `login`, `selectedUris`), active `ImportBatch` (`copying`), and retained `Result(paths, failures)`. Exposes read-only `changes: LiveData<Unit>` so `MainActivity` updates the import button and presents results, and `occupied` (true while selecting, holding picked URIs, copying, or retaining an undismissed `result`). Retains the `Application`, never an activity.
- `ImportBatch` — per-batch cancellation and staging helper holding a `CancellationSignal`, `@Volatile cancelled`, and the active provider `FutureTask<Unit>`. Unlinks each temporary cache file immediately after opening both streams and runs provider queries/reads on `terminal-import-provider` outside the store lock.

## Public entry points

- `TerminalFiles.begin(login)`, `selected(uris)`, `importSelected()`, `cancelImport()`, `dismissResult()`, and `onCleared()`.
- Read-only state: `occupied`, `copying`, `result`, `changes`.
- Companion helpers: `copyIntoHome` and `clipboardPaths`.

## Data flow / lifecycle

### Importing files

- `MainActivity` starts a picker flow only while unlocked and with a running kernel (`machine != 0`), using `ActivityResultContracts.OpenMultipleDocuments` for `*/*` without requiring storage permissions or the DocumentsProvider file-access setting.
- `TerminalFiles.begin(login)` records the `Settings.login` preference and sets `selecting = true` if `!occupied`; `selected(uris)` clears `selecting` and deduplicates URIs (`distinct()`). Both emit `changes`.
- When `MainActivity` is resumed and unlocked, `importSelected()` clears `selectedUris`, creates an `ImportBatch`, emits `changes`, and runs `copySelected` on the `terminal-import` thread, posting `batch = null` and `result` back to the main looper.
- `copySelected` captures `Rootfs.isReady`, `Rootfs.generation`, and `Rootfs.loginAccount(context, login)` under a short `Rootfs.access.read` lock. Home resolution depends only on that captured login account, never on tab cwd, effective user, or guest mounts.
- For each URI, `ImportBatch.stage` creates a `terminal-import-*` temp file in `context.cacheDir`, opens both `FileInputStream` and `FileOutputStream`, and immediately unlinks the file (`delete()`, failing if unlinking fails or cleaning up in `finally` if still linked).
- Inside `runProvider` (on `terminal-import-provider`, outside `Rootfs.access`), `ContentResolver` queries `OpenableColumns.DISPLAY_NAME` (falling back to `R.string.import_file_name`) and streams `openAssetFileDescriptor(uri, "r", signal)` into the temp file with `signal.setOnCancelListener` closing the input stream.
- After provider close, `copySelected` re-acquires `Rootfs.access.read`, checks cancellation and `Rootfs.generation == generation` (throwing `CancellationException` on rootfs reset/switch), and calls `copyIntoHome`.
- `copyIntoHome` validates `Documents.documentId(account.home)` is non-null and not `"/"`, replaces ISO control characters with `'_'`, normalizes via `Documents.fileName`, and invokes `Native.browseImport(store, top, name, account.uid, account.gid)` streaming 8 KiB chunks while checking cancellation before each read and after output close. On success it calls `Documents.dirsChanged` and returns the resolved guest path.
- Per-file non-cancellation failures record `R.string.import_file_failed` and continue the batch; `CancellationException` records `R.string.import_files_cancelled` and stops the batch.
- `clipboardPaths(paths)` joins paths with single spaces, escaping whitespace and shell metacharacters (`\'\"`$&|;<>*?()[]{}!#~^`) with backslashes, leaving ordinary paths unquoted and appending no newline.
- `dismissResult()` clears `result` and emits `changes`. `cancelImport()` / `onCleared()` sets `cancelled`, interrupts the provider `FutureTask`, and cancels `CancellationSignal` on `terminal-import-cancel` so a slow binder call does not block the main thread.

## Dependencies (inbound / outbound)

### Inbound

- `android/terminal`: `MainActivity` observes `changes`, launches the picker, calls `begin`/`selected`/`importSelected`/`cancelImport`/`dismissResult`, renders protected result dialogs, and writes `clipboardPaths` to the clipboard.
- `android/tests`: `TerminalFilesTest` tests `copyIntoHome`, collision numbering, error cleanup, `Documents` notifications, `clipboardPaths`, `ImportBatch` cancellation, and locked-picker ViewModel retention.

### Outbound

- Android `ContentResolver`: document display-name queries and `AssetFileDescriptor` reads.
- `android/setup`: `Rootfs.access`, `isReady`, `generation`, `loginAccount`, and `store`.
- `android/documents`: `documentId`, `fileName`, `dirsChanged`, `child`, and `displayName`.
- `android/native`: `Native.browseImport` (publishing through `kernel/store-host` and `kernel/store`).
- `android/terminal`: `R.string.import_*` localized strings.

## Invariants and gotchas

- `TerminalFiles` keeps `Application`, never an `Activity`; configuration recreation retains selection, active copy, and result, whereas process death drops pending state (already-published files survive in the store, and unlinked temp files vanish on death).
- `MainActivity` must be resumed and unlocked before starting `importSelected()` or displaying `result`, and must recheck privacy before writing `clipboardPaths` to the clipboard.
- Staging temporarily requires app-cache space for the current file alongside the published store copy.
- A provider that ignores `Future.cancel(true)` and `CancellationSignal.cancel()` can keep `terminal-import-provider` alive until its read returns, without holding `Rootfs.access` or blocking UI cancellation.

## Open questions

None.

## To verify

- Cloud document providers (slow/offline reads and `CancellationSignal` responsiveness) and OEM/vendor file pickers on physical devices.
