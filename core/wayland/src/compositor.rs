//! Public Wayland [`Compositor`] facade implementing [`DisplayBackend`] with an off-BKL worker
//! thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use appine_kernel::display::{DisplayBackend, DisplayConnection};
use appine_kernel::errno::Errno;

use crate::scene::{DisplaySink, OutputConfig, SceneSnapshot, WindowSummary};
use crate::state::{CompositorEffects, CompositorState};
use crate::transport::{ClientTransport, WorkerWake, lock_unpoisoned};

struct CompositorInner {
    state: Mutex<CompositorState>,
    pending_accepts: Mutex<Vec<Arc<ClientTransport>>>,
    next_client_id: AtomicU64,
    stopped: AtomicBool,
    worker_wake: Arc<WorkerWake>,
    sink: Arc<dyn DisplaySink>,
}

impl CompositorInner {
    fn deliver_effects(&self, effects: CompositorEffects) {
        if let Some((windows, active_id)) = effects.windows_changed {
            self.sink.on_windows_changed(windows, active_id);
        }
        if effects.request_frame {
            self.sink.request_frame();
        }
    }

    fn process_once(&self) {
        let accepted = {
            let mut q = lock_unpoisoned(&self.pending_accepts);
            std::mem::take(&mut *q)
        };
        let effects = {
            let mut state = lock_unpoisoned(&self.state);
            for transport in accepted {
                state.register_client(transport);
            }
            state.poll_clients()
        };
        self.deliver_effects(effects);
    }
}

