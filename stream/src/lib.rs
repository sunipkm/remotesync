//! Hands records and files to the local RemoteSync daemon, which streams
//! them to another device (see RemoteSync's docs/proposals/streams.md).
//!
//! A program opens a stream to a device, then hands it records (sensor
//! readings, which the receiving device collects into files) or whole
//! files (images). The daemon keeps them until the device acknowledges
//! them: in memory, and on disk when its memory budget is exceeded or it
//! stops. On Linux, files are handed over as memory-backed files
//! (`memfd`), without copying them between the processes.
//!
//! ```no_run
//! use remotesync_stream::{Stream, proto::{Boundary, Content, Format, Open}};
//! let mut gps = Stream::open(&Open::records("lab-nas", "gps", Format::Jsonl, Boundary::Hour))?;
//! gps.record(br#"{"lat":42.6,"lon":-71.3}"#)?;
//! gps.flush()?;
//! # Ok::<(), std::io::Error>(())
//! ```

pub mod proto;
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
            Reply::Flushed => Err(other("unexpected reply")),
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
    /// start.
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
            Reply::Opened { .. } => Err(other("unexpected reply")),
        }
    }
}
