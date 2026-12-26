//! Services: a program embedding this engine (e.g. nasd) speaks its own
//! protocol over RemoteSync's connections. They come with RemoteSync's
//! authentication (each device's certificate, checked against the account
//! server's list), its roles, and every path it finds (LAN, hole-punched,
//! relay).
//!
//! The host registers a service by name on the receiving side
//! ([`Node::register_service`]); the other side opens a stream to it
//! ([`Node::open_service`]). The name carries the service's own version,
//! e.g. `nasd.ingest/1`, independent of RemoteSync's: register one name per
//! version spoken.
//!
//! On the wire: the opener sends `Request::Service { name }`; the receiver
//! answers `Accepted` (the stream is then the service's) or `Rejected`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Result, bail};
use remotesync_coord::caps;
use remotesync_coord::proto::Role;
use remotesync_net::Locked;
use remotesync_net::transport::Stream;

use crate::config::Grant;
use crate::config::Relation;
use crate::node::{Node, Target};
use crate::protocol::{Msg, Request, expect_msg, write_msg};

/// Which way a service's data goes, seen from this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// This device takes data in (e.g. nasd ingesting from instruments):
    /// needs this device to receive and the other to send.
    Receive,
    /// This device gives data out: needs this device to send and the other
    /// to receive.
    Send,
    /// Both ways: both devices must send and receive.
    Both,
    /// Not files: the devices' roles don't apply (the service decides,
    /// e.g. tunnels, which each device switches on itself).
    Any,
}

/// The remote desktop service (`remotesync-desktop` speaks it). Named
/// here because a device with capabilities admits it by Remote Desktop,
/// not by Accept's services.
pub const DESKTOP: &str = "remotesync.desktop/1";

/// The traffic class of the service `name`'s streams (see
/// [`crate::transport::Class`]), on both devices: remote desktop, calls
/// and keyboard and mouse are real-time; SSH, control and the instrument
/// bus interactive; instruments' streams their own class; any other
/// (another program's, such as `nasd.ingest/1`) bulk. The version after
/// `/` doesn't matter.
pub fn class_of(name: &str) -> crate::transport::Class {
    use crate::transport::Class;
    match name.split_once('/').map_or(name, |(n, _)| n) {
        "remotesync.desktop" | "remotesync.call" | "remotesync.video" | "remotesync.share"
        | "remotesync.input" => Class::RealTime,
        "remotesync.tunnel"
        | "remotesync.bus"
        | "remotesync.layout"
        | "remotesync.desk-in-use"
        | "remotesync.desk-disconnect"
        | "remotesync.guests"
        | "remotesync.rename" => Class::Interactive,
        "remotesync.stream" => Class::Instrument,
        _ => Class::Bulk,
    }
}

/// What a viewer may do with a host device's screen ([`DESKTOP`]).
pub use remotesync_coord::caps::Desktop;

/// Who may open a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// The account's own devices only (a service account's instruments and
    /// its NAS, say).
    Own,
    /// Collaborators' devices too.
    Known,
}

/// The other device answered [`Node::open_service`] with no (it doesn't have
/// the service, or doesn't allow it): why, in its words. Find it with
/// `error.downcast_ref::<Rejected>()`. Any `Rejected` reply read with
/// [`expect_msg`] is one; it reads "rejected: <why>".
#[derive(Debug)]
pub struct Rejected(pub String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rejected: {}", self.0)
    }
}

impl std::error::Error for Rejected {}

impl Rejected {
    /// The other device doesn't have the service (an older RemoteSync).
    pub fn no_service(&self) -> bool {
        self.0
            .get(..10)
            .is_some_and(|s| s.eq_ignore_ascii_case("no service"))
    }
}

/// An accepted stream, handed to the service's handler.
pub struct ServiceConn {
    pub service: String,
    /// The other device's ID (its certificate fingerprint, as the account
    /// server lists it).
    pub peer_id: String,
    pub peer_name: String,
    pub relation: Relation,
    /// The other device's role, as the account server lists it.
    pub role: Role,
    pub stream: Stream,
}

type Handler = Arc<dyn Fn(ServiceConn) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Service {
    flow: Flow,
    who: Who,
    handler: Handler,
}

/// Whether data may flow as `flow` (seen from this device) with `peer`.
fn flow_allowed(cfg: &crate::config::Config, peer: &str, flow: Flow) -> Result<()> {
    match flow {
        Flow::Receive => cfg.may_take_from(peer),
        Flow::Send => cfg.may_send_to(peer),
        Flow::Both => cfg.may_take_from(peer).and_then(|()| cfg.may_send_to(peer)),
        Flow::Any => Ok(()),
    }
}

