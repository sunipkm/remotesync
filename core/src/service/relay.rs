//! A service spoken by another process on this computer (the remote
//! desktop viewer, a window of its own): it can't reach devices itself,
//! so the running app or daemon opens the service and relays its stream
//! over the control socket, as `remotesync tunnel` does.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow};

use super::Flow;
use crate::node::Node;
use crate::tunnel::relay::{Conn, Frame, pipe_with, read_frame, write_chunk, write_datagram};

/// The answer's word for a path with datagrams.
const WITH_DATAGRAMS: &str = "ok, with datagrams";
/// Before the device a taken stream came from, in the answer.
const FROM: &str = "; from ";

/// The running instance's side of [`crate::ipc::IpcRequest::Service`]:
/// opens `service` on `device` (a name or ID), answers, then relays
/// until either side ends.
pub fn serve(node: Arc<Node>, conn: Arc<dyn Conn>, device: String, service: String) {
    let answer = |ok: bool, message: String| {
        let line =
            serde_json::to_string(&crate::ipc::IpcResponse { ok, message }).unwrap_or_default();
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            match conn.write_some(rest) {
                Ok(0) | Err(_) => return,
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
            }
        }
        let _ = conn.flush_out();
    };
    let Some(id) = node.find_device(&device) else {
        answer(false, format!("no device matches {device:?}"));
        return;
    };
    let waits = node.waits.clone();
    let opened = waits.block_on(node.open_service(&id, &service, Flow::Any));
    match opened.unwrap_or_else(|| Err(anyhow::anyhow!(crate::cli::ENDED))) {
        Ok(stream) => {
            let datagrams = stream.datagrams(waits.handle());
            answer(
                true,
                (if datagrams.is_some() {
                    WITH_DATAGRAMS
                } else {
                    "ok"
                })
                .into(),
            );
            log::info!("service {service} on {device}: relaying");
            let opened = parked(|p| {
                p.next += 1;
                p.opened.insert(p.next, (service.clone(), id.clone()));
                p.next
            });
            let _session = (service == super::DESKTOP).then(|| node.desktop_session(&id));
            // Its program hears whether it goes through the relay.
            let ended = pipe_with(&waits, conn, stream, datagrams, true);
            parked(|p| p.opened.remove(&opened));
            log::info!("service {service} on {device}: ended ({ended})");
        }
        Err(e) => answer(false, format!("{e:#}")),
    }
}

/// Streams offered to a program of this computer ([`offer`]), and those
/// taken and still running, by ID.
static PARKED: std::sync::Mutex<Option<Parked>> = std::sync::Mutex::new(None);

/// A program's claim: where the stream goes.
pub type Claim = std::sync::mpsc::Sender<crate::transport::Stream>;

/// An offered stream: its kind, the device it comes from (an ID), and
/// where a claim goes.
type Offered = (&'static str, String, tokio::sync::mpsc::Sender<Claim>);

#[derive(Default)]
struct Parked {
    next: u64,
    offered: std::collections::HashMap<u64, Offered>,
    /// Taken and running: their kinds, and the devices they come from.
    running: std::collections::HashMap<u64, (&'static str, String)>,
    /// Streams this computer's programs opened ([`serve`]) and still
    /// relayed: their services, and the devices (IDs) they go to.
    opened: std::collections::HashMap<u64, (String, String)>,
}

fn parked<T>(f: impl FnOnce(&mut Parked) -> T) -> T {
    let mut p = PARKED.lock().unwrap_or_else(|e| e.into_inner());
    f(p.get_or_insert_with(Parked::default))
}

/// Offers an incoming stream (of `kind`, a call say) to a program of
/// this computer, which claims it with [`Link::take`] and the ID
/// returned: the program in the user's session that plays the call,
/// where this RemoteSync may run elsewhere (Windows' session 0). The
/// offerer keeps the stream meanwhile (it may read a cancel on it), and
/// hands it over when a claim arrives on the receiver; [`withdraw`] ends
/// the offer.
/// `peer`: the device (an ID) it comes from.
pub fn offer(kind: &'static str, peer: &str) -> (u64, tokio::sync::mpsc::Receiver<Claim>) {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let id = parked(|p| {
        p.next += 1;
        let id = p.next;
        p.offered.insert(id, (kind, peer.to_string(), tx));
        id
    });
    (id, rx)
}

