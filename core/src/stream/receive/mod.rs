//! The receiving end of streams: checks who may open one, writes each file
//! in the staging folder, checks it, and renames it into the repository
//! (`<repository>/<device name>@<short ID>/<stream>/<folder>/<path>`).

mod files;
mod records;

pub(super) use files::hash_file;
#[cfg(unix)]
pub(super) use records::read_batches;
pub(super) use remotesync_stream::records::free_name;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};

use super::wire::{Content, Down, Up};
use super::{SERVICE, check_name, wire};
use crate::Locked;
use crate::config::{Grant, Relation};
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};
use records::RecordSpec;

/// Streams being received now (device ID, name): one connection each.
static OPEN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Each incoming stream's last error, by node home, device ID and name.
#[allow(clippy::type_complexity)]
static ERRORS: Mutex<std::collections::BTreeMap<(PathBuf, String, String), String>> =
    Mutex::new(std::collections::BTreeMap::new());

/// An incoming stream's state, for `remotesync stream status`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct InStatus {
    /// The sending device's ID.
    pub device: String,
    pub name: String,
    pub records: bool,
    pub connected: bool,
    /// Files delivered, or the last record's number.
    pub received: u64,
    /// When the last arrived (Unix ms).
    pub last_ms: i64,
    /// Records the sender dropped, and files it deleted to make room.
    pub dropped: u64,
    pub lost: u64,
    pub last_error: Option<String>,
}

/// The state of this node's incoming streams, from what they left on disk.
pub fn in_status(node: &Node) -> Vec<InStatus> {
    let root = node.home.join("streams").join("in");
    let open = OPEN.locked().clone();
    let errors = ERRORS.locked().clone();
    let mut out = Vec::new();
    for peer in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let device = peer.file_name().to_string_lossy().into_owned();
        for e in std::fs::read_dir(peer.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let file = e.file_name().to_string_lossy().into_owned();
            let (name, records) = match (file.strip_suffix(".delivered"), file.strip_suffix(".seq"))
            {
                (Some(n), _) => (n.to_string(), false),
                (_, Some(n)) => (n.to_string(), true),
                _ => continue,
            };
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            let received = if records {
                text.trim().parse().unwrap_or(0)
            } else {
                text.lines().count() as u64
            };
            let side = |ext: &str| {
                std::fs::read_to_string(peer.path().join(format!("{name}.{ext}")))
                    .unwrap_or_default()
            };
            let dropped = side("dropped")
                .lines()
                .filter_map(|l| {
                    let mut p = l.split(' ').skip(1);
                    let (a, b): (u64, u64) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?);
                    Some(b.saturating_sub(a) + 1)
                })
                .sum();
            let key = (node.home.clone(), device.clone(), name.clone());
            out.push(InStatus {
                connected: open.contains(&(device.clone(), name.clone())),
                received,
                last_ms: e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as i64),
                dropped,
                lost: side("lost").lines().count() as u64,
                last_error: errors.get(&key).cloned(),
                device: device.clone(),
                name,
                records,
            });
        }
    }
    out.sort_by(|a, b| (&a.name, &a.device).cmp(&(&b.name, &b.device)));
    out
}

fn note_result(home: &Path, peer: &str, name: &str, r: &Result<()>) {
    let key = (home.to_path_buf(), peer.to_string(), name.to_string());
    match r {
        Ok(()) => ERRORS.locked().remove(&key),
        Err(e) => ERRORS.locked().insert(key, format!("{e:#}")),
    };
}

