# android/tabbar Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/tabbar.md` for the paired decision history (pre-split decisions D4, D18–D24, D27, the drawing half of D39, D51 and D54 stay in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-17 (full refresh: 11 claims independently verified — 11 confirmed, 0 partial, 0 refuted)

## Responsibilities

`android/tabbar` owns tab-bar/list presentation, number animations, and progress/status drawing in `android/app/src/main/java/io/github/mthli/appine/`: `TabBarView.kt`, `TabListView.kt`, `TabNumber.kt`, `TabMarks.kt`, and `ProgressLine.kt`.

`MainActivity` target adapters, session selection/closing, menu items, focus/Back/accessibility coordination, layout placement, and shared `Ui.kt`/theme/string resources remain `android/terminal`; session state and status descriptions belong to `android/vt`; shared indicator/fade helpers in `ExtraKeysView` belong to `android/keys`.

## Key types

- `TabBarView : FrameLayout` — `32 dp` (`BAR_DP`) top bar hosting optional left `⧉` (`listButton`), a `HorizontalScrollView` of numbered `Tab` views (`TabNumber`), and an end-aligned clickable `buttons` overlay (`×`, `+`, `@`/`■`, optional `□`, `⋮`). Exposes `render`, `refreshStatus`, `setImportState`, `setDisplayVisible`, `setListOpen`, and `setListVisible`; manages tab slide/leave/indicator animations and 3 s auto-reveal.
- `TabBarView.Target` — callback interface (`listTabs`, `show`, `closeCurrent`, `newTab`, `importFiles`, `openDisplay`, `menu`).
- `TabNumber : TextView` — draws its digits individually centered between paddings so unchanged digits never shift sub-pixel when sibling digits roll (`RENUMBER_MS = 300 ms`) with vertical translation, fade, and `BlurMaskFilter`.
- `TabMarks` — shared progress-bar and status-dot drawer (`draw`) and TalkBack status formatter (`describe`) for background tabs in `TabBarView` and all running rows in `TabListView`.
- `TabListView : FrameLayout` — overlay hosting a `RecyclerView` (`DefaultItemAnimator`, stable `session.id`s, immutable `Entry` snapshots, `Unit` payload partial binds) capped at 10 `32 dp` rows (`MAX_VISIBLE_ROWS`); exposes `open`, `render`, `refreshStatus`, and `close`.
- `ProgressLine : View` — `1 dp` (`LINE_DP`) view over the terminal's top row drawing `VtSession.Progress` (`show(p, jump)`), with `Colors` and companion `fractionOf`/`draw` reused by `TabMarks`.

## Public entry points

- `TabBarView`: `render`, `refreshStatus`, `setImportState`, `setDisplayVisible`, `setListOpen`, `setListVisible`, `BAR_DP`, `BAR_LABEL_DP`, `STANDARD`.
- `TabListView`: `open`, `render`, `refreshStatus`, `close`.
- `ProgressLine`: `show`, `Colors`, `TRACK_ALPHA`, `fractionOf`, `draw`.
- `TabBarView.Target` and `TabListView.Target`.

## Data flow / lifecycle

### Tab bar

