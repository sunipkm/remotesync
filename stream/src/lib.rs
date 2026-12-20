//! Hands records and files to the local RemoteSync daemon, which streams
//! them to another device (see RemoteSync's docs/STREAMS.md).
//!
//! A program opens a stream to a device, then hands it records (sensor
//! readings, which the receiving device collects into files) or whole
//! files (images). The daemon keeps them until the device acknowledges
//! them: in memory, and on disk when its memory budget is exceeded or it
//! stops. On Linux, files are handed over as memory-backed files
//! (`memfd`), without copying them between the processes.
//! The stream socket, and so `Stream` and `Consumer`, are available on
//! Unix (Linux and macOS) only.
//!
//! ```no_run
//! # #[cfg(unix)] {
//! use remotesync_stream::{Stream, proto::{Boundary, Format, Open}};
//! let mut gps = Stream::open(&Open::records("lab-nas", "gps", Format::Jsonl, Boundary::Hour))?;
//! gps.record(br#"{"lat":42.6,"lon":-71.3}"#)?;
//! gps.flush()?;
//! # }
//! # Ok::<(), std::io::Error>(())
//! ```

#[cfg(unix)]
pub mod bus;
pub mod proto;
#[cfg(feature = "writer")]
pub mod records;
#[cfg(target_os = "linux")]
pub mod shared;
#[cfg(unix)]
pub mod unix;

#[cfg(unix)]
use std::io::{self, Read, Write};
use std::path::PathBuf;

#[cfg(unix)]
use proto::{Memory, Open, Reply, Request};

/// The daemon's stream socket: `$REMOTESYNC_STREAM_SOCKET`, or
/// `stream.sock` in RemoteSync's home (`$REMOTESYNC_HOME`, or the OS
/// configuration directory's `remotesync`).
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("REMOTESYNC_STREAM_SOCKET") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("REMOTESYNC_HOME").map_or_else(
        || {
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("remotesync")
        },
        PathBuf::from,
    );
    home.join(proto::SOCKET_FILE)
}

/// Who is behind a connection that this program accepted on this device's
/// localhost, for example a web server: `from` is the connection's other
/// end. None: it did not come through RemoteSync. Ask while the connection
/// is open.
#[cfg(unix)]
pub fn caller(from: std::net::SocketAddr) -> io::Result<Option<proto::Caller>> {
    caller_at(&socket_path(), from)
}

/// The same from the daemon listening at `socket`.
#[cfg(unix)]
pub fn caller_at(
    socket: &std::path::Path,
    from: std::net::SocketAddr,
) -> io::Result<Option<proto::Caller>> {
    let sock = std::os::unix::net::UnixStream::connect(socket)?;
    let wait = Some(std::time::Duration::from_secs(2));
    sock.set_read_timeout(wait)?;
    sock.set_write_timeout(wait)?;
    let protocol = proto::PROTOCOL;
    (&sock).write_all(&proto::frame(&Request::Caller { protocol, from })?)?;
    match unix::FdReader::new(sock).message::<Reply>()? {
        Some(Reply::Caller { caller }) => Ok(caller),
        // An earlier daemon does not know the request.
        Some(Reply::Error { why }) if why.contains("unknown variant") => Err(other(
            "RemoteSync on this device does not state who connects: update it",
        )),
        Some(Reply::Refused { why } | Reply::Error { why }) => Err(other(why)),
        Some(_) => Err(other("unexpected reply")),
        None => Err(other("the daemon closed the connection")),
    }
}

#[cfg(unix)]
fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// An open stream: one connection to the daemon.
#[cfg(unix)]
pub struct Stream {
    sock: std::os::unix::net::UnixStream,
    memory: Memory,
}

#[cfg(unix)]
impl Stream {
    /// Opens a stream through the daemon at [`socket_path`].
    pub fn open(open: &Open) -> io::Result<Stream> {
        Stream::open_at(&socket_path(), open)
    }

