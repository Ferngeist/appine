//! Framed messages over a connected AF_UNIX stream, each optionally carrying one file descriptor.
//!
//! Frame: u32 LE payload length, then the payload. The descriptor rides on the header bytes as
//! SCM_RIGHTS. Calls in each direction must be serialized by the caller.

use std::fs::File;
use std::io::{self, Error, ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

// Bounds what a hostile peer can make this side allocate.
pub(super) const MAX_FRAME: usize = 256 * 1024;
const HEADER: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Channel {
    sock: UnixStream,
}

impl Channel {
    pub fn new(sock: UnixStream) -> io::Result<Self> {
        sock.set_read_timeout(Some(TIMEOUT))?;
        sock.set_write_timeout(Some(TIMEOUT))?;
        Ok(Self { sock })
    }

    /// The isolated worker's end: Android does not let it set socket options, and the host it
    /// waits for is trusted (and shuts the socket down to stop it).
    pub(super) fn untimed(sock: UnixStream) -> Self {
        Self { sock }
    }

    /// Waits for the first byte (or EOF) of a new request between operations, when the
    /// guest may be computing or idle. A partially received frame still has the read timeout.
    pub(super) fn wait_request(&self) -> io::Result<()> {
        let mut p = libc::pollfd {
            fd: self.sock.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let ready = unsafe { libc::poll(&mut p, 1, -1) };
            if ready > 0 {
                return Ok(());
            }
            let err = Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    pub fn send(&self, data: &[u8], file: Option<&File>) -> io::Result<()> {
        if data.len() > MAX_FRAME {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "broker frame too large",
            ));
        }
        // One write: a peer frozen or killed between two would leave half a frame
        let mut frame = Vec::with_capacity(HEADER + data.len());
        frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
        frame.extend_from_slice(data);
        self.send_all(&frame, file.map(|f| f.as_raw_fd()))
    }

    /// The next frame; UnexpectedEof once the peer hung up, also in the middle of one.
    pub fn recv(&self) -> io::Result<(Vec<u8>, Option<File>)> {
        let mut header = [0u8; HEADER];
        let mut file = None;
        let mut got = 0;
        while got < HEADER {
            let n = self.recv_some(&mut header[got..], &mut file)?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            got += n;
        }
        let len = u32::from_le_bytes(header) as usize;
        if len > MAX_FRAME {
            return Err(Error::new(ErrorKind::InvalidData, "broker frame too large"));
        }
        let mut data = vec![0; len];
        (&self.sock).read_exact(&mut data)?;
        Ok((data, file))
    }

    /// Sends all of `buf`; `fd` goes with the first chunk only.
    fn send_all(&self, mut buf: &[u8], mut fd: Option<RawFd>) -> io::Result<()> {
        let mut cmsg = [0u64; 4];
        while !buf.is_empty() {
            let mut iov = libc::iovec {
                iov_base: buf.as_ptr() as *mut _,
                iov_len: buf.len(),
            };
            // SAFETY: zeroed msghdr is valid; all pointers outlive the sendmsg call
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if let Some(fd) = fd {
                // SAFETY: cmsg holds CMSG_SPACE(4) bytes, u64-aligned
                unsafe {
                    let space = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
                    debug_assert!(space <= size_of_val(&cmsg));
                    msg.msg_control = cmsg.as_mut_ptr().cast();
                    msg.msg_controllen = space as _;
                    let c = libc::CMSG_FIRSTHDR(&msg);
                    (*c).cmsg_level = libc::SOL_SOCKET;
                    (*c).cmsg_type = libc::SCM_RIGHTS;
                    (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
                    libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd);
                }
            }
            // SAFETY: msg is fully initialized above
            let n = unsafe { libc::sendmsg(self.sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
            if n < 0 {
                let e = Error::last_os_error();
                if e.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            fd = None;
            buf = &buf[n as usize..];
        }
        Ok(())
    }

    /// One recvmsg into `buf`; adopts at most one descriptor into `file` across a frame header.
    fn recv_some(&self, buf: &mut [u8], file: &mut Option<File>) -> io::Result<usize> {
        // Room for two fds so a second one is seen and rejected rather than truncated.
        let mut cmsg = [0u64; 4];
        loop {
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            // SAFETY: zeroed msghdr is valid; all pointers outlive the recvmsg call
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg.as_mut_ptr().cast();
            msg.msg_controllen = size_of_val(&cmsg) as _;
            // SAFETY: msg is fully initialized above
            let n =
                unsafe { libc::recvmsg(self.sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let e = Error::last_os_error();
                if e.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            // Take ownership of every received fd first so all are closed on any error path.
            let mut fds = Vec::new();
            let mut foreign = false;
            // SAFETY: walking the control buffer the kernel just filled, bounded by msg_controllen
            unsafe {
                let mut c = libc::CMSG_FIRSTHDR(&msg);
                while !c.is_null() {
                    if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                        let bytes = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                        let p = libc::CMSG_DATA(c).cast::<RawFd>();
                        for i in 0..bytes / size_of::<RawFd>() {
                            fds.push(File::from_raw_fd(p.add(i).read_unaligned()));
                        }
                    } else {
                        foreign = true;
                    }
                    c = libc::CMSG_NXTHDR(&msg, c);
                }
            }
            if msg.msg_flags & libc::MSG_CTRUNC != 0 {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "broker ancillary data truncated",
                ));
            }
            if foreign || fds.len() + usize::from(file.is_some()) > 1 {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "unexpected broker descriptors",
                ));
            }
            *file = fds.pop().or(file.take());
            return Ok(n as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn round_trips_payload_with_and_without_descriptor() {
        let (a, b) = UnixStream::pair().unwrap();
        let (a, b) = (Channel::new(a).unwrap(), Channel::new(b).unwrap());

        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (rd, mut wr) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
        wr.write_all(b"via fd").unwrap();
        drop(wr);

        a.send(b"with", Some(&rd)).unwrap();
        a.send(b"", None).unwrap();

        let (data, file) = b.recv().unwrap();
        assert_eq!(data, b"with");
        let mut got = String::new();
        file.expect("descriptor").read_to_string(&mut got).unwrap();
        assert_eq!(got, "via fd");

        let (data, file) = b.recv().unwrap();
        assert!(data.is_empty());
        assert!(file.is_none());

        assert_eq!(
            a.send(&vec![0; MAX_FRAME + 1], None).unwrap_err().kind(),
            ErrorKind::InvalidInput,
        );
        // An oversized peer header is rejected without reading or allocating its payload.
        (&a.sock)
            .write_all(&((MAX_FRAME + 1) as u32).to_le_bytes())
            .unwrap();
        assert_eq!(b.recv().unwrap_err().kind(), ErrorKind::InvalidData);
    }
}
