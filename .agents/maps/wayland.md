# wayland Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/wayland.md` for the paired decision history (not yet created).
>
> Verified: 2026-12-13 (full mapping, 16 claims independently verified across transport, wire codec, wl_shm, commit/scene, xdg-shell, seat, keymap, text-input-v3, data-device clipboard, and headless tests)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: atomic dual-axis wl_pointer.frame and wl_pointer.axis_stop support)

## Responsibilities

`wayland` (`core/wayland/`, crate `appine-wayland`) implements Appine's pure-Rust Wayland compositor behind `appine_kernel::display::{DisplayBackend, DisplayConnection}` with zero new external dependencies (depending only on workspace-internal `appine-kernel` and `appine-hal` plus the workspace's existing `libc` crate):

- Accepts guest Wayland clients off the kernel BKL via `ClientTransport` (`DisplayConnection`) and processes all binary Wayland wire framing, object lifecycle, and protocol state transitions on a dedicated `appine-wayland` worker thread.
- Advertises 11 globals (`wl_compositor` v5, `wl_subcompositor` v1, `wl_shm` v1, `wl_output` v4, `wl_seat` v8, `xdg_wm_base` v6, `zxdg_decoration_manager_v1` v1, `wp_viewporter` v1, `wp_fractional_scale_manager_v1` v1, `wl_data_device_manager` v3, `zwp_text_input_manager_v3` v1).
- Provides `SIGBUS`-safe `wl_shm` backing (`ARGB8888`/`XRGB8888`): read-only `MAP_SHARED` aligned to `appine_hal::page_size()` for `F_SEAL_SHRINK`-sealed memfds and kernel-guarded `HostFd::PinnedMemfd` (`ShmGuard`) files, and upfront `fstat` + `pread` fallback (single-span compaction for wide rects) for unsealed unguarded fds, with single-shot per-attach `BufferReleaseToken` semantics.
- Manages double-buffered `wl_surface.commit`, synchronized subsurface caching and Z-order, a single-output maximized `xdg_toplevel` focus stack, centered child dialogs (`set_parent`), constraint-clamped `xdg_popup`s with grab dismissal, server-side decoration negotiation (`MODE_SERVER_SIDE`), VSync `wl_surface.frame` callbacks, `SceneSnapshot` assembly, and software RGBA compositing (`SceneSnapshot::render_rgba`) for headless testing.
- Drives `wl_seat` (`wl_pointer` + client cursor, `wl_keyboard` with an embedded sealed static US evdev XKB keymap memfd, `wl_touch`), `zwp_text_input_v3` IME with `wl_keyboard` ASCII fallback, and `wl_data_device_manager` v3 clipboard bridging with bounded off-lock async pipe I/O.

Outside the module: kernel Unix socket bridging and `SCM_RIGHTS` fd translation belong to `kernel/unix` and `kernel/pipe`; host EGL/GLES 3.0 rendering, adaptive output scaling, and JNI callbacks belong to `android/native`; Android `DisplayActivity` UI and input belong to `android/display`; CLI end-to-end guest Wayland tests belong to `harness/cli`.

## Key types

