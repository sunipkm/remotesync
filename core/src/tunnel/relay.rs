//! Lets `remotesync tunnel` and `forward` use the running app or daemon
//! (its live connections) over the local control socket. After the request
//! line and the answer line, both ways carry frames: u32 length (big-endian)
//! and data; length 0 ends that way.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::Rule;
use crate::node::{Node, Waits};
use remotesync_net::transport::Stream;

pub fn write_chunk(w: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    w.write_all(&(data.len() as u32).to_be_bytes())?;
    w.write_all(data)?;
    w.flush()
}

/// A datagram's chunk: its length has the top bit set.
const DATAGRAM: u32 = 1 << 31;

/// A datagram (see `transport::Datagrams`), as a chunk of its own.
pub fn write_datagram(w: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    w.write_all(&(data.len() as u32 | DATAGRAM).to_be_bytes())?;
    w.write_all(data)?;
    w.flush()
}

/// A route's chunk: its length has the second bit set, and its one byte
/// says whether the stream goes through the relay.
const ROUTE: u32 = 1 << 30;

/// The stream's path, as a chunk of its own: whether it goes through the
/// relay (sent to programs of service links, see [`pipe_with`]).
pub fn write_route(w: &mut impl Write, relayed: bool) -> std::io::Result<()> {
    w.write_all(&(1 | ROUTE).to_be_bytes())?;
    w.write_all(&[u8::from(relayed)])?;
    w.flush()
}

/// What a chunk carries.
pub enum Frame {
    /// The stream's bytes; empty at the end.
    Bytes(Vec<u8>),
    Datagram(Vec<u8>),
    /// The stream's path changed: through the relay, or not.
    Route(bool),
}

/// The next chunk, of the stream's bytes or a datagram.
pub fn read_frame(r: &mut impl Read) -> std::io::Result<Frame> {
    let mut len = [0u8; 4];
    if let Err(e) = r.read_exact(&mut len) {
        return if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Ok(Frame::Bytes(Vec::new()))
        } else {
            Err(e)
        };
    }
    let len = u32::from_be_bytes(len);
    let datagram = len & DATAGRAM != 0;
    let route = len & ROUTE != 0;
    let len = (len & !DATAGRAM & !ROUTE) as usize;
    if len > 1 << 20 {
        return Err(std::io::Error::other("chunk too large"));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    Ok(if route {
        Frame::Route(buf.first() == Some(&1))
    } else if datagram {
        Frame::Datagram(buf)
    } else {
        Frame::Bytes(buf)
    })
}

/// The next chunk of the stream's bytes (datagrams skipped); empty at
/// the end.
pub fn read_chunk(r: &mut impl Read) -> std::io::Result<Vec<u8>> {
    loop {
        if let Frame::Bytes(b) = read_frame(r)? {
            return Ok(b);
        }
    }
}

/// A local connection read and written from two threads at once: the
/// control socket, or (tests) a socket pair. Concrete impls only: a
/// generic bound over `&C: Read + Write` sends the macOS compiler into
/// Core Foundation's impls until it gives up.
pub trait Conn: Send + Sync {
    fn read_some(&self, buf: &mut [u8]) -> std::io::Result<usize>;
    fn write_some(&self, buf: &[u8]) -> std::io::Result<usize>;
    fn flush_out(&self) -> std::io::Result<()>;
}

impl Conn for interprocess::local_socket::Stream {
    fn read_some(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut r: &interprocess::local_socket::Stream = self;
        r.read(buf)
    }
    fn write_some(&self, buf: &[u8]) -> std::io::Result<usize> {
        let mut w: &interprocess::local_socket::Stream = self;
        w.write(buf)
    }
    fn flush_out(&self) -> std::io::Result<()> {
        let mut w: &interprocess::local_socket::Stream = self;
        w.flush()
    }
}

