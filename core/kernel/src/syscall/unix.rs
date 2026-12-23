//! AF_UNIX socket syscalls (the data structures are in [`crate::unix`]).
//!
//! [`super::net`] passes calls here when it finds the socket is AF_UNIX. Blocking operations use
//! [`Cx::wait_objects`] to wait for other threads to change a channel's state (they all request a
//! wake of that channel, see [`UnixSocket::wake_objects`]); they can be interrupted by signals and
//! time out according to `SO_RCVTIMEO`/`SO_SNDTIMEO`.

use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::fs::{AT_FDCWD, create_parent_at, lookup_at};
use super::net::{Message, SocketRef, epipe, timeval};
use crate::cell::RefCell;
use crate::cred::cap;
use crate::errno::Errno;
use crate::fd::FileRef;
use crate::kernel::{Cx, Kernel, request_wake_object, wake};
use crate::net::{
    AF_INET, AF_INET6, AF_UNIX, SO_PASSPIDFD, SO_PEERPIDFD, SOCK_DGRAM, SOCK_RAW, SOCK_STREAM,
    Socket,
};
use crate::unix::{
    ChannelRef, Link, Name, Packet, Pass, Received, SO_TIMESTAMP_NEW, SO_TIMESTAMP_OLD,
    SO_TIMESTAMPNS_NEW, SO_TIMESTAMPNS_OLD, SOCK_SEQPACKET, SOCKADDR_UN_LEN, SenderState,
    SendingRights, Tstamp, Ucred, UnixSocket, dgram_max_len, inet_addr, stream_chunk_limit,
    unnamed,
};
use crate::vfs::Node;
use crate::vfs::store::mode;

const SOL_SOCKET: i32 = 1;
const SOL_IP: i32 = 0;
const SOL_IPV6: i32 = 41;
const IP_RECVERR: i32 = 11;
const IPPROTO_IPV6: i32 = 41;
const IPV6_RECVERR: i32 = 25;
const IPV6_V6ONLY: i32 = 26;
const SO_TYPE: i32 = 3;
const SO_ERROR: i32 = 4;
const SO_SNDBUF: i32 = 7;
const SO_PASSCRED: i32 = 16;
const SO_PEERCRED: i32 = 17;
const SO_SNDLOWAT: i32 = 19;
const SO_RCVTIMEO: i32 = 20;
const SO_SNDTIMEO: i32 = 21;
const SO_ACCEPTCONN: i32 = 30;
const SO_SNDBUFFORCE: i32 = 32;
const SO_PROTOCOL: i32 = 38;
const SO_DOMAIN: i32 = 39;

const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
const SCM_PIDFD: i32 = 4;
/// The most open files one message passes (Linux's `SCM_MAX_FD`).
const SCM_MAX_FD: usize = 253;

const MSG_PEEK: u32 = 0x2;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u32 = 0x20;
const MSG_DONTWAIT: u32 = 0x40;
const MSG_WAITALL: u32 = 0x100;

/// The length of a `cmsghdr` (64-bit).
const CMSG_HDR: usize = 16;
/// The upper limit of the listen backlog (`SOMAXCONN`).
const SOMAXCONN: usize = 4096;

const CLOCK_REALTIME: i32 = 0;

// ---- Creating sockets ----

/// Creates an AF_UNIX socket.
pub(super) fn socket(ty: i32, protocol: i32) -> Result<Socket, Errno> {
    Ok(Socket::Unix(UnixSocket::new(socket_type(ty, protocol)?)))
}

/// socketpair(2): two sockets connected to each other.
pub(super) fn pair(cx: &Cx<'_>, ty: i32, protocol: i32) -> Result<(Socket, Socket), Errno> {
    let (mut a, mut b) = UnixSocket::pair(socket_type(ty, protocol)?, cx.ucred());
    let qlen = max_dgram_qlen(cx);
    let cred = cx.cred();
    for s in [&mut a, &mut b] {
        s.set_max_qlen(qlen);
        s.uid = cred.fsuid;
        s.gid = cred.fsgid;
    }
    let net = cx.task.ns.borrow().net.clone();
    if net.host_net.is_some() {
        a.net = Some(net.clone());
        b.net = Some(net);
    }
    Ok((Socket::Unix(a), Socket::Unix(b)))
}

/// `net.unix.max_dgram_qlen` of the caller's network namespace, which a datagram socket takes when
/// created (Linux's `unix_create1`).
pub(super) fn max_dgram_qlen(cx: &Cx<'_>) -> i64 {
    let net = cx.task.ns.borrow().net.clone();
    let conf = &net.devs.borrow().conf;
    crate::netconf::sysctl_read(conf, "unix/max_dgram_qlen")
        .trim()
        .parse()
        .unwrap_or(crate::unix::MAX_DGRAM_QLEN as i64)
}

/// Checks the socket type and protocol and returns the actual type.
fn socket_type(ty: i32, protocol: i32) -> Result<i32, Errno> {
    if protocol != 0 && protocol != AF_UNIX {
        return Err(Errno::EPROTONOSUPPORT);
    }
    match ty {
        SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET => Ok(ty),
        // As on Linux, SOCK_RAW is treated as datagram
        SOCK_RAW => Ok(SOCK_DGRAM),
        _ => Err(Errno::ESOCKTNOSUPPORT),
    }
}

// ---- Names and connections ----

fn inet_family(sock: &SocketRef) -> Option<i32> {
    match &*sock.borrow() {
        Socket::Unix(u) => u.inet_family,
        _ => None,
    }
}

fn inet_port(family: i32, addr: &[u8], binding: bool) -> Result<u16, Errno> {
    let len = if family == AF_INET { 16 } else { 28 };
    if addr.len() < len || addr[..2] != (family as u16).to_le_bytes() {
        return Err(Errno::EINVAL);
    }
    let ip = if family == AF_INET {
        &addr[4..8]
    } else {
        &addr[8..24]
    };
    let loopback = if family == AF_INET {
        ip == [127, 0, 0, 1]
    } else {
        ip == std::net::Ipv6Addr::LOCALHOST.octets()
    };
    // shortcut: only the canonical loopback per family; extend address keys before supporting aliases.
    if !(loopback || binding && ip.iter().all(|&byte| byte == 0)) {
        return Err(if binding {
            Errno::EADDRNOTAVAIL
        } else {
            Errno::ENETUNREACH
        });
    }
    Ok(u16::from_be_bytes([addr[2], addr[3]]))
}

fn inet_is_any(family: i32, addr: &[u8]) -> bool {
    let ip = if family == AF_INET {
        &addr[4..8]
    } else {
        &addr[8..24]
    };
    ip.iter().all(|&byte| byte == 0)
}

fn bind_inet(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    family: i32,
    port: u16,
    wildcard: bool,
) -> Result<(), Errno> {
    let (net_id, ty, ns, dual) = with(sock, |u| {
        (
            u.net_id(),
            u.ty,
            u.net.clone(),
            family == AF_INET6 && wildcard && !u.v6only,
        )
    });
    let ns = ns.unwrap_or_else(|| cx.kr().init_ns.net.clone());
    if port != 0
        && i64::from(port) < ns.devs.borrow().conf.prot_sock
        && !cx.cred().ns_capable(&ns.owner, cap::NET_BIND_SERVICE)
    {
        return Err(Errno::EACCES);
    }
    let port = cx
        .k()
        .unix
        .bind_inet(net_id, ty, family, port, dual, sock)
        .ok_or(Errno::EADDRINUSE)?;
    with(sock, |u| {
        *u.addr.borrow_mut() = inet_addr(family, port, true)
    });
    Ok(())
}

fn autobind_inet(cx: &mut Cx<'_>, sock: &SocketRef, family: i32) -> Result<(), Errno> {
    if with(sock, |u| u.addr.borrow().is_empty()) {
        bind_inet(cx, sock, family, 0, false)?;
    }
    Ok(())
}

pub(super) fn prepare_listen(cx: &mut Cx<'_>, sock: &SocketRef) -> Result<(), Errno> {
    if let Some(family) = inet_family(sock)
        && with(sock, |u| u.ty == SOCK_STREAM)
    {
        autobind_inet(cx, sock, family)?;
    }
    Ok(())
}

pub(super) fn bind(cx: &mut Cx<'_>, sock: &SocketRef, addr: &[u8]) -> Result<(), Errno> {
    if with(sock, |u| !u.addr.borrow().is_empty()) {
        return Err(Errno::EINVAL);
    }
    if let Some(family) = inet_family(sock) {
        let port = inet_port(family, addr, true)?;
        return bind_inet(cx, sock, family, port, inet_is_any(family, addr));
    }
    bind_addr(cx, sock, parse(addr)?)
}

fn bind_addr(cx: &mut Cx<'_>, sock: &SocketRef, addr: Addr<'_>) -> Result<(), Errno> {
    let mut bound = unnamed();
    let (net, ty) = with(sock, |u| (u.net_id(), u.ty));
    match addr {
        Addr::Unnamed => {
            let path = cx.k().unix.autobind(net, ty, sock).ok_or(Errno::ENOSPC)?;
            bound.extend_from_slice(&path);
        }
        Addr::Abstract(p) => {
            if !cx
                .k()
                .unix
                .insert(Name::Abstract(net, ty, p.to_vec()), sock)
            {
                return Err(Errno::EADDRINUSE);
            }
            bound.extend_from_slice(p);
        }
        Addr::Path(p) => {
            // As on Linux, create a socket node in the file system; fail when it already
            // exists. When the path is / or ends with ., it refers to an existing directory
            let key = if let Some(key) = super::fuse::bind_socket(cx, p, sock)? {
                key
            } else {
                let in_use = |e: Errno| {
                    if e == Errno::EEXIST {
                        Errno::EADDRINUSE
                    } else {
                        e
                    }
                };
                let (mnt, dir, name, ovl) = create_parent_at(cx, AT_FDCWD, p).map_err(in_use)?;
                if name == b"." || name == b".." {
                    return Err(Errno::EADDRINUSE);
                }
                let vfs = cx.vfs()?;
                super::fs::reject_trailing_slash(&vfs, (mnt, dir), name, p).map_err(in_use)?;
                let cred = cx.cred();
                let dir_st =
                    super::fs::may_create(&vfs, &cred, (mnt, dir), name).map_err(in_use)?;
                let (uid, gid, perm) = cred.new_owner(&dir_st, 0o777, cx.umask(), false);
                let tmpfs = super::fs::tmpfs_reserve(&vfs, (mnt, dir), 0)?;
                let ino = super::fs::create_in(
                    &vfs,
                    (mnt, dir),
                    name,
                    dir_st.default_acl.as_deref(),
                    || {
                        vfs.store()
                            .mknod(dir, name, mode::S_IFSOCK | perm, 0, uid, gid)
                    },
                    |&ino| ino,
                )
                .map_err(in_use)?;
                super::fs::tmpfs_created(&vfs, tmpfs, 0);
                super::fs::created_events(cx.kr(), (dir, ovl), name, 0);
                ino
            };
            cx.k().unix.insert(Name::Path(key), sock);
            bound.extend_from_slice(p);
            bound.push(0);
        }
    }
    with(sock, |u| *u.addr.borrow_mut() = bound);
    Ok(())
}

/// Linux assigns a reply address before looking up the peer, even if that lookup fails.
fn autobind_if_needed(cx: &mut Cx<'_>, sock: &SocketRef, peer: Option<&[u8]>) -> Result<(), Errno> {
    let needs_name = with(sock, |u| {
        u.addr.borrow().is_empty() && u.receive_queue().borrow().pass.wants_stamp()
    });
    if !needs_name {
        return Ok(());
    }
    if let Some(peer) = peer
        && matches!(parse(peer)?, Addr::Unnamed)
    {
        return Err(Errno::EINVAL);
    }
    bind_addr(cx, sock, Addr::Unnamed)
}

pub(super) fn listen(u: &mut UnixSocket, backlog: i32, cred: Ucred) -> Result<(), Errno> {
    if u.dialing {
        return Err(Errno::EALREADY);
    }
    let backlog = usize::try_from(backlog).map_or(SOMAXCONN, |b| b.min(SOMAXCONN));
    if u.ty == SOCK_DGRAM {
        return Err(Errno::EOPNOTSUPP);
    }
    if u.addr.borrow().is_empty() {
        return Err(Errno::EINVAL);
    }
    match &mut u.link {
        Link::None => {
            u.link = Link::Listening {
                backlog,
                pending: Default::default(),
                cred,
            };
            Ok(())
        }
        // unix_listen: every listen records the credentials again, and a larger backlog wakes the
        // connectors waiting for room
        Link::Listening {
            backlog: b,
            cred: c,
            ..
        } => {
            if backlog > *b {
                request_wake_object(wake::of(&u.rx));
            }
            *b = backlog;
            *c = cred;
            Ok(())
        }
        _ => Err(Errno::EINVAL),
    }
}

pub(super) fn accept(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
) -> Result<(SocketRef, Vec<u8>), Errno> {
    let (timeout, queue) = with(sock, |u| (u.rcvtimeo, u.rx.clone()));
    let deadline = deadline(timeout);
    loop {
        let new = with(sock, |u| match &mut u.link {
            Link::Listening { pending, .. } => Ok(pending.pop_front()),
            _ => Err(Errno::EINVAL),
        })?;
        if let Some(new) = new {
            let pass = with(sock, |u| u.receive_queue().borrow().pass);
            let cred = cx.cred();
            with(&new, |u| {
                u.embryo = false;
                u.uid = cred.fsuid;
                u.gid = cred.fsgid;
                u.receive_queue().borrow_mut().pass = pass;
            });
            cx.k().unix.remove_embryo(&new);
            // Connects waiting for room in the backlog can go on now
            request_wake_object(wake::of(&queue));
            let peer = with(&new, |u| u.peer_name()).unwrap_or_else(unnamed);
            return Ok((new, peer));
        }
        block(cx, nonblock, deadline, &queue)?;
    }
}

type DialResult = Arc<Mutex<Option<Result<(OwnedFd, u64), i32>>>>;

/// Datagrams a guest sent while its first dial was in flight; later ones are dropped, as a full
/// queue would.
const DIAL_QUEUE: usize = 8;

pub(crate) struct PendingDial {
    file: Weak<RefCell<crate::fd::OpenFile>>,
    /// The destination of the connect or first send, as the guest wrote it.
    peer: Vec<u8>,
    /// The guest called connect (a datagram socket then has this peer), rather than sending first.
    connected: bool,
    /// Datagrams to send once the descriptor arrives, each with its destination (empty: the peer).
    queued: Vec<(Vec<u8>, Vec<u8>)>,
    result: DialResult,
    /// [`Kernel::network_epoch`] when the dial started.
    epoch: u64,
}

fn release_host(broker_close: &Option<Arc<dyn Fn(u64) + Send + Sync>>, token: u64) {
    if token != 0
        && let Some(close) = broker_close
    {
        close(token);
    }
}

/// A completed dial moves the guest's private socket onto the host's descriptor in place: the
/// guest keeps its descriptor number, and everything after goes through the host socket code.
pub(crate) fn deliver_dial(k: &mut crate::kernel::Kernel) {
    let epoch = k.network_epoch;
    let broker_close = k.brokered_close.clone();
    k.dial_pending.retain_mut(|pending| {
        let Some(result) = pending
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return true;
        };
        // Answered after network off: the descriptor is dropped, closing it, and the host is
        // told so it can drop its tracked duplicate.
        let result = match result {
            Ok((fd, token)) if pending.epoch == epoch => Ok((fd, token)),
            Ok((fd, token)) => {
                release_host(&broker_close, token);
                drop(fd);
                Err(libc::ENETDOWN)
            }
            Err(error) => Err(error),
        };
        let Some(file) = pending.file.upgrade() else {
            if let Ok((fd, token)) = result {
                release_host(&broker_close, token);
                drop(fd);
            }
            return false;
        };
        let sock = match &file.borrow().kind {
            crate::fd::FileKind::Socket(sock) => sock.clone(),
            _ => unreachable!(),
        };
        let mut shut = None;
        let moved = {
            let mut state = sock.borrow_mut();
            let Socket::Unix(u) = &mut *state else {
                unreachable!()
            };
            u.dialing = false;
            request_wake_object(wake::of(&u.rx));
            match result {
                Ok((fd, token)) if appine_hal::net::adopt(fd.as_raw_fd()).is_ok() => {
                    let mut local = u.addr.borrow().clone();
                    local[4..].fill(0);
                    let raw = fd.into_raw_fd();
                    let mut inet = crate::net::InetSocket::new(raw, u.inet_family.unwrap(), u.ty);
                    inet.broker_local = Some(local);
                    if u.ty == SOCK_STREAM {
                        inet.broker_release = broker_close.clone();
                        inet.broker_token = token;
                        #[cfg(feature = "test-hooks")]
                        {
                            k.broker_probe_fd = Some(raw);
                        }
                    }
                    inet.rcvtimeo = u.rcvtimeo;
                    inet.sndtimeo = u.sndtimeo;
                    let rd_shut = u.rx.borrow().eof;
                    let wr_shut = u.shut_wr;
                    inet.rd_shut = rd_shut;
                    shut = Some((rd_shut, wr_shut));
                    if pending.connected || u.ty == SOCK_STREAM {
                        inet.guest_peer = Some(pending.peer.clone());
                    }
                    inet.sync_fast();
                    k.unix.forget(&sock);
                    k.moved_sockets.retain(|moved| moved.strong_count() > 0);
                    k.moved_sockets.push(Rc::downgrade(&sock));
                    *state = Socket::Inet(inet);
                    true
                }
                Ok((fd, token)) => {
                    release_host(&broker_close, token);
                    drop(fd);
                    u.dial_error.set(libc::EIO);
                    false
                }
                Err(error) => {
                    u.dial_error.set(error);
                    false
                }
            }
        };
        if moved {
            super::poll::watch_host_edges(&file);
            first_datagrams(&sock, pending);
            if let Some((rd, wr)) = shut {
                let state = sock.borrow();
                if let Socket::Inet(inet) = &*state {
                    let how = match (rd, wr) {
                        (true, true) => Some(libc::SHUT_RDWR),
                        (true, false) => Some(libc::SHUT_RD),
                        (false, true) => Some(libc::SHUT_WR),
                        (false, false) => None,
                    };
                    if let Some(how) = how {
                        let _ = appine_hal::net::shutdown(inet.fd, how);
                    }
                }
            }
        }
        false
    });
}

/// Network off: ends every socket moved onto a host descriptor and refuses answers to dials still
/// in flight. Later dials are the host's to refuse while the workspace's switch is off.
pub(crate) fn network_off(k: &mut crate::kernel::Kernel) {
    k.network_epoch += 1;
    for sock in k
        .moved_sockets
        .drain(..)
        .filter_map(|moved| moved.upgrade())
    {
        if let Socket::Inet(s) = &mut *sock.borrow_mut() {
            s.cut = true;
            s.sync_fast();
            // Wakes readers and ends a stream; a datagram socket is stopped by `cut` alone.
            let _ = appine_hal::net::shutdown(s.fd, libc::SHUT_RDWR);
        }
    }
}