/// Pure-Rust Wayland compositor implementing [`DisplayBackend`].
///
/// All protocol decoding and state transitions execute on a dedicated `appine-wayland` thread
/// (and host API calls), completely isolated from the kernel BKL.
pub struct Compositor {
    inner: Arc<CompositorInner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Compositor {
    /// Creates a compositor with the given virtual output configuration and host [`DisplaySink`],
    /// spawning the off-BKL `appine-wayland` worker thread.
    pub fn new(output: OutputConfig, sink: Arc<dyn DisplaySink>) -> Arc<Self> {
        let worker_wake = WorkerWake::new();
        let inner = Arc::new(CompositorInner {
            state: Mutex::new(CompositorState::new(output)),
            pending_accepts: Mutex::new(Vec::new()),
            next_client_id: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
            worker_wake: Arc::clone(&worker_wake),
            sink,
        });

        let thread_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("appine-wayland".to_owned())
            .spawn(move || {
                appine_hal::set_thread_name("appine-wayland");
                loop {
                    thread_inner.process_once();
                    if !thread_inner.worker_wake.wait() {
                        // Drain any final events queued before shutdown.
                        thread_inner.process_once();
                        break;
                    }
                }
            })
            .expect("failed to spawn appine-wayland thread");

        Arc::new(Self {
            inner,
            worker: Mutex::new(Some(handle)),
        })
    }

    /// Updates virtual output dimensions and fractional scale, sending updated `wl_output`,
    /// `wp_fractional_scale_v1`, and `xdg_toplevel.configure` events to all clients.
    pub fn set_output(&self, output: OutputConfig) {
        let effects = lock_unpoisoned(&self.inner.state).set_output(output);
        self.inner.deliver_effects(effects);
    }

    /// Captures an immutable snapshot of all currently visible committed layers in back-to-front
    /// order.
    pub fn snapshot(&self) -> SceneSnapshot {
        lock_unpoisoned(&self.inner.state).snapshot()
    }

    /// Marks every layer in `snapshot` as uploaded: clears pending damage for surfaces whose
    /// generation still matches and emits `wl_buffer.release` for each layer's buffer.
    pub fn release_snapshot_buffers(&self, snapshot: &SceneSnapshot) {
        let mut state = lock_unpoisoned(&self.inner.state);
        for layer in &snapshot.layers {
            state.mark_layer_uploaded(
                layer.surface_uid,
                layer.buffer_generation,
                layer.buffer.release_token(),
            );
        }
    }

    /// Marks one specific layer as uploaded (clears its damage if generation matches and emits
    /// `wl_buffer.release`).
    pub fn mark_layer_uploaded(
        &self,
        surface_uid: u64,
        buffer_generation: u64,
        token: &crate::shm::BufferReleaseToken,
    ) {
        lock_unpoisoned(&self.inner.state).mark_layer_uploaded(
            surface_uid,
            buffer_generation,
            token,
        );
    }

    /// Disconnects the client owning `token` with `WL_SHM_ERROR_INVALID_FD` (called when a
    /// host renderer encounters a truncated unsealed `wl_shm` backing file).
    pub fn report_shm_error(&self, token: &crate::shm::BufferReleaseToken, reason: &str) {
        let effects = lock_unpoisoned(&self.inner.state).report_shm_error(token, reason);
        self.inner.deliver_effects(effects);
    }

    /// Delivers `wl_surface.frame` callbacks to all mapped surfaces waiting for the next VSync.
    pub fn on_vsync(&self, timestamp_ms: u32) {
        lock_unpoisoned(&self.inner.state).on_vsync(timestamp_ms);
    }

    /// Returns the list of currently mapped `xdg_toplevel` windows.
    pub fn windows(&self) -> Vec<WindowSummary> {
        lock_unpoisoned(&self.inner.state).window_summaries().0
    }

    /// Brings the specified window to the front of the focus stack and activates it.
    pub fn activate_window(&self, window_id: u64) {
        let effects = lock_unpoisoned(&self.inner.state).activate_window(window_id);
        self.inner.deliver_effects(effects);
    }

    /// Sends `xdg_toplevel.close` to the specified window.
    pub fn close_window(&self, window_id: u64) {
        lock_unpoisoned(&self.inner.state).close_window(window_id);
    }

    /// Injects pointer movement in logical output coordinates.
    pub fn pointer_motion(&self, x: f64, y: f64, time_ms: u32) {
        let effects = lock_unpoisoned(&self.inner.state).pointer_motion(x, y, time_ms);
        self.inner.deliver_effects(effects);
    }

    /// Injects a Linux input button event (e.g., `BTN_LEFT = 0x110`, `BTN_RIGHT = 0x111`).
    pub fn pointer_button(&self, button: u32, pressed: bool, time_ms: u32) {
        let effects = lock_unpoisoned(&self.inner.state).pointer_button(button, pressed, time_ms);
        self.inner.deliver_effects(effects);
    }

    /// Injects a pointer scroll axis event (`source`: `wl_pointer::AXIS_SOURCE_*`).
    pub fn pointer_axis(
        &self,
        horizontal: bool,
        value: f64,
        discrete: i32,
        source: u32,
        time_ms: u32,
    ) {
        lock_unpoisoned(&self.inner.state)
            .pointer_axis(horizontal, value, discrete, source, time_ms);
    }

    /// Injects a Linux evdev keyboard key event (scancode without the XKB +8 offset).
    pub fn key(&self, linux_keycode: u32, pressed: bool, time_ms: u32) {
        lock_unpoisoned(&self.inner.state).key(linux_keycode, pressed, time_ms);
    }

    /// Updates XKB keyboard modifier masks on the focused client.
    pub fn modifiers(&self, depressed: u32, latched: u32, locked: u32, group: u32) {
        lock_unpoisoned(&self.inner.state).modifiers(depressed, latched, locked, group);
    }

    /// Injects a direct multi-touch down event in logical output coordinates.
    pub fn touch_down(&self, id: i32, x: f64, y: f64, time_ms: u32) {
        let effects = lock_unpoisoned(&self.inner.state).touch_down(id, x, y, time_ms);
        self.inner.deliver_effects(effects);
    }

    /// Injects a direct multi-touch motion event in logical output coordinates.
    pub fn touch_motion(&self, id: i32, x: f64, y: f64, time_ms: u32) {
        lock_unpoisoned(&self.inner.state).touch_motion(id, x, y, time_ms);
    }

    /// Injects a direct multi-touch up event.
    pub fn touch_up(&self, id: i32, time_ms: u32) {
        lock_unpoisoned(&self.inner.state).touch_up(id, time_ms);
    }

    /// Ends the current touch frame (`wl_touch.frame`).
    pub fn touch_frame(&self) {
        lock_unpoisoned(&self.inner.state).touch_frame();
    }

    /// Cancels all active direct touch sequences (`wl_touch.cancel`).
    pub fn touch_cancel(&self) {
        lock_unpoisoned(&self.inner.state).touch_cancel();
    }

    /// Synchronously drains all queued client requests (helpful for deterministic headless tests).
    pub fn flush(&self) {
        self.inner.process_once();
    }

    /// Stops the compositor worker thread and disconnects all clients. Idempotent.
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.worker_wake.stop();
        if let Some(handle) = lock_unpoisoned(&self.worker).take() {
            let _ = handle.join();
        }
        let leftover = {
            let mut q = lock_unpoisoned(&self.inner.pending_accepts);
            std::mem::take(&mut *q)
        };
        for t in leftover {
            t.close_from_server(false);
        }
        lock_unpoisoned(&self.inner.state).shutdown_all_clients();
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.stop();
    }
}

impl DisplayBackend for Compositor {
    fn accept(
        &self,
        _peer_uid: u32,
        _peer_gid: u32,
        _peer_pid: i32,
    ) -> Result<Arc<dyn DisplayConnection>, Errno> {
        if self.inner.stopped.load(Ordering::Acquire) {
            return Err(Errno::ECONNREFUSED);
        }
        let client_id = self.inner.next_client_id.fetch_add(1, Ordering::Relaxed);
        let transport = ClientTransport::new(client_id, Arc::clone(&self.inner.worker_wake))?;
        lock_unpoisoned(&self.inner.pending_accepts).push(Arc::clone(&transport));
        self.inner.worker_wake.notify();
        Ok(transport)
    }

    fn shutdown(&self) {
        self.stop();
    }
}