#[cfg(unix)]
impl Conn for std::os::unix::net::UnixStream {
    fn read_some(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut r: &std::os::unix::net::UnixStream = self;
        r.read(buf)
    }
    fn write_some(&self, buf: &[u8]) -> std::io::Result<usize> {
        let mut w: &std::os::unix::net::UnixStream = self;
        w.write(buf)
    }
    fn flush_out(&self) -> std::io::Result<()> {
        let mut w: &std::os::unix::net::UnixStream = self;
        w.flush()
    }
}

/// A [`Conn`] as `Read` and `Write`.
struct Io<'a>(&'a dyn Conn);

impl Read for Io<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read_some(buf)
    }
}

impl Write for Io<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write_some(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush_out()
    }
}

/// The running instance's side of `remotesync tunnel`: opens the tunnel,
/// answers, then relays chunks until either side ends.
pub fn serve_tunnel(node: Arc<Node>, conn: Arc<dyn Conn>, device: String, port: u16) {
    let waits = node.waits.clone();
    let answer = |ok: bool, msg: String| {
        let line = serde_json::to_string(&crate::ipc::IpcResponse { ok, message: msg })
            .unwrap_or_default();
        let mut c = Io(&*conn);
        c.write_all(format!("{line}\n").as_bytes())
    };
    let Some(device) = node.find_device(&device) else {
        let _ = answer(false, format!("no device matches {device:?}"));
        return;
    };
    let opened = waits.block_on(node.tunnel_to(&device, port));
    let stream = match opened.unwrap_or_else(|| Err(anyhow!(crate::cli::ENDED))) {
        Ok(s) => s,
        Err(e) => {
            let _ = answer(false, format!("{e:#}"));
            return;
        }
    };
    if answer(true, "ok".into()).is_err() {
        return;
    }
    pipe(&waits, conn, stream);
}

/// Why a relay ended, when this program does.
const ENDED: &str = "RemoteSync ended";

/// Relays chunks between `conn` and `stream` until either side ends.
pub fn pipe(waits: &Waits, conn: Arc<dyn Conn>, stream: Stream) {
    let _ = pipe_with(waits, conn, stream, None, false);
}

