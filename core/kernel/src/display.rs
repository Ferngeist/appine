//! Host display backend traits for kernel-native Wayland bridging (`/run/appine/wayland-0`).
//!
//! Parallels [`crate::gpu`] and [`crate::audio`]: no guest pointer or BKL-bound `Rc` ever crosses
//! this trait boundary. All [`DisplayBackend`] and [`DisplayConnection`] methods may be called
//! while holding the BKL, so implementations must hold only short leaf mutexes and must never
//! block on UI, EGL, or compositor work.

use std::os::fd::OwnedFd;
use std::sync::Arc;

use crate::errno::Errno;

/// Host file descriptor transferred across the kernel ↔ display backend `SCM_RIGHTS` boundary.
#[derive(Debug)]
pub enum HostFd {
    /// Duplicated host backing fd of a guest memfd or regular file (used by `wl_shm` pools and
    /// read-only XKB keymap memfds).
    Memfd(OwnedFd),
    /// Non-blocking host pipe end (host write end for guest paste, or host pipe write end handed
    /// to guest for copy).
    Pipe(OwnedFd),
}

/// Payload bytes and translated host file descriptors dequeued from a [`DisplayConnection`].
#[derive(Debug, Default)]
pub struct HostMessage {
    pub data: Vec<u8>,
    pub fds: Vec<HostFd>,
}

/// Host-agnostic display compositor backend bound at `/run/appine/wayland-0`.
pub trait DisplayBackend: Send + Sync {
    /// Called when a guest process connects to `/run/appine/wayland-0`.
    ///
    /// Must not block on UI or EGL work; returns a per-client stream handle immediately.
    fn accept(
        &self,
        peer_uid: u32,
        peer_gid: u32,
        peer_pid: i32,
    ) -> Result<Arc<dyn DisplayConnection>, Errno>;

    /// Called outside the BKL during `Machine::kill_all` / `shutdown` / `Drop` after all guest
    /// threads have exited, disconnecting clients and stopping compositor threads.
    fn shutdown(&self);
}

/// One connected guest client stream bridged to a host [`DisplayBackend`].
pub trait DisplayConnection: Send + Sync {
    /// Enqueues bytes and translated fds from guest `sendmsg()` / `write()`.
    ///
    /// Implementations take `fds` (e.g. `std::mem::take(fds)`) only when returning `Ok(_)`. On
    /// `Err(Errno::EAGAIN)` or other errors, `fds` must remain intact so blocking callers can
    /// retry without duplicating descriptors or re-bridging pipes.
    ///
    /// Returns bytes accepted, `Err(Errno::EAGAIN)` when the host queue is full, or
    /// `Err(Errno::EPIPE)` when the peer has closed.
    fn send(&self, data: &[u8], fds: &mut Vec<HostFd>) -> Result<usize, Errno>;

    /// Dequeues up to `max_bytes` and at most `max_fds` associated fds for guest `recvmsg()` /
    /// `read()`.
    ///
    /// Returns `Err(Errno::EAGAIN)` when empty and the peer is still open, `Ok(HostMessage::default())`
    /// on peer EOF, or `Err(Errno::ECONNRESET)` if the peer reset the connection.
    fn recv(&self, max_bytes: usize, max_fds: usize) -> Result<HostMessage, Errno>;

    /// Current poll readiness bitmask (`POLLIN`/`POLLRDNORM`/`POLLOUT`/`POLLWRNORM`/`POLLHUP`/
    /// `POLLRDHUP`/`POLLERR`).
    fn readiness(&self) -> i16;

    /// Queued unread payload bytes for `FIONREAD` (defaults to 0).
    fn unread(&self) -> usize {
        0
    }

    /// Non-blocking host eventfd signaled whenever readiness changes (data arrived, buffer space
    /// freed, EOF).
    fn wake_raw_fd(&self) -> Option<i32>;

    /// Drains the wake eventfd before sleeping in `poll`/`epoll` or blocking `send`/`recv`.
    ///
    /// Returns `true` if a pending wakeup counter was drained so callers re-check readiness and
    /// edge generations without losing wakeups between scan and sleep.
    fn drain_wake(&self) -> bool;

    /// Monotonic readiness generation counters `[in_gen, out_gen]` for edge-triggered `epoll`
    /// (`arrivals()`).
    fn wake_gen(&self) -> [u64; 2];

    /// Called on guest `shutdown(SHUT_RD / SHUT_WR / SHUT_RDWR)`.
    fn shutdown_dir(&self, read: bool, write: bool);

    /// Called when the last guest reference to the client socket drops (including `close` and
    /// `SIGKILL` teardown).
    fn close(&self);
}
