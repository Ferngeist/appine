//! A host bridge into one service's private in-process TCP listener.
//!
//! Service workloads run with [`Kernel::private_inet`]: a guest `AF_INET` socket is an in-process
//! [`crate::unix::UnixSocket`], never a host socket. This module wires one end of a host
//! socketpair to such a listener so the host can own the Android loopback listener and relay.
//!
//! The bridge runs on one thread: the guest socket's channels are touched only while holding the
//! BKL, and the host descriptor is polled without it. Half-close is preserved in both directions:
//! EOF from the host sets the guest write channel's EOF, and EOF from the guest shuts down only
//! the host's write side.

use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use crate::cell::RefCell;
use crate::errno::Errno;
use crate::kernel::{Kernel, Shared, request_wake_object, wake};
use crate::net::{AF_INET, SOCK_STREAM, Socket};
use crate::nsproxy::INIT_NET_NS;
use crate::unix::{Link, Name, Packet, Ucred, UnixSocket, inet_addr};

const BUFFER: usize = 32 * 1024;
/// Client uid/gid reported by `SO_PEERCRED` on the guest's accepted socket.
const BRIDGE_UID: u32 = 65534;
const POLL_MS: i32 = 5;

/// Whether a private loopback TCP listener is currently bound on `port` (no connection is made).
pub(crate) fn listening(k: &Kernel, port: u16) -> bool {
    if port == 0 {
        return false;
    }
    k.unix
        .lookup(&Name::Inet(INIT_NET_NS, SOCK_STREAM, AF_INET, port))
        .is_some_and(|socket| {
            matches!(
                &*socket.borrow(),
                Socket::Unix(u) if u.inet_family == Some(AF_INET) && matches!(u.link, Link::Listening { .. })
            )
        })
}

/// Connects one in-process stream to the private listener on `127.0.0.1:port`, without leaving a
/// host socket behind.
fn connect(k: &mut Kernel, port: u16) -> Result<Rc<RefCell<Socket>>, Errno> {
    if port == 0 {
        return Err(Errno::ECONNREFUSED);
    }
    let socket = Rc::new(RefCell::new(Socket::Unix(UnixSocket::new(SOCK_STREAM))));
    {
        let mut state = socket.borrow_mut();
        let Socket::Unix(client) = &mut *state else {
            unreachable!()
        };
        client.inet_family = Some(AF_INET);
    }
    let local = k
        .unix
        .bind_inet(INIT_NET_NS, SOCK_STREAM, AF_INET, 0, false, &socket)
        .ok_or(Errno::EADDRINUSE)?;
    {
        let mut state = socket.borrow_mut();
        let Socket::Unix(client) = &mut *state else {
            unreachable!()
        };
        *client.addr.borrow_mut() = inet_addr(AF_INET, local, true);
    }
    let target = k
        .unix
        .lookup(&Name::Inet(INIT_NET_NS, SOCK_STREAM, AF_INET, port))
        .ok_or(Errno::ECONNREFUSED)?;
    {
        let mut state = target.borrow_mut();
        let Socket::Unix(server) = &mut *state else {
            return Err(Errno::ECONNREFUSED);
        };
        let Link::Listening {
            backlog,
            pending,
            cred,
        } = &mut server.link
        else {
            return Err(Errno::ECONNREFUSED);
        };
        if pending.len() > *backlog {
            return Err(Errno::ECONNRESET);
        }
        let (end, own) = {
            let mut state = socket.borrow_mut();
            let Socket::Unix(client) = &mut *state else {
                unreachable!()
            };
            (
                client.connect_stream(
                    &server.addr,
                    server.inet_family,
                    cred.clone(),
                    Ucred::of(0, BRIDGE_UID, BRIDGE_UID),
                ),
                wake::of(&client.rx),
            )
        };
        pending.push_back(Rc::new(RefCell::new(Socket::Unix(end))));
        server.connections += 1;
        request_wake_object(wake::of(&server.rx));
        request_wake_object(own);
    }
    Ok(socket)
}