impl Node {
    pub(super) fn start_stream_receiver(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade()
                    && let Err(e) = node.receive_stream(conn).await
                {
                    log::info!("stream: {e:#}");
                }
            }
        });
    }

    /// Why `peer` may not open a stream here, if it may not: a device with
    /// capabilities needs Stream In for it; a user device takes streams
    /// from its account's devices.
    fn stream_refusal(&self, peer: &str) -> Option<String> {
        let cfg = self.config.locked();
        if cfg.streams.repository.is_none() && !cfg.streams.handover {
            return Some("No stream repository on this device".into());
        }
        match cfg.grant(peer) {
            Grant::Gets(g) if g.stream_in => None,
            Grant::Gets(_) | Grant::Refused => Some("Not allowed: Stream In".into()),
            Grant::Usual if cfg.relation(peer) == Some(Relation::Device) => None,
            Grant::Usual => Some("Only the owner's devices have access".into()),
        }
    }

    async fn receive_stream(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let mut s = conn.stream;
        let Up::Open { name, content } = wire::read(&mut s).await? else {
            bail!("expected a stream's opening");
        };
        let refused = check_name(&name)
            .err()
            .map(|e| e.to_string())
            .or_else(|| self.stream_refusal(&conn.peer_id));
        if let Some(why) = refused {
            wire::write(&mut s, &Down::Refused { why }).await?;
            s.finish().await;
            return Ok(());
        }
        let key = (conn.peer_id.clone(), name.clone());
        if OPEN.locked().contains(&key) {
            let why = "Already open. Try again.".to_string();
            wire::write(&mut s, &Down::Refused { why }).await?;
            s.finish().await;
            return Ok(());
        }
        OPEN.locked().push(key.clone());
        if self.config.locked().streams.handover {
            let r = self
                .receive_handover(s, &conn.peer_id, &conn.peer_name, &name, content)
                .await;
            OPEN.locked().retain(|k| *k != key);
            note_result(&self.home, &conn.peer_id, &name, &r);
            return r;
        }
        let result = match content {
            Content::Files { every } => {
                self.receive_files(&mut s, &conn.peer_id, &conn.peer_name, &name, every)
                    .await
            }
            Content::Records {
                format,
                boundary,
                pack,
                header,
            } => {
                let header = header
                    .unwrap_or_else(|| format!("RemoteSync stream {name} from {}", conn.peer_name));
                let spec = RecordSpec {
                    format,
                    boundary,
                    pack,
                    header,
                };
                let r = self
                    .receive_records(s, &conn.peer_id, &conn.peer_name, &name, spec)
                    .await;
                OPEN.locked().retain(|k| *k != key);
                note_result(&self.home, &conn.peer_id, &name, &r);
                return r;
            }
        };
        OPEN.locked().retain(|k| *k != key);
        note_result(&self.home, &conn.peer_id, &name, &result);
        s.finish().await;
        result
    }
}

/// A stream's folder in the repository: `<device name>@<short ID>/<name>`.
fn stream_dir(repo: &Path, peer: &str, peer_name: &str, name: &str) -> PathBuf {
    repo.join(stream_rel(peer, peer_name, name))
}

/// A stream's folder, relative to the repository (or a consumer's root):
/// `<device name>@<short ID>/<name>`.
fn stream_rel(peer: &str, peer_name: &str, name: &str) -> String {
    format!(
        "{}@{}/{name}",
        crate::account::clean_name(peer_name).replace(['/', '\\'], "_"),
        remotesync_net::identity::short_id(peer)
    )
}

impl Node {
    /// A stream handed over to the consumer (see `handover`), which decides
    /// whether it is taken.
    #[cfg(unix)]
    async fn receive_handover(
        &self,
        mut s: remotesync_net::transport::Stream,
        peer: &str,
        peer_name: &str,
        name: &str,
        content: Content,
    ) -> Result<()> {
        use super::handover::Session;
        let Some(link) = super::handover::link(&self.home) else {
            let why = "No program is taking incoming streams. Try again later.".to_string();
            wire::write(&mut s, &Down::Refused { why }).await?;
            s.finish().await;
            return Ok(());
        };
        // The consumer writes records with the stream's header.
        let content = match content {
            Content::Records {
                format,
                boundary,
                pack,
                header,
            } => Content::Records {
                format,
                boundary,
                pack,
                header: Some(
                    header.unwrap_or_else(|| format!("RemoteSync stream {name} from {peer_name}")),
                ),
            },
            files => files,
        };
        let dir = stream_rel(peer, peer_name, name);
        let (mut session, accepted) =
            Session::open(link, peer, peer_name, name, dir.clone(), content.clone()).await?;
        let last = match accepted {
            Ok(last) => last,
            Err(why) => {
                session.close(None);
                wire::write(&mut s, &Down::Refused { why }).await?;
                s.finish().await;
                return Ok(());
            }
        };
        log::info!("stream {name} from {peer_name}: handed over");
        let result = match content {
            Content::Files { every } => {
                let r = self.handover_files(&mut s, &mut session, &dir, every).await;
                s.finish().await;
                r
            }
            Content::Records { .. } => self.handover_records(s, &mut session, last).await,
        };
        session.close(result.as_ref().err().map(|e| format!("{e:#}")));
        result
    }

    #[cfg(not(unix))]
    async fn receive_handover(
        &self,
        mut s: remotesync_net::transport::Stream,
        _: &str,
        _: &str,
        _: &str,
        _: Content,
    ) -> Result<()> {
        let why = "Handing streams over requires Linux or macOS".to_string();
        wire::write(&mut s, &Down::Refused { why }).await?;
        s.finish().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
