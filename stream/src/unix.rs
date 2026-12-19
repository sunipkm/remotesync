//! File descriptors over the stream socket (`SCM_RIGHTS`): the program's
//! side sends one with a message; the daemon's side reads messages and
//! collects the descriptors that came with them.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};

/// Room for a few descriptors' control messages, when receiving.
const CMSG_ROOM: usize = 256;

/// Descriptors received are close-on-exec: atomically where the system
/// supports it (Linux), otherwise set right after `recvmsg`.
#[cfg(any(target_os = "linux", target_os = "android"))]
const RECV_FLAGS: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const RECV_FLAGS: RecvFlags = RecvFlags::empty();

/// A memory-backed file (Linux `memfd`) holding `data`, read from its
/// start. It is sealed, so programs that receive it share its memory (see
/// [`crate::shared`]).
#[cfg(target_os = "linux")]
pub fn memfd(name: &str, data: &[u8]) -> io::Result<std::fs::File> {
    use std::io::Seek;
    let fd = rustix::fs::memfd_create(
        name.replace('\0', "_"),
        rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
    )?;
    let mut file = std::fs::File::from(fd);
    file.write_all(data)?;
    file.rewind()?;
    crate::shared::seal(&file)?;
    Ok(file)
}

/// Sends `bytes` with `file`'s descriptor attached, then whatever of
/// `bytes` the first call didn't take.
pub fn send_with_fd(sock: &UnixStream, bytes: &[u8], file: &impl AsFd) -> io::Result<()> {
    let fds = [file.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("no room for the descriptor"));
    }
    let sent = rustix::net::sendmsg(
        sock,
        &[IoSlice::new(bytes)],
        &mut control,
        SendFlags::empty(),
    )?;
    (&*sock).write_all(bytes.get(sent..).unwrap_or_default())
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
        let mut space = [MaybeUninit::uninit(); CMSG_ROOM];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let n = rustix::net::recvmsg(
            &self.sock,
            &mut [IoSliceMut::new(&mut data)],
            &mut control,
            RECV_FLAGS,
        )?
        .bytes;
        for msg in control.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = msg {
                for fd in fds {
                    // Without MSG_CMSG_CLOEXEC (macOS), the descriptor is
                    // marked close-on-exec here, before anything can fork.
                    #[cfg(not(any(target_os = "linux", target_os = "android")))]
                    let _ = rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC);
                    self.fds.push_back(fd);
                }
            }
        }
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend(data.get(..n).unwrap_or_default());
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
