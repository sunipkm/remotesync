//! The receiving end of streams: checks who may open one, writes each file
//! in the staging folder, checks it, and renames it into the repository
//! (`<repository>/<device name>@<short ID>/<stream>/<folder>/<path>`).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncReadExt;

use super::wire::{self, Content, Down, Offer, Up};
use super::{Every, SERVICE, check_name, relative_path};
use crate::Locked;
use crate::config::{Grant, Relation};
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};
use remotesync_stream::proto::{Boundary, Format};
use std::io::Read;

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

    async fn receive_files(
        &self,
        s: &mut remotesync_net::transport::Stream,
        peer: &str,
        peer_name: &str,
        name: &str,
        every: Every,
    ) -> Result<()> {
        let (repo, staging) = {
            let cfg = self.config.locked();
            let st = &cfg.streams;
            (
                st.repository.clone().context("no repository")?,
                st.staging_dir().context("no repository")?,
            )
        };
        let dir = stream_dir(&repo, peer, peer_name, name);
        std::fs::create_dir_all(&staging)?;
        let mut delivered = Delivered::open(&self.home, peer, name)?;
        wire::write(s, &Down::Opened { last: None }).await?;
        log::info!("stream {name} from {peer_name}: open");
        loop {
            let offer = match wire::read::<_, Up>(s).await {
                Ok(Up::Offer(o)) => o,
                Ok(Up::Done) => return Ok(()),
                Ok(Up::Lost { files }) => {
                    let dir = self.home.join("streams").join("in").join(peer);
                    let mut f = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join(format!("{name}.lost")))?;
                    for l in &files {
                        log::warn!(
                            "stream {name} from {peer_name}: the sender deleted {} ({} bytes) to make room",
                            l.path,
                            l.size
                        );
                        writeln!(f, "{}", serde_json::to_string(l)?)?;
                    }
                    continue;
                }
                Ok(other @ (Up::Open { .. } | Up::Batch { .. } | Up::Dropped { .. })) => {
                    bail!("unexpected {other:?}")
                }
                // The sender went away; it offers again later.
                Err(_) => return Ok(()),
            };
            // A failure mid-file ends the session (the sender's bytes
            // can't be told apart from its next message); it offers again.
            let reply = self
                .receive_file(s, &offer, &staging, &dir, every, &mut delivered)
                .await
                .with_context(|| format!("stream {name} from {peer_name}: {}", offer.path))?;
            if let Some(reply) = reply {
                if let Down::Fail { why, .. } = &reply {
                    log::warn!("stream {name} from {peer_name}: {}: {why}", offer.path);
                }
                wire::write(s, &reply).await?;
            }
        }
    }

    /// Takes one offered file; the reply still to send (after its data, or
    /// instead of it), if any.
    async fn receive_file(
        &self,
        s: &mut remotesync_net::transport::Stream,
        offer: &Offer,
        staging: &Path,
        dir: &Path,
        every: Every,
        delivered: &mut Delivered,
    ) -> Result<Option<Down>> {
        let rel = match relative_path(&offer.path) {
            Ok(r) => r,
            Err(e) => {
                return Ok(Some(Down::Fail {
                    why: e.to_string(),
                    retry: false,
                }));
            }
        };
        if offer.hash.len() != 64 || !offer.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Some(Down::Fail {
                why: "malformed hash".into(),
                retry: false,
            }));
        }
        if delivered.has(offer) {
            return Ok(Some(Down::Have));
        }
        // Partial files are named by their content: one offered again
        // continues where it stopped.
        let part = staging.join(format!(".{}.part", offer.hash.to_ascii_lowercase()));
        let have = std::fs::metadata(&part).map_or(0, |m| m.len());
        let have = if have > offer.size {
            std::fs::remove_file(&part)?;
            0
        } else {
            have
        };
        wire::write(s, &Down::From { offset: have }).await?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .await?;
        let want = offer.size - have;
        let got = tokio::io::copy(&mut (&mut *s).take(want), &mut file).await?;
        file.sync_all().await?;
        drop(file);
        if got != want {
            bail!("connection lost after {got} of {want} bytes");
        }
        let (part2, hash) = (part.clone(), offer.hash.to_ascii_lowercase());
        let ok =
            tokio::task::spawn_blocking(move || hash_file(&part2).map(|h| h == hash)).await??;
        if !ok {
            std::fs::remove_file(&part)?;
            return Ok(Some(Down::Fail {
                why: "its content does not match its hash".into(),
                retry: true,
            }));
        }
        // Grouped by the sender's time when its clock is known, else by
        // arrival.
        let time = if offer.clock.known() {
            offer.time_ms
        } else {
            chrono::Utc::now().timestamp_millis()
        };
        let dest = dir.join(super::folder(every, time)).join(&rel);
        let mtime = offer.mtime_ms;
        let placed =
            tokio::task::spawn_blocking(move || place(&part, &dest, Some(mtime))).await??;
        delivered.add(offer)?;
        log::info!("stream: {} in {}", offer.path, placed.display());
        Ok(Some(Down::Ack))
    }
}

