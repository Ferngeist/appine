# App-wide authentication (android/privacy) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/privacy"`
>
> Last distilled: 2026-12-02 (HEAD = 44857822)
>
> Decisions made before android/privacy was split from android/terminal retain their `android/terminal` tags in `.agents/decisions/android/terminal.md`: the boundary in D4, lifecycle protection in D60 and export authorization in D61 (f61072f3 Decision 1 and c7309c0c Decision 3).

## Active

### D1: The authentication gate is separate from its consumers

- **What**: android/privacy owns Privacy.kt, NotificationActivity.kt and shield resources, inheriting the parent verification and residuals.
- **Why**: A gate protecting multiple activities needs a maintenance boundary independent of terminal controls.
- **Tradeoffs**: Call-site enforcement, settings, notifications, export creation/handoff, application registration and tests retain their existing module owners; runtime initialization, manifests and instrumentation belong to android/native, android/build and android/tests respectively.
- **Watch out**: Real biometrics, concurrent windows and vendor authentication remain unverified; the split is a boundary check rather than independent full verification.
- **Source**: 9c6c51a7; d053be24; 60790c14; 39e55b4b

### D2: Private notification address copies recheck the lock at clipboard delivery

- **What**: Route private address copies through `NotificationActivity` and check the current lock state again immediately before writing to the clipboard.
- **Why**: Copying a listening address while locked would disclose network details.
- **Tradeoffs**: Tapping Copy can require the user to unlock before the address reaches the clipboard.
- **Watch out**: A copy action posted before privacy mode changed must honor the lock state at delivery.
- **Source**: 118e3d96
