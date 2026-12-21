//! The seccomp filter installed in an isolated workspace worker before guest code runs.
//!
//! The worker process holds the host descriptors handed out by the network broker. A hostile
//! worker can re-aim or abuse them through syscalls Android's app seccomp permits, so this filter
//! denies:
//! - `connect` (re-aiming a connection), `sendto` with a destination (a connected stream ignores
//!   one, but a connected UDP socket can be redirected), and `MSG_FASTOPEN` on `sendto`/`sendmsg`;
//! - `io_uring_setup` (a ring can issue denied syscalls without the process syscall entry);
//! - `bind`, `socketpair`, `socket(AF_PACKET|AF_NETLINK|SOCK_RAW|SOCK_PACKET)`;
//! - privileged socket options (`IP_TRANSPARENT`, `IP_HDRINCL`, `IP_FREEBIND`,
//!   `IPV6_TRANSPARENT`, `IPV6_HDRINCL`, `SO_BINDTODEVICE`, `SO_MARK`);
//! - syscall numbers with the x32/ABI high bit set, and any architecture other than AArch64 and
//!   x86_64 (compat ABIs fail the arch check; the x32 bit shares `AUDIT_ARCH_X86_64`).
//!
//! What the filter cannot express, and what already constrains it on Android:
//! - `sendmsg` takes `msg_name` inside a user `struct msghdr`, which seccomp BPF cannot
//!   dereference. A destination is ignored on connected TCP/SEQPACKET sockets (the only
//!   descriptors the host hands out), and unconnected UDP sockets need a new socket.
//! - New socket creation is denied by SELinux for isolated workers:
//!   `system/sepolicy/private/isolated_app.te` allows only `tcp_socket`/`udp_socket` descriptors
//!   received over IPC from `ephemeral_app`, `priv_app` or `untrusted_app_all`, with the comment
//!   "New socket creation is not permitted"; `system/sepolicy/private/app_neverallows.te` also
//!   neverallows netlink, packet and raw socket classes for `all_untrusted_apps` (which includes
//!   `isolated_app`). The host app (`untrusted_app_all`) is what creates and connects descriptors.
//! - The privileged socket options also require `CAP_NET_ADMIN`/`CAP_NET_RAW` (and the raw/packet
//!   sockets `CAP_NET_RAW`); `system/sepolicy/private/app.te` neverallows all capabilities for
//!   `appdomain` except bluetooth/network_stack, so isolated workers lack them even before the
//!   filter.

use std::os::raw::{c_int, c_ulong};

#[derive(Clone, Copy)]
#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_ALU_AND_K: u16 = 0x54;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const MSG_FASTOPEN: u32 = 0x2000_0000;

const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
const SECCOMP_DATA_ARGS: u32 = 16;
const ARG_BYTES: u32 = 8;

// Socket constants from Linux's headers (the libc crate's Android surface omits some of them).
const SOL_SOCKET: u32 = 1;
const SOL_IP: u32 = 0;
const SOL_IPV6: u32 = 41;
const IP_HDRINCL: u32 = 3;
const IP_FREEBIND: u32 = 15;
const IP_TRANSPARENT: u32 = 19;
const IPV6_HDRINCL: u32 = 36;
const IPV6_TRANSPARENT: u32 = 75;
const SO_BINDTODEVICE: u32 = 25;
const SO_MARK: u32 = 36;
const AF_PACKET: u32 = 17;
const AF_NETLINK: u32 = 16;
const SOCK_RAW: u32 = 3;
const SOCK_PACKET: u32 = 10;
const SOCK_TYPE_MASK: u32 = 0xf;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

// Both ABIs can reach the kernel: native AArch64, and x86_64 when an ARM64 app runs under
// x86_64 ndk_translation (the emulator's ARM support). Syscall numbers are from Linux's
// asm-generic and x86_64 tables.
const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

const AARCH64_SYS_SOCKET: u32 = 198;
const AARCH64_SYS_SOCKETPAIR: u32 = 199;
const AARCH64_SYS_BIND: u32 = 200;
const AARCH64_SYS_CONNECT: u32 = 203;
const AARCH64_SYS_SENDTO: u32 = 206;
const AARCH64_SYS_SETSOCKOPT: u32 = 208;
const AARCH64_SYS_SENDMSG: u32 = 211;
const AARCH64_SYS_IO_URING_SETUP: u32 = 425;

