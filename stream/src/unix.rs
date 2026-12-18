//! File descriptors over the stream socket (`SCM_RIGHTS`): the program's
//! side sends one with a message; the daemon's side reads messages and
//! collects the descriptors that came with them.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Room for a few descriptors' control message.
const CMSG_ROOM: usize = 64;

/// Descriptors received are close-on-exec: atomically where the system
/// supports it (Linux), otherwise set right after `recvmsg`.
#[cfg(any(target_os = "linux", target_os = "android"))]
const RECV_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const RECV_FLAGS: libc::c_int = 0;

/// A memory-backed file (Linux `memfd`) holding `data`, read from its
/// start.
#[cfg(target_os = "linux")]
pub fn memfd(name: &str, data: &[u8]) -> io::Result<std::fs::File> {
    use std::io::Seek;
    let cname = std::ffi::CString::new(name.replace('\0', "_")).unwrap_or_default();
    // SAFETY: a valid C string; the descriptor returned is ours to own.
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created and is owned by nothing else.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(data)?;
    file.rewind()?;
    Ok(file)
}

/// Sends `bytes` with `file`'s descriptor attached, then whatever of
/// `bytes` the first call didn't take.
pub fn send_with_fd(sock: &UnixStream, bytes: &[u8], file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let mut cmsg = [0u8; CMSG_ROOM];
    // SAFETY: `msg` points at live buffers for the duration of the call;
    // the control message is laid out with the CMSG macros within `cmsg`.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut libc::c_int, fd);
        libc::sendmsg(sock.as_raw_fd(), &msg, 0)
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    (&*sock).write_all(&bytes[sent as usize..])
}

/// Reads a stream socket, keeping the descriptors that arrive with its
/// bytes, in order.
pub struct FdReader {
    sock: UnixStream,
    buf: VecDeque<u8>,
    fds: VecDeque<OwnedFd>,
}

impl FdReader {
    pub fn new(sock: UnixStream) -> FdReader {
        FdReader {
            sock,
            buf: VecDeque::new(),
            fds: VecDeque::new(),
        }
    }

    pub fn socket(&self) -> &UnixStream {
        &self.sock
    }

    /// Reads more: false at the end.
    fn fill(&mut self) -> io::Result<bool> {
        let mut data = [0u8; 64 << 10];
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        let mut cmsg = [0u8; CMSG_ROOM * 4];
        // SAFETY: as in `send_with_fd`; the kernel fills `data` and `cmsg`
        // within their lengths, and each SCM_RIGHTS descriptor received is
        // taken into an `OwnedFd` once.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = cmsg.len() as _;
            let n = libc::recvmsg(self.sock.as_raw_fd(), &mut msg, RECV_FLAGS);
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                        / size_of::<libc::c_int>();
                    let p = libc::CMSG_DATA(c) as *const libc::c_int;
                    for i in 0..count {
                        let fd = std::ptr::read_unaligned(p.add(i));
                        // Without MSG_CMSG_CLOEXEC (macOS), the descriptor is
                        // marked close-on-exec here, before anything can fork.
                        #[cfg(not(any(target_os = "linux", target_os = "android")))]
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                        self.fds.push_back(OwnedFd::from_raw_fd(fd));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
            if n == 0 {
                return Ok(false);
            }
            self.buf.extend(&data[..n as usize]);
        }
        Ok(true)
    }

    /// Fills `out` completely.
    pub fn read_exact(&mut self, out: &mut [u8]) -> io::Result<()> {
        while self.buf.len() < out.len() {
            if !self.fill()? {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let n = out.len();
        for (o, b) in out.iter_mut().zip(self.buf.drain(..n)) {
            *o = b;
        }
        Ok(())
    }

    /// The next message, or `None` at the end.
    pub fn message<T: for<'de> serde::Deserialize<'de>>(&mut self) -> io::Result<Option<T>> {
        while self.buf.len() < 4 {
            if !self.fill()? {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
        }
        let mut len = [0u8; 4];
        self.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > crate::proto::MAX_FRAME {
            return Err(io::Error::other("oversized message"));
        }
        let mut buf = vec![0; len];
        self.read_exact(&mut buf)?;
        serde_json::from_slice(&buf)
            .map(Some)
            .map_err(io::Error::other)
    }

    /// The oldest descriptor received and not yet taken.
    pub fn take_fd(&mut self) -> Option<OwnedFd> {
        self.fds.pop_front()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_memfd_travels_with_its_message() {
        let (a, b) = UnixStream::pair().unwrap();
        let file = memfd("img.fits", b"pixels").unwrap();
        send_with_fd(
            &a,
            &crate::proto::frame(&crate::proto::Request::Flush).unwrap(),
            &file,
        )
        .unwrap();
        drop(file);
        let mut r = FdReader::new(b);
        assert_eq!(
            r.message::<crate::proto::Request>().unwrap(),
            Some(crate::proto::Request::Flush)
        );
        let mut got = String::new();
        std::fs::File::from(r.take_fd().unwrap())
            .read_to_string(&mut got)
            .unwrap();
        assert_eq!(got, "pixels");
        drop(a);
        assert!(r.message::<crate::proto::Request>().unwrap().is_none());
    }
}