/// What a sender's half of a stream of records sends, read in a task of its
/// own: its messages, its batches of records (numbered), and the task (it
/// returns the half once done).
pub(super) type Batches = (
    tokio::sync::mpsc::Receiver<Result<Up, String>>,
    tokio::sync::mpsc::Receiver<Vec<super::outbox::Rec>>,
    tokio::task::JoinHandle<tokio::io::ReadHalf<remotesync_net::transport::Stream>>,
);

/// Reads a stream of records' messages and batches (see [`Batches`]).
pub(super) fn read_batches(
    mut rd: tokio::io::ReadHalf<remotesync_net::transport::Stream>,
) -> Batches {
    use tokio::io::AsyncReadExt;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Up, String>>(64);
    let (btx, brx) = tokio::sync::mpsc::channel::<Vec<super::outbox::Rec>>(64);
    let reader = tokio::spawn(async move {
        loop {
            let m = match wire::read::<_, Up>(&mut rd).await {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(Err(format!("{e:#}"))).await;
                    return rd;
                }
            };
            if let Up::Batch {
                first,
                count,
                bytes,
            } = &m
            {
                if *bytes as usize > BATCH_MAX {
                    let _ = tx.send(Err(format!("a batch of {bytes} bytes"))).await;
                    return rd;
                }
                let mut z = vec![0; *bytes as usize];
                if let Err(e) = rd.read_exact(&mut z).await {
                    let _ = tx.send(Err(format!("{e:#}"))).await;
                    return rd;
                }
                let recs = inflate(&z).and_then(|b| super::outbox::decode_records(&b, false));
                match recs {
                    Ok(mut recs) if recs.len() == *count as usize => {
                        for (i, r) in recs.iter_mut().enumerate() {
                            r.seq = first + i as u64;
                        }
                        if btx.send(recs).await.is_err() {
                            return rd;
                        }
                    }
                    Ok(_) => {
                        let _ = tx.send(Err("a batch's count is wrong".into())).await;
                        return rd;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("{e:#}"))).await;
                        return rd;
                    }
                }
                continue;
            }
            let end = matches!(m, Up::Done);
            if tx.send(Ok(m)).await.is_err() || end {
                return rd;
            }
        }
    });
    (rx, brx, reader)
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

/// How a stream of records is written.
struct RecordSpec {
    format: Format,
    boundary: Boundary,
    pack: bool,
    header: String,
}

/// Records are acknowledged at whichever comes first: this many records,
/// this many bytes of them, or this long after the first unacknowledged
/// one (ms).
const ACK_RECORDS: u64 = 1000;
const ACK_BYTES: u64 = 16 << 20;
const ACK_AFTER_MS: u64 = 60_000;
/// The largest batch, compressed or not: a sender's batch is 1 MiB, or one
/// record of up to 64 MiB, and the records' framing.
const BATCH_MAX: usize = remotesync_stream::proto::RECORD_MAX as usize + (1 << 20);