const X86_64_SYS_SOCKET: u32 = 41;
const X86_64_SYS_CONNECT: u32 = 42;
const X86_64_SYS_SENDTO: u32 = 44;
const X86_64_SYS_SENDMSG: u32 = 46;
const X86_64_SYS_BIND: u32 = 49;
const X86_64_SYS_SOCKETPAIR: u32 = 53;
const X86_64_SYS_SETSOCKOPT: u32 = 54;
const X86_64_SYS_IO_URING_SETUP: u32 = 425;

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("worker seccomp filter supports arm64 and x86_64 only");

// Keep the hardcoded numbers in step with libc for the ABI this build targets.
#[cfg(target_arch = "aarch64")]
const _: () = assert!(
    AARCH64_SYS_SOCKET == libc::SYS_socket as u32
        && AARCH64_SYS_SOCKETPAIR == libc::SYS_socketpair as u32
        && AARCH64_SYS_BIND == libc::SYS_bind as u32
        && AARCH64_SYS_CONNECT == libc::SYS_connect as u32
        && AARCH64_SYS_SENDTO == libc::SYS_sendto as u32
        && AARCH64_SYS_SETSOCKOPT == libc::SYS_setsockopt as u32
        && AARCH64_SYS_SENDMSG == libc::SYS_sendmsg as u32
        && AARCH64_SYS_IO_URING_SETUP == libc::SYS_io_uring_setup as u32
);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(
    X86_64_SYS_SOCKET == libc::SYS_socket as u32
        && X86_64_SYS_SOCKETPAIR == libc::SYS_socketpair as u32
        && X86_64_SYS_BIND == libc::SYS_bind as u32
        && X86_64_SYS_CONNECT == libc::SYS_connect as u32
        && X86_64_SYS_SENDTO == libc::SYS_sendto as u32
        && X86_64_SYS_SETSOCKOPT == libc::SYS_setsockopt as u32
        && X86_64_SYS_SENDMSG == libc::SYS_sendmsg as u32
        && X86_64_SYS_IO_URING_SETUP == libc::SYS_io_uring_setup as u32
);