- `Compositor` (and internal `CompositorInner`): Public facade implementing `DisplayBackend` and `Drop`, owning the `appine-wayland` worker thread, `Mutex<CompositorState>`, `pending_accepts`, `WorkerWake`, `guest_clipboard_gen`, `stopped`, and `Arc<dyn DisplaySink>`.
- `ClientTransport` (and `WorkerWake`): Per-client bidirectional queue implementing `DisplayConnection` with a non-blocking host eventfd (`wake`) for guest poll/epoll wakeups, `C2S_MAX_BYTES = 256 KiB` / `C2S_MAX_FDS = 128` backpressure, and `Mutex`+`Condvar` `WorkerWake` for waking `appine-wayland`.
- `WireDecoder`, `WireEncoder`, `Fixed`, `MessageHeader`, `WireError`: Host-endian Wayland wire codec (8-byte header, 4-byte aligned arguments, `MAX_MESSAGE_SIZE = 65_532`, out-of-band `HostFd` queue).
- `ShmPool`, `ShmBuffer`, `SurfaceBuffer`, `BufferReleaseToken`, `ShmFormat`, `ShmError`: `wl_shm` pool/buffer management (`SurfaceBuffer::Shm` reserves a future enum slot for `zwp_linux_dmabuf_v1`/AHB).
- `OutputConfig`, `Rect`, `FRect`, `WindowSummary`, `LayerKind` (`Toplevel`, `Subsurface`, `Dialog`, `Popup`, `Cursor`), `SceneLayer`, `DrawPlan`, `SceneSnapshot`, `RenderedFrame`, `DisplaySink`: Scene graph, opaque occlusion draw planning, output scaling geometry (default `1080×1920`, `scale_120 = 240`, `60_000 mHz`), software RGBA renderer, and host callback interface (`request_frame` vs callback-only `request_vsync`).
- `CompositorState`, `ClientState`, `CompositorEffects`, `ObjectKind`, `SurfaceState` (`pending`/`cached`/`committed`), `SurfaceRole`, `WindowEntry`, `CursorState`, `ProtoError`: Internal protocol state machine and deferred off-lock side-effect batch (`request_frame`, `request_vsync`, `windows_changed`, `ime_state`, `clipboard_reads`, `clipboard_writes`).
- `PositionerState`, `XdgSurfaceState`, `ToplevelState`, `PopupState`: `xdg-shell` placement, configure-serial tracking, window metadata, and popup grab state.
- `TextInputState`, `DataSourceState`, `DataOfferState`, `OfferOrigin`, `ClipboardSelection`, `GuestClipboardRead`, `HostClipboardWrite`: IME and clipboard protocol state plus off-lock pipe work items.

## Public entry points

- **Crate root (`appine_wayland`)**: Exports modules `compositor`, `keymap`, `protocol`, `scene`, `shm`, `wire` and re-exports `Compositor`, `DisplaySink`, `DrawPlan`, `FRect`, `LayerKind`, `OutputConfig`, `Rect`, `RenderedFrame`, `SceneLayer`, `SceneSnapshot`, `WindowSummary`, `BufferReleaseToken`, `ShmBuffer`, `ShmError`, `ShmFormat`, `SurfaceBuffer`, `Fixed`.
- **`Compositor` lifecycle & `DisplayBackend`**: `Compositor::new(output, sink)`, `flush()`, `stop()`, `DisplayBackend::accept`, `DisplayBackend::shutdown`.
- **Rendering & window management on `Compositor`**: `set_output`, `snapshot`, `release_snapshot_buffers`, `mark_layer_uploaded`, `finish_frame_upload`, `report_shm_error`, `on_vsync`, `windows`, `activate_window`, `close_window`.
- **Input, IME, and clipboard on `Compositor`**: `pointer_motion`, `pointer_motion_delta`, `set_cursor_visible`, `pointer_button`, `pointer_axis`, `pointer_axis_frame`, `pointer_axis_stop`, `key`, `modifiers`, `ime_active`, `ime_preedit`, `ime_commit`, `ime_delete_surrounding`, `ime_commit_or_fallback`, `ime_delete_surrounding_or_fallback`, `touch_down`, `touch_motion`, `touch_up`, `touch_frame`, `touch_cancel`, `set_host_clipboard`.
- **Keymap & scene helpers**: `keymap::{EVDEV_US_KEYMAP, create_keymap_memfd, ascii_char_to_evdev}`, `SceneSnapshot::{draw_plan, draw_plan_with, render_rgba}`, `SceneLayer::{damage_bounds, upload_damage_rects}`, `ShmBuffer::{is_zero_copy, try_with_mapped_bytes, with_sealed_bytes, read_rect_bgra, read_full_rgba}`.
- **Headless test suite**: `cargo test -p appine-wayland` runs 2 wire codec unit tests, 1 keymap unit test, 28 headless integration tests in `core/wayland/tests/compositor.rs`, and 4 deterministic wire/stateful fuzz & regression tests in `core/wayland/tests/fuzz.rs` (35 tests total).

## Data flow / lifecycle

### Transport, wire codec, and worker loop

