# android/setup Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/setup.md` for the paired decision history (it still holds the decisions on the Settings screen made before it was split out into `android/settings`).
>
> Verified: 2026-12-12 (full mapping, 16 claims independently verified across package fetching, verified downloads, store import/backup/swap, per-start setup, OpenRC, mirrors, login rules and shell integration)
>
> Maintained: 2026-12-21 (targeted verification only since the full mapping; latest change: export Alpine-only `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` when unset in `profile.sh` and record replaced `profile.sh` SHA-256 in `Rootfs.REPLACED_PROFILES`)

## Responsibilities

`android/setup` owns guest rootfs provisioning, backups, per-start setup, package mirrors, logins and shell integration:

- distributions (bundled Alpine, on-demand Debian 13), verified downloads, staged store imports and first-boot configuration (including bash as Alpine's login shell);
- backup export, streaming import, atomic store swap, crash recovery and async cleanup of retired trees;
- single-session per-start guest configuration, one-time offline Alpine OpenRC setup, pre-boot `osclock` preference and boot-log failure parsing;
- built-in mirror presets, import-time throughput probing and live preset inspection/switching;
- login account resolution, `login.sh` (bundled offline packages, first-login admin setup, NOPASSWD rules, session launch) and `LoginRules` polling;
- the `Rootfs.access` lock and `generation` counter shared with kernel startup, store replacement, terminal file imports and `Documents`.

Root: `android/app/src/main/java/io/github/mthli/appine/Rootfs.kt`, `android/app/src/main/assets/{login,install-openrc,profile,ashrc,bashrc,zshrc,xdg-open,appine-gpu,appine-x11}.sh`, `scripts/fetch-rootfs`.

Outside the module: settings UI (`android/settings`); service lifecycle, switches, backup orchestration and `settings` prefs (`android/service`); native store operations (`kernel/store-host`, `kernel/store`, `kernel/vfs`, `android/native`); APK packaging (`android/build`); terminal shell-mark handling (`android/vtcore`, `android/vtview`, `android/vtgestures`, `android/vt`).

## Key types

- `Rootfs` (`internal object`):
  - `Download(urls, sha256, size)` — pinned tarball sources and digest.
  - `Mirror(label, alpineHost, debianHost)` — `OFFICIAL` (`dl-cdn.alpinelinux.org` / `deb.debian.org`), `TUNA` (`mirrors.tuna.tsinghua.edu.cn`), `USTC` (`mirrors.ustc.edu.cn`), `ALIYUN` (`mirrors.aliyun.com`); `OFFICIAL` is first and the fallback.
  - `Distro(label, download, sourcesPath, probe)` with `address(mirror)` and `mirrors`:
    - `ALPINE`: `"Alpine Linux <branch>"` (`BuildConfig.ALPINE_BRANCH` without `v`), `download = null`, `sourcesPath = "/etc/apk/repositories"`, `probe = "<branch>/main/aarch64/APKINDEX.tar.gz"`, `address = "https://<alpineHost>/alpine"`.
    - `DEBIAN`: `"Debian 13"`, one pinned GitHub debuerreotype `debian:trixie` URL (49,776,179 B + SHA-256), `sourcesPath = "/etc/apt/sources.list.d/debian.sources"`, `probe = "debian/dists/trixie/InRelease"`, `address = <debianHost>` (probed over HTTPS; written as HTTP because rootfs lacks `ca-certificates`).
  - `PackageSources(mirror: Mirror?, fingerprint: String)`, `Account(name, uid, gid, home)`, `StartPreparation(browserReady, openRcDone)`, `LoginRules(machine)`.
  - Exceptions (all `IOException`): `Cancelled`, `BackupError(failure: BackupFailure, message, cause)` with `BackupFailure` (`NO_SPACE`, `UNSUPPORTED_DISTRO`, `WRONG_ARCHITECTURE`, `INVALID_ARCHIVE`), private `Oversize`.
  - `StoreAccess` (`internal interface`: `readFile`, `writeFile`) — single-session store abstraction backed by `Native.withStore` (mocked in JVM tests).
  - `access: ReentrantReadWriteLock`, `generation: Long` (`private set`, advanced under `access.write`), and serial daemon executor `cleanup` (`appine-rootfs-cleanup`) + `trashSeq: AtomicLong` for async `storeName.trash-<nanoTime>-<seq>` deletion.
- SharedPreferences file `rootfs` (`MODE_PRIVATE`), key `distro` — committed synchronously (`commit = true`); records the installed distro or, while no store is ready, the distro an import last started for.
- Assets and inline templates:
  - `login.sh` — `sh -c <script> appine-login <login> [<cwd>]` or `--refresh-rules`, run as root.
  - `install-openrc.sh` — staged to `/var/cache/appine/install-openrc.sh` for one-time Alpine OpenRC setup.
  - `profile.sh` -> `/etc/profile.d/appine.sh` (stock detection via `OLD_PROFILE`, `UNMARKED_PROFILE`, and 14 SHA-256s in `REPLACED_PROFILES`).
  - `ashrc.sh`, `bashrc.sh`, `zshrc.sh` -> `/etc/profile.d/appine.{ashrc,bashrc,zshrc}` (non-`.sh` so `/etc/profile` skips them); inline `BASH_HOOK` (`/etc/bash/appine.sh`), `DEBIAN_BASH_HOOK` (`/etc/bash.bashrc`), `ZSH_RC_HOOK` (`/etc/zsh/zshrc`), `ZSHENV` (`/etc/appine/zsh/.zshenv`), `BASH_PROFILE`/`BASHRC` (Alpine `/etc/skel` and bash homes), `ROOTLESS_CONTAINERS`, `DOAS_WHEEL_RULE`/`OLD_DOAS_WHEEL_RULE`.
  - `xdg-open.sh` -> `/usr/local/bin/xdg-open` (0755; execs `/usr/local/libexec/appine-open-url "$@"`).
  - `appine-gpu.sh` -> `/usr/local/bin/appine-gpu` (0755; selects first readable `/usr/share/vulkan/icd.d/{virtio_icd.aarch64.json,virtio_icd.json}`, sets `VK_DRIVER_FILES`, execs `"$@"`; exits 2 on missing command, 1 if neither manifest exists).
  - `appine-x11.sh` -> `/usr/local/bin/appine-x11` (0755; requires `/run/appine/wayland-0` and `Xwayland`, ensures `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` symlink, launches rootful `Xwayland -noreset -displayfd 3` over a temp FIFO, runs `"$@"` with `DISPLAY=:<N>` and X11 toolkit env while unsetting `WAYLAND_DISPLAY`, and terminates `Xwayland` on exit; exits 2 on missing command, 1 on missing Wayland/Xwayland).
- Guest state: `/var/lib/appine/{admins,doas-installed,sudo-installed,bash-startup-done,debian-bashrc-hook-done,zsh-rc-hook-done,openrc-setup-done}`, `/etc/doas.d/{20-wheel,30-appine}.conf`, `/etc/sudoers.d/appine`, `/etc/appine/{browser,zsh/.zshenv}`, `/var/cache/appine/{doas.apk,install-openrc.sh,{bash,procps,bubblewrap,openrc}/}`, `/var/log/{appine-openrc,boot}.log`, `/run/appine-{install,rules}.lock`.

## Public entry points

- Store & downloads: `Rootfs.store`, `isReady`, `installed`, `importing`, `prepare`, `download`, `fetch`, `tarball`, `deleteTarball`, `reset`, `access`, `generation`.
- Backups & recovery: `exportBackup`, `importBackup`, `recoverSwap`; internal `swapStore`, `mapBackupError`, `runSetupStep`.
- Per-start & boot: `prepareStart`, `ensureNetworkConfig`, `ensureContainersConfig`, `ensureLoginTools`, `ensureBashStartup`, `ensureGpuCommand`, `ensureX11Command`, `ensureBrowser`, `updateProfile`, `ensureOpenRc`, `boot`, `PREFER_OSCLOCK`, `failedServices`.
- Mirrors & accounts: `probeMirrors`, `packageSources`, `applyMirror`, `loginAccount`, `regularAccounts`, `LoginRules.poll`.
- Scripts: `scripts/fetch-rootfs [outdir|--assets]`, `login.sh`, `install-openrc.sh`, `xdg-open.sh`, `appine-gpu.sh`, `appine-x11.sh`.

## Data flow / lifecycle

### Tarballs and downloads

- Build-time Alpine (`scripts/fetch-rootfs`): fetches 16 pinned packages from `main/aarch64` (Alpine 3.24.3 / `v3.24`: `doas` -> `doas.apk`; `bash`, `readline`, `libncursesw`, `ncurses-terminfo-base` -> `bash/`; `procps-ng`, `libproc2`, `libintl`, `utmps-libs`, `skalibs-libs` + shared `libncursesw`/`ncurses-terminfo-base` -> `procps/`; `bubblewrap`, `libcap2` -> `bubblewrap/`; `bridge`, `ifupdown-ng`, `openrc`, `openrc-user` -> `openrc/`), verifying each by pinned SHA-256 (apk checks Alpine signatures at install), then fetches the minirootfs unless cached with matching SHA-256. If both `gpg` and `gpgv` exist, verifies `.asc` in a temp keyring built from `scripts/alpine-ncopa.asc` (failed signature download aborts; missing gpg warns and continues) before checking SHA-256. Outputs package paths then tarball last; `--assets` prints `filename sha256 destinations...` offline for Gradle. `BuildConfig.ALPINE_BRANCH` derives from the tarball name.
- Runtime (`download` / `fetch`): reuses `cacheDir/<distro>.tar.gz` when size and SHA-256 match. Else `fastest` probes URLs in parallel when `size >= 2` (Debian has one), and `fetch` tries sources in speed order, checking `cancelled()` before each, continuing on `IOException` except `Cancelled`, and throwing the last error.
- Single source: 30 s connect/read timeouts; streams 64 KiB chunks into `<dest>.part` while hashing, checking `cancelled()` per read and reporting progress every ~0.5% and at completion. An error after receiving bytes resumes with `Range: bytes=<done>-` up to 5 times; zero new bytes, non-HTTP URL, `Cancelled`, or `Oversize` (`done + n > size`) ends the source immediately. On resume, HTTP 206 appends (range header unchecked; final SHA-256 validates), HTTP 200 restarts from byte 0 (truncating `.part` and resetting digest/progress), and any other status throws. Breaking off at `done == download.size` skips resume (avoiding 416) and verifies directly. On exact size and SHA-256 match, `.part` renames to `dest`; `finally` always deletes `.part` (no cross-call/kill resume). `TerminalService` switches pass a cancel check to `download`; `prepare` does not.

### Store import

- `prepare` runs `recoverSwap(store)` (which acquires `access.write` briefly and uses synchronous default `retire`), returning immediately if `isReady(store)` (`meta.db` exists); `prepare` does not hold `access.write` across import/rename or increment `generation`. Otherwise it calls `awaitCleanup()` and deletes any stale `trashDirs(parent, store.name)`, then:
  1. if `store == store(context)`, commits `KEY_DISTRO` (`commit = true`) so a kill mid-import resumes the same distro via `importing(context)`;
  2. deletes `<store>.tmp`;
  3. populates `cacheDir/<distro>.tar.gz` (copies APK `rootfs.tgz` unchecked for Alpine; calls `download` for Debian);
  4. starts `startMirrorProbes(distro)` (default empty; `TerminalService` passes `Rootfs::probeMirrors`), calls `Native.importRootfs(tmp, tarball)`, opens one `withStore(tmp)` session to run `configure` and write `distro.sources(selectMirror(distro, probes))`, and cancels probes in `finally`;
  5. calls `Native.syncRootfs(tmp)`, renames `tmp` -> `store`, `fsync`s `store.parentFile` (`syncDir`, logging `ErrnoException` only), and only then deletes `tarball`.
- `installed(context)` returns `importing(context)` if `isReady(context)` else `null`; `importing(context)` returns the stored `Distro` or `ALPINE`.
- `configure` writes new files as 0644 (existing regular files keep mode; non-regular entries fail import):
  - both distros: `/etc/hostname` (`localhost`), `/etc/motd` (distro label, `apk`/`apt` commands, Codex example, issues URL), and `writeProfile`;
  - Alpine: `/etc/hosts` only if missing (`overwrite = false`; minirootfs ships one); no `/etc/resolv.conf` (kernel writes DNS stub if missing); `useBash` stages `bash/` packages to `/var/cache/appine/bash/` and, if non-empty, updates root's `/etc/passwd` shell from `/bin/sh` to `/bin/bash` (preserving other shells) and runs `ensureBashStartup`; `cachePackages` stages `procps/` and `bubblewrap/` into `/var/cache/appine/{procps,bubblewrap}/`;
  - Debian: writes `/etc/hosts` and `/etc/resolv.conf` (`nameserver 127.0.0.53`) unconditionally.

### Backups, atomic swap and recovery

- `exportBackup`: under `access.write`, streams `Native.exportRootfs(store, pfd.fd, cancelFlag, onProgress)` via `mapBackupError`, calls `onFinalizing()`, and calls `pfd.fileDescriptor.sync()` (ignoring `SyncFailedException`).
- `importBackup`: calls `awaitCleanup()`, removes stale `rootfs.tmp` and `rootfs.trash-*`, streams `Native.importRootfsFd` into `rootfs.tmp`, checks `isCancelled()`, calls `onFinalizing()`, validates via `Native.validateBackupStore` (`"alpine"` -> `ALPINE`, `"debian"` -> `DEBIAN`, else `BackupError(INVALID_ARCHIVE)`), rechecks cancellation, calls `Native.syncRootfs(tmp)`, rechecks cancellation, and runs `swapStore` (committing `distro` for default store and queuing `deleteInBackground`). Any error/cancel before swap stages `rootfs.tmp` to `rootfs.trash-*` for async deletion, leaving `rootfs` untouched.
- `mapBackupError` maps native messages `"backup:canceled"` -> `Cancelled`, `"backup:nospace"` -> `NO_SPACE`, `"backup:unsupported_distro"` -> `UNSUPPORTED_DISTRO`, `"backup:wrong_architecture"` -> `WRONG_ARCHITECTURE`, `"backup:invalid_archive"` -> `INVALID_ARCHIVE`; others pass through.
- `swapStore`: under `access.write`, deletes stale `old`, moves `store` -> `old`, moves `tmp` -> `store` (restoring `old` -> `store` on failure), calls `syncParent`, `onSwapped`, `generation++`, and stages `old` to `storeName.trash-<nanoTime>-<seq>` via `stageForCleanup` (inline delete fallback if rename fails); outside `access.write`, invokes `retireOld`.
- `recoverSwap`: run before `isReady` in `TerminalService.startOrImport` (`recoverSwap(context)`, async `cleanup`) and `prepare` (`recoverSwap(store)`, sync). Under `access.write`, restores `old` -> `store` (deleting partial `store`, syncing parent) if `!isReady(store) && isReady(old)`; once ready, stages leftover `tmp`/`old` and collects `trashDirs` to retire outside the lock.
- `reset`: under `access.write`, increments `generation++`, stages `rootfs.tmp`, `rootfs.old` and `rootfs` aside via `stageForCleanup` (falling back to inline delete if rename fails), throws `IOException` if `dir.exists()`, calls `syncDir(parent)`, collects staged and leftover `trashDirs`, and outside `access.write` queues `deleteInBackground` for each (keeping prefs and cache tarballs).

### Per-start preparation and boot

- Before `Native.start`, `TerminalService` calls `prepareStart` in one `Native.withStore` session (wrapped in `runSetupStep(store, handleFailure)`). On fresh imports (`importing = true`), `handleFailure` is `FAIL_FAST` (aborts on first `IOException`); on existing stores (`importing = false`), each helper and independent sub-step catches `IOException`, reports `(path, e)` to `onFailure`, and continues so obstructed paths or full disk never block a repair shell. Order:
  1. `ensureNetworkConfig`: loopback-only `/etc/network/interfaces` (`overwrite = false`) so OpenRC networking works without `rc_provide` cycles.
  2. `ensureContainersConfig`: `/etc/containers/containers.rootless.conf.d/appine.conf` (`netns = "host"`, `overwrite = false`, since Appine lacks TUN for pasta/slirp4netns); container storage stays package defaults (overlay/overlayfs; legacy `storage.conf`/`daemon.json` stay until removed).
  3. `ensureLoginTools` (Alpine): refreshes `/var/cache/appine/doas.apk` (`writeIfChanged`) and upgrades unmodified `/etc/doas.d/20-wheel.conf` (`permit persist :wheel` -> `permit persist setenv { ENV=/etc/profile.d/appine.ashrc } :wheel`).
  4. `ensureBashStartup` (Alpine): gated by `/var/lib/appine/bash-startup-done` via `readMarker` (unreadable marker reports to `onFailure` and skips migration). Seeds `/etc/skel/.{bash_profile,bashrc}` (`overwrite = false`) and, for `root` and UID 1000–65533 `/bin/bash` accounts (non-negative GID) whose absolute home exists as a non-regular entry (`hasNonRegularEntry`), seeds missing `.bash_profile` (skipped if `.bash_profile`, `.bash_login` or `.profile` exists or throws) and `.bashrc` (`overwrite = false`, owned by `uid:gid`). Writes `bash-startup-done` only if all seed writes succeeded.
  5. `ensureGpuCommand` (when `gpu = true`): writes `appine-gpu.sh` (0755, `overwrite = false`) if `/usr/local/bin/appine-gpu` is unreadable/missing, skipping asset reads/writes when a regular file exists.
  6. `ensureX11Command` (when `gui = true`): writes `appine-x11.sh` (0755, `overwrite = false`) if `/usr/local/bin/appine-x11` is unreadable/missing, skipping asset reads/writes when a regular file exists.
  7. `ensureBrowser` (when `browserConfiguration != null`): refreshes `/usr/local/libexec/appine-open-url` (0755, `writeIfChanged`), writes `BrowserBridge.CONFIG_PATH` (`/etc/appine/browser`, 0644; determines `StartPreparation.browserReady`), and writes `xdg-open.sh` to `/usr/local/bin/xdg-open` (0755) only if absent/unreadable (`overwrite = false`) or matching the legacy OSC helper SHA-256 (`abaf8d81...`, `overwrite = true`), preserving custom launchers/symlinks.
  8. `updateProfile(..., upgradeDoas = false)`: reads `/etc/profile.d/appine.sh` (returns quietly without rc hooks if missing/unreadable). If matching `OLD_PROFILE`, `UNMARKED_PROFILE`, or `REPLACED_PROFILES`, calls `writeProfile` (companions, `.zshenv`, Alpine `/etc/bash/appine.sh`, `appine.sh`, `ensureShellRcHooks`); else preserves edited profile and still runs `ensureShellRcHooks`. Direct callers pass `upgradeDoas = true`. `ensureShellRcHooks` appends `DEBIAN_BASH_HOOK` to `/etc/bash.bashrc` once on Debian (`debian-bashrc-hook-done`) and appends/creates `ZSH_RC_HOOK` in `/etc/zsh/zshrc` once on either distro (`zsh-rc-hook-done`; creates `zshrc` with `overwrite = false` if `/etc/zsh/zprofile` is readable and `zshrc` does not exist).
  9. `openRcDone` precheck: `distro == ALPINE` and `readFile(OPENRC_DONE)` succeeds as non-null (absent/obstructed yields `false` silently so `ensureOpenRc` handles it).
- One-time Alpine OpenRC setup (`ensureOpenRc`, skipped when `openRcDone` is true):
  - `needsOpenRcSetup` returns false if `OPENRC_DONE` exists, true if `/var/cache/appine/install-openrc.sh` is staged (resuming interrupted installs), else runs offline `apk info -e openrc` (0 -> writes `OPENRC_DONE`, returns false; 1 -> true; other -> throws).
  - `installOpenRc` clears `/var/cache/appine/openrc` in guest, opens `withStore` to copy `openrc/` assets + `bubblewrap/libcap2-*` into `/var/cache/appine/openrc/` and `install-openrc.sh`, and runs `sh install-openrc.sh >/var/log/appine-openrc.log 2>&1` (attaching log on error). `install-openrc.sh` installs missing deps under virtual `.appine-openrc`, adds `openrc` to world by name, and deletes `.appine-openrc`.
  - Runs `boot(machine)` synchronously (`booted = true`), checks `/run/openrc/exclusive` dir and `/run/openrc/softlevel == default`, deletes `/var/cache/appine/openrc` and `install-openrc.sh`, and writes `OPENRC_DONE`. Failures call `onFailure` (fatal on fresh import; repair login + retry on existing store) while still returning `booted`.
- Every boot (`boot(machine)`): spawns `PREFER_OSCLOCK` without console (if `/sbin/rc-update` executable, `/etc/init.d/osclock` exists, and no `/etc/runlevels/*/{hwclock,osclock,swclock}` entry/symlink exists, runs `rc-update -q add osclock boot`; ignores exit status, logs exceptions only), then calls `Native.boot(machine)`. `failedServices` extracts distinct `ERROR: <name> failed to start` entries from `/var/log/boot.log`.

### Shell integration and prompt marks

- `/etc/profile.d/appine.sh` prints `/etc/motd` once (`__appine_profile_seen`), exports `TERM=xterm-256color`, `LANG=C.UTF-8`, `NMAP_UNPRIVILEGED=1`, exports `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` on Alpine (`/etc/alpine-release`) when unset/empty (working around Alpine 3.24 musl `pwritev2` GPU-sandbox crashes), exports `BROWSER=/usr/local/bin/xdg-open` when unset/empty and executable (restoring after `su -`), exports `ENV=/etc/profile.d/appine.ashrc` when unset/empty and readable, configures Wayland display environment when `/run/appine/wayland-0` is a socket (`XDG_RUNTIME_DIR` as `0700` `/run/user/$uid` with `/tmp/appine-runtime-$uid` fallback, `$XDG_RUNTIME_DIR/wayland-0` symlink, `WAYLAND_DISPLAY=wayland-0`, `XDG_SESSION_TYPE=wayland`, and toolkit Wayland hints), and integrates bash, busybox ash or zsh (other shells keep distro defaults; shells skipping the profile inherit `TERM`/`LANG`/`NMAP_UNPRIVILEGED`/`BROWSER` from `ConsolePty` without motd):
  - **bash** (`appine.bashrc`): sets coloured `PS1`; interactive shells enable `histappend`. Prepends `__appine_prompt` once to `PROMPT_COMMAND` (array or scalar). Per primary prompt: flushes accepted history (`builtin history -a`) when history is on, `HISTFILE` nonempty and `HISTFILESIZE != 0` (surviving force-stops); emits OSC 133 `D;<status>` + `A;redraw=last;cl=line` and OSC 2 sanitized `$PWD` (controls -> `?`); re-wraps `PS1` (`P;k=i`, `P;k=c` after `\n` escapes and command-substitution-free literal newlines, `B`), `PS2` (`P;k=s` … `B`), and appends `\e]133;C\a` and `$(__appine_preexec)` to `PS0` when missing; snapshots `HISTCMD`. `__appine_preexec` emits OSC 2 from `HISTTIMEFORMAT= builtin history 1` only when history is on and `HISTCMD` advanced, else `bash` (no `DEBUG` trap). Nested bash loads it via Alpine `/etc/bash/appine.sh` or Debian `/etc/bash.bashrc`.
  - **busybox ash** (`appine.ashrc`): exports `ENV` if unset; `__appine_ash_path` formats physical `PWD` (`cd -P .`, `~`-abbreviated) for visible prompt and logical `PWD` for title, sanitizing controls to `?` and doubling `\` before BusyBox prompt expansion. Replaces plain `\w \$ ` in nested ash, and wraps unmarked `PS1` (`D;$?`, `A;cl=line;appine_lf=output`, `P;k=c;appine_lf=output` after `\n` escapes, `B`, then OSC 2 title) and `PS2` (`P;k=s;appine_lf=output` … `B`). `appine_lf=output` lets `android/vtcore` tell ash line-wraps from output. Sourced via profile and `ENV` (after `~/.profile`, and inside nested `ash`/`sh`/`su`/`doas -s` via Alpine `setenv`). No preexec hook (`android/vtcore` falls back to foreground cmdline).
  - **zsh** (`appine.zshrc`): profile sets coloured `PS1` and sources `appine.zshrc`. `login.sh` sets `ZDOTDIR=/etc/appine/zsh` when unset and `/etc/appine/zsh/.zshenv` is readable; `.zshenv` unsets `ZDOTDIR`, sources `~/.zshenv`, and in `always` sources `appine.sh` under `emulate sh` for non-Alpine interactive login shells (or `appine.zshrc` for interactive non-login shells). Nested zsh also loads `appine.zshrc` via `/etc/zsh/zshrc`. Registers `__appine_precmd` and `__appine_preexec` inside anonymous `emulate -L zsh -o no_aliases` (deduplicating on reload). `__appine_precmd` (kept last in `precmd_functions`) emits `D;<ret>` + OSC 2 `$PWD`, restores saved clean prompts, and with `prompt_percent` wraps unmarked `PS1` (`A;cl=line`, `k=c` on newlines, `B`), `PS2` (`k=s`, `k=c`, `B`), non-empty `RPROMPT` (`k=r` on single-line `PS1` / `k=c` on multi-line `PS1`, `B`) and `RPS2` (`k=s`, `B`) in `%{...%}` (doubling trailing bare `%`), or emits `A;cl=line` directly with `nopromptpercent`. `__appine_preexec` restores clean prompts and emits `C` + OSC 2 command.
- `cl=line` enables tap-to-move-cursor (`android/vtgestures`); programs may override OSC 0/2 until the next primary prompt restores `$PWD`.

### Mirrors

- Import probing: `probeMirrors` runs one HTTP/HTTPS GET per mirror (`Range: bytes=0-524287`, 5 s connect/read timeouts, 16 KiB reads capped at 512 KiB / 5 s; speed = bytes/ms, `null` on non-2xx or 0 bytes). After `configure`, `selectMirror` picks the highest completed speed (ties broken by `Mirror.entries`, fallback `OFFICIAL`), writes Alpine `main`+`community` to `/etc/apk/repositories` or Debian HTTP deb822 `trixie`/`trixie-updates` + `trixie-security` (signed with `/usr/share/keyrings/debian-archive-keyring.pgp`) to `/etc/apt/sources.list.d/debian.sources`, and cancels remaining probes.
- Live inspection and switching: `packageSources` opens a 1×100 console, runs `fingerprint` on `distro.sourcesPath` (symlink -> `link:<sha256(readlink)>`, regular file -> `<sha256>`, absent -> `missing`, other -> exit 1), and matches presets (`mirror = null` for custom, symlink, or missing). `applyMirror` runs without console, writes the preset to a `mktemp` sibling (0644), rechecks `fingerprint == previous.fingerprint` (exit 3 -> `false`), and atomically replaces via `mv -fT` (preserving symlink targets; returns `true` on 0, throws otherwise).

### Accounts and login

- `loginAccount` and `regularAccounts` read `/etc/passwd` once: `auto` picks lowest-UID regular user (UID 1000–65533, non-negative numeric UID and GID, shell nonempty and not ending in `/nologin` or `/false`), else `root`; `root` defaults to `0:0:/root` if unreadable; missing named account falls back to `root`. `parsePasswd` rejects negative `uid` or `gid`. `login.sh` applies the same rules without requiring numeric GID or all 7 fields.
- `login.sh` ignores `SIGINT` (`trap '' INT`) during short setup, enables `cancellable` (`trap 'interrupted=1' INT`, default in child) only around `flock 9`, `apk add --wait 3600`, and Debian `apt-get`/`sleep`, and restores `trap - INT` before every `exec`:
  - Detects Alpine (`/etc/alpine-release` -> `wheel`, `doas`, `/etc/doas.d/{30-appine,20-wheel}.conf`) vs Debian (`sudo`, `sudo`, `/etc/sudoers.d/appine`).
  - `--refresh-rules`: runs `refresh_rules` and exits with its status. `LoginRules` exposes `isRefreshing` (`pendingRefresh?.isAlive == true`); `LoginRules.poll(context, sampledInputs = null, hasSampledInputs = false)` (2 s service poll) skips while `isRefreshing`, reuses `sampledInputs` when `hasSampledInputs` is true (else samples `Native.loginRuleInputs(machine)` for `/etc`, `/etc/{passwd,group,shadow}`, `/var/lib/appine/admins`), clears `appliedInputs` on change or `null`, spawns `--refresh-rules` without console, and stores `appliedInputs = inputs` on thread `appine-login-rules` only on exit 0.
  - `refresh_rules` (subshell, `umask 077`, `/run/appine-rules.lock`): upgrades stock `20-wheel.conf` on Alpine, deduplicates `admins`, checks `ingroup` and `/etc/shadow` (passwordless iff field 2 after leading `!`s is empty or `*`; `!hash`, missing entry, or unreadable shadow count as passworded), writes 0440 `$rules.new.$$` and `mv -f`s to `$rules` (deleting `$rules` if none qualify or dir missing, and deleting both `$tmp` and `$rules` on failure).
  - Pre-account installs: installs `/var/cache/appine/procps` then `/var/cache/appine/bubblewrap` offline under `locked` (`/run/appine-install.lock`, `umask 077` around lock creation, braced group so `interrupted=1` propagates), checking `apk info -e`, re-adding by name, and removing cache only on success (retaining failures for retry and respecting user removal).
  - `ensure_shell`: if shell is `/bin/bash` and `/var/cache/appine/bash` exists, under `locked` installs offline if `! apk info -e bash` or `! -x /bin/bash`, runs `apk_add bash`, and removes bundle only on success (still execs `/bin/bash` if world registration fails; falls back to `/bin/sh` if missing).
  - Root login: pre-creates `1777` `/tmp/.X11-unix` when `/run/appine/wayland-0` is a socket, runs `refresh_rules`, `cd`s to `<cwd>` (else home, else `/`), runs `ensure_shell`, falls back to `/bin/sh` if non-executable, exports `SHELL`/`HOME` (and `ZDOTDIR=/etc/appine/zsh` for `zsh` when unset), restores `SIGINT`, `exec "$shell" -l`.
  - Non-root login:
    1. If absent from `admins` (`grep -Fqsx`), `ensure_admin` holds `/run/appine-rules.lock`, adds to `wheel` (atomically writing `20-wheel.conf` if absent/stock, else appending `wheel_rule` once if neither rule exists) or `sudo` (`usermod -aG sudo`), and appends to `admins` once `ingroup` succeeds.
    2. While `/var/lib/appine/<tool>-installed` is absent: Alpine runs `locked install_doas` (installs `doas.apk` + `apk_add doas` when `doas` is absent, runs `apk_add doas` when apk-managed, leaves custom non-apk `doas` alone, and touches `doas-installed` in all succeeding branches); Debian runs `apt_update` (2 s lock-retry loop showing non-lock stderr after) + `apt-get -o DPkg::Lock::Timeout=3600 install -y sudo` without install lock (Ctrl-C skips), touching marker once `sudo` is on PATH.
    3. Runs `refresh_rules`, `ensure_shell`, pre-creates `0700` `/run/user/$uid` owned by `$uid:$gid` when `/run/appine/wayland-0` is a socket, adds `-s /bin/sh` if shell is non-executable (or `ZDOTDIR` snippet for `zsh`), `cd /`, and `exec su` with `--session-command=<cmd> <user>` if util-linux `su --help` supports it (else `<user> -c <cmd>`), where `<cmd>` enters `<cwd>` (else home) and `exec "$SHELL" -l`. All package installs read `/dev/null` so early typing reaches the shell.
  - `apk_add` runs offline (`--no-network --repositories-file /dev/null`); on `Unable to lock database`, notifies user and retries with `cancellable apk add --wait 3600`.

## Dependencies (inbound / outbound)

### Inbound

- `TerminalService` (`android/service`): `recoverSwap`, `isReady`, `importing`, `store`, `installed`, `prepare`, `probeMirrors`, `prepareStart`, `access`, `ensureOpenRc`, `boot`, `failedServices`, `LoginRules`, `deleteTarball`, `loginAccount`, `exportBackup`, `importBackup`, `download`, `reset`, `Distro`, `Cancelled`, `BackupError`, `BackupFailure`.
- `SettingsFragment` (`android/settings`): `Distro`, `Mirror`, `Account`, `PackageSources`, `installed`, `regularAccounts`, `packageSources`, `applyMirror`.
- `Documents` (`android/documents`): `isReady`, `installed`, `store`, `access`, `loginAccount`.
- `TerminalFiles` (`android/file-import`): `access`, `isReady`, `generation`, `loginAccount`, `store`, `Account`.
- `Diagnostics` (`android/reports`): `installed`; `ConsolePty` (`android/vt`): loads/runs `login.sh`.
- Instrumentation and JVM tests (`android/tests`, `StartConfigTest`, `BackupUnitTest`, `TerminalServiceLifecycleTest`): `prepare`, `fetch`, `deleteTarball`, `prepareStart`, `ensure*`, `updateProfile`, `ensureOpenRc`, `PREFER_OSCLOCK`, `failedServices`, `LoginRules`, `packageSources`, `applyMirror`, `exportBackup`, `importBackup`, `swapStore`, `recoverSwap`, `mapBackupError`, `runSetupStep`, `Distro`.

### Outbound

- `Native` (`android/native`): `importRootfs`, `importRootfsFd`, `exportRootfs`, `validateBackupStore`, `syncRootfs`, `withStore`, `storeReadFile`, `storeWriteFile`, `readFile`, `writeFile` (creates parents, never follows symlinks), `openConsole`, `read`, `closeConsole`, `spawn`, `waitFor`, `boot`, `loginRuleInputs`.
- `ConsolePty` (`android/vt`): `LOGIN_AUTO`, `LOGIN_ROOT`, `ENVIRONMENT`, `argv`, `script`; `BrowserBridge.CONFIG_PATH` (`android/service`).
- `BuildConfig.ALPINE_BRANCH`, bundled APK assets (`android/build`), `R.string.mirror_*` (`android/terminal`), `HttpURLConnection` (system proxy), `Os.{open,fsync,close}`, `ParcelFileDescriptor`, `SharedPreferences`.

## Invariants and gotchas

- `Rootfs.access` prevents `Documents` read-lock opens from overlapping `Native.start`, `exportBackup`, `swapStore`, `recoverSwap`, or `reset` (`access.write`). `prepare` acquires `access.write` only in its leading `recoverSwap(store)` call (not across import/rename); `prepareStart` runs without `access`.
- `Rootfs.generation` advances under `access.write` in `reset` and `swapStore`; `TerminalFiles` rechecks it under `access.read` before publishing staged imports.
- A store is ready only once `meta.db` exists after synced rename. `prepare` commits `KEY_DISTRO` before importing (default store only) and deletes the cached tarball only after rename + `syncDir`; on Debian fallback to Alpine, `TerminalService` calls `deleteTarball` to clean up abandoned cache + `.part`. Non-default test stores skip `KEY_DISTRO` but still share `cacheDir/<distro>.tar.gz`.
- A crash between `swapStore`'s `syncDir` and `commitDistro` can briefly desync `KEY_DISTRO`; `importBackup` needs headroom for both `rootfs` and `rootfs.tmp`, and `rootfs.trash-*` (retired by `swapStore` and `reset`) reclaims space asynchronously until drained by `awaitCleanup()` (in `prepare` and `importBackup`) or `recoverSwap`.
- `updateProfile` replaces only exact stock versions (`OLD_PROFILE`, `UNMARKED_PROFILE` by text; `REPLACED_PROFILES` by SHA-256). Edits to `profile.sh` must append the replaced asset's SHA-256 to `REPLACED_PROFILES`; companions (`ashrc`/`bashrc`/`zshrc`/`.zshenv`/`/etc/bash/appine.sh`) only update alongside `profile.sh`. `/etc/motd` is import-only.
- `writeIfChanged` skips byte-identical `doas.apk` and `appine-open-url` (preserving mode/owner); `ensureGpuCommand` and `xdg-open` skip asset reads and store writes for non-legacy regular files.
- `/run/appine-rules.lock` and `/run/appine-install.lock` are never nested, both created root-only (`umask 077`), restoring caller umask before other work.
- `apk` 3 fails immediately on lock contention without `--wait` (accepted though undocumented in `--help`); `apt` 3's `DPkg::Lock::Timeout` omits `apt-get update`'s package-lists lock (hence the 2 s retry loop). Alpine branch mirrors retain only the latest `-rN` rebuild, so upstream rebuilds break fresh `scripts/fetch-rootfs` until repinned.
- `applyMirror` rechecks the fingerprint before `mv -fT`, but a concurrent guest edit can still race between check and rename.
- Prompt marks depend on bash/ash/zsh redrawing on `SIGWINCH`; `writeFile` updates are immediately visible to a running kernel via the store commit counter.

## Open questions

None.

## To verify

- Alpine `.bash_profile`/`.bashrc` seeding and `TerminalService` upgrade cold starts on 16 KB-page devices.
- Large-store backup export/import swap and asynchronous cleanup on physical devices.
- Real Android OAuth/browser authorization with `appine-open-url` and Debian's static launcher.
- Alpine `doas` lexical ordering of `/etc/doas.d/*.conf` (`30-appine.conf` after `20-wheel.conf`), `doas` ignoring non-`*.conf` temp files, and Debian `sudo` ignoring dotted temp filenames (`appine.new.$$`).
- In-app Debian bash/zsh marks and command titles with third-party prompt/history frameworks (oh-my-zsh, powerlevel10k, late `PROMPT_COMMAND` mutators) and live upgrades of already-running shells.