    /// Opens a stream through the daemon listening at `socket`.
    pub fn open_at(socket: &std::path::Path, open: &Open) -> io::Result<Stream> {
        let sock = std::os::unix::net::UnixStream::connect(socket)?;
        let mut s = Stream {
            sock,
            memory: open.memory,
        };
        s.send(&Request::Open(open.clone()), &[])?;
        match s.reply()? {
            Reply::Opened { memory, .. } => {
                s.memory = memory;
                Ok(s)
            }
            Reply::Refused { why } | Reply::Error { why } => Err(other(why)),
            Reply::Flushed | Reply::Consuming { .. } | Reply::Bus { .. } | Reply::Caller { .. } => {
                Err(other("unexpected reply"))
            }
        }
    }

    /// The stream's memory budget, as the daemon granted it.
    pub fn memory(&self) -> Memory {
        self.memory
    }

    fn send(&mut self, req: &Request, data: &[u8]) -> io::Result<()> {
        let head = proto::frame(req)?;
        self.sock.write_all(&head)?;
        self.sock.write_all(data)
    }

    fn reply(&mut self) -> io::Result<Reply> {
        let mut len = [0; 4];
        self.sock.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > proto::MAX_FRAME {
            return Err(other("oversized reply"));
        }
        let mut buf = vec![0; len];
        self.sock.read_exact(&mut buf)?;
        serde_json::from_slice(&buf).map_err(other)
    }

    /// Hands over a record, timed by the daemon as it arrives.
    pub fn record(&mut self, data: &[u8]) -> io::Result<()> {
        self.record_inner(None, data)
    }

    /// Hands over a record of time `time_ms` (Unix milliseconds, UTC).
    pub fn record_at(&mut self, time_ms: i64, data: &[u8]) -> io::Result<()> {
        self.record_inner(Some(time_ms), data)
    }

    fn record_inner(&mut self, time_ms: Option<i64>, data: &[u8]) -> io::Result<()> {
        let len = u32::try_from(data.len())
            .ok()
            .filter(|&n| n <= proto::RECORD_MAX)
            .ok_or_else(|| other(format!("a record of {} bytes", data.len())))?;
        self.send(&Request::Record { time_ms, len }, data)
    }

    /// Hands over a whole file, `path` relative to the stream
    /// (`/`-separated), of time `time_ms` (none: now). On Linux it goes
    /// as a memory-backed file.
    pub fn file(&mut self, path: &str, time_ms: Option<i64>, data: &[u8]) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let fd = unix::memfd(path, data)?;
            self.file_fd(path, time_ms, fd)
        }
        #[cfg(not(target_os = "linux"))]
        {
            if data.len() as u64 > proto::INLINE_MAX {
                return Err(other(format!("{path}: hand it over with file_fd")));
            }
            let req = Request::File {
                path: path.into(),
                time_ms,
                len: data.len() as u64,
                fd: false,
            };
            self.send(&req, data)
        }
    }

    /// Hands over an open file (for example a `memfd` the program wrote
    /// an image into) without copying it; the daemon reads it from its
    /// start. If it is a memory file sealed with [`shared::seal`], the
    /// daemon sends it from the same memory.
    pub fn file_fd(
        &mut self,
        path: &str,
        time_ms: Option<i64>,
        file: std::fs::File,
    ) -> io::Result<()> {
        let len = file.metadata()?.len();
        let req = Request::File {
            path: path.into(),
            time_ms,
            len,
            fd: true,
        };
        let head = proto::frame(&req)?;
        unix::send_with_fd(&self.sock, &head, &file)
    }

    /// Waits until the daemon holds everything handed over so far (in its
    /// outbox, not yet delivered).
    pub fn flush(&mut self) -> io::Result<()> {
        self.send(&Request::Flush, &[])?;
        match self.reply()? {
            Reply::Flushed => Ok(()),
            Reply::Refused { why } | Reply::Error { why } => Err(other(why)),
            Reply::Opened { .. }
            | Reply::Consuming { .. }
            | Reply::Bus { .. }
            | Reply::Caller { .. } => Err(other("unexpected reply")),
        }
    }
}