impl Node {
    /// Accepts streams for the service `name` (e.g. `nasd.ingest/1`):
    /// `handler` runs for each, on its own task. `flow` is which way data
    /// goes from this device, checked against both devices' roles; `who`,
    /// which devices may open it. Registering a name again replaces it.
    pub fn register_service<F, Fut>(&self, name: &str, flow: Flow, who: Who, handler: F)
    where
        F: Fn(ServiceConn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |c| Box::pin(handler(c)));
        self.services
            .locked()
            .insert(name.to_string(), Service { flow, who, handler });
    }

    pub fn unregister_service(&self, name: &str) {
        self.services.locked().remove(name);
    }

    /// Opens a stream to the service `name` on the device `peer_id`, by
    /// any path (LAN, direct, relay). `flow` is which way data goes from
    /// this device; the other side checks its own.
    pub async fn open_service(&self, peer_id: &str, name: &str, flow: Flow) -> Result<Stream> {
        {
            let cfg = self.config.locked();
            if cfg.relation(peer_id).is_none() {
                bail!("Not associated with this account or a collaborator");
            }
            flow_allowed(&cfg, peer_id, flow)?;
        }
        let mut s = self.connect(&Target::Device(peer_id.to_string())).await?;
        crate::protocol::write_request(
            &mut s,
            Request::Service {
                name: name.to_string(),
            },
        )
        .await?;
        match expect_msg(&mut s).await? {
            Msg::Accepted => Ok(s),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    /// The receiving side of `Request::Service` (see `handle_stream`).
    pub(crate) async fn serve_service(&self, mut stream: Stream, name: String) -> Result<()> {
        let peer_id = stream.peer_id.clone();
        let service = self.services.locked().get(&name).cloned();
        // This device's manager (its fleet's), which may rename it.
        let my_manager = self
            .account
            .locked()
            .me
            .as_ref()
            .and_then(|m| m.manager.clone());
        let (relation, role, peer_name, refused) = {
            let cfg = self.config.locked();
            let relation = cfg.relation(&peer_id);
            // A device with capabilities: Accept decides, except for SSH
            // and tunnels (`tunnel.rs` decides, collaborators included)
            // and renaming (its sponsor's devices, whatever Accept says).
            let grant = cfg.grant(&peer_id);
            let tunnel = name == crate::tunnel::SERVICE;
            // A host device's screen: Remote Desktop decides, the sponsor's
            // user devices always (`Config::desktop`).
            let desktop = cfg.desktop(&peer_id).filter(|_| name == DESKTOP);
            let rename = name == crate::naming::SERVICE;
            // Streams decide for themselves (Stream In, or the account's
            // devices), managed callers included.
            let stream = name == crate::stream::SERVICE;
            let from_manager = my_manager.is_some()
                && cfg.peer(&peer_id).and_then(|p| p.key.clone()) == my_manager;
            let refused = match (&service, relation) {
                (None, _) => Some(format!("No service “{name}” present")),
                (_, None) => Some("Not associated with this account or a collaborator".into()),
                (Some(_), Some(_)) if tunnel && grant != Grant::Usual => None,
                (Some(_), Some(_)) if desktop == Some(caps::Desktop::None) => {
                    Some("Not allowed".into())
                }
                (Some(_), Some(_)) if desktop.is_some() => None,
                // A user device: the collaborators let in (`guests.rs`).
                (Some(_), Some(Relation::Contact)) if tunnel => None,
                (Some(s), Some(Relation::Contact)) if s.who == Who::Own => {
                    Some("Only the owner's devices have access".into())
                }
                (Some(_), Some(Relation::Device)) if stream => None,
                // Its manager renames it, though a managed device.
                (Some(_), Some(Relation::Device)) if rename && from_manager => None,
                // A device without capabilities: a managed device uses
                // tunnels and its own kind of services, not RemoteSync's
                // (keyboard and mouse, desks, renaming).
                (Some(_), Some(_))
                    if grant == Grant::Usual
                        && cfg.is_managed(&peer_id)
                        && name.starts_with("remotesync.") =>
                {
                    Some("Not allowed".into())
                }
                (Some(_), Some(_)) if rename => None,
                (Some(_), Some(_)) if grant == Grant::Refused => Some("Not allowed".into()),
                // Within what its Accept entry gives.
                (Some(s), Some(_)) => match &grant {
                    Grant::Gets(g)
                        if (matches!(s.flow, Flow::Receive | Flow::Both) && !g.receive)
                            || (matches!(s.flow, Flow::Send | Flow::Both) && !g.send) =>
                    {
                        Some("Not allowed".into())
                    }
                    _ => flow_allowed(&cfg, &peer_id, s.flow)
                        .err()
                        .map(|e| e.to_string()),
                },
            };
            let name = cfg
                .peer(&peer_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            (relation, cfg.role_of(&peer_id), name, refused)
        };
        let (Some(service), Some(relation), None) = (service, relation, refused.clone()) else {
            let why = refused.unwrap_or_else(|| "refused".into());
            write_msg(&mut stream, &Msg::Rejected(why)).await?;
            stream.finish().await;
            return Ok(());
        };
        write_msg(&mut stream, &Msg::Accepted).await?;
        (service.handler)(ServiceConn {
            service: name,
            peer_id,
            peer_name,
            relation,
            role,
            stream,
        })
        .await;
        Ok(())
    }
}

/// A service spoken by another process on this computer (the remote
/// desktop viewer, a window of its own): it can't reach devices itself,
/// so the running app or daemon opens the service and relays its stream
/// over the control socket, as `remotesync tunnel` does.
pub mod relay {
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
        let rt = node.rt.clone();
        match rt.block_on(node.open_service(&id, &service, Flow::Any)) {
            Ok(stream) => {
                let datagrams = stream.datagrams(&rt);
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
                // Its program hears whether it goes through the relay.
                let ended = pipe_with(&rt, conn, stream, datagrams, true);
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
        let ended = pipe_with(&node.rt, conn, stream, datagrams, false);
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
            let said = crate::tunnel::client::ask_message(
                &mut conn,
                &crate::ipc::IpcRequest::Take { id },
            )?;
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
}