/// Records the peer of a connected moved datagram socket, then sends the datagrams queued while
/// its relay dial was in flight.
fn first_datagrams(sock: &SocketRef, pending: &PendingDial) {
    let Socket::Inet(s) = &mut *sock.borrow_mut() else {
        return;
    };
    if s.ty != SOCK_DGRAM {
        return;
    }
    if pending.connected {
        s.peer = Some(pending.peer.clone());
    }
    let mut error = None;
    for (datagram, to) in &pending.queued {
        let destination = if to.is_empty() {
            if !pending.connected {
                continue;
            }
            pending.peer.as_slice()
        } else {
            to.as_slice()
        };
        // A destination that fails validation must not stop valid datagrams queued behind it.
        if !crate::net::ip_of(destination).is_some_and(dialable)
            || (!to.is_empty() && super::net::inet_send_addr(s, to).is_err())
        {
            continue;
        }
        // One datagram the host rejects must not discard the valid ones queued behind it.
        if let Err(e) = super::net::relay_send_frame(s.fd, destination, datagram)
            && error.is_none()
        {
            error = Some(e);
        }
    }
    if let Some(e) = error {
        s.set_pending_err(e);
    }
}

fn wait_dial(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
    ongoing: bool,
) -> Result<(), Errno> {
    let pending = if ongoing {
        Errno::EALREADY
    } else {
        Errno::EINPROGRESS
    };
    if nonblock {
        return Err(pending);
    }
    let (timeout, queue) = with(sock, |u| (u.sndtimeo, u.rx.clone()));
    let deadline = deadline(timeout);
    loop {
        match &*sock.borrow() {
            Socket::Unix(u) if u.dialing => {}
            Socket::Unix(u) => {
                return Err(match u.dial_error.replace(0) {
                    0 => Errno::ECONNABORTED,
                    e => Errno(e),
                });
            }
            Socket::Inet(_) => return Ok(()),
            Socket::Netlink(_) => unreachable!(),
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(pending);
        }
        if cx.interrupted() {
            return Err(if timeout.is_some() {
                Errno::EINTR
            } else {
                Errno::ERESTARTSYS
            });
        }
        cx.wait_objects(deadline, &mut [], wake::FILE, &[wake::of(&queue)])?;
    }
}

#[cfg(test)]
thread_local! {
    /// Lifts the range policy so tests can dial this machine's own addresses.
    static ANY_DESTINATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the host may be asked to reach `ip`: global addresses only ([`crate::net::is_global`]).
pub(super) fn dialable(ip: std::net::IpAddr) -> bool {
    #[cfg(test)]
    if ANY_DESTINATION.get() {
        return !ip.is_loopback() && !ip.is_unspecified();
    }
    crate::net::is_global(ip)
}

/// The public address a private socket's connect or first send should be dialed to by the host:
/// the hook is set, the destination is a global address (the host's own loopback and the networks
/// it sits on are not the guest's to reach), the DNS stub keeps its own path, and the socket is a stream or
/// datagram socket outside any new network namespace.
fn brokered_destination(
    cx: &Cx<'_>,
    sock: &SocketRef,
    addr: &[u8],
) -> Option<(std::net::IpAddr, u16)> {
    let family = inet_family(sock)?;
    cx.kr().brokered_dial.as_ref()?;
    if !matches!(inet_port(family, addr, false), Err(Errno::ENETUNREACH))
        || dns_destination(cx, sock, addr)
    {
        return None;
    }
    let ip = crate::net::ip_of(addr).filter(|&ip| dialable(ip))?;
    with(sock, |u| {
        u.net.is_none() && matches!(u.ty, SOCK_STREAM | SOCK_DGRAM)
    })
    .then(|| (ip, u16::from_be_bytes([addr[2], addr[3]])))
}

/// Asks the host for a descriptor on its own thread: the host call is a Binder transaction, which
/// must not hold the kernel lock. [`deliver_dial`] applies the answer.
fn start_dial(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    file: &FileRef,
    family: i32,
    addr: &[u8],
    connected: bool,
    queued: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<(), Errno> {
    let (ip, port) = brokered_destination(cx, sock, addr).ok_or(Errno::ENETUNREACH)?;
    let dial = cx.kr().brokered_dial.clone().ok_or(Errno::ENETUNREACH)?;
    if cx.kr().dial_pending.len() >= 4 {
        return Err(Errno::EAGAIN);
    }
    let ty = with(sock, |u| u.ty);
    autobind_inet(cx, sock, family)?;
    let result = DialResult::default();
    let complete = result.clone();
    let timers = cx.shared.timers.clone();
    std::thread::Builder::new()
        .name("workspace-brokered-dial".into())
        .spawn(move || {
            let dialed = dial(ty, ip, port);
            *complete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dialed);
            timers.signal();
        })
        .map_err(|_| Errno::EAGAIN)?;
    with(sock, |u| {
        u.dialing = true;
        u.dial_error.set(0);
    });
    let epoch = cx.k().network_epoch;
    cx.k().dial_pending.push(PendingDial {
        file: Rc::downgrade(file),
        peer: addr[..if family == AF_INET { 16 } else { 28 }].to_vec(),
        connected,
        queued,
        result,
        epoch,
    });
    Ok(())
}

/// A datagram socket's first send to a public address (or any send while that dial is in flight)
/// is held for the host's descriptor, and the call returns as a UDP send does. Whether the send
/// was taken.
fn brokered_first_send(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    family: i32,
    data: &[u8],
    addr: &[u8],
) -> Result<bool, Errno> {
    let (ty, v6only) = with(sock, |u| (u.ty, u.v6only));
    let connected_peer = with(sock, |u| match &u.link {
        Link::Dgram { peer_addr, .. } => Some(peer_addr.borrow().clone()),
        _ => None,
    });
    let destination = if !addr.is_empty() {
        addr
    } else {
        connected_peer.as_deref().ok_or(Errno::EDESTADDRREQ)?
    };
    // Linux rejects a datagram over the destination family's maximum before it reaches the host;
    // validate it here so the deferred path does not promise success for something the flush will
    // reject. An IPv4 destination from an AF_INET6 socket (explicitly or IPv4-mapped) caps at IPv4.
    let v4 = destination.starts_with(&(AF_INET as u16).to_le_bytes())
        || (destination.len() >= 24
            && destination.starts_with(&(AF_INET6 as u16).to_le_bytes())
            && destination[8..18].iter().all(|&b| b == 0)
            && destination[18] == 0xff
            && destination[19] == 0xff);
    let limit = if v4 { 65_535 - 20 - 8 } else { 65_535 - 8 };
    if data.len() > limit {
        return Err(Errno::EMSGSIZE);
    }
    super::net::private_inet_send_addr(family, ty, v6only, destination)?;
    if with(sock, |u| u.dialing) {
        if !addr.is_empty() && !crate::net::ip_of(addr).is_some_and(dialable) {
            return Err(Errno::ENETUNREACH);
        }
        let queue = cx.k().dial_pending.iter_mut().find(|p| {
            p.file.upgrade().is_some_and(|f| {
                matches!(&f.borrow().kind, crate::fd::FileKind::Socket(s) if Rc::ptr_eq(s, sock))
            })
        });
        if let Some(pending) = queue.filter(|p| p.queued.len() < DIAL_QUEUE) {
            pending.queued.push((data.to_vec(), addr.to_vec()));
        }
        return Ok(true);
    }
    // A datagram socket connected to a public peer dials for the first time on its first send:
    // the host socket connects to that peer, while this datagram can still name another one.
    let connected = connected_peer.filter(|peer| brokered_destination(cx, sock, peer).is_some());
    if connected.is_some() && !addr.is_empty() && !crate::net::ip_of(addr).is_some_and(dialable) {
        return Err(Errno::ENETUNREACH);
    }
    let peer = match &connected {
        Some(peer) => peer.as_slice(),
        None if !addr.is_empty() && brokered_destination(cx, sock, addr).is_some() => addr,
        None => return Ok(false),
    };
    // shortcut: the open file is found by scanning this process's descriptors, since send has only
    // the socket; pass the file down when more callers need it
    let file = {
        let fds = cx.fds();
        fds.open_fds()
            .into_iter()
            .filter_map(|fd| fds.get(fd).ok())
            .find(|f| matches!(&f.borrow().kind, crate::fd::FileKind::Socket(s) if Rc::ptr_eq(s, sock)))
            .ok_or(Errno::ENETUNREACH)?
    };
    start_dial(
        cx,
        sock,
        &file,
        family,
        peer,
        connected.is_some(),
        vec![(data.to_vec(), addr.to_vec())],
    )?;
    Ok(true)
}

pub(super) fn connect(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    file: &FileRef,
    nonblock: bool,
    addr: &[u8],
) -> Result<(), Errno> {
    if let Some(family) = inet_family(sock)
        && !addr.starts_with(&[0, 0])
    {
        let dgram = with(sock, |u| u.ty == SOCK_DGRAM);
        if with(sock, |u| u.dialing) {
            // shortcut: a connect while the first dial is in flight keeps the first peer, upgrade
            // when a resolver reconnects a datagram socket quickly
            return if dgram {
                Ok(())
            } else {
                wait_dial(cx, sock, nonblock, true)
            };
        }
        if brokered_destination(cx, sock, addr).is_some() {
            if !with(sock, |u| matches!(u.link, Link::None)) {
                return Err(Errno::EISCONN);
            }
            if dgram {
                // A datagram connect only names the peer: the host dial waits for the first send,
                // so a connect-and-close probe (musl's getaddrinfo address sorting) never dials.
                autobind_inet(cx, sock, family)?;
                let peer = addr[..if family == AF_INET { 16 } else { 28 }].to_vec();
                relink_dgram(
                    cx,
                    sock,
                    Link::Dgram {
                        tx: Weak::new(),
                        peer_addr: Rc::new(RefCell::new(peer)),
                    },
                );
                return Ok(());
            }
            start_dial(cx, sock, file, family, addr, true, Vec::new())?;
            return wait_dial(cx, sock, nonblock, false);
        }
        if !dns_destination(cx, sock, addr) {
            inet_port(family, addr, false)?;
        }
        autobind_inet(cx, sock, family)?;
    }
    let (ty, timeout) = with(sock, |u| (u.ty, u.sndtimeo));
    if ty == SOCK_DGRAM && addr.starts_with(&[0, 0]) {
        // AF_UNSPEC disconnects without choosing a local name.
        relink_dgram(cx, sock, Link::None);
        return Ok(());
    }
    autobind_if_needed(cx, sock, Some(addr))?;
    if ty == SOCK_DGRAM {
        return connect_dgram(cx, sock, addr);
    }
    let cred = cx.ucred();
    let deadline = deadline(timeout);
    loop {
        with(sock, |u| match u.link {
            Link::None => Ok(()),
            Link::Listening { .. } => Err(Errno::EINVAL),
            _ => Err(Errno::EISCONN),
        })?;
        let target = find(cx, sock, addr)?;
        if Rc::ptr_eq(&target, sock) {
            return Err(Errno::ECONNREFUSED);
        }
        let queue = {
            let mut t = target.borrow_mut();
            let Socket::Unix(server) = &mut *t else {
                return Err(Errno::ECONNREFUSED);
            };
            if server.ty != ty {
                return Err(Errno::EPROTOTYPE);
            }
            let Link::Listening {
                backlog,
                pending,
                cred: server_cred,
            } = &mut server.link
            else {
                return Err(Errno::ECONNREFUSED);
            };
            // As on Linux, at most backlog + 1 connections wait for accept
            if pending.len() <= *backlog {
                let (end, own) = with(sock, |u| {
                    (
                        u.connect_stream(
                            &server.addr,
                            server.inet_family,
                            server_cred.clone(),
                            cred.clone(),
                        ),
                        wake::of(&u.rx),
                    )
                });
                let embryo = Rc::new(RefCell::new(Socket::Unix(end)));
                pending.push_back(embryo.clone());
                server.connections += 1;
                request_wake_object(wake::of(&server.rx));
                // Connected: threads polling this socket registered its own receive queue
                request_wake_object(own);
                drop(t);
                cx.k().unix.add_embryo(&embryo);
                return Ok(());
            }
            server.rx.clone()
        };
        block(cx, nonblock, deadline, &queue)?;
    }
}

fn connect_dgram(cx: &mut Cx<'_>, sock: &SocketRef, addr: &[u8]) -> Result<(), Errno> {
    if dns_destination(cx, sock, addr) {
        let peer_addr = Rc::new(RefCell::new(addr.to_vec()));
        relink_dgram(
            cx,
            sock,
            Link::Dgram {
                tx: Weak::new(),
                peer_addr,
            },
        );
        return Ok(());
    }
    let target = find(cx, sock, addr)?;
    let own_rx = with(sock, |u| Rc::downgrade(&u.rx));
    let link = match &*target.borrow() {
        // unix_may_send: a peer connected to another socket takes nothing from this one
        Socket::Unix(p) if p.ty == SOCK_DGRAM => match &p.link {
            Link::Dgram { tx, .. } if !Weak::ptr_eq(tx, &own_rx) => return Err(Errno::EPERM),
            _ => Link::Dgram {
                tx: Rc::downgrade(&p.rx),
                peer_addr: p.addr.clone(),
            },
        },
        Socket::Unix(_) => return Err(Errno::EPROTOTYPE),
        _ => return Err(Errno::ECONNREFUSED),
    };
    relink_dgram(cx, sock, link);
    Ok(())
}

/// Replaces a datagram socket's link and releases any purged `SCM_RIGHTS` files after borrows end.
fn relink_dgram(cx: &mut Cx<'_>, sock: &SocketRef, link: Link) {
    let dropped = with(sock, |u| u.set_dgram_link(link));
    if !dropped.is_empty() {
        crate::unix::released(cx.k(), dropped);
    }
}

// ---- Sending and receiving ----

pub(super) fn send(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
    data: &[u8],
    addr: &[u8],
    control: &[u8],
    flags: u32,
) -> Result<usize, Errno> {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    if let Some(family) = inet_family(sock) {
        if !control.is_empty() {
            return Err(Errno::EINVAL);
        }
        let dns = if addr.is_empty() {
            with(sock, |u| {
                matches!(&u.link, Link::Dgram { peer_addr, .. }
                    if crate::net::is_stub(&peer_addr.borrow()))
            })
        } else {
            dns_destination(cx, sock, addr)
        };
        if dns {
            if data.len() > 512 {
                return Err(Errno::EMSGSIZE);
            }
            if with(sock, |u| u.shut_wr) {
                return Err(Errno::EPIPE);
            }
            autobind_inet(cx, sock, family)?;
            let broker = cx.kr().brokered_dns.clone().ok_or(Errno::ENETUNREACH)?;
            return super::net::submit_dns(cx, sock, data, Some(broker));
        }
        if with(sock, |u| u.ty == SOCK_DGRAM) {
            if with(sock, |u| u.shut_wr) {
                return Err(Errno::EPIPE);
            }
            if brokered_first_send(cx, sock, family, data, addr)? {
                return Ok(data.len());
            }
        }
        if !addr.is_empty() && with(sock, |u| u.ty == SOCK_DGRAM) {
            inet_port(family, addr, false)?;
            autobind_inet(cx, sock, family)?;
        }
    }
    let (files, declared) = rights(cx, control)?;
    let mut files = SendingRights::track(cx.k(), files);
    let (ty, timeout) = with(sock, |u| (u.ty, u.sndtimeo));
    let deadline = deadline(timeout);
    if ty == SOCK_DGRAM {
        return send_dgram(cx, sock, nonblock, deadline, data, addr, files, declared);
    }
    if ty == SOCK_SEQPACKET && with(sock, |u| matches!(u.link, Link::Stream { .. })) {
        autobind_if_needed(cx, sock, None)?;
    }
    let outq = with(sock, |u| u.outq.clone());
    // A stream socket takes no destination (unix_stream_sendmsg); seqpacket ignores it
    if ty == SOCK_STREAM && !addr.is_empty() {
        let connected = with(sock, |u| matches!(u.link, Link::Stream { .. }));
        return Err(if connected {
            Errno::EISCONN
        } else {
            Errno::EOPNOTSUPP
        });
    }
    let mut done = 0;
    loop {
        let (tx, stamp) = with(sock, |u| match &u.link {
            Link::Stream { rx, tx, .. } => Ok((tx.clone(), rx.borrow().pass.wants_stamp())),
            _ => Err(Errno::ENOTCONN),
        })?;
        let sndbuf = outq.sndbuf();
        {
            let mut c = tx.borrow_mut();
            if c.eof || c.closed {
                drop(c);
                return if done > 0 {
                    Ok(done)
                } else if ty == SOCK_SEQPACKET {
                    // Linux's unix_seqpacket_sendmsg delegates to unix_dgram_sendmsg, which
                    // returns EPIPE without raising SIGPIPE.
                    Err(Errno::EPIPE)
                } else {
                    Err(epipe(cx, flags))
                };
            }
            if ty == SOCK_SEQPACKET {
                if data.len() > dgram_max_len(sndbuf) {
                    return Err(Errno::EMSGSIZE);
                }
                if outq.has_room() {
                    let cred = packet_cred(cx, declared.as_ref(), stamp || c.pass.wants_stamp());
                    let mut p = packet(cx.k(), &tx, data, files, cred, &outq);
                    p.time = c.tstamp.on.then(realtime);
                    c.push(p);
                    return Ok(data.len());
                }
            } else {
                if data.is_empty() && files.is_none() {
                    return Ok(0);
                }
                // Linux's unix_stream_sendmsg checks sk_wmem_alloc < sk_sndbuf before allocating
                // each chunk of up to min((sk_sndbuf >> 1) - 64, STREAM_MAX_CHUNK) bytes, charging
                // its skb truesize to the sender. Open files go with the first chunk; zero-byte
                // sends carrying SCM_RIGHTS still wait when the send buffer is full.
                if outq.has_room() {
                    let n = (data.len() - done).min(stream_chunk_limit(sndbuf));
                    let cred = packet_cred(cx, declared.as_ref(), stamp || c.pass.wants_stamp());
                    c.push(packet(
                        cx.k(),
                        &tx,
                        &data[done..done + n],
                        files.take(),
                        cred,
                        &outq,
                    ));
                    done += n;
                    if done == data.len() {
                        return Ok(done);
                    }
                    continue;
                }
            }
        }
        if let Err(e) = block_on(cx, nonblock, deadline, &[wake::of(&tx), outq.wake_object()]) {
            return if done > 0 { Ok(done) } else { Err(e) };
        }
    }
}

/// Parses sendmsg's control messages, taking out the open files `SCM_RIGHTS` passes and the
/// credentials `SCM_CREDENTIALS` declares (kernel IDs, global pid). Non-`SOL_SOCKET` control
/// messages are skipped after length validation (Linux's `__scm_send`).
fn rights(cx: &Cx<'_>, control: &[u8]) -> Result<(Vec<FileRef>, Option<Ucred>), Errno> {
    let mut files = Vec::new();
    let mut declared = None;
    let mut off = 0;
    while off + CMSG_HDR <= control.len() {
        let h = &control[off..];
        let len = u64::from_le_bytes(h[..8].try_into().unwrap()) as usize;
        let level = i32::from_le_bytes(h[8..12].try_into().unwrap());
        let ty = i32::from_le_bytes(h[12..16].try_into().unwrap());
        if len < CMSG_HDR || len > h.len() {
            return Err(Errno::EINVAL);
        }
        if level != SOL_SOCKET {
            off += len.next_multiple_of(8);
            continue;
        }
        match ty {
            SCM_RIGHTS => {
                let n = (len - CMSG_HDR) / 4;
                if files.len() + n > SCM_MAX_FD {
                    return Err(Errno::EINVAL);
                }
                for fd in h[CMSG_HDR..CMSG_HDR + n * 4].chunks_exact(4) {
                    files.push(cx.fds().get(i32::from_le_bytes(fd.try_into().unwrap()))?);
                }
            }
            SCM_CREDENTIALS => {
                if len != CMSG_HDR + 12 {
                    return Err(Errno::EINVAL);
                }
                let word = |i: usize| {
                    u32::from_le_bytes(
                        h[CMSG_HDR + i * 4..CMSG_HDR + i * 4 + 4]
                            .try_into()
                            .unwrap(),
                    )
                };
                declared = Some(check_creds(cx, word(0) as i32, word(1), word(2))?);
            }
            _ => return Err(Errno::EINVAL),
        }
        off += len.next_multiple_of(8);
    }
    Ok((files, declared))
}

/// The credentials the sender declares in `SCM_CREDENTIALS` (Linux's `scm_check_creds` and
/// `__scm_send`): the IDs must have a mapping in the sender's own namespace (EINVAL); the pid must
/// be the sender's own, or the sender must have CAP_SYS_ADMIN over the owner of its pid namespace;
/// the user ID must be one of its real, effective and saved ones, or it must have CAP_SETUID, and
/// likewise for the group ID (CAP_SETGID), otherwise EPERM; a pid that does not exist is ESRCH.
fn check_creds(cx: &Cx<'_>, pid: i32, uid: u32, gid: u32) -> Result<Ucred, Errno> {
    let c = cx.cred();
    let (Some(kuid), Some(kgid)) = (c.uid_in(uid), c.gid_in(gid)) else {
        return Err(Errno::EINVAL);
    };
    let pid_ok = pid == cx.pid_out(cx.tgid()) || c.ns_capable(&cx.pid_ns().owner, cap::SYS_ADMIN);
    let uid_ok = [c.ruid, c.euid, c.suid].contains(&kuid) || c.capable_here(cap::SETUID);
    let gid_ok = [c.rgid, c.egid, c.sgid].contains(&kgid) || c.capable_here(cap::SETGID);
    if !(pid_ok && uid_ok && gid_ok) {
        return Err(Errno::EPERM);
    }
    let global = cx.pid_in(pid);
    if pid <= 0 {
        return Err(Errno::ESRCH);
    }
    let leader = cx.kr().tasks.get(&global).map_or(global, |task| task.tgid);
    let group = cx.kr().groups.get(&leader).ok_or(Errno::ESRCH)?;
    Ok(Ucred::new(global, group, kuid, kgid))
}

#[allow(clippy::too_many_arguments)]
fn send_dgram(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
    deadline: Option<Instant>,
    data: &[u8],
    addr: &[u8],
    files: Option<Rc<SendingRights>>,
    declared: Option<Ucred>,
) -> Result<usize, Errno> {
    let destination = (!addr.is_empty()).then_some(addr);
    if destination.is_some() || with(sock, |u| matches!(u.link, Link::Dgram { .. })) {
        autobind_if_needed(cx, sock, destination)?;
    }
    let (own_rx, outq, connected, shut_wr) = with(sock, |u| {
        let connected = match &u.link {
            Link::Dgram { tx, .. } => Some(tx.clone()),
            _ => None,
        };
        (Rc::downgrade(&u.rx), u.outq.clone(), connected, u.shut_wr)
    });
    // Datagram sends never raise SIGPIPE (only unix_stream_sendmsg sends it)
    if shut_wr {
        return Err(Errno::EPIPE);
    }
    let rx: ChannelRef = if let Some(tx) = connected.as_ref().filter(|_| addr.is_empty()) {
        let Some(rx) = tx.upgrade() else {
            return Err(disconnect_dead_dgram(cx, sock, tx));
        };
        // unix_may_send: even for a previously connected peer, if it has since connected to a
        // third socket it rejects datagrams from this one
        if !rx.borrow().may_receive_from(&own_rx) {
            return Err(Errno::EPERM);
        }
        rx
    } else if addr.is_empty() {
        return Err(Errno::ENOTCONN);
    } else {
        let target = find(cx, sock, addr)?;
        let t = target.borrow();
        let Socket::Unix(p) = &*t else {
            return Err(Errno::ECONNREFUSED);
        };
        if p.ty != SOCK_DGRAM {
            return Err(Errno::EPROTOTYPE);
        }
        // When the peer is connected to another socket it receives only datagrams from that socket
        if let Link::Dgram { tx, .. } = &p.link
            && !Weak::ptr_eq(tx, &own_rx)
        {
            return Err(Errno::EPERM);
        }
        p.rx.clone()
    };
    if data.len() > dgram_max_len(outq.sndbuf()) {
        return Err(Errno::EMSGSIZE);
    }
    loop {
        // A datagram socket may be sending to itself.
        let stamp = with(sock, |u| u.rx.borrow().pass.wants_stamp());
        {
            let mut c = rx.borrow_mut();
            if c.closed {
                drop(c);
                return Err(match connected.as_ref().filter(|_| addr.is_empty()) {
                    Some(tx) => disconnect_dead_dgram(cx, sock, tx),
                    None => Errno::ECONNREFUSED,
                });
            }
            // The receiver has shut down reading (RCV_SHUTDOWN): EPIPE, without SIGPIPE
            if c.eof {
                return Err(Errno::EPIPE);
            }
            // Room in the sender's send buffer (sk_wmem_alloc < sk_sndbuf) and, unless the
            // receiver is connected back to this socket, below max_dgram_qlen (unix_recvq_full).
            if outq.has_room() && !c.holds_back(&own_rx) {
                let cred = packet_cred(cx, declared.as_ref(), stamp || c.pass.wants_stamp());
                let mut p = packet(cx.k(), &rx, data, files, cred, &outq);
                p.time = c.tstamp.on.then(realtime);
                c.push(p);
                return Ok(data.len());
            }
        }
        block_on(cx, nonblock, deadline, &[wake::of(&rx), outq.wake_object()])?;
    }
}

/// unix_dgram_sendmsg: sending to a dead connected peer disconnects the socket, ECONNREFUSED
/// this time and ENOTCONN from then on.
fn disconnect_dead_dgram(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    tx: &Weak<RefCell<crate::unix::Channel>>,
) -> Errno {
    let dropped = with(sock, |u| {
        if matches!(&u.link, Link::Dgram { tx: t, .. } if Weak::ptr_eq(t, tx)) {
            u.set_dgram_link(Link::None)
        } else {
            Vec::new()
        }
    });
    if !dropped.is_empty() {
        crate::unix::released(cx.k(), dropped);
    }
    Errno::ECONNREFUSED
}

/// Record explicit credentials, or the sender's real IDs when either endpoint requests them.
fn packet_cred(cx: &Cx<'_>, declared: Option<&Ucred>, stamp: bool) -> Ucred {
    declared
        .cloned()
        .or_else(|| stamp.then(|| cx.scm_cred()))
        .unwrap_or(Ucred::UNSTAMPED)
}

fn packet(
    k: &mut Kernel,
    channel: &ChannelRef,
    data: &[u8],
    rights: Option<Rc<SendingRights>>,
    cred: Ucred,
    sender: &Rc<SenderState>,
) -> Packet {
    Packet {
        data: data.to_vec(),
        off: 0,
        fds: rights
            .map(|r| r.into_packet(k, channel))
            .unwrap_or_default(),
        cred,
        from: Vec::new(),
        outq: Some(sender.charge(data.len())),
        time: None,
    }
}

fn dns_destination(cx: &Cx<'_>, sock: &SocketRef, addr: &[u8]) -> bool {
    cx.kr().brokered_dns.is_some()
        && crate::net::is_stub(addr)
        && with(sock, |u| {
            u.net.is_none()
                && u.ty == SOCK_DGRAM
                && u.inet_family
                    .is_some_and(|family| addr.starts_with(&(family as u16).to_le_bytes()))
        })
}

pub(super) fn deliver_dns(u: &mut UnixSocket, answer: Vec<u8>) {
    let Some(family) = u.inet_family else { return };
    let mut rx = u.rx.borrow_mut();
    if !rx.closed && rx.max_qlen.is_none_or(|qlen| rx.packets.len() < qlen) {
        rx.push(Packet {
            data: answer,
            off: 0,
            fds: Vec::new(),
            cred: Ucred::of(0, 0, 0),
            from: crate::net::stub_addr(family),
            time: None,
            outq: None,
        });
    }
}

/// `CLOCK_REALTIME` as (seconds, nanoseconds), the clock of Linux's `__net_timestamp`.
fn realtime() -> (i64, i64) {
    appine_hal::clock_gettime(CLOCK_REALTIME).unwrap_or_default()
}

pub(super) fn recv(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
    max: usize,
    control_len: usize,
    flags: u32,
) -> Result<Message, Errno> {
    let (_, m) = recv_inner(cx, sock, nonblock, max, None, control_len, flags)?;
    Ok(m)
}

/// Receives from an AF_UNIX socket directly into guest `iovecs`: stream bytes are copied to user
/// memory before being consumed from the channel so a copy fault never loses stream data, while a
/// faulting datagram/seqpacket is dropped (as Linux's `unix_dgram_recvmsg` does) unless the fault
/// is `FUSE_RETRY`. Returns `(copied_bytes, message)` with `message.data` empty and `message.len`
/// holding the untruncated length for `MSG_TRUNC`.
pub(super) fn recv_into(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
    iovecs: &[(u64, usize)],
    control_len: usize,
    flags: u32,
) -> Result<(usize, Message), Errno> {
    let total: usize = iovecs.iter().map(|v| v.1).sum();
    let max = total.min(super::net::MSG_MAX);
    recv_inner(cx, sock, nonblock, max, Some(iovecs), control_len, flags)
}

fn recv_inner(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    nonblock: bool,
    max: usize,
    iovecs: Option<&[(u64, usize)]>,
    control_len: usize,
    flags: u32,
) -> Result<(usize, Message), Errno> {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let peek = flags & MSG_PEEK != 0;
    let (ty, timeout) = with(sock, |u| (u.ty, u.rcvtimeo));
    let deadline = deadline(timeout);
    if ty == SOCK_STREAM {
        recv_stream(
            cx,
            sock,
            (nonblock, peek, deadline),
            max,
            iovecs,
            control_len,
            flags,
        )
    } else {
        recv_packet(
            cx,
            sock,
            (nonblock, peek, deadline),
            max,
            iovecs,
            control_len,
            flags,
        )
    }
}

fn empty_message() -> Message {
    Message {
        data: Vec::new(),
        len: 0,
        addr: Vec::new(),
        control: Vec::new(),
        rights: None,
        flags: 0,
    }
}

fn rx_channel(sock: &SocketRef) -> Result<ChannelRef, Errno> {
    with(sock, |u| match &u.link {
        Link::Listening { .. } => Err(Errno::EINVAL),
        Link::None if u.ty != SOCK_DGRAM => Err(Errno::ENOTCONN),
        _ => Ok(u.receive_queue().clone()),
    })
}

fn recv_stream(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    (nonblock, peek, deadline): (bool, bool, Option<Instant>),
    max: usize,
    mut iovecs: Option<&[(u64, usize)]>,
    control_len: usize,
    flags: u32,
) -> Result<(usize, Message), Errno> {
    // Linux's sock_rcvlowat(sk, flags & MSG_WAITALL, size): non-peek reads wait for at least
    // min(SO_RCVLOWAT, max) bytes (or max under MSG_WAITALL) unless EOF, reset, rights, cred
    // change, nonblocking/timeout or a signal ends the wait early.
    let target = if peek {
        0
    } else if flags & MSG_WAITALL != 0 {
        max
    } else {
        with(sock, |u| u.opts.rcvlowat()).min(max)
    };
    // Bytes and ancillary data already read while filling up to `target`.
    let mut part: Option<Received> = None;
    // Once this read takes credentials, their boundary survives a wait and any later option change.
    let mut checked_cred = None;
    let mut iov_offset = 0;
    let rx = rx_channel(sock)?;
    let finish = |cx: &mut Cx<'_>, r: Received| {
        let pass = rx.borrow().pass;
        Ok((
            r.len,
            deliver(cx, r, false, pass, Tstamp::default(), control_len),
        ))
    };
    loop {
        let copied = part.as_ref().map_or(0, |r| r.len);
        let room = max - copied;
        let mut c = rx.borrow_mut();
        let check_stamp = checked_cred.is_some() || c.pass.wants_stamp();
        let queued = !c.packets.is_empty();
        if checked_cred
            .as_ref()
            .is_some_and(|cred| c.packets.front().is_some_and(|h| &h.cred != cred))
        {
            drop(c);
            return finish(cx, part.unwrap());
        }
        let (mut taken, short_fault) = if let Some(vecs) = &mut iovecs {
            // Guest writes (including stack growth) run under the BKL. A FUSE miss returns
            // FUSE_RETRY here. The page fill runs after the channel borrow is released.
            match c.read_stream_to(room, peek, check_stamp, |bytes| {
                super::net::scatter_partial(cx, vecs, &mut iov_offset, bytes)
            }) {
                Ok(r) => r,
                Err(e) => {
                    drop(c);
                    return match part {
                        Some(r) => finish(cx, r),
                        None => Err(e),
                    };
                }
            }
        } else {
            (c.read_stream(room, peek, check_stamp), false)
        };
        if taken.len != 0 || !taken.fds.is_empty() || (room == 0 && queued) {
            drop(c);
            taken.len += copied;
            if check_stamp {
                checked_cred = Some(taken.cred.clone());
            }
            let mut r = match part.take() {
                Some(mut p) => {
                    p.data.extend_from_slice(&taken.data);
                    p.len = taken.len;
                    p.fds.extend(taken.fds);
                    p
                }
                None => taken,
            };
            r.cred = checked_cred.clone().unwrap_or(Ucred::UNSTAMPED);
            if short_fault || peek || r.len >= target || !r.fds.is_empty() {
                return finish(cx, r);
            }
            part = Some(r);
            continue;
        }
        // A partial result leaves ECONNRESET pending for the next read.
        let reset = if part.is_some() {
            c.reset
        } else {
            c.take_reset()
        };
        let eof = c.eof;
        drop(c);
        if reset {
            return match part.take() {
                Some(r) => finish(cx, r),
                None => Err(Errno::ECONNRESET),
            };
        }
        if eof {
            return match part.take() {
                Some(r) => finish(cx, r),
                None => Ok((0, empty_message())),
            };
        }
        if let Err(e) = block(cx, nonblock, deadline, &rx) {
            return match part.take() {
                Some(r) => finish(cx, r),
                None => Err(e),
            };
        }
    }
}