- Height is fixed to `32 dp` (`BAR_DP`); buttons and tab numbers use `14 dp` (`BAR_LABEL_DP`, `TAB_NUMBER_DP`) so system font scaling does not resize them.
- `listButton` (`⧉`) sits at `Gravity.START`; `setListVisible` toggles `VISIBLE`/`GONE` and adjusts `scroll`'s `marginStart` (`32 dp` or `0`), posting `revealCurrentTab()`. When `sessions` is empty, `listButton` is disabled at `0.38` alpha; `setListOpen` updates `isSelected` and `currentColor`/`mutedColor`.
- End `buttons` (`×`, `+`, `@`/`■`, `□`, `⋮`) are `32 dp` squares. `closeButton` (`×`) uses `INVISIBLE` when `current == null` (preserving space), whereas `displayButton` (`□`) defaults to `GONE` and toggles via `setDisplayVisible`. `scroll` sets end padding to `visibleButtonCount() * dp(BAR_DP)` (`128 dp` without `□`, `160 dp` with `□`) and draws a `32 dp` right fading edge (`FADE_DP`) offset `12 dp` (`FADE_INTO_CLOSE_DP`) into `×`.
- `setImportState(canStart, copying)` enables `importButton` when `canStart || copying` (`1f` / `0.38f` alpha), switches glyph between `"@"` and `"■"`, and updates both `contentDescription` and `tooltipText`.
- Colors use `terminalControlColor` (selected vs muted) on `terminalBackground()`. Ended tabs fade to `0.38f` alpha. All fixed buttons and tabs attach `touchFeedback()` and request `KEYBOARD_TAP` in their click listeners before invoking `Target` (programmatic/Ctrl+Tab switches do not). Fixed buttons and tabs set native `tooltipText` (`Tab.update` sets program title or `"sh"`, appending `R.string.tab_ended` when stopped).
- `render(sessions, current)` snapshots pre-layout screen positions into `slideFrom`/`indicatorFrom` on `row.viewTreeObserver` (`OnPreDrawListener`), detaches removed tabs into `row.overlay` to shrink/fade (`LEAVE_MS = 150 ms`, `LEAVE_SCALE = 0.6f`, `ACCELERATE`), adds new tabs at the end, slides remaining tabs (`SLIDE_MS = 200 ms`, `STANDARD`) then rolls changed numbers (`TabNumber`), slides the `16 x line()` indicator `4 dp` below baseline, and posts `revealCurrentTab()`.
- `revealCurrentTab()` scrolls `currentTab` clear of the right fade (or to the row end if less than a fade width remains beyond the padding). Touching `scroll` cancels `returnToCurrentTab`; lifting or non-touch scrolling (`onScrollChanged`) schedules it `3000 ms` later (`RETURN_TO_CURRENT_TAB_MS`). `onLayout` excludes `[scroll.left, 0, width - scroll.paddingRight, height]` from `systemGestureExclusionRects`.
- `drawMarks` draws progress bars and status dots (`TabMarks`) over non-current running tabs in `row.dispatchDraw`, calling `postInvalidateOnAnimation()` while any sweep animates. `refreshStatus()` updates tab TalkBack descriptions (`R.string.tab_description` / `tab_description_status`) and invalidates `row`.

### Tab list

- `TabListView` starts `GONE` with `IMPORTANT_FOR_ACCESSIBILITY_NO` and `tab_list` pane title; tapping outside the `RecyclerView` invokes `target.dismiss()`.
- `open(sessions, current)` renders immutable `Entry` snapshots (`title` falling back to `"sh"`, `tab_ended` when stopped), makes the view `VISIBLE`, and scrolls `LinearLayoutManager` to the selected row at offset `0` without calling `requestFocus()`.
- `onMeasure` caps `RecyclerView` height to `min(itemCount.coerceAtMost(10) * dp(32), availableHeight)`, scrolling internally when overflowing and drawing the theme `scrollbarThumbVertical`.
- Each row (`32 dp`) holds a focusable `select` group (number + single-line end-ellipsized title, dimmed to `0.38f` when ended, colored with selected/muted control color, drawing `TabMarks` for all running rows including `current` in `dispatchDraw`) and an independent focusable `close` button (`×`). Clicks request `KEYBOARD_TAP` and dispatch the bound `entry.session` (never adapter position).
- `Rows` enables `hasStableIds`, diffs `Entry` lists by `session === next` and value equality, and supplies `Unit` payloads so content updates rebind partially without `DefaultItemAnimator` cross-fades while additions/removals/moves keep default animations. `refreshStatus()` updates `progress`/`status` snapshots only while `VISIBLE`. `close()` hides, detaches and reattaches `adapter`, clears `rows`, and clears `recycledViewPool`.

### Progress line and shared marks

- `ProgressLine` is non-clickable and `IMPORTANT_FOR_ACCESSIBILITY_NO`, showing `VtSession.Progress` with `Colors` (`colorPrimary`, `colorError`, `colorOnSurfaceVariant` for pause).
- `show(p, jump)` skips only if `p == progress && (!jump || p == null)`. Null `p` fades out (`150 ms`) and clears `drawn` on end. Non-null `p` sets `fraction` (`fractionOf`: `-1` for `PROGRESS_INDETERMINATE` or negative percent except `PROGRESS_PAUSE` which fills `1f`) and animates from a prior visible percentage (`200 ms`, `EASE_IN_OUT`) unless `jump` is true. Negative fraction sweeps `25%` width over a `30%` alpha track (`TRACK_ALPHA = 77`) synced to `SystemClock.uptimeMillis()` (`1200 ms` half-period).
- `TabMarks` reuses `ExtraKeysView.indicatorBounds` and `ProgressLine.draw(..., rounded = true)` for progress (falling back to `STATUS_WORKING`, or `STATUS_BLOCKED` with `percent >= 0`, in primary color) and draws a `1.5 dp` radius dot `2 dp` right of the number's text (`STATUS_BLOCKED` primary, `STATUS_ERROR` error, `STATUS_DONE` muted), fading with `view.alpha`. `describe` formats non-idle status or progress into TalkBack strings.