- `Compositor::new` spawns `"appine-wayland"`, sets the OS thread name, blocks `SIGPIPE` on the thread, and loops running `process_once()` then waiting on `WorkerWake`.
- `DisplayBackend::accept` checks `stopped` before creating `ClientTransport` and re-checks `stopped` while holding `pending_accepts` (returning `ECONNREFUSED` when stopped) before appending and notifying `WorkerWake`.
- Guest `send()` appends up to `C2S_MAX_BYTES` (256 KiB) / `C2S_MAX_FDS` (128), returning `EAGAIN` on backpressure or `EPIPE` on peer close/EOF, and wakes `WorkerWake`. `process_once()` registers pending clients, drains incoming bytes/fds (incrementing `out_gen` and signaling the client eventfd), frames messages via `peek_message`, dispatches by object ID, and then drops the state lock before running `deliver_effects()` (`DisplaySink` callbacks and clipboard pipe helper threads).
- Server events encode via `WireEncoder` and queue into `s2c_msgs` (incrementing `in_gen` and signaling the client eventfd). Guest `recv(max_bytes, max_fds)` returns an empty message without mutating the queue when `max_bytes == 0 && max_fds == 0`, coalesces consecutive fd-free messages up to `max_bytes`, stops before an fd-carrying message once bytes are collected or when `max_bytes == 0` cannot consume its payload bytes, and delivers up to `max_fds` on an fd-carrying message (dropping excess fds like Linux `MSG_CTRUNC`).
- Object IDs partition into client-allocated (`1..=0xfeff_ffff`, emitting `wl_display.delete_id` on destruction) and server-allocated (`0xff00_0000..=u32::MAX - 1`, wrapping back to `0xff00_0000` and omitting `delete_id`). Any wire or protocol error sends `wl_display.error`, closes the client cleanly (`close_from_server(false)` so the client can read the error before EOF), and tears down only that client.
- `Compositor::stop()` (also called by `Drop` and `DisplayBackend::shutdown`) sets `stopped`, stops `WorkerWake` (letting the worker run one final drain), joins `appine-wayland`, closes leftover `pending_accepts`, and disconnects all clients.

### `wl_shm`, surface commit, and scene assembly

- `wl_shm.create_pool` accepts `HostFd::Memfd` or `HostFd::PinnedMemfd`, verifies `S_IFREG` and `st_size >= size` (refreshing `ShmGuard` when present), maps read-only `MAP_SHARED` rounded to `appine_hal::page_size()` whenever `F_GET_SEALS & F_SEAL_SHRINK != 0` or a kernel `ShmGuard` is present, and otherwise reads via upfront `fstat` + `pread` (single contiguous span with in-place compaction when `row_bytes * 2 >= stride`, per-row `pread` for narrower strips) so guest `ftruncate` never raises `SIGBUS`. `wl_shm_pool.resize` forbids shrinking, refreshes `ShmGuard`, and remaps mapped pools.
- `wl_surface.attach` clones the `ShmBuffer` with a fresh `BufferReleaseToken` (immediately releasing any previously attached pending buffer being overwritten) so reused buffers receive one `wl_buffer.release` per attach/commit; `wl_buffer.destroy` removes the protocol ID while keeping committed `Arc<ShmBuffer>` alive for rendering and suppressing future release events.
- `wl_surface.commit` caches `pending` into `cached` when the surface or any ancestor subsurface is synchronized (`is_subsurface_effectively_sync`), otherwise executes `apply_surface_state`: checks xdg configure-before-buffer rules, re-validates buffer backing size (via `ShmGuard::tracked_size` without `fstat` for kernel-pinned pools), applies viewport/scale/opaque/subsurface ordering and surface-to-buffer damage while comparing against previously committed values so pure `wl_surface.frame` or redundant no-op commits emit `DisplaySink::request_vsync()` instead of `request_frame()`, increments `committed.generation` on visual changes, releases superseded buffers, applies pending child subsurface positions, flushes cached subsurface trees across all direct children (recursing up to depth 32 even when an intermediate subsurface has no cached commit of its own), and updates window stack/focus. `wl_surface.destroy` preserves `keyboard_focus` until `reconcile_focus` runs so `wl_keyboard.leave`, `zwp_text_input_v3.leave`, and `DisplaySink::on_ime_state(false, None)` fire cleanly.
- `build_layers_with_keys` renders only `active_root_window()` (topmost stack entry with `parent_toplevel_id.is_none()`, fallback `window_stack.last()`) plus its subsurfaces (`below` → self → `above`, max depth 32) and mapped popups (sorted by `popup_id`, max depth 16), followed in stack order by same-client descendant dialogs (`is_dialog_of`, max depth 16) centered on the logical output. `snapshot()` appends `LayerKind::Cursor` at `round(pointer_pos) - hotspot` when `cursor_visible` is true. `SceneSnapshot::draw_plan` / `draw_plan_with` culls off-screen layers and layers completely covered by a drawn opaque layer above them (reporting `opaque_fullscreen`, reused by `render_rgba`). `SceneLayer::upload_damage_rects` keeps up to 8 sparse clipped, deduplicated rectangles (collapsing to the bounding box when > 8 rects or combined area >= 75% of bbox).
- `mark_layer_uploaded(uid, generation, token)` emits `wl_buffer.release` and clears `committed.damage_buffer` only when `committed.generation == generation`; `finish_frame_upload(uploaded, vsync_ms)` batches all layer release acks and optional visible-only `on_vsync` under one state lock. `report_shm_error` emits `wl_shm::ERR_INVALID_FD` and disconnects the offending client. `on_vsync(ts)` fires `wl_callback.done(ts)` only for currently visible mapped surfaces (active root toplevel, its subsurfaces/popups/dialogs, and visible client cursor), pausing hidden background windows until activated.

