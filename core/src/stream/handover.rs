//! Handing incoming streams over to a consumer: a program on this device
//! (such as NASd) that connects to the stream socket with `Consume` and
//! places the data itself (see `remotesync_stream::proto::Incoming`).
//!
//! For a whole file, the consumer passes an open file and RemoteSync writes
//! the data from the network into it; for records, RemoteSync passes each
//! batch as it arrives. RemoteSync acknowledges data to the sender only
//! after the consumer's answer says it is in place.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use remotesync_stream::proto::{self, Incoming, Reply, Taken};
use remotesync_stream::unix::FdReader;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::wire::{self, Content, Down, Up};
use super::{Every, relative_path};
use crate::Locked;
use crate::node::Node;

/// How long RemoteSync waits for the consumer's answer.
const ANSWER_WAIT: Duration = Duration::from_secs(120);

/// An answer of the consumer, with the file that travels with `WriteTo`.
pub(super) struct Answer {
    taken: Taken,
    file: Option<std::fs::File>,
}

/// What is written to the consumer, with the file that travels with it.
type Frame = (Vec<u8>, Option<std::fs::File>);

/// The connection to the consumer.
pub(super) struct Link {
    /// To the thread writing to the consumer.
    out: std::sync::mpsc::Sender<Frame>,
    /// Each stream's answers, by `sid`.
    sessions: Mutex<HashMap<u64, mpsc::UnboundedSender<Answer>>>,
    next: AtomicU64,
}

/// The consumer of each node (by home), while connected.
static LINKS: Mutex<BTreeMap<PathBuf, Arc<Link>>> = Mutex::new(BTreeMap::new());

/// The consumer of the node at `home`, if one is connected.
pub(super) fn link(home: &Path) -> Option<Arc<Link>> {
    LINKS.locked().get(home).cloned()
}

impl Link {
    /// A new stream: its `sid` and its answers.
    fn session(&self) -> (u64, mpsc::UnboundedReceiver<Answer>) {
        let sid = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.sessions.locked().insert(sid, tx);
        (sid, rx)
    }

    fn end(&self, sid: u64) {
        self.sessions.locked().remove(&sid);
    }

    /// Sends `msg`, and the bytes that follow it.
    fn send(&self, msg: &Incoming, data: &[u8]) -> Result<()> {
        let mut frame = proto::frame(msg)?;
        frame.extend_from_slice(data);
        self.send_frame((frame, None))
    }

    fn send_frame(&self, frame: Frame) -> Result<()> {
        self.out
            .send(frame)
            .map_err(|_| anyhow!("the program taking incoming streams disconnected"))
    }
}

/// Serves the consumer's connection, after its `Consume`: one consumer at a
/// time per node.
pub(super) fn serve_consumer(node: &Weak<Node>, mut r: FdReader) -> Result<()> {
    let home = node.upgrade().context("stopping")?.home.clone();
    let writer = r.socket().try_clone()?;
    let (out, frames) = std::sync::mpsc::channel::<Frame>();
    let link = Arc::new(Link {
        out,
        sessions: Mutex::new(HashMap::new()),
        next: AtomicU64::new(1),
    });
    {
        let mut links = LINKS.locked();
        if links.contains_key(&home) {
            drop(links);
            super::local::answer(
                r.socket(),
                &Reply::Refused {
                    why: "Another program takes incoming streams".into(),
                },
            )?;
            return Ok(());
        }
        links.insert(home.clone(), link.clone());
    }
    super::local::answer(
        r.socket(),
        &Reply::Consuming {
            protocol: proto::PROTOCOL,
            memory: cfg!(target_os = "linux"),
        },
    )?;
    log::info!("stream socket: a program takes incoming streams");
    std::thread::spawn(move || write_frames(writer, frames));
    let result = read_answers(&link, &mut r);
    // Gone: streams in progress end, and new ones are refused until a
    // consumer connects again.
    LINKS.locked().remove(&home);
    link.sessions.locked().clear();
    let _ = r.socket().shutdown(std::net::Shutdown::Both);
    log::info!("stream socket: the program taking incoming streams disconnected");
    result
}