fn arg(index: u32) -> u32 {
    SECCOMP_DATA_ARGS + index * ARG_BYTES
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Label {
    ArchArm64,
    ArchX86_64,
    Socket,
    Sendto,
    Sendmsg,
    Setsockopt,
    SockOptSocket,
    SockOptIp,
    SockOptIpv6,
    Deny,
}

#[derive(Clone, Copy)]
enum Target {
    Next,
    Label(Label),
}

struct Program {
    code: Vec<SockFilter>,
    labels: Vec<(Label, usize)>,
    fixups: Vec<(usize, bool, Label)>,
}

impl Program {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    fn label(&mut self, label: Label) {
        self.labels.push((label, self.code.len()));
    }

    fn add(&mut self, code: u16, k: u32, jt: Target, jf: Target) {
        let index = self.code.len();
        if let Target::Label(label) = jt {
            self.fixups.push((index, true, label));
        }
        if let Target::Label(label) = jf {
            self.fixups.push((index, false, label));
        }
        self.code.push(SockFilter {
            code,
            jt: 0,
            jf: 0,
            k,
        });
    }

    fn ld(&mut self, offset: u32) {
        self.add(BPF_LD_W_ABS, offset, Target::Next, Target::Next);
    }

    fn and(&mut self, mask: u32) {
        self.add(BPF_ALU_AND_K, mask, Target::Next, Target::Next);
    }

    fn jeq(&mut self, k: u32, jt: Target, jf: Target) {
        self.add(BPF_JEQ_K, k, jt, jf);
    }

    fn jset(&mut self, mask: u32, jt: Target, jf: Target) {
        self.add(BPF_JSET_K, mask, jt, jf);
    }

    fn ret(&mut self, value: u32) {
        self.add(BPF_RET_K, value, Target::Next, Target::Next);
    }

    fn finish(mut self) -> Vec<SockFilter> {
        for (index, is_jt, label) in self.fixups {
            let target = self
                .labels
                .iter()
                .find_map(|&(candidate, offset)| (candidate == label).then_some(offset))
                .expect("seccomp jump target has a label");
            let offset = target
                .checked_sub(index + 1)
                .expect("seccomp jumps are forward-only");
            assert!(offset <= u8::MAX as usize, "seccomp jump exceeds u8");
            if is_jt {
                self.code[index].jt = offset as u8;
            } else {
                self.code[index].jf = offset as u8;
            }
        }
        self.code
    }
}

/// Installs the worker's syscall filter on every thread (`TSYNC`). Call before guest code runs.
pub fn install() -> Result<(), i32> {
    let filter = filter();
    apply(&filter)
}

fn filter() -> Vec<SockFilter> {
    use Label::*;
    use Target::{Label as L, Next};

    let mut p = Program::new();
    // Wrong architecture (compat syscalls) -> deny.
    p.ld(SECCOMP_DATA_ARCH);
    p.jeq(AUDIT_ARCH_AARCH64, L(ArchArm64), Next);
    p.jeq(AUDIT_ARCH_X86_64, L(ArchX86_64), L(Deny));

    p.label(ArchArm64);
    p.ld(SECCOMP_DATA_NR);
    // x32 syscalls keep AUDIT_ARCH_X86_64 and set bit 30 in nr; deny that bit everywhere.
    p.jset(X32_SYSCALL_BIT, L(Deny), Next);
    p.jeq(AARCH64_SYS_CONNECT, L(Deny), Next);
    p.jeq(AARCH64_SYS_IO_URING_SETUP, L(Deny), Next);
    p.jeq(AARCH64_SYS_BIND, L(Deny), Next);
    p.jeq(AARCH64_SYS_SOCKETPAIR, L(Deny), Next);
    p.jeq(AARCH64_SYS_SOCKET, L(Socket), Next);
    p.jeq(AARCH64_SYS_SENDTO, L(Sendto), Next);
    p.jeq(AARCH64_SYS_SENDMSG, L(Sendmsg), Next);
    p.jeq(AARCH64_SYS_SETSOCKOPT, L(Setsockopt), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(ArchX86_64);
    p.ld(SECCOMP_DATA_NR);
    p.jset(X32_SYSCALL_BIT, L(Deny), Next);
    p.jeq(X86_64_SYS_CONNECT, L(Deny), Next);
    p.jeq(X86_64_SYS_IO_URING_SETUP, L(Deny), Next);
    p.jeq(X86_64_SYS_BIND, L(Deny), Next);
    p.jeq(X86_64_SYS_SOCKETPAIR, L(Deny), Next);
    p.jeq(X86_64_SYS_SOCKET, L(Socket), Next);
    p.jeq(X86_64_SYS_SENDTO, L(Sendto), Next);
    p.jeq(X86_64_SYS_SENDMSG, L(Sendmsg), Next);
    p.jeq(X86_64_SYS_SETSOCKOPT, L(Setsockopt), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(Socket);
    p.ld(arg(0));
    p.jeq(AF_PACKET, L(Deny), Next);
    p.jeq(AF_NETLINK, L(Deny), Next);
    p.ld(arg(1));
    p.and(SOCK_TYPE_MASK);
    p.jeq(SOCK_RAW, L(Deny), Next);
    p.jeq(SOCK_PACKET, L(Deny), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(Sendto);
    // Any destination on sendto is refused; a null destination is a connected send.
    p.ld(arg(4));
    p.jeq(0, Next, L(Deny));
    p.ld(arg(4) + 4);
    p.jeq(0, Next, L(Deny));
    p.ld(arg(3));
    p.jset(MSG_FASTOPEN, L(Deny), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(Sendmsg);
    p.ld(arg(2));
    p.jset(MSG_FASTOPEN, L(Deny), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(Setsockopt);
    p.ld(arg(1));
    p.jeq(SOL_SOCKET, L(SockOptSocket), Next);
    p.jeq(SOL_IP, L(SockOptIp), Next);
    p.jeq(SOL_IPV6, L(SockOptIpv6), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(SockOptSocket);
    p.ld(arg(2));
    p.jeq(SO_BINDTODEVICE, L(Deny), Next);
    p.jeq(SO_MARK, L(Deny), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(SockOptIp);
    p.ld(arg(2));
    p.jeq(IP_HDRINCL, L(Deny), Next);
    p.jeq(IP_FREEBIND, L(Deny), Next);
    p.jeq(IP_TRANSPARENT, L(Deny), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(SockOptIpv6);
    p.ld(arg(2));
    p.jeq(IPV6_HDRINCL, L(Deny), Next);
    p.jeq(IPV6_TRANSPARENT, L(Deny), Next);
    p.ret(SECCOMP_RET_ALLOW);

    p.label(Deny);
    p.ret(SECCOMP_RET_ERRNO | libc::EPERM as u32);
    p.finish()
}

fn apply(filter: &[SockFilter]) -> Result<(), i32> {
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    // SAFETY: `prog` points at a valid filter array for the duration of the syscall.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(last_errno());
        }
        let rc = libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER as c_int,
            libc::SECCOMP_FILTER_FLAG_TSYNC as c_ulong,
            &prog as *const SockFprog,
        );
        if rc != 0 {
            return Err(last_errno());
        }
    }
    Ok(())
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod tests {
    use super::*;

    fn errno() -> i32 {
        // SAFETY: the thread-local errno pointer is valid.
        unsafe { *libc::__errno_location() }
    }

    macro_rules! denied {
        ($call:expr) => {{
            let rc = $call;
            rc == -1 && errno() == libc::EPERM
        }};
    }

    #[test]
    fn the_filter_denies_re_aiming_and_abusive_sockets_in_a_child() {
        let filter = filter();
        let mut pair = [0i32; 2];
        // Create the allowed-path socketpair before the filter denies socketpair(2).
        // SAFETY: `pair` is a valid two-element array.
        let paired =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, pair.as_mut_ptr()) };
        // SAFETY: fork is used only to run sandboxed libc calls in the child, which calls _exit.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let mut ok = paired == 0 && apply(&filter).is_ok();
            let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            let addr = libc::sockaddr_in {
                sin_family: libc::AF_INET as _,
                sin_port: 1u16.to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
                },
                sin_zero: [0; 8],
            };
            let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            let byte = [0u8; 1];
            let ptr = byte.as_ptr().cast::<libc::c_void>();
            // SAFETY: all pointers/sizes below point at live stack data.
            unsafe {
                ok &= denied!(libc::connect(
                    fd,
                    &addr as *const _ as *const libc::sockaddr,
                    len,
                ));
                ok &= denied!(libc::sendto(
                    fd,
                    ptr,
                    1,
                    libc::MSG_FASTOPEN,
                    &addr as *const _ as *const libc::sockaddr,
                    len,
                ));
                ok &= denied!(libc::sendto(
                    fd,
                    ptr,
                    1,
                    0,
                    &addr as *const _ as *const libc::sockaddr,
                    len,
                ));
                ok &= libc::sendto(pair[0], ptr, 1, 0, std::ptr::null(), 0) == 1;
                let iov = libc::iovec {
                    iov_base: ptr as *mut libc::c_void,
                    iov_len: 1,
                };
                let mut msg: libc::msghdr = std::mem::zeroed();
                msg.msg_iov = &iov as *const _ as *mut libc::iovec;
                msg.msg_iovlen = 1;
                ok &= libc::sendmsg(pair[0], &msg, 0) == 1;
                ok &= denied!(libc::sendmsg(pair[0], &msg, libc::MSG_FASTOPEN));
                ok &= denied!(libc::syscall(
                    libc::SYS_io_uring_setup,
                    1u32,
                    std::ptr::null_mut::<libc::c_void>(),
                ));
                ok &= denied!(libc::syscall(
                    (X32_SYSCALL_BIT | libc::SYS_getpid as u32) as libc::c_long,
                ));
                ok &= denied!(libc::bind(pair[0], std::ptr::null(), 0));
                let mut denied_pair = [0i32; 2];
                ok &= denied!(libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_DGRAM,
                    0,
                    denied_pair.as_mut_ptr(),
                ));
                ok &= denied!(libc::socket(AF_PACKET as i32, SOCK_RAW as i32, 0));
                ok &= denied!(libc::socket(AF_NETLINK as i32, SOCK_RAW as i32, 0));
                ok &= denied!(libc::socket(
                    libc::AF_INET,
                    SOCK_RAW as i32,
                    libc::IPPROTO_ICMP,
                ));
                let value = 1i32;
                let val = &value as *const _ as *const libc::c_void;
                for (level, name) in [
                    (SOL_IP, IP_HDRINCL),
                    (SOL_IP, IP_FREEBIND),
                    (SOL_IP, IP_TRANSPARENT),
                    (SOL_IPV6, IPV6_HDRINCL),
                    (SOL_IPV6, IPV6_TRANSPARENT),
                    (SOL_SOCKET, SO_BINDTODEVICE),
                    (SOL_SOCKET, SO_MARK),
                ] {
                    ok &= denied!(libc::setsockopt(
                        pair[0],
                        level as c_int,
                        name as c_int,
                        val,
                        4,
                    ));
                }
                ok &= libc::setsockopt(pair[0], libc::SOL_SOCKET, libc::SO_SNDBUF, val, 4) == 0;
            }
            // SAFETY: _exit terminates the forked child without running parent destructors.
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        if paired == 0 {
            // SAFETY: `pair` was created by socketpair in the parent.
            unsafe {
                libc::close(pair[0]);
                libc::close(pair[1]);
            }
        }
        let mut status = 0;
        // SAFETY: `pid` is the child just forked above.
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        assert!(
            status & 0x7f == 0 && status >> 8 == 0,
            "child status {status}"
        );
    }
}