### `xdg-shell`, window stack, and decorations

- `xdg_wm_base.get_xdg_surface` rejects surfaces with a committed or pending non-null buffer (`ERR_INVALID_SURFACE_STATE`); `wl_surface.attach` rejects non-null buffers on an `xdg_surface` before its initial `configure` (`ERR_UNCONFIGURED_BUFFER`); `xdg_surface` enforces empty-buffer initial commit before triggering initial `configure`, rejects buffers before `ack_configure` (`ERR_UNCONFIGURED_BUFFER`), and tracks bounded FIFO `pending_serials` (`ERR_INVALID_SERIAL`). `xdg_toplevel.set_parent` walks ancestors and rejects self-parenting or descendant cycles with `xdg_toplevel::ERR_INVALID_PARENT`.
- `send_toplevel_configure` emits `zxdg_toplevel_decoration_v1.configure(MODE_SERVER_SIDE)` (if bound), `configure_bounds` (v4+), `wm_capabilities([MAXIMIZE, FULLSCREEN])` (v5+), `xdg_toplevel.configure` (`(0, 0)` for non-fullscreen child dialogs; `(out_w, out_h)` with `MAXIMIZED` or `FULLSCREEN` for root/fullscreen windows, plus `ACTIVATED` when top/unmapped), and `xdg_surface.configure(serial)`.
- First non-null buffer commit maps the toplevel, emits `wl_surface.enter` for bound outputs, pushes it onto `window_stack`, and reconciles keyboard/clipboard/IME focus; null buffer commit unmaps and resets configure state. `activate_window` raises the window, dismisses popups, and reconciles focus; `close_window` sends `xdg_toplevel.close`.
- `xdg_surface.get_popup` rejects self-parented (`parent_xdg_id == xdg_id`) and role-less parent `xdg_surface`s with `xdg_wm_base::ERR_INVALID_POPUP_PARENT`, and `xdg_surface_global_geo_origin` caps recursion at depth 16. `PositionerState::compute_rect` places popups in output space and applies X then Y constraint adjustments (`FLIP` → `SLIDE` → `RESIZE`), translating back relative to parent window geometry. `xdg_popup.reposition` emits `repositioned(token)` (v3+) + `configure`; `xdg_popup.grab` pushes onto `popup_grabs`, and `dismiss_all_popups` sends `popup_done` top-to-bottom. `xdg_popup.destroy` enforces `ERR_NOT_THE_TOPMOST_POPUP`.