fn recv_packet(
    cx: &mut Cx<'_>,
    sock: &SocketRef,
    (nonblock, peek, deadline): (bool, bool, Option<Instant>),
    max: usize,
    iovecs: Option<&[(u64, usize)]>,
    control_len: usize,
    flags: u32,
) -> Result<(usize, Message), Errno> {
    loop {
        // A deferred dial moves a private datagram socket to the host and wakes this wait: the
        // read continues on the generic inet path, whose host socket the data now arrives on.
        if matches!(&*sock.borrow(), Socket::Inet(_)) {
            return super::net::recv_moved(
                cx,
                sock,
                nonblock,
                max,
                iovecs,
                control_len,
                flags,
                deadline,
            );
        }
        let rx = rx_channel(sock)?;
        let mut c = rx.borrow_mut();
        if c.take_reset() {
            return Err(Errno::ECONNRESET);
        }
        if let Some(head) = c.packets.front() {
            let n = head.data.len().min(max);
            let buffered = if let Some(vecs) = iovecs {
                if let Err(e) = super::net::scatter(vecs, 0, &head.data[..n], |dst, bytes| {
                    cx.mm().write(dst, bytes)
                }) {
                    if !peek && e != Errno::FUSE_RETRY {
                        let dropped = c.read_packet(0, false).unwrap();
                        drop(c);
                        if !dropped.fds.is_empty() {
                            crate::unix::released(cx.k(), dropped.fds);
                        }
                    }
                    return Err(e);
                }
                0
            } else {
                max
            };
            let pass = c.pass;
            let tstamp = c.tstamp;
            // A datagram queued before SO_TIMESTAMP was turned on gets the time it is first read,
            // kept for later reads (Linux's __sock_recv_timestamp stamps the skb then).
            if tstamp.on
                && let Some(p) = c.packets.front_mut()
            {
                p.time.get_or_insert_with(realtime);
            }
            let r = c.read_packet(buffered, peek).unwrap();
            let truncated = n < r.len;
            drop(c);
            return Ok((n, deliver(cx, r, truncated, pass, tstamp, control_len)));
        }
        let eof = c.eof;
        drop(c);
        if eof {
            return Ok((0, empty_message()));
        }
        block(cx, nonblock, deadline, &rx)?;
    }
}

/// Hands the data read to the guest: attaches the credentials and reserves slots for passed files
/// into the current process's fd table, as Linux's `scm_recv` fills a control buffer of
/// `control_len` bytes: the receive time for a datagram or seqpacket reader with `SO_TIMESTAMP`
/// (`__sock_recv_timestamp`), then the credentials, each cut to what fits (`put_cmsg`), then as
/// many files as fit after a header (`scm_detach_fds`), then a complete SCM_PIDFD. Missing space
/// sets `MSG_CTRUNC`.
fn deliver(
    cx: &mut Cx<'_>,
    r: Received,
    truncated: bool,
    pass: Pass,
    tstamp: Tstamp,
    control_len: usize,
) -> Message {
    let mut control = Vec::new();
    let mut room = control_len;
    let mut out_flags = if truncated { MSG_TRUNC } else { 0 };
    if tstamp.on {
        let (ty, data) = tstamp.cmsg(r.time.unwrap_or_else(realtime));
        super::net::put_cmsg(
            &mut control,
            &mut room,
            &mut out_flags,
            SOL_SOCKET,
            ty,
            &data,
        );
    }
    if pass.cred {
        // pid and IDs as the receiver sees them (Linux's scm_recv uses pid_vnr, from_kuid_munged)
        let data = r.cred.encode(&cx.pid_ns(), &cx.cred());
        super::net::put_cmsg(
            &mut control,
            &mut room,
            &mut out_flags,
            SOL_SOCKET,
            SCM_CREDENTIALS,
            &data,
        );
    }
    let mut pending = crate::unix::PendingRights::new(&cx.t.fds);
    if !r.fds.is_empty() {
        let fit = room.saturating_sub(CMSG_HDR) / 4;
        let mut fds = Vec::new();
        let mut files = r.fds.into_iter();
        let mut dropped = Vec::new();
        for file in files.by_ref().take(fit) {
            let Ok(fd) = cx.reserve_fd() else {
                dropped.push(file);
                break;
            };
            pending.push(fd, file, false);
            fds.extend_from_slice(&fd.to_le_bytes());
        }
        dropped.extend(files);
        if !dropped.is_empty() {
            out_flags |= MSG_CTRUNC;
            crate::unix::released(cx.k(), dropped);
        }
        if !fds.is_empty() {
            super::net::put_cmsg(
                &mut control,
                &mut room,
                &mut out_flags,
                SOL_SOCKET,
                SCM_RIGHTS,
                &fds,
            );
        }
    }
    if pass.pidfd {
        if room < CMSG_HDR + size_of::<i32>() {
            out_flags |= MSG_CTRUNC;
        } else if r.cred.pid.tgid != 0 {
            // scm_pidfd_recv puts the negative errno in the cmsg when pidfd creation fails.
            let fd = r
                .cred
                .pid
                .file(cx.kr())
                .and_then(|file| {
                    let fd = cx.reserve_fd()?;
                    cx.record_opener(&file);
                    pending.push(fd, file, true);
                    Ok(fd)
                })
                .unwrap_or_else(|e| -e.0);
            super::net::put_cmsg(
                &mut control,
                &mut room,
                &mut out_flags,
                SOL_SOCKET,
                SCM_PIDFD,
                &fd.to_le_bytes(),
            );
        }
    }
    let rights = pending.track(cx.k());
    Message {
        data: r.data,
        len: r.len,
        addr: r.from,
        control,
        flags: out_flags,
        rights,
    }
}