impl Node {
    /// A stream of records: each written in its file (see `records`), and
    /// acknowledged once on disk.
    async fn receive_records(
        &self,
        stream: remotesync_net::transport::Stream,
        peer: &str,
        peer_name: &str,
        name: &str,
        spec: RecordSpec,
    ) -> Result<()> {
        let (repo, staging) = {
            let cfg = self.config.locked();
            let st = &cfg.streams;
            (
                st.repository.clone().context("no repository")?,
                st.staging_dir().context("no repository")?,
            )
        };
        let dir = stream_dir(&repo, peer, peer_name, name);
        // Staging mirrors the repository: open files at the relative path
        // they will have.
        let staging = stream_dir(&staging, peer, peer_name, name);
        let state = self.home.join("streams").join("in").join(peer);
        std::fs::create_dir_all(&state)?;
        let seq_file = state.join(format!("{name}.seq"));
        let mut last: Option<u64> = std::fs::read_to_string(&seq_file)
            .ok()
            .and_then(|t| t.trim().parse().ok());
        let mut writer = super::records::Writer::new(
            dir,
            staging,
            spec.format,
            spec.boundary,
            spec.pack,
            spec.header,
        )?;
        let (rd, mut wr) = tokio::io::split(stream);
        wire::write(&mut wr, &Down::Opened { last }).await?;
        log::info!("stream {name} from {peer_name}: open (records)");
        // The reader: messages and their records, to the writer here.
        let (mut rx, mut brx, reader) = read_batches(rd);
        let (mut pending, mut pending_bytes) = (0u64, 0u64);
        let mut since = std::time::Instant::now();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let result: Result<()> = loop {
            tokio::select! {
                recs = brx.recv() => {
                    let Some(recs) = recs else { break Ok(()) };
                    for r in recs {
                        if last.is_some_and(|l| r.seq <= l) {
                            continue;
                        }
                        let time = if r.clock.known() { r.time_ms } else { chrono::Utc::now().timestamp_millis() };
                        if let Err(e) = writer.write(time, &r.data) {
                            log::warn!("stream {name} from {peer_name}: record {}: {e:#}", r.seq);
                        }
                        last = Some(r.seq);
                        if pending == 0 {
                            since = std::time::Instant::now();
                        }
                        pending += 1;
                        pending_bytes += r.data.len() as u64;
                    }
                    // For readers of the data still arriving.
                    if let Err(e) = writer.flush() {
                        log::warn!("stream {name} from {peer_name}: {e:#}");
                    }
                    if pending >= ACK_RECORDS || pending_bytes >= ACK_BYTES {
                        self.ack_records(&mut writer, &mut wr, &seq_file, last).await?;
                        (pending, pending_bytes) = (0, 0);
                    }
                }
                m = rx.recv() => match m {
                    // Records this side already has were not lost.
                    Some(Ok(Up::Dropped { to, .. })) if last.is_some_and(|l| to <= l) => {}
                    Some(Ok(Up::Dropped { from, to })) => {
                        let from = last.map_or(from, |l| from.max(l + 1));
                        log::warn!("stream {name} from {peer_name}: the sender lost records {from}-{to}");
                        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(state.join(format!("{name}.dropped")))?;
                        writeln!(f, "{} {from} {to}", chrono::Utc::now().to_rfc3339())?;
                    }
                    Some(Ok(Up::Done)) | None => break Ok(()),
                    Some(Ok(other)) => break Err(anyhow!("unexpected {other:?}")),
                    Some(Err(e)) => break Err(anyhow!(e)),
                },
                _ = tick.tick() => {
                    writer.tick(chrono::Utc::now().timestamp_millis())?;
                    if pending > 0 && since.elapsed().as_millis() as u64 >= ACK_AFTER_MS {
                        self.ack_records(&mut writer, &mut wr, &seq_file, last).await?;
                        (pending, pending_bytes) = (0, 0);
                    }
                }
            }
        };
        // What arrived is acknowledged before the session ends.
        while let Ok(recs) = brx.try_recv() {
            for r in recs {
                if last.is_some_and(|l| r.seq <= l) {
                    continue;
                }
                let time = if r.clock.known() {
                    r.time_ms
                } else {
                    chrono::Utc::now().timestamp_millis()
                };
                let _ = writer.write(time, &r.data);
                last = Some(r.seq);
                pending += 1;
            }
        }
        if pending > 0 {
            let _ = self
                .ack_records(&mut writer, &mut wr, &seq_file, last)
                .await;
        }
        drop(writer);
        if let Ok(rd) = reader.await {
            let s = rd.unsplit(wr);
            s.finish().await;
        }
        result
    }