### Seat input, keymap, IME, and clipboard

- Binding `wl_seat` advertises `POINTER | KEYBOARD | TOUCH` and name `"seat0"`. `wl_seat.get_keyboard` creates a fresh NUL-terminated sealed `memfd` containing `EVDEV_US_KEYMAP`, sends `keymap(XKB_V1, fd, size)` and `repeat_info(25, 400)` (v4+), and immediately sends `enter` + `modifiers` if focused.
- Pointer motion clamps to `[0, logical_w - 1] × [0, logical_h - 1]`, restores `cursor_visible`, hit-tests layers back-to-front respecting `input_region`, and sends `leave`/`enter`/`motion` + `frame` (v5+). `wl_pointer.set_cursor` ignores requests from clients without `pointer_focus`. `pointer_button` and `touch_down` walk `subsurface_parent` (up to 32 hops) so clicking or touching a popup's subsurface keeps the grab alive while pressing outside dismisses grabbed popups; `pointer_button` and `pointer_axis`/`pointer_axis_frame` auto-enter on focus mismatch/absence. `pointer_axis_frame` (with `pointer_axis` delegating for single-axis callers) skips zero/non-finite axes, emits `axis_source` once when valid (v5+), per-axis `axis_value120` (v8) or `axis_discrete` (v5–7) and `axis`, and a single `frame` (v5+); `pointer_axis_stop` emits `axis_source` (if valid), `axis_stop` for stopped axes, and `frame` on v5+ pointers without auto-entering when unfocused.
- `zwp_text_input_v3` double-buffers `enable`/`disable`/`surrounding_text`/`cursor_rect` per `commit` (incrementing `commit_serial`), tracks focus via `sync_text_input_focus`, and deduplicates `DisplaySink::on_ime_state`. `ime_commit_or_fallback` uses `zwp_text_input_v3` when active with `mods_mask == 0` and text is not lone `\n`/`\r`, otherwise synthesizes `wl_keyboard` modifier + ASCII key presses via `ascii_char_to_evdev`. `ime_delete_surrounding_or_fallback` sends `delete_surrounding_text` and optimistically mutates cached `surrounding_text`/`surrounding_cursor` only when an active text-input has non-empty `surrounding_text` yielding a non-zero UTF-8 deletion span, and otherwise falls back to synthesizing at most 64 `KEY_BACKSPACE` and 64 `KEY_DELETE` press/release pairs.
- `wl_data_device_manager` v3 enforces keyboard focus on `set_selection` (unfocused clients receive `cancelled`), offers server-allocated `wl_data_offer` IDs, and bridges clipboard I/O off the state lock:
  - **Host → guest**: `set_host_clipboard` truncates to 1 MiB, deduplicates identical active host text without bumping `host_clipboard_epoch`, and revokes stale offers on update/clear (`None`). `wl_data_offer.receive` writes synchronously via `try_write_clipboard_now` (with `SIGPIPE` blocked) and spawns detached `"appine-clip-tx"` (`2 s` timeout) only if `EAGAIN` leaves remaining bytes.
  - **Guest → host**: `set_selection` prefers `text/plain;charset=utf-8` > `UTF8_STRING` > `TEXT` > `text/plain`, sends `wl_data_source.send` with a non-blocking host pipe, and spawns detached `"appine-clip-rx"` (1 MiB / 2 s cap, checking `stopped` and `guest_clipboard_gen`) to call `DisplaySink::on_guest_clipboard`.
  - **Guest → guest**: Focus switches advertise the active selection; `wl_data_offer.receive` forwards `wl_data_source.send(mime, fd)` directly to the source client. `start_drag` immediately emits `wl_data_source.cancelled`.

## Dependencies (inbound / outbound)

### Inbound

- `android/native` (`hosts/android/src/display.rs` wraps `Compositor` in `AndroidDisplay`, implements `DisplaySink`, drives `snapshot`, `mark_layer_uploaded`, `report_shm_error`, `on_vsync`, and input/IME/clipboard forwarding).
- `harness/cli` (`hosts/cli/tests/wayland.rs` and `hosts/cli/tests/wayland_apps.rs` run guest Wayland integration tests against `Compositor`).
- `harness` (`tests/wlcs/integration/` wraps `Compositor` in the `libappine_wlcs.so` `cdylib` adapter for `scripts/wlcs` conformance testing).

