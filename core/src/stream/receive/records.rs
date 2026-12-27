//! Receiving records: in numbered batches, written to files and
//! acknowledged.

use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use remotesync_stream::proto::{Boundary, Format};

use super::stream_dir;
use crate::Locked;
use crate::node::Node;
use crate::stream::wire;
use crate::stream::wire::{Down, Up};

/// What a sender's half of a stream of records sends, read in a task of its
/// own: its messages, its batches of records (numbered), and the task (it
/// returns the half once done).
pub(in crate::stream) type Batches = (
    tokio::sync::mpsc::Receiver<Result<Up, String>>,
    tokio::sync::mpsc::Receiver<Vec<crate::stream::outbox::Rec>>,
    tokio::task::JoinHandle<tokio::io::ReadHalf<remotesync_net::transport::Stream>>,
);

/// Reads a stream of records' messages and batches (see [`Batches`]).
pub(in crate::stream) fn read_batches(
    mut rd: tokio::io::ReadHalf<remotesync_net::transport::Stream>,
) -> Batches {
    use tokio::io::AsyncReadExt;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Up, String>>(64);
    let (btx, brx) = tokio::sync::mpsc::channel::<Vec<crate::stream::outbox::Rec>>(64);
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
                let recs =
                    inflate(&z).and_then(|b| crate::stream::outbox::decode_records(&b, false));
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

/// How a stream of records is written.
pub(super) struct RecordSpec {
    pub(super) format: Format,
    pub(super) boundary: Boundary,
    pub(super) pack: bool,
    pub(super) header: String,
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
    pub(super) async fn receive_records(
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
        let mut writer = crate::stream::records::Writer::new(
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
        writer: &mut crate::stream::records::Writer,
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
pub(in crate::stream) fn inflate(z: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    std::io::Read::take(flate2::read::DeflateDecoder::new(z), BATCH_MAX as u64 + 1)
        .read_to_end(&mut out)?;
    anyhow::ensure!(out.len() <= BATCH_MAX, "a batch over {BATCH_MAX} bytes");
    Ok(out)
}