// ---- Options and shutdown ----

/// `privileged` is (`CAP_NET_ADMIN` in the initial user namespace, whether a priority outside
/// 0..=6 is allowed), for [`SockOpts::set`](crate::net::SockOpts::set).
pub(super) fn setsockopt(
    u: &mut UnixSocket,
    level: i32,
    name: i32,
    value: &[u8],
    (admin, net_admin): (bool, bool),
) -> Result<(), Errno> {
    if (level, name) == (IPPROTO_IPV6, IPV6_V6ONLY) && u.inet_family == Some(AF_INET6) {
        let on = value.get(..4).ok_or(Errno::EINVAL)?;
        if !u.addr.borrow().is_empty() {
            return Err(Errno::EINVAL);
        }
        u.v6only = i32::from_le_bytes(on.try_into().unwrap()) != 0;
        return Ok(());
    }
    // A private inet socket has no host socket to carry IP_RECVERR: record it, as Linux's
    // ip_setsockopt/ipv6_setsockopt do. glibc's resolver fails at once if it cannot set it.
    if let Some(family) = u.inet_family
        && ((level, name) == (SOL_IP, IP_RECVERR) && family == AF_INET
            || (level, name) == (SOL_IPV6, IPV6_RECVERR) && family == AF_INET6)
    {
        let on = value.get(..4).ok_or(Errno::EINVAL)?;
        u.recverr = i32::from_le_bytes(on.try_into().unwrap()) != 0;
        return Ok(());
    }
    if level != SOL_SOCKET {
        return Err(Errno::EOPNOTSUPP);
    }
    if u.inet_family.is_some() && matches!(name, SO_PASSCRED | SO_PEERCRED) {
        return Err(Errno::ENOPROTOOPT);
    }
    match name {
        SO_PASSCRED => {
            u.receive_queue().borrow_mut().pass.cred =
                value.get(..4).ok_or(Errno::EINVAL)? != [0; 4]
        }
        SO_PASSPIDFD => {
            u.receive_queue().borrow_mut().pass.pidfd =
                value.get(..4).ok_or(Errno::EINVAL)? != [0; 4]
        }
        SO_RCVTIMEO => u.rcvtimeo = timeval(value)?,
        SO_SNDTIMEO => u.sndtimeo = timeval(value)?,
        SO_TIMESTAMP_OLD | SO_TIMESTAMPNS_OLD | SO_TIMESTAMP_NEW | SO_TIMESTAMPNS_NEW => {
            let on = value.get(..4).ok_or(Errno::EINVAL)? != [0; 4];
            u.receive_queue().borrow_mut().tstamp.set(name, on)
        }
        // Read-only options (Linux's sk_setsockopt checks optlen < sizeof(int) before ENOPROTOOPT)
        SO_SNDLOWAT | SO_ACCEPTCONN | SO_PEERCRED | SO_PEERPIDFD => {
            value.get(..4).ok_or(Errno::EINVAL)?;
            return Err(Errno::ENOPROTOOPT);
        }
        // Generic SOL_SOCKET options; SO_SNDBUF / SO_SNDBUFFORCE also update live sender capacity
        // and wake blocked writers / POLLOUT waiters.
        _ => {
            u.opts.set(name, value, admin, net_admin)?;
            if matches!(name, SO_SNDBUF | SO_SNDBUFFORCE) {
                u.outq.set_sndbuf(u.opts.sndbuf());
            }
        }
    }
    Ok(())
}

/// SO_PEERPIDFD uses the shared syscall copyout path to publish its descriptor.
/// `pid_ns` and `cred` are the caller's pid namespace and credentials: `SO_PEERCRED`'s pid and IDs
/// are translated by them (Linux's `cred_to_ucred`).
pub(super) fn getsockopt(
    u: &UnixSocket,
    level: i32,
    name: i32,
    pid_ns: &crate::pidns::PidNs,
    cred: &crate::cred::Cred,
) -> Result<Vec<u8>, Errno> {
    if (level, name) == (IPPROTO_IPV6, IPV6_V6ONLY) && u.inet_family == Some(AF_INET6) {
        return Ok((u.v6only as i32).to_le_bytes().to_vec());
    }
    if let Some(family) = u.inet_family
        && ((level, name) == (SOL_IP, IP_RECVERR) && family == AF_INET
            || (level, name) == (SOL_IPV6, IPV6_RECVERR) && family == AF_INET6)
    {
        return Ok((u.recverr as i32).to_le_bytes().to_vec());
    }
    if level != SOL_SOCKET {
        return Err(Errno::EOPNOTSUPP);
    }
    if u.inet_family.is_some() && matches!(name, SO_PASSCRED | SO_PEERCRED) {
        return Err(Errno::ENOPROTOOPT);
    }
    let int = |v: i32| v.to_le_bytes().to_vec();
    Ok(match name {
        SO_TYPE => int(u.ty),
        SO_PROTOCOL => int(if u.inet_family.is_none() {
            0
        } else if u.ty == SOCK_STREAM {
            6
        } else {
            17
        }),
        // A connection reset by the peer, reported once (sock_error)
        SO_ERROR if u.dial_error.get() != 0 => int(u.dial_error.replace(0)),
        SO_ERROR => {
            if u.receive_queue().borrow_mut().take_reset() {
                int(Errno::ECONNRESET.0)
            } else {
                int(0)
            }
        }
        SO_DOMAIN => int(u.inet_family.unwrap_or(AF_UNIX)),
        SO_PASSCRED => int(u.receive_queue().borrow().pass.cred as i32),
        SO_PASSPIDFD => int(u.receive_queue().borrow().pass.pidfd as i32),
        SO_ACCEPTCONN => int(matches!(u.link, Link::Listening { .. }) as i32),
        SO_RCVTIMEO => encode_timeval(u.rcvtimeo),
        SO_SNDTIMEO => encode_timeval(u.sndtimeo),
        // A listener's are its own, recorded at listen; without a peer, as Linux's cred_to_ucred
        // without credentials: pid 0, uid and gid -1
        SO_PEERCRED => peer_cred(u)
            .map_or_else(
                || {
                    let mut bytes = [u8::MAX; 12];
                    bytes[..4].fill(0);
                    bytes
                },
                |c| c.encode(pid_ns, cred),
            )
            .to_vec(),
        SO_TIMESTAMP_OLD | SO_TIMESTAMPNS_OLD | SO_TIMESTAMP_NEW | SO_TIMESTAMPNS_NEW => {
            int(u.receive_queue().borrow().tstamp.get(name) as i32)
        }
        _ => return u.opts.get(name).ok_or(Errno::ENOPROTOOPT),
    })
}

/// The listener records the task that last called listen.
pub(super) fn peer_cred(u: &UnixSocket) -> Option<&Ucred> {
    match &u.link {
        Link::Listening { cred, .. } => Some(cred),
        _ => u.peer_cred.as_ref(),
    }
}

fn encode_timeval(t: Option<Duration>) -> Vec<u8> {
    let t = t.unwrap_or_default();
    let mut b = (t.as_secs() as i64).to_le_bytes().to_vec();
    b.extend_from_slice(&(t.subsec_micros() as i64).to_le_bytes());
    b
}

pub(super) fn sockname(u: &UnixSocket, peer: bool) -> Result<Vec<u8>, Errno> {
    if peer {
        u.peer_name().ok_or(Errno::ENOTCONN)
    } else {
        Ok(u.name())
    }
}

pub(super) fn shutdown(u: &mut UnixSocket, how: i32) -> Result<(), Errno> {
    // Linux 6.1's unix_shutdown records the flags on any socket, connected or not
    if !(0..=2).contains(&how) {
        return Err(Errno::EINVAL);
    }
    u.shutdown(how);
    Ok(())
}

// ---- Addresses and waiting ----

/// An address given by the guest.
enum Addr<'a> {
    /// Only the address family: bind autobinds.
    Unnamed,
    /// A path (without the trailing NUL).
    Path(&'a [u8]),
    /// An abstract address: all bytes of `sun_path`.
    Abstract(&'a [u8]),
}

/// Finds the socket bound at an address (abstract addresses are looked up in the network
/// namespace of `sock`).
fn find(cx: &Cx<'_>, sock: &SocketRef, addr: &[u8]) -> Result<SocketRef, Errno> {
    if let Some(family) = inet_family(sock) {
        let port = inet_port(family, addr, false)?;
        let (net, ty) = with(sock, |u| (u.net_id(), u.ty));
        return cx
            .kr()
            .unix
            .lookup(&Name::Inet(net, ty, family, port))
            .ok_or(Errno::ECONNREFUSED);
    }
    let name = match parse(addr)? {
        Addr::Unnamed => return Err(Errno::EINVAL),
        Addr::Abstract(p) => {
            let (net, ty) = with(sock, |u| (u.net_id(), u.ty));
            Name::Abstract(net, ty, p.to_vec())
        }
        Addr::Path(p) => {
            let node = lookup_at(cx, AT_FDCWD, p, true)?;
            let vfs = cx.vfs()?;
            // Linux's unix_find_bsd checks MAY_WRITE before S_ISSOCK (EACCES before ECONNREFUSED)
            let ino = match node {
                Node::Fuse(_, f) => {
                    vfs.fuse_permission(&cx.cred(), f, crate::cred::MAY_WRITE)?;
                    if vfs.fuse().get(f).ok_or(Errno::ENOTCONN)?.kind() != mode::S_IFSOCK {
                        return Err(Errno::ECONNREFUSED);
                    }
                    return cx
                        .kr()
                        .unix
                        .lookup(&Name::Path(crate::vfs::fuse::key(f)))
                        .ok_or(Errno::ECONNREFUSED);
                }
                Node::Pseudo(_, p) => {
                    let st = crate::pseudo::stat(&cx.view(&vfs), &p)?;
                    cx.cred().permission(&st, crate::cred::MAY_WRITE)?;
                    return Err(Errno::ECONNREFUSED);
                }
                Node::Store(_, ino) => ino,
                // The socket file behind an overlay's node (in the upper layer when it was
                // bound through the overlay)
                Node::Overlay(_, o) => vfs.overlay().node(o).real(),
            };
            let st = vfs.store().stat(ino)?;
            cx.cred().permission(&st, crate::cred::MAY_WRITE)?;
            if st.mode & mode::S_IFMT != mode::S_IFSOCK {
                return Err(Errno::ECONNREFUSED);
            }
            Name::Path(ino)
        }
    };
    cx.kr().unix.lookup(&name).ok_or(Errno::ECONNREFUSED)
}

fn parse(addr: &[u8]) -> Result<Addr<'_>, Errno> {
    if addr.len() < 2 || addr.len() > SOCKADDR_UN_LEN {
        return Err(Errno::EINVAL);
    }
    if u16::from_le_bytes([addr[0], addr[1]]) as i32 != AF_UNIX {
        return Err(Errno::EINVAL);
    }
    let path = &addr[2..];
    Ok(match path.first() {
        None => Addr::Unnamed,
        Some(0) => Addr::Abstract(path),
        Some(_) => Addr::Path(&path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())]),
    })
}

/// Borrows the internal state of an AF_UNIX socket.
fn with<R>(sock: &SocketRef, f: impl FnOnce(&mut UnixSocket) -> R) -> R {
    match &mut *sock.borrow_mut() {
        Socket::Unix(u) => f(u),
        _ => unreachable!("not an AF_UNIX socket"),
    }
}

fn deadline(timeout: Option<Duration>) -> Option<Instant> {
    timeout.map(|t| Instant::now() + t)
}

/// The common part of blocking operations: EAGAIN when nonblocking or timed out; on a signal,
/// EINTR when `SO_RCVTIMEO`/`SO_SNDTIMEO` set a deadline and ERESTARTSYS otherwise (Linux's
/// `sock_intr_errno`), so a timed wait is never restarted with its whole timeout again; otherwise
/// wait until some thread changes the state of channel `on` (a listening socket's connection
/// queue is recorded on its receive queue).
fn block(
    cx: &mut Cx<'_>,
    nonblock: bool,
    deadline: Option<Instant>,
    on: &ChannelRef,
) -> Result<(), Errno> {
    block_on(cx, nonblock, deadline, &[wake::of(on)])
}