/// Runs a full-duplex relay between `fd` and the private listener until both directions end.
/// The host owns `fd`; this closes it.
pub(crate) fn relay(shared: &Shared, fd: OwnedFd, port: u16) {
    let socket = {
        let mut k = shared.lock();
        match connect(&mut k, port) {
            Ok(socket) => socket,
            Err(_) => return,
        }
    };
    let (rx, tx) = {
        let state = socket.borrow();
        let Socket::Unix(client) = &*state else {
            return;
        };
        let Link::Stream { rx, tx, .. } = &client.link else {
            return;
        };
        (rx.clone(), tx.clone())
    };
    let raw = fd.as_raw_fd();
    set_nonblocking(raw);
    let mut buffer = [0u8; BUFFER];
    let mut host_read_eof = false;
    let mut host_write_shut = false;
    let mut broken = false;
    loop {
        // Guest -> host: take everything currently queued, then write it out.
        loop {
            let mut read = 0usize;
            let eof: bool;
            let reset: bool;
            {
                let _kernel = shared.lock();
                let mut channel = rx.borrow_mut();
                if !channel.packets.is_empty() {
                    let received = channel.read_stream(BUFFER, false, false);
                    let len = received.data.len();
                    buffer[..len].copy_from_slice(&received.data);
                    read = len;
                }
                eof = channel.eof && channel.bytes == 0;
                reset = channel.take_reset();
            }
            if reset {
                broken = true;
                break;
            }
            if read != 0 && !write_all(raw, &buffer[..read]) {
                broken = true;
                break;
            }
            if eof {
                if !host_write_shut {
                    shutdown_write(raw);
                    host_write_shut = true;
                }
                break;
            }
            if read < BUFFER {
                break;
            }
        }
        if broken {
            break;
        }
        // Host -> guest.
        if !host_read_eof {
            let (space, closed) = {
                let _kernel = shared.lock();
                let channel = tx.borrow();
                (
                    crate::unix::CAPACITY.saturating_sub(channel.bytes),
                    channel.closed,
                )
            };
            if closed {
                host_read_eof = true;
                shutdown_read(raw);
            } else if space != 0 {
                match read_host(raw, &mut buffer[..space.min(BUFFER)]) {
                    HostRead::Data(len) => {
                        let _kernel = shared.lock();
                        let mut channel = tx.borrow_mut();
                        channel.push(Packet {
                            data: buffer[..len].to_vec(),
                            off: 0,
                            fds: Vec::new(),
                            cred: Ucred::of(0, BRIDGE_UID, BRIDGE_UID),
                            from: Vec::new(),
                            time: None,
                            outq: None,
                        });
                    }
                    HostRead::Eof | HostRead::Closed => {
                        host_read_eof = true;
                        let _kernel = shared.lock();
                        let mut channel = tx.borrow_mut();
                        if !channel.eof {
                            channel.eof = true;
                            request_wake_object(wake::of_value(&*channel));
                        }
                    }
                    HostRead::WouldBlock => {}
                    HostRead::Error => break,
                }
            }
        }
        if host_read_eof && host_write_shut {
            break;
        }
        let events = if host_read_eof { 0 } else { libc::POLLIN };
        let mut poll = libc::pollfd {
            fd: raw,
            events,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut poll, 1, POLL_MS) };
        if result < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
        if poll.revents & libc::POLLNVAL != 0 {
            break;
        }
        if poll.revents & (libc::POLLHUP | libc::POLLERR) != 0 && poll.revents & libc::POLLIN == 0 {
            // No more host input can arrive; the guest may still have data to flush.
            if !host_read_eof {
                host_read_eof = true;
                let _kernel = shared.lock();
                let mut channel = tx.borrow_mut();
                if !channel.eof {
                    channel.eof = true;
                    request_wake_object(wake::of_value(&*channel));
                }
            }
        }
    }
    // Dropping the guest end closes both directions and wakes the service.
    drop(socket);
    unsafe {
        libc::shutdown(raw, libc::SHUT_RDWR);
    }
    drop(fd);
}

fn set_nonblocking(fd: i32) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn shutdown_write(fd: i32) {
    unsafe {
        libc::shutdown(fd, libc::SHUT_WR);
    }
}

fn shutdown_read(fd: i32) {
    unsafe {
        libc::shutdown(fd, libc::SHUT_RD);
    }
}

enum HostRead {
    Data(usize),
    Eof,
    Closed,
    WouldBlock,
    Error,
}

fn read_host(fd: i32, buffer: &mut [u8]) -> HostRead {
    loop {
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read > 0 {
            return HostRead::Data(read as usize);
        }
        if read == 0 {
            return HostRead::Eof;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return HostRead::WouldBlock,
            Some(libc::ECONNRESET) | Some(libc::EPIPE) => return HostRead::Closed,
            _ => return HostRead::Error,
        }
    }
}

fn write_all(fd: i32, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if written > 0 {
            data = &data[written as usize..];
            continue;
        }
        if written < 0 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    let mut poll = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    unsafe { libc::poll(&mut poll, 1, POLL_MS) };
                    continue;
                }
                _ => return false,
            }
        }
        // A socket write of zero bytes would spin.
        return false;
    }
    true
}