/// Ends offer `id` (answered, given up, cancelled).
pub fn withdraw(id: u64) {
    parked(|p| p.offered.remove(&id));
}

/// How many streams of `kind` were taken and still run.
pub fn running(kind: &str) -> usize {
    parked(|p| p.running.values().filter(|(k, _)| *k == kind).count())
}

/// Whether a stream with device `peer` (an ID) runs: one of `kind` that
/// it opened and a program took, or one of `service` that a program of
/// this computer opened to it.
pub fn with(kind: &str, service: &str, peer: &str) -> bool {
    parked(|p| {
        p.running.values().any(|(k, d)| *k == kind && d == peer)
            || p.opened.values().any(|(s, d)| s == service && d == peer)
    })
}

/// The running instance's side of [`crate::ipc::IpcRequest::Take`]:
/// hands parked stream `id` over, and relays until either side ends.
pub fn serve_parked(node: Arc<Node>, conn: Arc<dyn Conn>, id: u64) {
    let answer = |ok: bool, message: String| {
        let line =
            serde_json::to_string(&crate::ipc::IpcResponse { ok, message }).unwrap_or_default();
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            match conn.write_some(rest) {
                Ok(0) | Err(_) => return,
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
            }
        }
        let _ = conn.flush_out();
    };
    let gone = || format!("nothing is waiting as {id} (answered elsewhere, or abandoned)");
    let Some((kind, peer, offerer)) = parked(|p| p.offered.remove(&id)) else {
        answer(false, gone());
        return;
    };
    let (claim, handed) = std::sync::mpsc::channel();
    let stream = match offerer.try_send(claim) {
        Ok(()) => handed.recv_timeout(std::time::Duration::from_secs(5)).ok(),
        Err(_) => None,
    };
    let Some(stream) = stream else {
        answer(false, gone());
        return;
    };
    parked(|p| p.running.insert(id, (kind, peer.clone())));
    let datagrams = stream.datagrams(&node.rt);
    // The device it comes from, after the path's word (see `Link::new`).
    answer(
        true,
        format!(
            "{}{FROM}{peer}",
            if datagrams.is_some() {
                WITH_DATAGRAMS
            } else {
                "ok"
            }
        ),
    );
    log::info!("{kind} {id}: taken, relaying");
    let ended = pipe_with(&node.waits, conn, stream, datagrams, false);
    log::info!("{kind} {id}: ended ({ended})");
    parked(|p| p.running.remove(&id));
}

/// A service's stream with a device, through the running RemoteSync.
pub struct Link {
    conn: Arc<interprocess::local_socket::Stream>,
    /// One chunk written at a time (several threads send).
    writing: std::sync::Mutex<()>,
    /// The path carries datagrams ([`Link::send_datagram`]).
    datagrams: bool,
    /// Datagrams that arrived, as the reader meets them.
    arrived: Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>>,
    /// The device at the other end (a name or ID), where known.
    peer: Option<String>,
    /// The stream goes through the relay, as the running RemoteSync last
    /// said (its route chunks, which readers meet).
    relayed: Arc<std::sync::atomic::AtomicBool>,
}