fn write_frames(mut sock: UnixStream, frames: std::sync::mpsc::Receiver<Frame>) {
    while let Ok((frame, file)) = frames.recv() {
        let sent = match file {
            Some(f) => remotesync_stream::unix::send_with_fd(&sock, &frame, &f),
            None => sock.write_all(&frame),
        };
        if sent.is_err() {
            return;
        }
    }
}

fn read_answers(link: &Link, r: &mut FdReader) -> Result<()> {
    while let Some(taken) = r.message::<Taken>()? {
        let file = match &taken {
            Taken::WriteTo { .. } => Some(std::fs::File::from(
                r.take_fd().context("WriteTo without a file")?,
            )),
            _ => None,
        };
        let sid = match &taken {
            Taken::Accept { sid, .. }
            | Taken::Refuse { sid, .. }
            | Taken::Have { sid }
            | Taken::WriteTo { sid, .. }
            | Taken::Memory { sid }
            | Taken::Fail { sid, .. }
            | Taken::Placed { sid }
            | Taken::Through { sid, .. } => *sid,
        };
        // A stream that has ended meanwhile: its answer is moot.
        if let Some(tx) = link.sessions.locked().get(&sid) {
            let _ = tx.send(Answer { taken, file });
        }
    }
    Ok(())
}

/// The consumer's next answer for a stream.
async fn answer(rx: &mut mpsc::UnboundedReceiver<Answer>) -> Result<Answer> {
    match tokio::time::timeout(ANSWER_WAIT, rx.recv()).await {
        Ok(Some(a)) => Ok(a),
        Ok(None) => bail!("the program taking incoming streams disconnected"),
        Err(_) => bail!("the program taking incoming streams does not answer"),
    }
}

/// A stream handed over: opened with the consumer, and closed with it when
/// it ends, however it ends.
pub(super) struct Session {
    link: Arc<Link>,
    pub sid: u64,
    rx: mpsc::UnboundedReceiver<Answer>,
}

impl Session {
    /// Opens stream `name` from `peer` with the consumer: its answer, which
    /// for records says the last record it has.
    pub(super) async fn open(
        link: Arc<Link>,
        peer: &str,
        peer_name: &str,
        name: &str,
        dir: String,
        content: Content,
    ) -> Result<(Session, std::result::Result<Option<u64>, String>)> {
        let (sid, rx) = link.session();
        let mut s = Session { link, sid, rx };
        s.link.send(
            &Incoming::Opened {
                sid,
                peer: peer.into(),
                peer_name: peer_name.into(),
                name: name.into(),
                dir,
                content,
            },
            &[],
        )?;
        let answer = match answer(&mut s.rx).await?.taken {
            Taken::Accept { last, .. } => Ok(last),
            Taken::Refuse { why, .. } => Err(why),
            other => bail!("unexpected {other:?}"),
        };
        Ok((s, answer))
    }

    pub(super) fn close(self, error: Option<String>) {
        let _ = self.link.send(
            &Incoming::Closed {
                sid: self.sid,
                error,
            },
            &[],
        );
        self.link.end(self.sid);
    }
}

/// The consumer's answer once it has a whole file.
async fn placed(session: &mut Session, offer: &wire::Offer) -> Result<Down> {
    Ok(match answer(&mut session.rx).await?.taken {
        Taken::Placed { .. } => {
            log::info!("stream: {} handed over", offer.path);
            Down::Ack
        }
        Taken::Fail { why, retry, .. } => Down::Fail { why, retry },
        other => bail!("unexpected {other:?}"),
    })
}