    /// Writes the records so far to disk, keeps the last number, and tells
    /// the sender.
    async fn ack_records<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        writer: &mut super::records::Writer,
        wr: &mut W,
        seq_file: &Path,
        last: Option<u64>,
    ) -> Result<()> {
        let Some(last) = last else { return Ok(()) };
        writer.sync()?;
        let tmp = seq_file.with_extension("seq.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(last.to_string().as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, seq_file)?;
        wire::write(wr, &Down::Acked { through: last }).await
    }
}

/// Decompresses a batch.
pub(super) fn inflate(z: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    std::io::Read::take(flate2::read::DeflateDecoder::new(z), BATCH_MAX as u64 + 1)
        .read_to_end(&mut out)?;
    anyhow::ensure!(out.len() <= BATCH_MAX, "a batch over {BATCH_MAX} bytes");
    Ok(out)
}

/// BLAKE3 of a file, hex.
pub(super) fn hash_file(path: &Path) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_reader(std::fs::File::open(path)?)?;
    Ok(h.finalize().to_hex().to_string())
}

pub(super) use remotesync_stream::records::{free_name, place};

/// The files a stream has delivered (hash, size, path), kept on disk so a
/// file sent again after a lost acknowledgement is stored once.
pub(super) struct Delivered {
    path: PathBuf,
    seen: HashSet<(String, u64, String)>,
}

impl Delivered {
    pub(super) fn open(home: &Path, peer: &str, name: &str) -> Result<Delivered> {
        let dir = home.join("streams").join("in").join(peer);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{name}.delivered"));
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let seen = text
            .lines()
            .filter_map(|l| {
                let mut p = l.splitn(3, ' ');
                Some((p.next()?.into(), p.next()?.parse().ok()?, p.next()?.into()))
            })
            .collect();
        Ok(Delivered { path, seen })
    }

    fn has(&self, o: &Offer) -> bool {
        self.seen
            .contains(&(o.hash.to_ascii_lowercase(), o.size, o.path.clone()))
    }

    fn add(&mut self, o: &Offer) -> Result<()> {
        let entry = (o.hash.to_ascii_lowercase(), o.size, o.path.clone());
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| anyhow!("{}: {e}", self.path.display()))?;
        writeln!(f, "{} {} {}", entry.0, entry.1, entry.2)?;
        f.sync_all()?;
        self.seen.insert(entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taken_names_get_another() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("img.fits");
        assert_eq!(free_name(&a), a);
        std::fs::write(&a, b"1").unwrap();
        assert_eq!(free_name(&a), dir.path().join("img~1.fits"));
    }

    #[test]
    fn placing_keeps_the_time_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join(".x.part");
        std::fs::write(&part, b"data").unwrap();
        let dest = dir.path().join("a").join("b.bin");
        let at = place(&part, &dest, Some(1_700_000_000_000)).unwrap();
        assert_eq!(at, dest);
        assert!(!part.exists());
        let m = std::fs::metadata(&dest).unwrap().modified().unwrap();
        assert_eq!(
            m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
            1_700_000_000_000
        );
        std::fs::write(&part, b"other").unwrap();
        assert_eq!(
            place(&part, &dest, None).unwrap(),
            dir.path().join("a").join("b~1.bin")
        );
    }
}