impl Link {
    /// Opens `service` on `device`. Fails when no app or daemon runs,
    /// the device isn't reached, or it refuses (a
    /// [`super::Rejected`]'s words are in the message).
    pub fn open(home: &Path, device: &str, service: &str) -> Result<Link> {
        let mut conn =
            crate::ipc::connect(home).ok_or_else(|| anyhow!("RemoteSync is not running"))?;
        let said = crate::tunnel::client::ask_message(
            &mut conn,
            &crate::ipc::IpcRequest::Service {
                device: device.into(),
                service: service.into(),
            },
        )?;
        let mut link = Link::new(conn, &said);
        link.peer = Some(device.to_string());
        Ok(link)
    }

    /// Takes the incoming stream offered as `id` (see [`offer`]).
    pub fn take(home: &Path, id: u64) -> Result<Link> {
        let mut conn =
            crate::ipc::connect(home).ok_or_else(|| anyhow!("RemoteSync is not running"))?;
        let said =
            crate::tunnel::client::ask_message(&mut conn, &crate::ipc::IpcRequest::Take { id })?;
        Ok(Link::new(conn, &said))
    }

    /// `said`: the answer, the path's word then, from a parked stream,
    /// [`FROM`] and the device it came from.
    fn new(conn: interprocess::local_socket::Stream, said: &str) -> Link {
        let (word, peer) = match said.split_once(FROM) {
            Some((w, p)) => (w, Some(p.to_string())),
            None => (said, None),
        };
        Link {
            conn: Arc::new(conn),
            writing: std::sync::Mutex::new(()),
            datagrams: word == WITH_DATAGRAMS,
            arrived: Arc::new(std::sync::Mutex::new(None)),
            peer,
            relayed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Whether the stream goes through the relay, as last heard: a
    /// link opened to a device hears it while something reads it.
    pub fn relayed(&self) -> bool {
        self.relayed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The device at the other end: the one opened, or the one a taken
    /// stream came from (None from an older RemoteSync).
    pub fn peer(&self) -> Option<&str> {
        self.peer.as_deref()
    }

    /// Whether the path carries datagrams.
    pub fn has_datagrams(&self) -> bool {
        self.datagrams
    }

    /// Sends one datagram (unreliable: media).
    pub fn send_datagram(&self, data: &[u8]) -> std::io::Result<()> {
        let _one = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = &*self.conn;
        write_datagram(&mut c, data)
    }

    /// The datagrams that arrive from now on (as the reader reads).
    pub fn datagrams(&self) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self.arrived.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        rx
    }

    /// Sends bytes to the device.
    pub fn send(&self, data: &[u8]) -> std::io::Result<()> {
        let _one = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = &*self.conn;
        write_chunk(&mut c, data)
    }

    /// Ends the stream (the device reads its end).
    pub fn close(&self) {
        let _ = self.send(&[]);
    }

    /// What the device sends, as a byte stream: one reader at a time,
    /// on any thread.
    pub fn reader(&self) -> LinkReader {
        LinkReader {
            conn: self.conn.clone(),
            chunk: Vec::new(),
            at: 0,
            arrived: self.arrived.clone(),
            relayed: self.relayed.clone(),
        }
    }
}

/// See [`Link::reader`].
pub struct LinkReader {
    conn: Arc<interprocess::local_socket::Stream>,
    chunk: Vec<u8>,
    at: usize,
    arrived: Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>>,
    relayed: Arc<std::sync::atomic::AtomicBool>,
}

impl Read for LinkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at >= self.chunk.len() {
            let mut c = &*self.conn;
            match read_frame(&mut c)? {
                Frame::Bytes(b) => {
                    self.chunk = b;
                    self.at = 0;
                    if self.chunk.is_empty() {
                        return Ok(0);
                    }
                }
                Frame::Datagram(d) => {
                    if let Some(to) = self
                        .arrived
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                    {
                        let _ = to.send(d);
                    }
                }
                Frame::Route(relayed) => {
                    self.relayed
                        .store(relayed, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let rest = self.chunk.get(self.at..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        if let (Some(to), Some(from)) = (buf.get_mut(..n), rest.get(..n)) {
            to.copy_from_slice(from);
        }
        self.at += n;
        Ok(n)
    }
}
