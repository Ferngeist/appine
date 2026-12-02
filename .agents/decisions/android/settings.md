# Settings screen (android/settings) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/settings"`
>
> Last distilled: 2026-12-02 (HEAD = 44857822)
>
> Decisions on android/settings made before it was split from android/setup keep their `android/setup` tags and live in `.agents/decisions/android/setup.md`: D10–D12, D21–D23, D25, D26, D28, D31–D33, D35, D36, D38, D41, and the Settings halves of D1, D3, D9, D14 and D15.

## Active

### D1: The Settings screen has a dedicated module

- **What**: android/settings owns `SettingsActivity.kt` (`SettingsActivity`, `SettingsFragment`, `ChoiceDialog` and `PendingLogSave`), while preference storage stays in `android/service`, rootfs/account queries in `android/setup` and archive export in `android/reports`.
- **Why**: The 728-line Settings UI needed a focused map independent of rootfs import and guest shell integration.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/android/setup.md`.
- **Watch out**: Changes touching service setters, diagnostic export or login-account lists require reading `android/settings` together with `android/service`, `android/reports` or `android/setup`.
- **Source**: e4d7bbe5

### D2: Package source selection reads the running guest’s configuration

- **What**: Read the guest file when Settings opens and again on tap, select the detected preset, and apply the user’s choice after confirming any overwrite of custom sources.
- **Why**: The picker must reflect edits made in the terminal and preserve them until the user confirms replacement.
- **Tradeoffs**: Choosing a preset requires a running guest.
- **Watch out**: Discard callbacks from a replaced machine or an older Settings page.
- **Source**: b7f8f58f

### D3: Settings offers a terminal-specific theme

- **What**: Offer Follow system, Dark and Light in the Terminal group and persist the selection through the service.
- **Why**: Users need to choose the terminal’s appearance independently of the system theme.
- **Tradeoffs**: The choice applies to the terminal and its chrome while Settings and license pages follow the system.
- **Watch out**: A theme change recreates the terminal activity while the service keeps its sessions alive.
- **Source**: 4976b6f2

### D4: Settings exposes local network access while permission is missing

- **What**: On Android 17+, show Local network access below App battery usage while permission is missing, share the notification permission launcher, and refresh on creation, permission results and resume.
- **Why**: A user who dismissed the terminal banner still needs a way to grant LAN access.
- **Tradeoffs**: After the first request, the row opens app details, where the user must find the Nearby devices permission.
- **Watch out**: The Android 17 settings flow and vendor permission layouts still need device verification.
- **Source**: 0e3bd4c3