/// [`pipe`], with the stream's datagrams too (as datagram chunks), and,
/// with `routes`, its path: whether it goes through the relay, at the
/// start and whenever that changes (as route chunks).
pub fn pipe_with(
    waits: &Waits,
    conn: Arc<dyn Conn>,
    stream: Stream,
    datagrams: Option<remotesync_net::transport::Datagrams>,
    routes: bool,
) -> String {
    use remotesync_net::transport::Kind;
    let mut path = routes.then(|| stream.path());
    let mut datagrams = datagrams.map(Arc::new);
    let up_datagrams = datagrams.clone();
    let (mut rd, mut wr) = tokio::io::split(stream);
    let up = {
        let conn = conn.clone();
        let waits = waits.clone();
        std::thread::spawn(move || {
            let mut c = Io(&*conn);
            let why = loop {
                match read_frame(&mut c) {
                    Ok(Frame::Bytes(d)) if !d.is_empty() => {
                        match waits.block_on(wr.write_all(&d)) {
                            Some(Ok(())) => {}
                            Some(Err(e)) => break format!("sending to the device failed ({e})"),
                            None => break ENDED.to_string(),
                        }
                    }
                    Ok(Frame::Datagram(d)) => {
                        if let Some(dg) = &up_datagrams {
                            let _ = dg.send(&d);
                        }
                    }
                    // Programs send none (the path is the device's to say).
                    Ok(Frame::Route(_)) => {}
                    Ok(Frame::Bytes(_)) => break "the program ended it".to_string(),
                    Err(e) => break format!("the program disconnected ({e})"),
                }
            };
            let _ = waits.block_on(wr.shutdown());
            why
        })
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut c = Io(&*conn);
    enum Got {
        Read(std::io::Result<usize>),
        Datagram(Option<bytes::Bytes>),
        /// The path changed (None: it no longer can).
        Route(bool),
    }
    let relayed = |p: &Option<remotesync_net::transport::PathWatch>| {
        p.as_ref().is_some_and(|w| w.kind() == Kind::Relay)
    };
    if path.is_some() && write_route(&mut c, relayed(&path)).is_err() {
        path = None;
    }
    let down = loop {
        let got = waits.block_on(async {
            tokio::select! {
                r = rd.read(&mut buf) => Got::Read(r),
                d = async {
                    match &datagrams {
                        Some(dg) => dg.recv().await,
                        None => std::future::pending().await,
                    }
                } => Got::Datagram(d),
                p = async {
                    match path.as_mut() {
                        Some(w) => w.changed().await.is_some(),
                        None => std::future::pending().await,
                    }
                } => Got::Route(p),
            }
        });
        let Some(got) = got else {
            break ENDED.to_string();
        };
        match got {
            Got::Read(Ok(n)) if n > 0 => {
                if write_chunk(&mut c, buf.get(..n).unwrap_or_default()).is_err() {
                    break "the program disconnected".to_string();
                }
            }
            Got::Datagram(Some(d)) => {
                if write_datagram(&mut c, &d).is_err() {
                    break "the program disconnected".to_string();
                }
            }
            // The connection's datagrams ended: the stream goes on,
            // without them (else their end is met again at once).
            Got::Datagram(None) => datagrams = None,
            Got::Route(true) => {
                if write_route(&mut c, relayed(&path)).is_err() {
                    break "the program disconnected".to_string();
                }
            }
            // The path can't change any more.
            Got::Route(false) => path = None,
            Got::Read(Ok(_)) => break "the device ended it".to_string(),
            Got::Read(Err(e)) => break format!("the device's stream failed ({e})"),
        }
    };
    let _ = write_chunk(&mut c, &[]);
    let up = up
        .join()
        .unwrap_or_else(|_| "the relay's thread failed".to_string());
    format!("from the device: {down}; to the device: {up}")
}

/// The running instance's side of `remotesync forward`: runs the rules,
/// sending what they say as lines, until the command goes away.
pub fn serve_forward(node: Arc<Node>, conn: Arc<dyn Conn>, rules: Vec<Rule>) {
    let rt = node.rt.clone();
    let rules = match rules
        .into_iter()
        .map(|r| node.resolve_rule(r))
        .collect::<Result<Vec<_>>>()
    {
        Ok(r) => r,
        Err(e) => {
            let line = serde_json::to_string(&crate::ipc::IpcResponse {
                ok: false,
                message: format!("{e:#}"),
            })
            .unwrap_or_default();
            let mut c = Io(&*conn);
            let _ = c.write_all(format!("{line}\n").as_bytes());
            return;
        }
    };
    {
        let line = serde_json::to_string(&crate::ipc::IpcResponse {
            ok: true,
            message: "ok".into(),
        })
        .unwrap_or_default();
        let mut c = Io(&*conn);
        if c.write_all(format!("{line}\n").as_bytes()).is_err() {
            return;
        }
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let tasks: Vec<_> = rules
        .into_iter()
        .map(|rule| {
            let node = node.clone();
            let tx = tx.clone();
            rt.spawn(async move {
                let text = rule.to_string();
                if let Err(e) = node.run_forward(rule, tx.clone()).await {
                    let _ = tx.send(format!("{text}: {e:#}"));
                }
            })
        })
        .collect();
    drop(tx);
    let writer = {
        let conn = conn.clone();
        let waits = node.waits.clone();
        std::thread::spawn(move || {
            let mut c = Io(&*conn);
            while let Some(line) = waits.block_on(rx.recv()).flatten() {
                if write_chunk(&mut c, line.as_bytes()).is_err() {
                    break;
                }
            }
        })
    };
    // Until the command ends (its connection closes).
    let mut c = Io(&*conn);
    while matches!(read_chunk(&mut c), Ok(d) if !d.is_empty()) {}
    for t in tasks {
        t.abort();
    }
    let _ = writer.join();
}