### Outbound

- `kernel/unix` (`appine_kernel::display::{DisplayBackend, DisplayConnection, HostFd, HostMessage}`, `appine_kernel::errno::Errno`).
- `hal` (`appine_hal::{set_thread_name, eventfd_nonblock, pipe_nonblock, page_size, fstat, pread, unmap, read, write, lseek}`).
- `libc` (host `mmap`, `memfd_create`, `fcntl(F_GET_SEALS/F_ADD_SEALS)`, `poll`, `read`, `write`, `pthread_sigmask(SIGPIPE)`, `POLL*` flags).

## Invariants and gotchas

- **Lock ordering & BKL isolation**: `DisplayBackend::accept` and `DisplayConnection` methods acquire only leaf locks (`pending_accepts`, `ClientTransport::inner`, `WorkerWake::state`) and never lock `CompositorState` or call `DisplaySink`. Strict lock hierarchy: `Compositor::worker` → `pending_accepts` → `CompositorInner::state` → `ClientTransport::inner` → (released before) `WorkerWake` / eventfd signal. `deliver_effects` always runs after dropping `CompositorState`.
- **`SIGPIPE` blocking**: Android ART does not ignore `SIGPIPE`; `block_sigpipe_on_thread()` is invoked on `appine-wayland` startup and on every host clipboard write path.
- **16 KiB host page alignment & `SIGBUS` defense**: Sealed `wl_shm` mappings align to `appine_hal::page_size()`, and unsealed fds always go through `fstat` + `pread` so a guest `ftruncate` can never raise `SIGBUS` in the host process.
- **Server-allocated object IDs**: IDs `>= 0xff00_0000` (`wl_data_offer`) must never emit `wl_display.delete_id`.
- **Single-active-root presentation**: Only the topmost root toplevel and its same-client dialogs/popups appear in `SceneSnapshot`, `hit_test`, and `on_vsync`; background root windows stay tracked in `window_stack` with their frame callbacks paused until activated.
- **Bounded transport queues, error truncation, and worker caps**: `ClientTransport` enforces `EAGAIN` backpressure on `c2s` (`256 KiB` / `128` fds) and resets stalled clients exceeding `s2c` caps (`4 MiB` / `8192` msgs / `256` fds); `poll_clients` disconnects clients accumulating `> 128` unconsumed `rx_fds`; detached clipboard helper threads (`appine-clip-tx`/`appine-clip-rx`) are capped at `16`; `wl_display.error` messages truncate at `4096` UTF-8 bytes; damage vectors collapse to a bounding box at `256` rects and `wl_region` collapses at `2048` rects; `WireEncoder::finish()` checks `len <= u16::MAX` and alignment via `debug_assert!` while `peek_message` enforces `HEADER_SIZE = 8`, `MAX_MESSAGE_SIZE = 65_532`, and 4-byte alignment at runtime.
- **Stubbed drag-and-drop and `xdg_wm_base.ping`**: `wl_data_device.start_drag` always sends `cancelled`; `xdg_wm_base.pong` is a no-op and `ping` is never emitted.

## Confirmed bugs / technical debt

- **Ignored `wl_surface.offset` and unapplied `buffer_transform`**: `wl_surface.offset` (and v<5 `attach` offsets) is stored only in pending/cached state and ignored on commit; `buffer_transform` is forwarded to `SceneLayer` without adjusting layout, damage transforms, or `SceneSnapshot::render_rgba`.
- **Minor protocol validation omissions**: `PositionerState::is_valid()` accepts omitted `set_anchor_rect`; `xdg_positioner.set_reactive` popups are never re-configured on output resize or parent commit; `xdg_toplevel.destroy` omits `ERR_ORPHANED` / child-popup checks; `xdg_surface.set_window_geometry` omits `ERR_NOT_CONSTRUCTED`.

## Open questions

- None currently recorded.