fn block_on(
    cx: &mut Cx<'_>,
    nonblock: bool,
    deadline: Option<Instant>,
    objects: &[wake::Object],
) -> Result<(), Errno> {
    if nonblock || deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(Errno::EAGAIN);
    }
    if cx.interrupted() {
        return Err(if deadline.is_some() {
            Errno::EINTR
        } else {
            Errno::ERESTARTSYS
        });
    }
    cx.wait_objects(deadline, &mut [], wake::FILE, objects)
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::fd::FromRawFd;
    use std::sync::Arc;

    use super::*;
    use crate::fd::{FdTable, FileKind, OpenFile, oflags};
    use crate::kernel::{Kernel, Shared};
    use crate::mm::Mm;
    use crate::net::AF_INET6;
    use crate::process::{RLIMIT_NOFILE, ThreadGroup, Tier};
    use crate::signal::SigHandlers;
    use crate::task::{FsContext, Task, TaskState};
    use crate::vfs::{INIT_MNT_NS, MntNs, Node};

    #[test]
    fn accept4_and_scm_rights_respect_lowered_nr_open() {
        let shared = Arc::new(Shared::new(Kernel::new(Tier::Interpreter)));
        let _cpu = {
            let mut k = shared.lock();
            let group = Rc::new(RefCell::new(ThreadGroup::new(
                10,
                1,
                Rc::new(RefCell::new(SigHandlers::default())),
            )));
            group.borrow_mut().rlimits[RLIMIT_NOFILE as usize] = (4096, 4096);
            let mm = Mm::new().into_shared();
            let fds = Rc::new(RefCell::new(FdTable::with_host_stdio()));
            let fs = Rc::new(RefCell::new(FsContext {
                root: Node::ROOT,
                cwd: Node::ROOT,
                umask: 0o022,
                mnt_ns: MntNs::standalone(INIT_MNT_NS, crate::cred::UserNs::init()),
            }));
            let cpu = unsafe { appine_engine::Cpu::new(mm.borrow().mmu()) };
            let state = TaskState {
                mm,
                fds,
                fs,
                group: group.clone(),
                vfs: None,
                altstack: Default::default(),
                clear_child_tid: 0,
                vfork_done: None,
                restart: None,
                fast_sleep: None,
                sem_undo: Rc::new(crate::ipc::SemUndo::new()),
            };
            let task = Task::new(10, 10, &cpu, state, k.init_ns.clone(), 0, [0; 16]).unwrap();
            group.borrow_mut().threads.push(10);
            k.groups.insert(10, group);
            k.tasks.insert(10, task.clone());

            let mut t = task.state.borrow_mut();
            let mut cx = Cx::new(&shared, k, &task, &mut t);

            // Set up a listening AF_UNIX stream socket with two pending client connections.
            let srv: SocketRef = Rc::new(RefCell::new(socket(SOCK_STREAM, 0).unwrap()));
            let mut addr = (AF_UNIX as u16).to_le_bytes().to_vec();
            addr.extend_from_slice(b"\0nr-open-reserve-test");
            bind(&mut cx, &srv, &addr).unwrap();
            with(&srv, |u| listen(u, 4, cx.ucred())).unwrap();
            let srv_fd = cx
                .install_fd(OpenFile::new(FileKind::Socket(srv), oflags::O_RDWR), true)
                .unwrap();

            let mut clients = Vec::new();
            for _ in 0..2 {
                let cli: SocketRef = Rc::new(RefCell::new(socket(SOCK_STREAM, 0).unwrap()));
                let file = OpenFile::new(FileKind::Socket(cli.clone()), oflags::O_RDWR);
                connect(&mut cx, &cli, &file, true, &addr).unwrap();
                clients.push(cli);
            }

            // Lower nr_open to 64 while RLIMIT_NOFILE stays 4096, and occupy all slots 0..64.
            cx.k().nr_open = 64;
            let filler = cx.fds().get(1).unwrap();
            let mut spare = -1;
            for fd in 0..64 {
                if cx.fds().get(fd).is_err() {
                    assert_eq!(cx.install_fd(filler.clone(), true), Ok(fd));
                    spare = fd;
                }
            }
            assert!(spare >= 0);
            assert_eq!(cx.fds().capacity(), 64);

            let accept = |cx: &mut Cx<'_>| {
                super::super::net::accept4(cx, srv_fd, 0, 0, oflags::O_NONBLOCK | oflags::O_CLOEXEC)
            };
            let recv = |cx: &mut Cx<'_>, byte: u8, fds: Vec<FileRef>| {
                deliver(
                    cx,
                    Received {
                        data: vec![byte],
                        len: 1,
                        fds,
                        cred: Ucred::UNSTAMPED,
                        from: Vec::new(),
                        time: None,
                    },
                    false,
                    Pass::default(),
                    Tstamp::default(),
                    64,
                )
            };

            // accept4 must fail with EMFILE and keep table capacity at 64.
            assert_eq!(accept(&mut cx), Err(Errno::EMFILE));
            assert_eq!(cx.fds().capacity(), 64);

            // SCM_RIGHTS with 0 free slots < 64 sets MSG_CTRUNC and delivers no descriptors.
            let msg = recv(&mut cx, b'x', vec![filler.clone(), filler.clone()]);
            assert_ne!(msg.flags & MSG_CTRUNC, 0);
            assert!(msg.control.is_empty());
            assert!(msg.rights.is_none());
            assert_eq!(cx.fds().capacity(), 64);

            // Free one slot below 64: SCM_RIGHTS reserves that slot and truncates the second fd.
            cx.fds_mut().close(spare).unwrap();
            let msg = recv(&mut cx, b'y', vec![filler.clone(), filler.clone()]);
            assert_ne!(msg.flags & MSG_CTRUNC, 0);
            assert_eq!(msg.control.len(), CMSG_HDR + 4 + 4); // 16-byte header + 1 fd + 4-byte align
            assert_eq!(
                i32::from_le_bytes(msg.control[CMSG_HDR..CMSG_HDR + 4].try_into().unwrap()),
                spare
            );
            assert_eq!(cx.fds().capacity(), 64);
            // Dropping PendingRights unreserves `spare` cleanly.
            drop(msg.rights);
            assert_eq!(cx.fds().get(64).err(), Some(Errno::EBADF));

            // Now accept4 succeeds in `spare` without expanding past 64.
            assert_eq!(accept(&mut cx), Ok(spare as u64));
            assert_eq!(cx.fds().capacity(), 64);

            // Expanding across 128 with nr_open = 192 caps capacity at 192 (not 256) for both
            // accept4 and SCM_RIGHTS.
            cx.k().nr_open = 192;
            for fd in 64..128 {
                assert_eq!(cx.install_fd(filler.clone(), true), Ok(fd));
            }
            assert_eq!(cx.fds().capacity(), 128);
            assert_eq!(accept(&mut cx), Ok(128));
            assert_eq!(cx.fds().capacity(), 192);

            for fd in 129..192 {
                assert_eq!(cx.install_fd(filler.clone(), true), Ok(fd));
            }
            let msg = recv(&mut cx, b'z', vec![filler.clone()]);
            assert_ne!(msg.flags & MSG_CTRUNC, 0);
            assert!(msg.control.is_empty());
            assert!(msg.rights.is_none());
            assert_eq!(cx.fds().capacity(), 192);

            drop(clients);
            drop(cx);
            cpu
        };
    }

    const SO_RCVLOWAT: i32 = 18;

    pub(in crate::syscall) fn with_test_cx(f: impl FnOnce(&mut Cx<'_>, &Rc<Task>)) {
        let mut k = Kernel::new(Tier::Interpreter);
        let (_, _, _cpu) = crate::pseudo::tests::add_task(&mut k, 10, 0, true, b"");
        let shared = Arc::new(Shared::new(k));
        let k = shared.lock();
        let task = k.tasks[&10].clone();
        let mut state = task.state.borrow_mut();
        let mut cx = Cx::new(&shared, k, &task, &mut state);
        f(&mut cx, &task);
    }

    fn pair_refs(cx: &Cx<'_>, ty: i32) -> (SocketRef, SocketRef) {
        let (a, b) = pair(cx, ty, 0).unwrap();
        (Rc::new(RefCell::new(a)), Rc::new(RefCell::new(b)))
    }

    fn set_int_opt(sock: &SocketRef, name: i32, val: i32) {
        with(sock, |u| {
            setsockopt(u, SOL_SOCKET, name, &val.to_le_bytes(), (false, false)).unwrap();
        });
    }

    fn get_int_opt(cx: &Cx<'_>, sock: &SocketRef, name: i32) -> i32 {
        let raw = with(sock, |u| {
            getsockopt(u, SOL_SOCKET, name, &cx.pid_ns(), &cx.cred()).unwrap()
        });
        i32::from_le_bytes(raw.try_into().unwrap())
    }

    fn abs_addr(name: &[u8]) -> Vec<u8> {
        let mut addr = unnamed();
        addr.push(0);
        addr.extend_from_slice(name);
        addr
    }

    #[test]
    fn peerpidfd_copyout_rolls_back_both_faults_and_handles_short_optlen() {
        const PROT_READ: u32 = 1;
        const PROT_RW: u32 = 3;
        const TEST_BASE: u64 = 0x4000_0000;
        const FD_LEN: i32 = size_of::<i32>() as i32;

        with_test_cx(|cx, _| {
            let (sock, _peer) = pair_refs(cx, SOCK_STREAM);
            let socket_fd = cx
                .install_fd(OpenFile::new(FileKind::Socket(sock), oflags::O_RDWR), false)
                .unwrap();
            let first_free = cx.reserve_fd().unwrap();
            cx.fds_mut().unreserve(first_free);
            let page = appine_engine::PAGE_SIZE;
            cx.mm_mut()
                .map_anonymous(TEST_BASE, page * 2, PROT_RW)
                .unwrap();
            super::super::put(cx, TEST_BASE, FD_LEN.to_le_bytes()).unwrap();
            let get = |cx: &mut Cx<'_>, value| {
                super::super::net::getsockopt(
                    cx,
                    socket_fd,
                    SOL_SOCKET,
                    SO_PEERPIDFD,
                    value,
                    TEST_BASE,
                )
            };
            assert_eq!(get(cx, 0), Err(Errno::EFAULT));
            cx.mm_mut().mprotect(TEST_BASE, page, PROT_READ).unwrap();
            assert_eq!(get(cx, TEST_BASE + page), Err(Errno::EFAULT));
            cx.mm_mut().mprotect(TEST_BASE, page, PROT_RW).unwrap();

            // Linux 6.12 copies min(optlen, 4) bytes and still installs the cloexec pidfd.
            for room in [0, 1, 2, 3, FD_LEN, FD_LEN * 2] {
                super::super::put(cx, TEST_BASE, room.to_le_bytes()).unwrap();
                let value_addr = if room == 0 { 0 } else { TEST_BASE + page };
                assert_eq!(get(cx, value_addr), Ok(0));
                let out_len = i32::from_le_bytes(super::super::get(cx, TEST_BASE).unwrap());
                assert_eq!(out_len, room.min(FD_LEN));
                let fd = first_free;
                if room > 0 {
                    let mut raw = [0u8; size_of::<i32>()];
                    cx.mm()
                        .read(
                            crate::uaccess::UserSlice::new(value_addr, out_len as usize),
                            &mut raw[..out_len as usize],
                        )
                        .unwrap();
                    assert_eq!(
                        &raw[..out_len as usize],
                        &fd.to_le_bytes()[..out_len as usize]
                    );
                }
                assert_eq!(cx.fds().cloexec(fd), Ok(true));
                let file = cx.fds().get(fd).unwrap();
                assert_eq!(file.borrow().flags, oflags::O_RDWR);
                assert!(
                    matches!(&file.borrow().kind, FileKind::Pidfd(p) if Rc::ptr_eq(&p.group(cx.kr()).unwrap(), &cx.t.group))
                );
                cx.fds_mut().close(fd).unwrap();
            }
        });
    }

    #[test]
    fn faulty_control_copyout_releases_rights_and_pidfd() {
        use super::super::{get, net, put};
        const PROT_RW: u32 = 3;
        const TEST_HEADER: u64 = 0x4000_0000;
        const MSGHDR_CONTROL_OFF: u64 = 32;
        const MSGHDR_CONTROLLEN_OFF: u64 = 40;
        const MSGHDR_FLAGS_OFF: u64 = 48;
        const CONTROL_BUF_OFF: u64 = 64;

        with_test_cx(|cx, _| {
            let (sender, receiver) = pair_refs(cx, SOCK_DGRAM);
            set_int_opt(&receiver, SO_PASSPIDFD, 1);
            let fd = cx
                .install_fd(
                    OpenFile::new(FileKind::Socket(receiver), oflags::O_RDWR),
                    false,
                )
                .unwrap();
            let mut control = Vec::new();
            let mut room = CONTROL_BUF_OFF as usize;
            let mut flags = 0;
            net::put_cmsg(
                &mut control,
                &mut room,
                &mut flags,
                SOL_SOCKET,
                SCM_RIGHTS,
                &fd.to_le_bytes(),
            );
            send(cx, &sender, true, &[], &[], &control, 0).unwrap();

            let page = appine_engine::PAGE_SIZE;
            cx.mm_mut()
                .map_anonymous(TEST_HEADER, page, PROT_RW)
                .unwrap();
            let capacity = (control.len() * 2) as u64;
            put(
                cx,
                TEST_HEADER + MSGHDR_CONTROL_OFF,
                (TEST_HEADER + page).to_le_bytes(),
            )
            .unwrap();
            put(
                cx,
                TEST_HEADER + MSGHDR_CONTROLLEN_OFF,
                capacity.to_le_bytes(),
            )
            .unwrap();
            let next = cx.reserve_fd().unwrap();
            cx.fds_mut().unreserve(next);
            assert_eq!(net::recvmsg(cx, fd, TEST_HEADER, MSG_PEEK), Ok(0));
            assert_eq!(
                u32::from_le_bytes(get(cx, TEST_HEADER + MSGHDR_FLAGS_OFF).unwrap()),
                MSG_CTRUNC
            );
            assert_eq!(
                u64::from_le_bytes(get(cx, TEST_HEADER + MSGHDR_CONTROLLEN_OFF).unwrap()),
                0
            );

            // The same datagram now fits and reuses both consecutive slots.
            let buffer = TEST_HEADER + CONTROL_BUF_OFF;
            put(cx, TEST_HEADER + MSGHDR_CONTROL_OFF, buffer.to_le_bytes()).unwrap();
            put(
                cx,
                TEST_HEADER + MSGHDR_CONTROLLEN_OFF,
                capacity.to_le_bytes(),
            )
            .unwrap();
            assert_eq!(net::recvmsg(cx, fd, TEST_HEADER, 0), Ok(0));
            let data = buffer + CMSG_HDR as u64;
            assert_eq!(i32::from_le_bytes(get(cx, data).unwrap()), next);
            assert_eq!(
                i32::from_le_bytes(get(cx, data + control.len() as u64).unwrap()),
                next + 1
            );
            assert_eq!(cx.fds().cloexec(next), Ok(false));
            assert_eq!(cx.fds().cloexec(next + 1), Ok(true));
        });
    }

    #[test]
    fn pidfd_delivery_reserves_until_copyout_and_rejects_reaped_identity() {
        with_test_cx(|cx, _| {
            let (sender, receiver) = pair_refs(cx, SOCK_DGRAM);
            set_int_opt(&receiver, SO_PASSPIDFD, 1);
            send(cx, &sender, true, b"x", &[], &[], 0).unwrap();
            let first_free = cx.reserve_fd().unwrap();
            cx.fds_mut().unreserve(first_free);
            let peek =
                |cx: &mut Cx<'_>, room| recv(cx, &receiver, true, 1, room, MSG_PEEK).unwrap();
            let pidfd = |m: &Message| {
                i32::from_le_bytes(m.control[CMSG_HDR..CMSG_HDR + 4].try_into().unwrap())
            };
            for room in [0, 8, 16, 18] {
                let m = peek(cx, room);
                assert_eq!(m.flags, MSG_CTRUNC);
                assert!(m.control.is_empty());
            }
            let m = peek(cx, CMSG_HDR + 4);
            assert_eq!(pidfd(&m), first_free);
            assert_eq!(cx.fds().get(first_free).err(), Some(Errno::EBADF));
            let second = peek(cx, CMSG_HDR + 4);
            assert_ne!(pidfd(&m), pidfd(&second));
            drop((m, second));
            let m = peek(cx, CMSG_HDR + 4);
            assert_eq!(pidfd(&m), first_free);
            m.rights.unwrap().install(&mut cx.fds_mut(), false);
            assert_eq!(cx.fds().cloexec(first_free), Ok(true));
            let tgid = cx.tgid();
            cx.k().groups.remove(&tgid);
            let m = peek(cx, CMSG_HDR + 4);
            assert_eq!((pidfd(&m), m.flags), (-Errno::EINVAL.0, 0));
            assert!(m.rights.is_none());
        });
    }

    #[test]
    fn seqpacket_epipe_omits_sigpipe_while_stream_raises_it() {
        use crate::process::Signal;

        with_test_cx(|cx, task| {
            // SOCK_SEQPACKET: EPIPE without SIGPIPE on peer close, peer SHUT_RD, and local SHUT_WR.
            for mode in 0..3 {
                let (a, b) = pair_refs(cx, SOCK_SEQPACKET);
                match mode {
                    0 => drop(b),
                    1 => with(&b, |u| shutdown(u, 0).unwrap()),
                    _ => with(&a, |u| shutdown(u, 1).unwrap()),
                }
                assert_eq!(send(cx, &a, true, b"x", &[], &[], 0), Err(Errno::EPIPE));
                assert_eq!(task.pending.borrow().set() & Signal::PIPE.bit(), 0);
            }

            // SOCK_STREAM: EPIPE raises SIGPIPE when MSG_NOSIGNAL is not set.
            let (a, b) = pair_refs(cx, SOCK_STREAM);
            drop(b);
            assert_eq!(send(cx, &a, true, b"x", &[], &[], 0), Err(Errno::EPIPE));
            assert_ne!(task.pending.borrow().set() & Signal::PIPE.bit(), 0);
        });
    }

    #[test]
    fn sndbuf_enforces_stream_truesize_dgram_max_len_and_sender_isolation() {
        const SO_RCVBUF: i32 = 8;

        with_test_cx(|cx, _| {
            // Stream: SO_SNDBUF=4096 (doubled to 8192) chunks at 4032 B and fills at 8064 B / 9728 outq.
            let (a, b) = pair_refs(cx, SOCK_STREAM);
            set_int_opt(&a, SO_SNDBUF, 4096);
            assert_eq!(get_int_opt(cx, &a, SO_SNDBUF), 8192);
            let big = vec![0x41u8; 65536];
            assert_eq!(send(cx, &a, true, &big, &[], &[], 0), Ok(8064));
            assert_eq!(with(&a, |u| u.outq()), 9728);
            assert_eq!(with(&b, |u| u.unread()), Some(8064));
            assert_eq!(send(cx, &a, true, b"x", &[], &[], 0), Err(Errno::EAGAIN));
            // Raising SO_SNDBUF immediately restores send room and POLLOUT.
            set_int_opt(&a, SO_SNDBUF, 65536);
            assert_eq!(send(cx, &a, true, b"y", &[], &[], 0), Ok(1));

            // Stream 1-byte writes at default SO_SNDBUF cap at 278 packets by truesize (213504 >= 212992)
            // while FIONREAD reports exact payload bytes (278).
            let (a2, b2) = pair_refs(cx, SOCK_STREAM);
            // Shrinking receiver SO_RCVBUF has no effect on AF_UNIX queueing.
            set_int_opt(&b2, SO_RCVBUF, 1);
            let mut ones = 0;
            while send(cx, &a2, true, b"x", &[], &[], 0) == Ok(1) {
                ones += 1;
            }
            assert_eq!(ones, 278);
            assert_eq!(with(&a2, |u| u.outq()), 278 * 768);
            assert_eq!(with(&b2, |u| u.unread()), Some(278));

            // Default stream send(524288) queues 6 * 36544 = 219264 bytes (outq = 222720).
            let (a3, _b3) = pair_refs(cx, SOCK_STREAM);
            let huge = vec![0x42u8; 524_288];
            assert_eq!(send(cx, &a3, true, &huge, &[], &[], 0), Ok(219_264));
            assert_eq!(with(&a3, |u| u.outq()), 222_720);

            // Datagram & seqpacket: dynamic dgram_max_len = sk_sndbuf - 32.
            for ty in [SOCK_DGRAM, SOCK_SEQPACKET] {
                let (a, b) = pair_refs(cx, ty);
                set_int_opt(&a, SO_SNDBUF, 1);
                assert_eq!(
                    send(cx, &a, true, &vec![0u8; 4577], &[], &[], 0),
                    Err(Errno::EMSGSIZE)
                );
                assert_eq!(send(cx, &a, true, &vec![0u8; 4576], &[], &[], 0), Ok(4576));
                let _ = recv(cx, &b, true, 8192, 0, 0).unwrap();
            }

            // Datagram multi-sender & multi-receiver per-sender accounting.
            let srv1: SocketRef = Rc::new(RefCell::new(socket(SOCK_DGRAM, 0).unwrap()));
            let srv2: SocketRef = Rc::new(RefCell::new(socket(SOCK_DGRAM, 0).unwrap()));
            let a_srv1 = abs_addr(b"sndbuf-ms-1");
            let a_srv2 = abs_addr(b"sndbuf-ms-2");
            bind(cx, &srv1, &a_srv1).unwrap();
            bind(cx, &srv2, &a_srv2).unwrap();

            let c1: SocketRef = Rc::new(RefCell::new(socket(SOCK_DGRAM, 0).unwrap()));
            let c2: SocketRef = Rc::new(RefCell::new(socket(SOCK_DGRAM, 0).unwrap()));
            set_int_opt(&c1, SO_SNDBUF, 1);
            let blk = [0u8; 1024];
            assert_eq!(send(cx, &c1, true, &blk, &a_srv1, &[], 0), Ok(1024));
            assert_eq!(send(cx, &c1, true, &blk, &a_srv1, &[], 0), Ok(1024));
            assert_eq!(
                send(cx, &c1, true, &blk, &a_srv1, &[], 0),
                Err(Errno::EAGAIN)
            );
            // Same sender cannot send to a second receiver while its own outq is full.
            assert_eq!(
                send(cx, &c1, true, &blk, &a_srv2, &[], 0),
                Err(Errno::EAGAIN)
            );
            // A second sender with default SO_SNDBUF can still send to srv1.
            assert_eq!(send(cx, &c2, true, &blk, &a_srv1, &[], 0), Ok(1024));
        });
    }

    #[test]
    fn stream_scatter_keeps_iovec_progress_and_pending_reset() {
        with_test_cx(|cx, _| {
            let (a, b) = pair_refs(cx, SOCK_STREAM);
            let page = appine_engine::PAGE_SIZE;
            let base = 0x4000_0000;
            cx.mm_mut().map_anonymous(base, 2 * page, 3).unwrap();
            let head = [1; 64];
            let body = [2; 8192];
            send(cx, &a, true, &head, &[], &[], 0).unwrap();
            send(cx, &a, true, &body, &[], &[], 0).unwrap();
            let rx = rx_channel(&b).unwrap();
            rx.borrow_mut().reset = true;
            set_int_opt(&b, SO_RCVLOWAT, 8192);
            let vecs = [(0, 0), (base, 17), (base + 17, 8241)];
            let valid = (2 * page) as usize;
            for flags in [MSG_PEEK, MSG_WAITALL] {
                let (n, r) = recv_into(cx, &b, true, &vecs, 0, flags).unwrap();
                assert_eq!((n, r.len, r.data.capacity()), (valid, valid, 0));
                let mut data = vec![0; valid];
                cx.mm()
                    .read(crate::uaccess::UserSlice::new(base, valid), &mut data)
                    .unwrap();
                assert_eq!(&data[..64], &head);
                assert_eq!(&data[64..], &body[..valid - 64]);
                assert!(rx.borrow().reset);
            }
            let (n, _) = recv_into(cx, &b, true, &[(base, 128)], 0, MSG_WAITALL).unwrap();
            assert_eq!(n, 8256 - valid);
            assert_eq!(
                recv_into(cx, &b, true, &[(base, 1)], 0, 0).err(),
                Some(Errno::ECONNRESET)
            );
            assert!(!rx.borrow().reset);
        });
    }

    #[test]
    fn unix_payload_faults_preserve_retry_and_drop_only_consuming_records() {
        use crate::mm::{Fill, FillPages, flags};
        with_test_cx(|cx, _| {
            let page = appine_engine::PAGE_SIZE;
            let host = appine_hal::memfd(c"unix-recv-test").unwrap();
            host.set_len(page).unwrap();
            let fill = Rc::new(Fill {
                shared: false,
                source: OpenFile::new(FileKind::Host(-1), oflags::O_RDWR),
                pages: FillPages::new(host, page),
            });
            let cold = cx
                .mm_mut()
                .mmap_fill(0, page, 3, flags::MAP_PRIVATE, (fill, 0))
                .unwrap();
            for ty in [SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET] {
                let (a, b) = pair_refs(cx, ty);
                send(cx, &a, true, b"queued", &[], &[], 0).unwrap();
                let rx = rx_channel(&b).unwrap();
                // The received right is the last external reference to a socket in its own
                // inbox. Merely dropping the record's file vector would leak that cycle.
                let (tx, cyclic) = pair_refs(cx, SOCK_STREAM);
                send(cx, &tx, true, b"x", &[], &[], 0).unwrap();
                let inbox = rx_channel(&cyclic).unwrap();
                let file = OpenFile::new(FileKind::Socket(cyclic), oflags::O_RDWR);
                let weak = Rc::downgrade(&file);
                for channel in [&inbox, &rx] {
                    let rights = SendingRights::track(cx.k(), vec![file.clone()]).unwrap();
                    let files = rights.into_packet(cx.k(), channel);
                    channel.borrow_mut().packets[0].fds = files;
                }
                drop((file, tx, inbox));
                let charge = with(&a, |u| u.outq());
                for (addr, flags, error) in [
                    (cold, MSG_PEEK, Errno::FUSE_RETRY),
                    (cold, 0, Errno::FUSE_RETRY),
                    (0, MSG_PEEK, Errno::EFAULT),
                ] {
                    assert_eq!(
                        recv_into(cx, &b, true, &[(addr, 6)], 0, flags).err(),
                        Some(error)
                    );
                    assert_eq!(with(&a, |u| u.outq()), charge);
                    let c = rx.borrow();
                    assert_eq!((c.bytes, c.arrivals, c.taken), (6, 1, 0));
                    assert_eq!(c.packets[0].fds.len(), 1);
                }
                assert_eq!(
                    recv_into(cx, &b, true, &[(0, 6)], 0, 0).err(),
                    Some(Errno::EFAULT)
                );
                if ty == SOCK_STREAM {
                    assert_eq!(rx.borrow().bytes, 6);
                    assert!(weak.upgrade().is_some());
                    assert_eq!(recv(cx, &b, true, 6, 0, 0).unwrap().data, b"queued");
                } else {
                    assert!(rx.borrow().packets.is_empty());
                    assert_eq!(rx.borrow().taken, u64::from(ty == SOCK_DGRAM));
                    send(cx, &a, true, b"", &[], &[], 0).unwrap();
                    assert_eq!(recv_into(cx, &b, true, &[], 0, 0).unwrap().0, 0);
                    send(cx, &a, true, b"hello", &[], &[], 0).unwrap();
                    for flags in [MSG_PEEK, 0] {
                        let (n, r) = recv_into(cx, &b, true, &[], 0, flags | MSG_TRUNC).unwrap();
                        assert_eq!((n, r.len, r.flags & MSG_TRUNC), (0, 5, MSG_TRUNC));
                    }
                }
                assert!(weak.upgrade().is_none());
                assert_eq!(with(&a, |u| u.outq()), 0);
            }
            assert!(crate::mm::take_wanted().is_some());
        });
    }

    #[test]
    fn rcvlowat_stream_nonblock_peek_eof_and_dgram_ignored() {
        with_test_cx(|cx, _| {
            let (a, b) = pair_refs(cx, SOCK_STREAM);
            set_int_opt(&b, SO_RCVLOWAT, 10);
            assert_eq!(get_int_opt(cx, &b, SO_RCVLOWAT), 10);
            send(cx, &a, true, b"12345", &[], &[], 0).unwrap();
            // Linux AF_UNIX unix_poll reports POLLIN regardless of SO_RCVLOWAT.
            assert_ne!(with(&b, |u| u.readiness()) & 0x001, 0);
            // MSG_PEEK returns queued bytes immediately without waiting for SO_RCVLOWAT.
            assert_eq!(recv(cx, &b, false, 20, 0, MSG_PEEK).unwrap().data, b"12345");
            // Nonblocking recv returns queued bytes immediately even when below SO_RCVLOWAT.
            assert_eq!(recv(cx, &b, true, 20, 0, 0).unwrap().data, b"12345");
            // Blocking recv with max <= queued returns immediately (target = min(lowat, max)).
            send(cx, &a, true, b"abcde", &[], &[], 0).unwrap();
            assert_eq!(recv(cx, &b, false, 4, 0, 0).unwrap().data, b"abcd");
            // EOF finishes blocking recv below SO_RCVLOWAT.
            with(&a, |u| shutdown(u, 1).unwrap());
            assert_eq!(recv(cx, &b, false, 20, 0, 0).unwrap().data, b"e");
            assert_eq!(recv(cx, &b, false, 20, 0, 0).unwrap().data, b"");

            // Datagram and seqpacket ignore SO_RCVLOWAT.
            for ty in [SOCK_DGRAM, SOCK_SEQPACKET] {
                let (a, b) = pair_refs(cx, ty);
                set_int_opt(&b, SO_RCVLOWAT, 10);
                send(cx, &a, true, b"hello", &[], &[], 0).unwrap();
                assert_eq!(recv(cx, &b, false, 20, 0, 0).unwrap().data, b"hello");
            }
        });
    }

    const DIAL_BASE: u64 = 0x4000_0000;
    const DIAL_PROT_RW: u32 = 3;
    const SOCK_NONBLOCK: u32 = oflags::O_NONBLOCK;

    fn sockaddr_in(ip: [u8; 4], port: u16) -> [u8; 16] {
        let mut a = [0u8; 16];
        a[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
        a[2..4].copy_from_slice(&port.to_be_bytes());
        a[4..8].copy_from_slice(&ip);
        a
    }

    /// A private-inet kernel whose host answers every dial with `grant`.
    fn dial_cx(
        cx: &mut Cx<'_>,
        grant: impl Fn(i32, std::net::IpAddr, u16) -> Result<(OwnedFd, u64), i32>
        + Send
        + Sync
        + 'static,
    ) {
        cx.k().private_inet = true;
        cx.k().brokered_dial = Some(Arc::new(grant));
        ANY_DESTINATION.set(true);
        cx.mm_mut()
            .map_anonymous(DIAL_BASE, appine_engine::PAGE_SIZE, DIAL_PROT_RW)
            .unwrap();
    }

    fn guest_connect(cx: &mut Cx<'_>, fd: i32, ip: [u8; 4], port: u16) -> Result<u64, Errno> {
        super::super::put(cx, DIAL_BASE, sockaddr_in(ip, port)).unwrap();
        super::super::net::connect(cx, fd, DIAL_BASE, 16)
    }

    /// Runs the timer loop's delivery step until `done`, as the machine does between syscalls.
    fn deliver_until(cx: &mut Cx<'_>, done: impl Fn(&mut Cx<'_>) -> bool) {
        for _ in 0..1000 {
            deliver_dial(cx.k());
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the dial never completed");
    }

    fn socket_of_fd(cx: &Cx<'_>, fd: i32) -> SocketRef {
        match &cx.fds().get(fd).unwrap().borrow().kind {
            FileKind::Socket(s) => s.clone(),
            _ => unreachable!(),
        }
    }

    fn is_inet(cx: &Cx<'_>, fd: i32) -> bool {
        matches!(&*socket_of_fd(cx, fd).borrow(), Socket::Inet(_))
    }

    struct TestRig {
        shared: Arc<Shared>,
    }

    impl TestRig {
        fn cx<R>(&self, tid: crate::kernel::Tid, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
            let k = self.shared.lock();
            let task = k.tasks[&tid].clone();
            let mut state = task.state.borrow_mut();
            let mut cx = Cx::new(&self.shared, k, &task, &mut state);
            f(&mut cx)
        }
    }

    /// Two guest threads sharing memory and the fd table, as a process's threads do.
    fn two_thread_rig() -> (TestRig, Vec<appine_engine::Cpu>) {
        let mut k = Kernel::new(Tier::Interpreter);
        let group = Rc::new(RefCell::new(ThreadGroup::new(
            10,
            1,
            Rc::new(RefCell::new(SigHandlers::default())),
        )));
        group.borrow_mut().rlimits[RLIMIT_NOFILE as usize] = (4096, 4096);
        let mm = Mm::new().into_shared();
        let fds = Rc::new(RefCell::new(FdTable::with_host_stdio()));
        let fs = Rc::new(RefCell::new(FsContext {
            root: Node::ROOT,
            cwd: Node::ROOT,
            umask: 0o022,
            mnt_ns: MntNs::standalone(INIT_MNT_NS, crate::cred::UserNs::init()),
        }));
        let cpu10 = unsafe { appine_engine::Cpu::new(mm.borrow().mmu()) };
        let cpu11 = unsafe { appine_engine::Cpu::new(mm.borrow().mmu()) };
        let state = || TaskState {
            mm: mm.clone(),
            fds: fds.clone(),
            fs: fs.clone(),
            group: group.clone(),
            vfs: None,
            altstack: Default::default(),
            clear_child_tid: 0,
            vfork_done: None,
            restart: None,
            fast_sleep: None,
            sem_undo: Rc::new(crate::ipc::SemUndo::new()),
        };
        let task10 = Task::new(10, 10, &cpu10, state(), k.init_ns.clone(), 0, [0; 16]).unwrap();
        let task11 = Task::new(11, 10, &cpu11, state(), k.init_ns.clone(), 0, [0; 16]).unwrap();
        group.borrow_mut().threads.push(10);
        group.borrow_mut().threads.push(11);
        k.groups.insert(10, group);
        k.tasks.insert(10, task10);
        k.tasks.insert(11, task11);
        let shared = Arc::new(Shared::new(k));
        (TestRig { shared }, vec![cpu10, cpu11])
    }

    #[test]
    fn a_private_stream_moves_onto_the_hosts_descriptor_at_connect() {
        use super::super::net;
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        with_test_cx(|cx, _| {
            let (near, mut far) = UnixStream::pair().unwrap();
            let near = Mutex::new(Some(OwnedFd::from(near)));
            dial_cx(cx, move |ty, ip, port| {
                assert_eq!(
                    (ty, ip, port),
                    (SOCK_STREAM, "93.184.216.34".parse().unwrap(), 443)
                );
                near.lock()
                    .unwrap()
                    .take()
                    .map(|fd| (fd, 0))
                    .ok_or(libc::EIO)
            });
            let fd =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, fd, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            assert!(!is_inet(cx, fd));
            deliver_until(cx, |cx| is_inet(cx, fd));

            // The same descriptor now reads and writes through the host socket.
            super::super::put(cx, DIAL_BASE, *b"ping").unwrap();
            assert_eq!(net::sendto(cx, fd, DIAL_BASE, 4, 0, 0, 0), Ok(4));
            let mut got = [0u8; 4];
            far.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"ping");
            far.write_all(b"pong").unwrap();
            assert_eq!(net::recvfrom(cx, fd, DIAL_BASE, 16, 0, 0, 0), Ok(4));
            assert_eq!(super::super::get::<4>(cx, DIAL_BASE).unwrap(), *b"pong");
            assert_eq!(
                guest_connect(cx, fd, [93, 184, 216, 34], 443),
                Err(Errno::EISCONN)
            );
        });
    }

    #[test]
    fn a_refused_dial_fails_the_connect_and_leaves_the_socket_private() {
        use super::super::net;
        with_test_cx(|cx, _| {
            dial_cx(cx, |_, _, _| Err(libc::EACCES));
            let fd =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, fd, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            deliver_until(cx, |cx| cx.k().dial_pending.is_empty());
            assert!(!is_inet(cx, fd));
            let sock = socket_of_fd(cx, fd);
            assert_eq!(with(&sock, |u| u.dial_error.get()), libc::EACCES);
        });
    }

    #[test]
    fn a_moved_stream_reports_its_host_token_on_close() {
        use super::super::{fs, net};
        use std::os::unix::net::UnixStream;
        with_test_cx(|cx, _| {
            let tokens = Arc::new(Mutex::new(Vec::new()));
            let seen = tokens.clone();
            cx.k().brokered_close = Some(Arc::new(move |token| seen.lock().unwrap().push(token)));
            let (near, _far) = UnixStream::pair().unwrap();
            let near = Mutex::new(Some(OwnedFd::from(near)));
            dial_cx(cx, move |_, _, _| {
                near.lock()
                    .unwrap()
                    .take()
                    .map(|fd| (fd, 42))
                    .ok_or(libc::EIO)
            });
            let fd =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, fd, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));
            assert_ne!(fd, 42, "the token is not the reusable descriptor number");
            fs::close(cx, fd).unwrap();
            assert_eq!(*tokens.lock().unwrap(), vec![42]);
        });
    }

    #[test]
    fn an_abandoned_or_off_dial_releases_the_host_token() {
        use super::super::net;
        use std::os::unix::net::UnixStream;
        with_test_cx(|cx, _| {
            let tokens = Arc::new(Mutex::new(Vec::new()));
            let seen = tokens.clone();
            cx.k().brokered_close = Some(Arc::new(move |token| seen.lock().unwrap().push(token)));
            let first = UnixStream::pair().unwrap();
            let second = UnixStream::pair().unwrap();
            let grants = Mutex::new(vec![OwnedFd::from(first.0), OwnedFd::from(second.0)]);
            dial_cx(cx, move |_, _, _| {
                grants
                    .lock()
                    .unwrap()
                    .drain(..1)
                    .next()
                    .map(|fd| (fd, 77))
                    .ok_or(libc::EIO)
            });
            // The guest abandons a dial before its answer arrives.
            let abandoned =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, abandoned, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            super::super::fs::close(cx, abandoned).unwrap();
            deliver_until(cx, |cx| cx.k().dial_pending.is_empty());
            assert_eq!(*tokens.lock().unwrap(), vec![77]);
            // Network off while another dial is in flight discards its answer too.
            tokens.lock().unwrap().clear();
            let late =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, late, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            network_off(cx.k());
            deliver_until(cx, |cx| cx.k().dial_pending.is_empty());
            assert_eq!(*tokens.lock().unwrap(), vec![77]);
        });
    }

    /// A non-loopback IPv4 address of this machine, standing in for "the internet" in tests.
    fn public_v4() -> Option<std::net::Ipv4Addr> {
        appine_hal::net::interfaces()
            .into_iter()
            .flat_map(|i| i.addrs)
            .find_map(|(family, ip, _)| {
                let ip = <[u8; 4]>::try_from(ip.as_slice())
                    .ok()
                    .filter(|_| family == AF_INET)?;
                Some(std::net::Ipv4Addr::from(ip))
                    .filter(|ip| !ip.is_loopback() && !ip.is_link_local())
            })
    }

    fn test_relay_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn test_frame_addr(frame: &[u8]) -> Option<(std::net::SocketAddr, usize)> {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        let (alen, addr) = match *frame.first()? {
            4 => (4usize, 1usize),
            6 => (16usize, 1usize),
            _ => return None,
        };
        let header = 1 + alen + 2;
        if frame.len() < header {
            return None;
        }
        let port = u16::from_be_bytes([frame[1 + alen], frame[2 + alen]]);
        let ip = if alen == 4 {
            IpAddr::V4(Ipv4Addr::from(
                <[u8; 4]>::try_from(&frame[addr..addr + 4]).ok()?,
            ))
        } else {
            IpAddr::V6(Ipv6Addr::from(
                <[u8; 16]>::try_from(&frame[addr..addr + 16]).ok()?,
            ))
        };
        Some((SocketAddr::new(ip, port), header))
    }

    fn test_frame(source: std::net::SocketAddr, payload: &[u8]) -> Vec<u8> {
        let (version, octets) = match source.ip() {
            std::net::IpAddr::V4(ip) => (4u8, ip.octets().to_vec()),
            std::net::IpAddr::V6(ip) => (6u8, ip.octets().to_vec()),
        };
        let mut frame = Vec::with_capacity(1 + octets.len() + 2 + payload.len());
        frame.push(version);
        frame.extend_from_slice(&octets);
        frame.extend_from_slice(&source.port().to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    /// A test host relay: forwards worker frames to a real UDP socket and frames its replies back.
    fn spawn_test_relay(host: OwnedFd) {
        std::thread::spawn(move || {
            use std::net::UdpSocket;
            use std::os::fd::AsRawFd;
            let host = host.into_raw_fd();
            let udp = UdpSocket::bind("0.0.0.0:0").unwrap();
            udp.set_nonblocking(true).unwrap();
            let udp_fd = udp.as_raw_fd();
            let mut buf = [0u8; 65_536];
            loop {
                let mut poll = [
                    libc::pollfd {
                        fd: host,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: udp_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                if unsafe { libc::poll(poll.as_mut_ptr(), 2, 100) } < 0 {
                    continue;
                }
                if poll[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    let n = unsafe { libc::recv(host, buf.as_mut_ptr().cast(), buf.len(), 0) };
                    if n <= 0 {
                        break;
                    }
                    let frame = &buf[..n as usize];
                    if let Some((dest, header)) = test_frame_addr(frame) {
                        let _ = udp.send_to(&frame[header..], dest);
                    }
                }
                if poll[1].revents & libc::POLLIN != 0 {
                    while let Ok((len, source)) = udp.recv_from(&mut buf) {
                        let frame = test_frame(source, &buf[..len]);
                        if unsafe { libc::send(host, frame.as_ptr().cast(), frame.len(), 0) } < 0 {
                            break;
                        }
                    }
                }
            }
            unsafe { libc::close(host) };
        });
    }

    fn udp_dial_cx(cx: &mut Cx<'_>) -> Option<std::net::UdpSocket> {
        let ip = public_v4()?;
        let server = std::net::UdpSocket::bind((ip, 0)).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        dial_cx(cx, |ty, _, _| {
            assert_eq!(ty, SOCK_DGRAM);
            let (host, worker) = test_relay_pair();
            spawn_test_relay(host);
            Ok((worker, 0))
        });
        Some(server)
    }

    fn server_v4(server: &std::net::UdpSocket) -> ([u8; 4], u16) {
        let std::net::SocketAddr::V4(a) = server.local_addr().unwrap() else {
            unreachable!()
        };
        (a.ip().octets(), a.port())
    }

    #[test]
    fn a_private_datagram_socket_moves_at_its_first_send_and_keeps_the_sends_in_order() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(cx, DIAL_BASE, *b"one").unwrap();
            // A UDP send never waits for the network, and one sent during the dial is queued
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            assert!(!is_inet(cx, fd));
            put(cx, DIAL_BASE, *b"two").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));

            let mut buf = [0u8; 16];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"one");
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            assert_eq!(&buf[..3], b"two");
            // The socket is not connected, so it takes a reply from any peer and sends to any.
            server.send_to(b"reply", from).unwrap();
            let mut got = Ok(0);
            for _ in 0..200 {
                got = net::recvfrom(cx, fd, DIAL_BASE, 16, 0, 0, 0);
                if got != Err(Errno::EAGAIN) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(got, Ok(5));
            put(cx, DIAL_BASE, *b"three").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 5, 0, DIAL_BASE + 64, 16),
                Ok(5)
            );
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 5);
        });
    }

    #[test]
    fn a_connected_private_datagram_socket_moves_without_waiting() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(guest_connect(cx, fd, ip, port), Ok(0));
            put(cx, DIAL_BASE, *b"hi").unwrap();
            assert_eq!(net::sendto(cx, fd, DIAL_BASE, 2, 0, 0, 0), Ok(2));
            deliver_until(cx, |cx| is_inet(cx, fd));
            let mut buf = [0u8; 8];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"hi");
            // A connected socket takes only its peer's datagrams: this one is from another port.
            let stranger = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
            stranger.send_to(b"no", from).unwrap();
            server.send_to(b"yes", from).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(net::recvfrom(cx, fd, DIAL_BASE, 8, 0, 0, 0), Ok(3));
        });
    }

    #[test]
    fn unsent_datagram_connects_do_not_fill_the_dial_cap() {
        use super::super::{net, put};
        use std::sync::atomic::{AtomicUsize, Ordering};
        with_test_cx(|cx, _| {
            let dials = Arc::new(AtomicUsize::new(0));
            let count = dials.clone();
            dial_cx(cx, move |_, _, _| {
                count.fetch_add(1, Ordering::SeqCst);
                let (near, _far) = std::os::unix::net::UnixStream::pair().unwrap();
                Ok((OwnedFd::from(near), 0))
            });
            // musl's getaddrinfo sorts the addresses by connecting a UDP socket to each one on
            // port 65535, reading getsockname, and closing it without sending a datagram.
            let v4 = |ip: [u8; 4]| {
                let mut a = [0u8; 28];
                a[..16].copy_from_slice(&sockaddr_in(ip, 65535));
                a
            };
            let v6 = |ip: std::net::Ipv6Addr| sockaddr_in6(ip.octets(), 65535);
            let probes = [
                (AF_INET, v4([172, 66, 147, 243]), 16),
                (AF_INET, v4([104, 20, 23, 154]), 16),
                (AF_INET6, v6("2606:4700:10::ac42:93f3".parse().unwrap()), 28),
                (AF_INET6, v6("2606:4700:10::6814:179a".parse().unwrap()), 28),
            ];
            for (family, addr, len) in probes {
                let fd =
                    net::socket(cx, family, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
                put(cx, DIAL_BASE, addr).unwrap();
                assert_eq!(net::connect(cx, fd, DIAL_BASE, len), Ok(0));
            }
            // The stream connect after the probes must start its own dial, not get the cap's EAGAIN.
            let stream =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, stream, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            deliver_until(cx, |cx| is_inet(cx, stream));
            assert_eq!(
                dials.load(Ordering::SeqCst),
                1,
                "only the stream's dial reached the host"
            );
            assert!(cx.k().dial_pending.is_empty());
        });
    }

    fn sockaddr_in6(ip: [u8; 16], port: u16) -> [u8; 28] {
        let mut a = [0u8; 28];
        a[..2].copy_from_slice(&(AF_INET6 as u16).to_le_bytes());
        a[2..4].copy_from_slice(&port.to_be_bytes());
        a[8..24].copy_from_slice(&ip);
        a
    }

    #[test]
    fn only_global_addresses_are_ever_dialed() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            dial_cx(cx, |_, _, _| panic!("the host dialed a non-global address"));
            ANY_DESTINATION.set(false);
            let v4 = |ip: [u8; 4]| {
                let mut a = [0u8; 28];
                a[..16].copy_from_slice(&sockaddr_in(ip, 80));
                (a, 16)
            };
            let v6 = |ip: &str| {
                (
                    sockaddr_in6(ip.parse::<std::net::Ipv6Addr>().unwrap().octets(), 80),
                    28,
                )
            };
            let refused = [
                (AF_INET, v4([127, 0, 0, 2])),
                (AF_INET, v4([0, 0, 0, 0])),
                (AF_INET, v4([10, 0, 0, 1])),
                (AF_INET, v4([192, 168, 1, 1])),
                (AF_INET, v4([169, 254, 1, 1])),
                (AF_INET, v4([100, 64, 0, 1])),
                (AF_INET, v4([224, 0, 0, 1])),
                (AF_INET6, v6("fe80::1")),
                (AF_INET6, v6("fd00::1")),
                (AF_INET6, v6("::ffff:10.0.0.1")),
            ];
            for (family, (addr, len)) in refused {
                for ty in [SOCK_STREAM, SOCK_DGRAM] {
                    let fd = net::socket(cx, family, ty as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
                    put(cx, DIAL_BASE, addr).unwrap();
                    assert_eq!(
                        net::connect(cx, fd, DIAL_BASE, len),
                        Err(Errno::ENETUNREACH),
                        "connect {addr:?} type {ty}"
                    );
                    if ty != SOCK_DGRAM {
                        continue;
                    }
                    put(cx, DIAL_BASE + 64, *b"x").unwrap();
                    put(cx, DIAL_BASE + 128, addr).unwrap();
                    assert_eq!(
                        net::sendto(cx, fd, DIAL_BASE + 64, 1, 0, DIAL_BASE + 128, len),
                        Err(Errno::ENETUNREACH),
                        "sendto {addr:?} type {ty}"
                    );
                }
            }
            assert!(cx.k().dial_pending.is_empty());
        });
    }

    #[test]
    fn a_moved_datagram_socket_cannot_send_to_a_non_global_address() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(cx, DIAL_BASE, *b"one").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));
            // The host's socket can address anyone, so the kernel holds the range policy after the move.
            ANY_DESTINATION.set(false);
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Err(Errno::ENETUNREACH)
            );
            let mut buf = [0u8; 8];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            server
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(
                server.recv_from(&mut buf).is_err(),
                "the refused datagram was sent"
            );
        });
    }

    #[test]
    fn datagrams_during_a_dial_are_range_checked() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let loopback = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            loopback.set_nonblocking(true).unwrap();
            let std::net::SocketAddr::V4(lo) = loopback.local_addr().unwrap() else {
                unreachable!()
            };
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(
                cx,
                DIAL_BASE + 128,
                sockaddr_in(lo.ip().octets(), lo.port()),
            )
            .unwrap();
            put(cx, DIAL_BASE, *b"one").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            assert!(!is_inet(cx, fd));
            // A send to a non-dialable peer while the dial is in flight is refused, not queued.
            put(cx, DIAL_BASE, *b"bad").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 128, 16),
                Err(Errno::ENETUNREACH)
            );
            put(cx, DIAL_BASE, *b"two").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));

            let mut buf = [0u8; 16];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            assert_eq!(&buf[..3], b"one");
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            assert_eq!(&buf[..3], b"two");
            assert_eq!(
                loopback.recv_from(&mut buf).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );

            // A queued destination is checked again before it is sent after the move.
            let sock = socket_of_fd(cx, fd);
            let pending = PendingDial {
                file: Weak::new(),
                peer: Vec::new(),
                connected: false,
                queued: vec![
                    (
                        b"bad".to_vec(),
                        sockaddr_in(lo.ip().octets(), lo.port()).to_vec(),
                    ),
                    (b"zero".to_vec(), sockaddr_in(ip, 0).to_vec()),
                    (
                        b"v6".to_vec(),
                        sockaddr_in6(
                            "2606:4700:10::ac42:93f3"
                                .parse::<std::net::Ipv6Addr>()
                                .unwrap()
                                .octets(),
                            443,
                        )
                        .to_vec(),
                    ),
                    (b"good".to_vec(), sockaddr_in(ip, port).to_vec()),
                ],
                result: Default::default(),
                epoch: cx.k().network_epoch,
            };
            first_datagrams(&sock, &pending);
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 4);
            assert_eq!(&buf[..4], b"good");
            assert_eq!(
                loopback.recv_from(&mut buf).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        });
    }

    #[test]
    fn a_flush_error_does_not_discard_datagrams_behind_it() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(cx, DIAL_BASE, *b"ok").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Ok(2)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));
            let sock = socket_of_fd(cx, fd);
            let pending = PendingDial {
                file: Weak::new(),
                peer: Vec::new(),
                connected: false,
                queued: vec![
                    (vec![0; 65_536], sockaddr_in(ip, port).to_vec()),
                    (b"good".to_vec(), sockaddr_in(ip, port).to_vec()),
                ],
                result: Default::default(),
                epoch: cx.k().network_epoch,
            };
            first_datagrams(&sock, &pending);
            let mut buf = [0u8; 16];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 2);
            assert_eq!(&buf[..2], b"ok");
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 4);
            assert_eq!(&buf[..4], b"good");
            match &*sock.borrow() {
                Socket::Inet(s) => assert_eq!(s.pending_err.get(), Errno::EMSGSIZE.0),
                _ => unreachable!(),
            }
        });
    }

    #[test]
    fn an_oversized_first_send_is_rejected_before_dialing_and_smaller_sends_deliver() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            let sock = socket_of_fd(cx, fd);
            let addr = sockaddr_in(ip, port);
            let oversized = vec![0u8; 65_536];
            assert_eq!(
                net::send(cx, &sock, true, &oversized, &addr, &[], 0),
                Err(Errno::EMSGSIZE)
            );
            assert!(!is_inet(cx, fd));
            assert!(
                cx.k().dial_pending.is_empty(),
                "the rejected send started a dial"
            );

            put(cx, DIAL_BASE + 64, addr).unwrap();
            put(cx, DIAL_BASE, *b"ok").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Ok(2)
            );
            // Still oversized while the dial is in flight: rejected, not queued.
            assert_eq!(
                net::send(cx, &sock, true, &oversized, &addr, &[], 0),
                Err(Errno::EMSGSIZE)
            );
            assert_eq!(cx.k().dial_pending[0].queued.len(), 1);
            put(cx, DIAL_BASE, *b"up").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Ok(2)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));

            let mut buf = [0u8; 16];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 2);
            assert_eq!(&buf[..2], b"ok");
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 2);
            assert_eq!(&buf[..2], b"up");
        });
    }

    #[test]
    fn a_moved_receiver_keeps_its_original_deadline() {
        use super::super::{net, put};
        use std::sync::atomic::Ordering;
        let (rig, _cpus) = two_thread_rig();
        let Some((server, fd)) = rig.cx(10, |cx| {
            let server = udp_dial_cx(cx)?;
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32, 0).unwrap() as i32;
            assert_eq!(guest_connect(cx, fd, ip, port), Ok(0));
            let sock = socket_of_fd(cx, fd);
            with(&sock, |u| u.rcvtimeo = Some(Duration::from_millis(400)));
            Some((server, fd))
        }) else {
            return;
        };
        std::thread::scope(|scope| {
            let receiver = scope.spawn(|| {
                rig.cx(11, |cx| {
                    let started = Instant::now();
                    (
                        net::recvfrom(cx, fd, DIAL_BASE, 16, 0, 0, 0),
                        started.elapsed(),
                    )
                })
            });
            // The receiver is parked on the private socket's queue before the first send.
            loop {
                let k = rig.shared.lock();
                if k.tasks[&11].sleeping.load(Ordering::SeqCst) {
                    break;
                }
                drop(k);
                std::thread::sleep(Duration::from_millis(1));
            }
            // Clearing the timeout and moving the socket before the original 400 ms deadline
            // would leave the old redispatch waiting forever.
            rig.cx(10, |cx| {
                let sock = socket_of_fd(cx, fd);
                with(&sock, |u| u.rcvtimeo = None);
                put(cx, DIAL_BASE, *b"up").unwrap();
                assert_eq!(net::sendto(cx, fd, DIAL_BASE, 2, 0, 0, 0), Ok(2));
                deliver_until(cx, |cx| is_inet(cx, fd));
                assert!(!receiver.is_finished());
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !receiver.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if !receiver.is_finished() {
                // Let a regressed implementation finish so the failure is reported, not a hang.
                let mut buf = [0u8; 16];
                let (_, from) = server.recv_from(&mut buf).unwrap();
                server.send_to(b"late", from).unwrap();
            }
            let (result, elapsed) = receiver.join().unwrap();
            assert_eq!(result, Err(Errno::EAGAIN));
            assert!(
                elapsed >= Duration::from_millis(250),
                "receive returned before its timeout: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "deadline was extended after the socket moved: {elapsed:?}"
            );
            let mut buf = [0u8; 16];
            server
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 2);
            assert_eq!(&buf[..2], b"up");
        });
    }

    #[test]
    fn a_shutdown_send_does_not_start_a_deferred_dial() {
        use super::super::{net, put};
        use std::sync::atomic::{AtomicUsize, Ordering};
        with_test_cx(|cx, _| {
            let dials = Arc::new(AtomicUsize::new(0));
            let count = dials.clone();
            dial_cx(cx, move |_, _, _| {
                count.fetch_add(1, Ordering::SeqCst);
                Err(libc::EIO)
            });
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(guest_connect(cx, fd, [93, 184, 216, 34], 443), Ok(0));
            assert_eq!(net::shutdown(cx, fd, 1), Ok(0));
            put(cx, DIAL_BASE, *b"one").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, 0, 0),
                Err(Errno::EPIPE)
            );
            put(cx, DIAL_BASE + 64, sockaddr_in([93, 184, 216, 34], 443)).unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Err(Errno::EPIPE)
            );
            assert_eq!(dials.load(Ordering::SeqCst), 0);
            assert!(cx.k().dial_pending.is_empty());
        });
    }

    #[test]
    fn a_shutdown_wr_survives_adopting_the_host_descriptor() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(cx, DIAL_BASE, *b"one").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            assert_eq!(net::shutdown(cx, fd, 1), Ok(0));
            deliver_until(cx, |cx| is_inet(cx, fd));

            let mut buf = [0u8; 16];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            assert_eq!(&buf[..3], b"one");
            put(cx, DIAL_BASE, *b"two").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Err(Errno::EPIPE)
            );
            server
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(
                server.recv_from(&mut buf).is_err(),
                "the host socket was not shut down"
            );
        });
    }

    #[test]
    fn a_connected_first_send_checks_the_explicit_destination_first() {
        use super::super::{net, put};
        use std::sync::atomic::{AtomicUsize, Ordering};
        with_test_cx(|cx, _| {
            let dials = Arc::new(AtomicUsize::new(0));
            let count = dials.clone();
            dial_cx(cx, move |_, _, _| {
                count.fetch_add(1, Ordering::SeqCst);
                Err(libc::EIO)
            });
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(guest_connect(cx, fd, [93, 184, 216, 34], 443), Ok(0));
            put(cx, DIAL_BASE, *b"hi").unwrap();
            let v6 = sockaddr_in6(
                "2606:4700:10::ac42:93f3"
                    .parse::<std::net::Ipv6Addr>()
                    .unwrap()
                    .octets(),
                443,
            );
            put(cx, DIAL_BASE + 64, v6).unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 28),
                Err(Errno::EAFNOSUPPORT)
            );
            let short = [AF_INET as u8, 0, 0, 0, 93, 184, 216, 34];
            put(cx, DIAL_BASE + 128, short).unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 128, 8),
                Err(Errno::EINVAL)
            );
            assert_eq!(dials.load(Ordering::SeqCst), 0);
            assert!(cx.k().dial_pending.is_empty());
        });
    }

    #[test]
    fn a_connected_first_send_rejects_port_zero_before_queuing() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(guest_connect(cx, fd, ip, port), Ok(0));
            put(cx, DIAL_BASE, *b"bad").unwrap();
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, 0)).unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Err(Errno::EINVAL)
            );
            assert!(!is_inet(cx, fd));
            assert!(cx.k().dial_pending.is_empty());

            // The rejected override never reached the queue: the connected peer's send works.
            put(cx, DIAL_BASE, *b"ok!").unwrap();
            assert_eq!(net::sendto(cx, fd, DIAL_BASE, 3, 0, 0, 0), Ok(3));
            deliver_until(cx, |cx| is_inet(cx, fd));
            let mut buf = [0u8; 16];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            assert_eq!(&buf[..3], b"ok!");
            // The moved socket applies the same port-zero rejection.
            put(cx, DIAL_BASE, *b"no").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Err(Errno::EINVAL)
            );
        });
    }

    #[test]
    fn a_connected_first_send_accepts_a_24_byte_ipv6_sockaddr() {
        use super::super::{net, put};
        use std::sync::atomic::{AtomicUsize, Ordering};
        with_test_cx(|cx, _| {
            let dials = Arc::new(AtomicUsize::new(0));
            let count = dials.clone();
            dial_cx(cx, move |ty, ip, port| {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!((ty, port), (SOCK_DGRAM, 443));
                assert_eq!(
                    ip,
                    "2606:4700:10::ac42:93f3"
                        .parse::<std::net::IpAddr>()
                        .unwrap()
                );
                Err(libc::EIO)
            });
            let fd =
                net::socket(cx, AF_INET6, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            let peer = "2606:4700:10::ac42:93f3"
                .parse::<std::net::Ipv6Addr>()
                .unwrap();
            put(cx, DIAL_BASE + 256, sockaddr_in6(peer.octets(), 443)).unwrap();
            assert_eq!(net::connect(cx, fd, DIAL_BASE + 256, 28), Ok(0));
            let target = "2606:4700:10::ac42:93f4"
                .parse::<std::net::Ipv6Addr>()
                .unwrap();
            put(cx, DIAL_BASE + 64, sockaddr_in6(target.octets(), 444)).unwrap();
            put(cx, DIAL_BASE, *b"hi").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 24),
                Ok(2)
            );
            assert_eq!(cx.k().dial_pending[0].queued[0].1.len(), 24);
            deliver_until(cx, |cx| cx.k().dial_pending.is_empty());
            assert_eq!(dials.load(Ordering::SeqCst), 1);

            // Port zero is rejected for an IPv6 sockaddr as well.
            put(cx, DIAL_BASE + 128, sockaddr_in6(target.octets(), 0)).unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 128, 28),
                Err(Errno::EINVAL)
            );
        });
    }

    #[test]
    fn a_waiting_datagram_receiver_continues_after_the_first_send_moves_it() {
        use super::super::{net, put};
        use std::sync::atomic::Ordering;
        let (rig, _cpus) = two_thread_rig();
        let Some((server, fd)) = rig.cx(10, |cx| {
            let server = udp_dial_cx(cx)?;
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32, 0).unwrap() as i32;
            assert_eq!(guest_connect(cx, fd, ip, port), Ok(0));
            Some((server, fd))
        }) else {
            return;
        };
        std::thread::scope(|scope| {
            let receiver =
                scope.spawn(|| rig.cx(11, |cx| net::recvfrom(cx, fd, DIAL_BASE, 16, 0, 0, 0)));
            // The receiver is parked on the private socket's queue before the first send.
            loop {
                let k = rig.shared.lock();
                if k.tasks[&11].sleeping.load(Ordering::SeqCst) {
                    break;
                }
                drop(k);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!receiver.is_finished());
            rig.cx(10, |cx| {
                put(cx, DIAL_BASE, *b"up").unwrap();
                assert_eq!(net::sendto(cx, fd, DIAL_BASE, 2, 0, 0, 0), Ok(2));
                assert!(!is_inet(cx, fd));
                deliver_until(cx, |cx| is_inet(cx, fd));
                let mut buf = [0u8; 16];
                let (n, from) = server.recv_from(&mut buf).unwrap();
                assert_eq!(&buf[..n], b"up");
                server.send_to(b"pong", from).unwrap();
            });
            assert_eq!(receiver.join().unwrap(), Ok(4));
            rig.cx(10, |cx| {
                assert_eq!(super::super::get::<4>(cx, DIAL_BASE).unwrap(), *b"pong");
            });
        });
    }

    #[test]
    fn network_off_ends_moved_streams_and_datagram_sockets_and_dials_in_flight() {
        use super::super::{net, put};
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let (near, mut far) = UnixStream::pair().unwrap();
            let near = Mutex::new(Some(OwnedFd::from(near)));
            let hook = cx.k().brokered_dial.clone().unwrap();
            cx.k().brokered_dial = Some(Arc::new(move |ty, ip, port| match ty {
                SOCK_STREAM => near
                    .lock()
                    .unwrap()
                    .take()
                    .map(|fd| (fd, 0))
                    .ok_or(libc::EIO),
                _ => hook(ty, ip, port),
            }));
            let stream =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, stream, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            deliver_until(cx, |cx| is_inet(cx, stream));
            let datagram =
                net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(cx, DIAL_BASE, *b"one").unwrap();
            assert_eq!(
                net::sendto(cx, datagram, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            deliver_until(cx, |cx| is_inet(cx, datagram));
            // One more dial is in flight: its answer arrives after the switch went off.
            let late =
                net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                net::sendto(cx, late, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );

            network_off(cx.k());
            deliver_until(cx, |cx| cx.k().dial_pending.is_empty());

            assert_eq!(
                net::sendto(cx, stream, DIAL_BASE, 3, 0, 0, 0),
                Err(Errno::EPIPE)
            );
            assert_eq!(
                net::recvfrom(cx, stream, DIAL_BASE, 16, 0, 0, 0),
                Ok(0),
                "the guest reads the end of the stream"
            );
            assert_eq!(
                net::sendto(cx, datagram, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Err(Errno::ENETDOWN)
            );
            let mut got = Vec::new();
            far.read_to_end(&mut got).unwrap();
            assert!(got.is_empty(), "the far end sees the stream end");
            assert!(
                !is_inet(cx, late),
                "a dial answered after network off does not move the socket"
            );
            let mut buf = [0u8; 8];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 3);
            server
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(
                server.recv_from(&mut buf).is_err(),
                "a send went out after network off"
            );
            // Turning the network back on dials again.
            let again =
                net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                net::sendto(cx, again, DIAL_BASE, 3, 0, DIAL_BASE + 64, 16),
                Ok(3)
            );
            deliver_until(cx, |cx| is_inet(cx, again));
        });
    }

    #[test]
    fn a_moved_socket_is_nonblocking_so_the_kernel_never_waits_on_it() {
        use super::super::net;
        with_test_cx(|cx, _| {
            // The host's descriptor arrives as the host made it: blocking.
            let (near, _far) = std::os::unix::net::UnixStream::pair().unwrap();
            near.set_nonblocking(false).unwrap();
            let near = Mutex::new(Some(OwnedFd::from(near)));
            dial_cx(cx, move |_, _, _| {
                near.lock()
                    .unwrap()
                    .take()
                    .map(|fd| (fd, 0))
                    .ok_or(libc::EIO)
            });
            let fd =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, fd, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));
            let sock = socket_of_fd(cx, fd);
            let Socket::Inet(s) = &*sock.borrow() else {
                unreachable!()
            };
            let flags = unsafe { libc::fcntl(s.fd, libc::F_GETFL) };
            assert_ne!(
                flags & libc::O_NONBLOCK,
                0,
                "a blocking host socket would stop the kernel under its lock"
            );
            let close_on_exec = unsafe { libc::fcntl(s.fd, libc::F_GETFD) };
            assert_ne!(close_on_exec & libc::FD_CLOEXEC, 0);
        });
    }

    #[test]
    fn a_moved_socket_gives_up_its_private_port() {
        use super::super::net;
        with_test_cx(|cx, _| {
            let (near, _far) = std::os::unix::net::UnixStream::pair().unwrap();
            let near = Mutex::new(Some(OwnedFd::from(near)));
            dial_cx(cx, move |_, _, _| {
                near.lock()
                    .unwrap()
                    .take()
                    .map(|fd| (fd, 0))
                    .ok_or(libc::EIO)
            });
            let fd =
                net::socket(cx, AF_INET, SOCK_STREAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            assert_eq!(
                guest_connect(cx, fd, [93, 184, 216, 34], 443),
                Err(Errno::EINPROGRESS)
            );
            let sock = socket_of_fd(cx, fd);
            let name = with(&sock, |u| {
                let port = u16::from_be_bytes([u.addr.borrow()[2], u.addr.borrow()[3]]);
                Name::Inet(u.net_id(), SOCK_STREAM, AF_INET, port)
            });
            assert!(cx.k().unix.lookup(&name).is_some());
            deliver_until(cx, |cx| is_inet(cx, fd));
            assert!(cx.k().unix.lookup(&name).is_none());
        });
    }

    fn private_listener(
        cx: &mut Cx<'_>,
        family: i32,
        bind_addr: &[u8],
        v6only: Option<bool>,
    ) -> (SocketRef, u16) {
        let srv: SocketRef = Rc::new(RefCell::new(socket(SOCK_STREAM, 0).unwrap()));
        with(&srv, |u| u.inet_family = Some(family));
        if let Some(on) = v6only {
            with(&srv, |u| {
                setsockopt(
                    u,
                    IPPROTO_IPV6,
                    IPV6_V6ONLY,
                    &(i32::from(on)).to_le_bytes(),
                    (false, false),
                )
                .unwrap();
            });
        }
        bind(cx, &srv, bind_addr).unwrap();
        with(&srv, |u| listen(u, 4, cx.ucred())).unwrap();
        let port = with(&srv, |u| {
            let addr = u.addr.borrow();
            u16::from_be_bytes([addr[2], addr[3]])
        });
        (srv, port)
    }

    fn private_client(cx: &mut Cx<'_>, family: i32, addr: &[u8]) -> SocketRef {
        let cli: SocketRef = Rc::new(RefCell::new(socket(SOCK_STREAM, 0).unwrap()));
        with(&cli, |u| u.inet_family = Some(family));
        let file = OpenFile::new(FileKind::Socket(cli.clone()), oflags::O_RDWR);
        connect(cx, &cli, &file, true, addr).unwrap();
        cli
    }

    #[test]
    fn private_ipv6_wildcard_listener_accepts_ipv4_unless_v6only() {
        with_test_cx(|cx, _| {
            cx.k().private_inet = true;

            // Dual-stack [::] listener: an IPv4 connection to 127.0.0.1 reaches it.
            let (srv, port) = private_listener(cx, AF_INET6, &sockaddr_in6([0; 16], 0), None);
            let option = |cx: &Cx<'_>, s: &SocketRef| {
                with(s, |u| {
                    getsockopt(u, IPPROTO_IPV6, IPV6_V6ONLY, &cx.pid_ns(), &cx.cred()).unwrap()
                })
            };
            assert_eq!(option(cx, &srv), 0i32.to_le_bytes());
            let cli = private_client(cx, AF_INET, &sockaddr_in([127, 0, 0, 1], port));
            let client_addr = with(&cli, |u| u.addr.borrow().clone());
            let client_port = u16::from_be_bytes([client_addr[2], client_addr[3]]);
            let mut accepted_peer = [0u8; 28];
            accepted_peer[..2].copy_from_slice(&(AF_INET6 as u16).to_le_bytes());
            accepted_peer[2..4].copy_from_slice(&client_port.to_be_bytes());
            accepted_peer[18..20].copy_from_slice(&[0xff, 0xff]);
            accepted_peer[20..24].copy_from_slice(&[127, 0, 0, 1]);
            let (accepted, accepted_addr) = accept(cx, &srv, true).unwrap();
            assert_eq!(with(&accepted, |u| u.inet_family), Some(AF_INET6));
            assert_eq!(accepted_addr, accepted_peer);
            assert_eq!(
                with(&accepted, |u| sockname(u, true)).unwrap(),
                accepted_peer
            );
            assert_eq!(
                with(&accepted, |u| sockname(u, false)).unwrap(),
                sockaddr_in6([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], port)
            );
            assert_eq!(
                with(&cli, |u| sockname(u, true)).unwrap(),
                sockaddr_in([127, 0, 0, 1], port).to_vec()
            );
            assert_eq!(
                with(&cli, |u| sockname(u, false)).unwrap(),
                sockaddr_in([127, 0, 0, 1], client_port).to_vec()
            );
            send(cx, &cli, true, b"hi", &[], &[], 0).unwrap();
            assert_eq!(recv(cx, &accepted, true, 16, 0, 0).unwrap().data, b"hi");

            // V6ONLY [::] listener: IPv4 is refused.
            let (v6only, port) =
                private_listener(cx, AF_INET6, &sockaddr_in6([0; 16], 0), Some(true));
            assert_eq!(option(cx, &v6only), 1i32.to_le_bytes());
            let cli: SocketRef = Rc::new(RefCell::new(socket(SOCK_STREAM, 0).unwrap()));
            with(&cli, |u| u.inet_family = Some(AF_INET));
            let file = OpenFile::new(FileKind::Socket(cli.clone()), oflags::O_RDWR);
            assert_eq!(
                connect(cx, &cli, &file, true, &sockaddr_in([127, 0, 0, 1], port)),
                Err(Errno::ECONNREFUSED)
            );
            drop(v6only);
        });
    }

    #[test]
    fn deferred_udp_size_limit_follows_the_effective_destination_family() {
        use super::super::net;
        with_test_cx(|cx, _| {
            dial_cx(cx, |_, _, _| Err(libc::EIO));
            let a4 = sockaddr_in([93, 184, 216, 34], 53);
            let v4 = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            let sock4 = socket_of_fd(cx, v4);
            assert_eq!(
                net::send(cx, &sock4, true, &vec![0u8; 65_508], &a4, &[], 0),
                Err(Errno::EMSGSIZE)
            );
            assert_eq!(
                net::send(cx, &sock4, true, &vec![0u8; 65_507], &a4, &[], 0),
                Ok(65_507)
            );

            let v6 =
                net::socket(cx, AF_INET6, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            let sock6 = socket_of_fd(cx, v6);
            let mapped = sockaddr_in6(
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 93, 184, 216, 34],
                53,
            );
            // Put the IPv6 socket's first dial in flight, then exercise sends to both forms of
            // IPv4 destination (they queue while the dial is in flight).
            assert_eq!(net::send(cx, &sock6, true, b"x", &mapped, &[], 0), Ok(1));
            assert_eq!(
                net::send(cx, &sock6, true, &vec![0u8; 65_508], &a4, &[], 0),
                Err(Errno::EMSGSIZE)
            );
            assert_eq!(
                net::send(cx, &sock6, true, &vec![0u8; 65_507], &a4, &[], 0),
                Ok(65_507)
            );
            assert_eq!(
                net::send(cx, &sock6, true, &vec![0u8; 65_508], &mapped, &[], 0),
                Err(Errno::EMSGSIZE)
            );
            assert_eq!(
                net::send(cx, &sock6, true, &vec![0u8; 65_507], &mapped, &[], 0),
                Ok(65_507)
            );
            let v6dst = sockaddr_in6(
                "2606:4700:10::ac42:93f3"
                    .parse::<std::net::Ipv6Addr>()
                    .unwrap()
                    .octets(),
                53,
            );
            assert_eq!(
                net::send(cx, &sock6, true, &vec![0u8; 65_508], &v6dst, &[], 0),
                Ok(65_508)
            );
            deliver_until(cx, |cx| cx.k().dial_pending.is_empty());
        });
    }

    #[test]
    fn a_deferred_flush_error_is_reported_to_a_send_only_datagram_socket() {
        use super::super::{net, put};
        with_test_cx(|cx, _| {
            let Some(server) = udp_dial_cx(cx) else {
                return;
            };
            let (ip, port) = server_v4(&server);
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32 | SOCK_NONBLOCK, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in(ip, port)).unwrap();
            put(cx, DIAL_BASE, *b"ok").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Ok(2)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));
            let sock = socket_of_fd(cx, fd);
            let pending = PendingDial {
                file: Weak::new(),
                peer: Vec::new(),
                connected: false,
                queued: vec![(vec![0; 65_536], sockaddr_in(ip, port).to_vec())],
                result: Default::default(),
                epoch: cx.k().network_epoch,
            };
            first_datagrams(&sock, &pending);
            put(cx, DIAL_BASE, *b"hi").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Err(Errno::EMSGSIZE)
            );
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 2, 0, DIAL_BASE + 64, 16),
                Ok(2)
            );
            let mut buf = [0u8; 16];
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 2);
            assert_eq!(&buf[..2], b"ok");
            assert_eq!(server.recv_from(&mut buf).unwrap().0, 2);
            assert_eq!(&buf[..2], b"hi");
        });
    }

    #[test]
    fn a_moved_timed_receive_returns_eintr_on_a_signal() {
        use super::super::{net, put};
        with_test_cx(|cx, task| {
            let (host, worker) = test_relay_pair();
            spawn_test_relay(host);
            dial_cx(cx, move |_, _, _| {
                worker
                    .try_clone()
                    .map(|fd| (fd, 0))
                    .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
            });
            let fd = net::socket(cx, AF_INET, SOCK_DGRAM as u32, 0).unwrap() as i32;
            put(cx, DIAL_BASE + 64, sockaddr_in([93, 184, 216, 34], 53)).unwrap();
            put(cx, DIAL_BASE, *b"x").unwrap();
            assert_eq!(
                net::sendto(cx, fd, DIAL_BASE, 1, 0, DIAL_BASE + 64, 16),
                Ok(1)
            );
            deliver_until(cx, |cx| is_inet(cx, fd));
            let sock = socket_of_fd(cx, fd);
            if let Socket::Inet(s) = &mut *sock.borrow_mut() {
                s.rcvtimeo = Some(Duration::from_millis(400));
            }
            task.pending
                .borrow_mut()
                .add(crate::process::Signal::USR1, Default::default(), false);
            let started = Instant::now();
            assert_eq!(
                net::recvfrom(cx, fd, DIAL_BASE, 16, 0, 0, 0),
                Err(Errno::EINTR)
            );
            assert!(started.elapsed() < Duration::from_millis(200));
        });
    }

    #[test]
    fn so_timestamp_stamps_datagrams_at_send_and_follows_linux_flags() {
        // The control messages as (level, type, payload).
        fn cmsgs(control: &[u8]) -> Vec<(i32, i32, Vec<u8>)> {
            let mut out = Vec::new();
            let mut off = 0;
            while off + CMSG_HDR <= control.len() {
                let h = &control[off..];
                let len = u64::from_le_bytes(h[..8].try_into().unwrap()) as usize;
                let level = i32::from_le_bytes(h[8..12].try_into().unwrap());
                let ty = i32::from_le_bytes(h[12..16].try_into().unwrap());
                out.push((level, ty, h[CMSG_HDR..len].to_vec()));
                off += len.next_multiple_of(8);
            }
            out
        }
        // A timestamp payload in nanoseconds, its second field scaled by `unit`.
        fn nanos(data: &[u8], unit: i128) -> i128 {
            let sec = i64::from_le_bytes(data[..8].try_into().unwrap()) as i128;
            let frac = i64::from_le_bytes(data[8..16].try_into().unwrap()) as i128;
            sec * 1_000_000_000 + frac * unit
        }
        let now = || {
            let (sec, nsec) = realtime();
            sec as i128 * 1_000_000_000 + nsec as i128
        };
        const NAMES: [i32; 4] = [
            SO_TIMESTAMP_OLD,
            SO_TIMESTAMPNS_OLD,
            SO_TIMESTAMP_NEW,
            SO_TIMESTAMPNS_NEW,
        ];

        with_test_cx(|cx, _| {
            // getsockopt after each setsockopt, as Linux's sk_getsockopt reports the flags.
            let (a, b) = pair_refs(cx, SOCK_DGRAM);
            let get = |cx: &Cx<'_>| NAMES.map(|n| get_int_opt(cx, &b, n));
            assert_eq!(get(cx), [0, 0, 0, 0]);
            set_int_opt(&b, SO_TIMESTAMPNS_NEW, 1);
            assert_eq!(get(cx), [0, 0, 1, 1]);
            set_int_opt(&b, SO_TIMESTAMP_NEW, 1);
            assert_eq!(get(cx), [0, 0, 1, 0]);
            set_int_opt(&b, SO_TIMESTAMPNS_OLD, 1);
            assert_eq!(get(cx), [0, 1, 0, 0]);
            set_int_opt(&b, SO_TIMESTAMP_OLD, 0);
            assert_eq!(get(cx), [0, 0, 0, 0]);
            assert_eq!(
                with(&b, |u| setsockopt(
                    u,
                    SOL_SOCKET,
                    SO_TIMESTAMP_OLD,
                    &[1, 0],
                    (false, false)
                )),
                Err(Errno::EINVAL)
            );

            // SO_TIMESTAMP: a timeval taken at send, ahead of SCM_CREDENTIALS.
            set_int_opt(&b, SO_TIMESTAMP_OLD, 1);
            set_int_opt(&b, SO_PASSCRED, 1);
            let before = now();
            send(cx, &a, true, b"one", &[], &[], 0).unwrap();
            let sent = now();
            std::thread::sleep(Duration::from_millis(2));
            let m = recv(cx, &b, true, 16, 128, 0).unwrap();
            assert_eq!(m.data, b"one");
            let c = cmsgs(&m.control);
            assert_eq!(c.len(), 2);
            assert_eq!(
                (c[0].0, c[0].1, c[0].2.len()),
                (SOL_SOCKET, SO_TIMESTAMP_OLD, 16)
            );
            let t = nanos(&c[0].2, 1000);
            assert!(
                (before / 1000 * 1000..=sent).contains(&t),
                "{before} <= {t} <= {sent}"
            );
            assert_eq!((c[1].0, c[1].1), (SOL_SOCKET, SCM_CREDENTIALS));

            // No room for the payload: the header is cut to what fits and MSG_CTRUNC is set.
            send(cx, &a, true, b"two", &[], &[], 0).unwrap();
            let m = recv(cx, &b, true, 16, CMSG_HDR, 0).unwrap();
            assert_eq!(
                (m.control.len(), m.flags & MSG_CTRUNC),
                (CMSG_HDR, MSG_CTRUNC)
            );
            set_int_opt(&b, SO_PASSCRED, 0);

            // A datagram queued while the option was off is stamped when first read and keeps that
            // time; SO_TIMESTAMPNS_NEW gives nanoseconds.
            set_int_opt(&b, SO_TIMESTAMP_OLD, 0);
            send(cx, &a, true, b"three", &[], &[], 0).unwrap();
            set_int_opt(&b, SO_TIMESTAMPNS_NEW, 1);
            let before = now();
            let peeked = recv(cx, &b, true, 16, 64, MSG_PEEK).unwrap();
            let c = cmsgs(&peeked.control);
            assert_eq!((c.len(), c[0].1), (1, SO_TIMESTAMPNS_NEW));
            assert!(nanos(&c[0].2, 1) >= before);
            let m = recv(cx, &b, true, 16, 64, 0).unwrap();
            assert_eq!(m.control, peeked.control);

            // Seqpacket records are stamped too; stream reads carry no timestamp.
            let (a, b) = pair_refs(cx, SOCK_SEQPACKET);
            set_int_opt(&b, SO_TIMESTAMPNS_OLD, 1);
            send(cx, &a, true, b"rec", &[], &[], 0).unwrap();
            let c = cmsgs(&recv(cx, &b, true, 16, 64, 0).unwrap().control);
            assert_eq!((c.len(), c[0].1), (1, SO_TIMESTAMPNS_OLD));
            let (a, b) = pair_refs(cx, SOCK_STREAM);
            set_int_opt(&b, SO_TIMESTAMP_OLD, 1);
            assert_eq!(get_int_opt(cx, &b, SO_TIMESTAMP_OLD), 1);
            send(cx, &a, true, b"bytes", &[], &[], 0).unwrap();
            assert!(recv(cx, &b, true, 16, 64, 0).unwrap().control.is_empty());
        });
    }
}
