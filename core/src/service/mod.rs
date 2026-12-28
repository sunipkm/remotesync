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

pub mod relay;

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
            // and tunnels (`tunnel/` decides, collaborators included)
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
        let _open =
            (name == DESKTOP).then(|| (self.open.desktops.one(), self.desktop_session(&peer_id)));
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