impl Node {
    /// A stream of whole files, handed over: each offer goes to the
    /// consumer, which answers "have it", a file to write it into, or a
    /// refusal; the sender's acknowledgement waits for its "placed".
    pub(super) async fn handover_files(
        &self,
        s: &mut remotesync_net::transport::Stream,
        session: &mut Session,
        dir: &str,
        every: Every,
    ) -> Result<()> {
        wire::write(s, &Down::Opened { last: None }).await?;
        loop {
            let offer = match wire::read::<_, Up>(s).await {
                Ok(Up::Offer(o)) => o,
                Ok(Up::Done) => return Ok(()),
                Ok(Up::Lost { files }) => {
                    session.link.send(
                        &Incoming::Lost {
                            sid: session.sid,
                            files,
                        },
                        &[],
                    )?;
                    continue;
                }
                Ok(other) => bail!("unexpected {other:?}"),
                // The sender went away; it offers again later.
                Err(_) => return Ok(()),
            };
            let reply = self
                .handover_file(s, session, dir, every, &offer)
                .await
                .with_context(|| offer.path.clone())?;
            if let Down::Fail { why, .. } = &reply {
                log::warn!("stream: {}: {why}", offer.path);
            }
            wire::write(s, &reply).await?;
        }
    }

    async fn handover_file(
        &self,
        s: &mut remotesync_net::transport::Stream,
        session: &mut Session,
        dir: &str,
        every: Every,
        offer: &wire::Offer,
    ) -> Result<Down> {
        let fail = |why: String, retry: bool| Down::Fail { why, retry };
        let path = match relative_path(&offer.path) {
            Ok(p) => p,
            Err(e) => return Ok(fail(e.to_string(), false)),
        };
        let hash = offer.hash.to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(fail("malformed hash".into(), false));
        }
        // Grouped by the sender's time when its clock is known, else by
        // arrival.
        let time = if offer.clock.known() {
            offer.time_ms
        } else {
            chrono::Utc::now().timestamp_millis()
        };
        let rel = Path::new(dir)
            .join(super::folder(every, time))
            .join(path)
            .to_string_lossy()
            .replace('\\', "/");
        session.link.send(
            &Incoming::Offer {
                sid: session.sid,
                rel,
                size: offer.size,
                mtime_ms: offer.mtime_ms,
                hash: hash.clone(),
            },
            &[],
        )?;
        let a = answer(&mut session.rx).await?;
        let (offset, file) = match (a.taken, a.file) {
            (Taken::Have { .. }, _) => return Ok(Down::Have),
            (Taken::Fail { why, retry, .. }, _) => return Ok(fail(why, retry)),
            (Taken::WriteTo { offset, .. }, Some(f)) if offset <= offer.size => (offset, f),
            #[cfg(target_os = "linux")]
            (Taken::Memory { .. }, _) if offer.size <= proto::MEMORY_MAX => {
                return self.handover_memory(s, session, offer, &hash).await;
            }
            (Taken::WriteTo { .. }, _) => {
                session
                    .link
                    .send(&Incoming::Discard { sid: session.sid }, &[])?;
                return Ok(fail(
                    "the receiving program sent an invalid answer".into(),
                    true,
                ));
            }
            (other, _) => bail!("unexpected {other:?}"),
        };
        wire::write(s, &Down::From { offset }).await?;
        // The hash covers the whole file: the part written before, then
        // the rest as it arrives.
        let (file, mut hasher) = tokio::task::spawn_blocking(move || {
            let mut h = blake3::Hasher::new();
            let mut buf = vec![0; 1 << 20];
            let mut at = 0;
            while at < offset {
                let most = (offset - at).min(1 << 20) as usize;
                let n = file.read_at(buf.get_mut(..most).unwrap_or_default(), at)?;
                if n == 0 {
                    bail!("the partial file is shorter than its offset");
                }
                h.update(buf.get(..n).unwrap_or_default());
                at += n as u64;
            }
            Ok((file, h))
        })
        .await??;
        let mut file = tokio::fs::File::from_std(file);
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut left = offer.size - offset;
        let mut buf = vec![0; 1 << 20];
        while left > 0 {
            let most = left.min(1 << 20) as usize;
            let n = s.read(buf.get_mut(..most).unwrap_or_default()).await?;
            if n == 0 {
                bail!(
                    "connection lost after {} of {} bytes",
                    offer.size - left,
                    offer.size
                );
            }
            let data = buf.get(..n).unwrap_or_default();
            file.write_all(data).await?;
            hasher.update(data);
            left -= n as u64;
        }
        file.flush().await?;
        file.sync_data().await?;
        drop(file);
        if hasher.finalize().to_hex().as_str() != hash {
            session
                .link
                .send(&Incoming::Discard { sid: session.sid }, &[])?;
            return Ok(fail("its content does not match its hash".into(), true));
        }
        session
            .link
            .send(&Incoming::Written { sid: session.sid }, &[])?;
        placed(session, offer).await
    }

    /// Receives a file into memory, in place, and hands the memory over.
    #[cfg(target_os = "linux")]
    async fn handover_memory(
        &self,
        s: &mut remotesync_net::transport::Stream,
        session: &mut Session,
        offer: &wire::Offer,
        hash: &str,
    ) -> Result<Down> {
        let mut memory =
            remotesync_stream::shared::Writable::new(&offer.path, usize::try_from(offer.size)?)?;
        wire::write(s, &Down::From { offset: 0 }).await?;
        let mut hasher = blake3::Hasher::new();
        for part in memory.chunks_mut(1 << 20) {
            s.read_exact(part)
                .await
                .with_context(|| format!("connection lost within {} bytes", offer.size))?;
            hasher.update(part);
        }
        if hasher.finalize().to_hex().as_str() != hash {
            return Ok(Down::Fail {
                why: "its content does not match its hash".into(),
                retry: true,
            });
        }
        let frame = proto::frame(&Incoming::Memory { sid: session.sid })?;
        session.link.send_frame((frame, Some(memory.finish()?)))?;
        placed(session, offer).await
    }

    /// A stream of records, handed over: each batch goes to the consumer as
    /// it arrives, and its "through" becomes the sender's acknowledgement.
    pub(super) async fn handover_records(
        &self,
        stream: remotesync_net::transport::Stream,
        session: &mut Session,
        last: Option<u64>,
    ) -> Result<()> {
        let (rd, mut wr) = tokio::io::split(stream);
        wire::write(&mut wr, &Down::Opened { last }).await?;
        let (mut rx, mut brx, reader) = super::receive::read_batches(rd);
        let mut sent = last;
        let result: Result<()> = loop {
            tokio::select! {
                recs = brx.recv() => {
                    let Some(recs) = recs else { break Ok(()) };
                    // Records the consumer has already are not sent again.
                    let recs: Vec<_> = recs
                        .into_iter()
                        .filter(|r| sent.is_none_or(|l| r.seq > l))
                        .collect();
                    let (Some(first), Some(end)) = (recs.first(), recs.last()) else {
                        continue;
                    };
                    let (first, end) = (first.seq, end.seq);
                    let now = chrono::Utc::now().timestamp_millis();
                    let data = proto::encode_records(recs.iter().map(|r| {
                        (if r.clock.known() { r.time_ms } else { now }, r.data.as_slice())
                    }));
                    session.link.send(
                        &Incoming::Records {
                            sid: session.sid,
                            first,
                            count: recs.len() as u32,
                            bytes: data.len() as u32,
                        },
                        &data,
                    )?;
                    sent = Some(end);
                }
                m = rx.recv() => match m {
                    Some(Ok(Up::Dropped { from, to })) => {
                        session.link.send(&Incoming::Dropped { sid: session.sid, from, to }, &[])?;
                    }
                    Some(Ok(Up::Done)) | None => break Ok(()),
                    Some(Ok(other)) => break Err(anyhow!("unexpected {other:?}")),
                    Some(Err(e)) => break Err(anyhow!(e)),
                },
                a = session.rx.recv() => match a.map(|a| a.taken) {
                    Some(Taken::Through { through, .. }) => {
                        wire::write(&mut wr, &Down::Acked { through }).await?;
                    }
                    Some(other) => break Err(anyhow!("unexpected {other:?}")),
                    None => break Err(anyhow!("the program taking incoming streams disconnected")),
                },
            }
        };
        // The consumer's last acknowledgements, briefly, before closing.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(a) = session.rx.recv().await {
                if let Taken::Through { through, .. } = a.taken
                    && wire::write(&mut wr, &Down::Acked { through })
                        .await
                        .is_err()
                {
                    return;
                }
            }
        })
        .await;
        reader.abort();
        if let Ok(rd) = reader.await {
            rd.unsplit(wr).finish().await;
        }
        result
    }
}