/// The consumer of incoming streams: a program (such as NASd) that takes
/// over the streams this device receives, and places their data itself.
/// The daemon acknowledges data to the sender only after the consumer's
/// answer says it is in place (see [`proto::Incoming`]).
#[cfg(unix)]
pub struct Consumer {
    reader: unix::FdReader,
    answers: Answers,
    memory: bool,
}

/// Sends a consumer's answers; cloned to answer from other threads.
#[cfg(unix)]
#[derive(Clone)]
pub struct Answers {
    sock: std::sync::Arc<std::sync::Mutex<std::os::unix::net::UnixStream>>,
}

/// A message from the daemon, with the records that follow
/// `Incoming::Records` (time, data).
#[cfg(unix)]
#[derive(Debug)]
pub struct Delivery {
    pub msg: proto::Incoming,
    pub records: Vec<(i64, Vec<u8>)>,
    /// The sealed memory file that travels with `Incoming::Memory`.
    pub file: Option<std::fs::File>,
}

#[cfg(unix)]
impl Consumer {
    /// Takes over incoming streams through the daemon at [`socket_path`].
    pub fn open() -> io::Result<Consumer> {
        Consumer::open_at(&socket_path())
    }

    /// Takes over incoming streams through the daemon listening at `socket`.
    pub fn open_at(socket: &std::path::Path) -> io::Result<Consumer> {
        let sock = std::os::unix::net::UnixStream::connect(socket)?;
        let answers = Answers {
            sock: std::sync::Arc::new(std::sync::Mutex::new(sock.try_clone()?)),
        };
        let mut reader = unix::FdReader::new(sock);
        answers.send_frame(&proto::frame(&Request::Consume {
            protocol: proto::PROTOCOL,
        })?)?;
        match reader.message::<Reply>()? {
            Some(Reply::Consuming { memory, .. }) => Ok(Consumer {
                reader,
                answers,
                memory,
            }),
            Some(Reply::Refused { why } | Reply::Error { why }) => Err(other(why)),
            Some(_) => Err(other("unexpected reply")),
            None => Err(other("the daemon closed the connection")),
        }
    }

    /// Whether the daemon hands files over in memory (`Taken::Memory`).
    pub fn memory(&self) -> bool {
        self.memory
    }

    /// Where answers go (to send them from another thread).
    pub fn answers(&self) -> Answers {
        self.answers.clone()
    }

    /// The next message from the daemon; none once it closes the
    /// connection.
    pub fn receive(&mut self) -> io::Result<Option<Delivery>> {
        let Some(msg) = self.reader.message::<proto::Incoming>()? else {
            return Ok(None);
        };
        let records = match &msg {
            proto::Incoming::Records { bytes, count, .. } => {
                let mut b = vec![0; *bytes as usize];
                self.reader.read_exact(&mut b)?;
                let records = proto::decode_records(&b)?;
                if records.len() != *count as usize {
                    return Err(other("a batch's count is wrong"));
                }
                records
            }
            _ => Vec::new(),
        };
        let file = match &msg {
            proto::Incoming::Memory { .. } => {
                let fd = self.reader.take_fd();
                Some(fd.ok_or_else(|| other("a file without its memory"))?.into())
            }
            _ => None,
        };
        Ok(Some(Delivery { msg, records, file }))
    }
}

#[cfg(unix)]
impl Answers {
    fn send_frame(&self, bytes: &[u8]) -> io::Result<()> {
        let sock = self
            .sock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (&*sock).write_all(bytes)
    }

    /// Sends an answer.
    pub fn send(&self, msg: &proto::Taken) -> io::Result<()> {
        self.send_frame(&proto::frame(msg)?)
    }

    /// Answers an offer: the daemon writes the file from byte `offset`
    /// into `file`, opened for writing by the consumer.
    pub fn write_to(&self, sid: u64, offset: u64, file: &std::fs::File) -> io::Result<()> {
        let head = proto::frame(&proto::Taken::WriteTo { sid, offset })?;
        let sock = self
            .sock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unix::send_with_fd(&sock, &head, file)
    }
}