## Dependencies (inbound / outbound)

### Inbound

- `android/terminal`: `TerminalLayout` builds `TabBarView`, `TabListView`, and `ProgressLine`; `MainActivity` drives `render`, `refreshStatus`, `setImportState`, `setDisplayVisible`, `setListOpen`, `setListVisible`, `open`/`close`, `show`, and coordinates Back/focus/covered-column accessibility.
- `android/tests`: `TabListTest` tests stable session identity across removal, 50-tab bounded measurement, and IME/editor focus preservation.

### Outbound

- `TabBarView.Target` and `TabListView.Target` -> `android/terminal`.
- `android/vt`: `VtSession` (`id`, `title`, `isRunning`, `progress`, `status`, `describe`).
- `android/keys`: `ExtraKeysView` (`FADE_DP`, `indicatorPaint`, `drawIndicator`, `indicatorBounds`).
- `android/terminal`: `Ui.kt` (`dp`, `themeColor`, `terminalBackground`, `terminalControlColor`, `themeDrawable`, `touchFeedback`) and `R.string.*`.
- AndroidX `RecyclerView` (`DefaultItemAnimator`, `DiffUtil`, `LinearLayoutManager`).

## Invariants and gotchas

- `buttons` is clickable with `InsetDrawable(terminalBackground, dp(FADE_INTO_CLOSE_DP), 0, 0, 0)` and zeroed padding, plus `IMPORTANT_FOR_ACCESSIBILITY_NO`, so hidden (`INVISIBLE`) `×` space still blocks taps from reaching tabs underneath while TalkBack reads each button individually.
- `render()` posts `revealCurrentTab()` directly rather than via `returnToCurrentTab`: layout of a shorter row triggers `onScrollChanged` without a touch, which resets the 3 s delayed callback.
- `TabBarView` assumes sessions are only appended at the end and captures pre-draw bounds at the first `render()` before layout (double renders during current-tab close keep initial positions). `row.overlay` lets closed tabs finish shrinking/fading past the shortened row's bounds.
- `TabNumber` draws digits manually and manages `BlurMaskFilter` in `ValueAnimator` listeners (clearing `paint.maskFilter` after `onDraw`, skipping blur below `0.5 px`) so `onDraw` never allocates and static digits never shift sub-pixel relative to `TextView` layout rounding.
- `TabBarView` uses multiplication sign `×` (U+00D7) rather than `✕` (U+2715) so Roboto matches `+` weight/size; `@` and `■` toggle import/cancel, and `□` opens `DisplayActivity`.
- Programmatic `TabListView` must assign `verticalScrollbarThumbDrawable = themeDrawable(android.R.attr.scrollbarThumbVertical)` explicitly; enabling the scrollbar alone leaves the thumb unset.
- `TabListView.close()` clears `adapter`, `rows`, and `recycledViewPool` before reattaching `rows` so closed `VtSession` references cannot linger in pooled `Row` holders.

## Open questions

- Should background-tab progress use a distinct color from `colorPrimary`, since a nearly full progress bar resembles the current tab's indicator when only number colors differ?

## To verify

- Physical-device ergonomics for `32 dp` touch targets, `□` button layout in narrow windows, and haptic feel under device touch-feedback settings.
- `TabNumber` `BlurMaskFilter` rendering on real GPUs and older Android releases, OEM fallback font spacing in the `12 dp` fade into `×`, and control/ended-tab contrast under device wallpaper palettes.
- Native tooltip wrapping, edge placement, release behavior without clicking, and coexistence with IME, tab list, and privacy transitions on physical devices.
- Tab-list `DefaultItemAnimator` behavior during rapid closes or bottom-row removal as the viewport shrinks, live progress marks from real programs (`cargo`, `systemd`, coding CLIs), and TalkBack traversal/speech (including covered-banner exclusion and status descriptions).
