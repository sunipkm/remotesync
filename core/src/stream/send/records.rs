//! Sending a program's records, in batches acknowledged as they arrive.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::AsyncWriteExt;

use super::status::update;
use super::{Pace, rate_of};
use crate::node::Node;
use crate::service::Flow;
use crate::stream::outbox::Outbox;
use crate::stream::wire::{Down, Up};
use crate::stream::{SERVICE, wire};

/// A batch of records ends at whichever comes first: this many records,
/// this many bytes of them (a larger record goes alone), or this long
/// waiting for more.
const BATCH_RECORDS: usize = 1000;
const BATCH_BYTES: usize = 1 << 20;
const BATCH_WAIT: Duration = Duration::from_millis(50);

/// How long a stream stays open with nothing to send, once everything sent
/// is acknowledged and no program is connected to feed it. While a program
/// is connected, it stays open however long between records.
const IDLE_CLOSE: Duration = Duration::from_secs(30);
/// Records sent and not acknowledged at most, by number and by bytes,
/// before waiting.
const WINDOW: u64 = 100_000;
const WINDOW_BYTES: u64 = 64 << 20;

/// A session's hold on its outbox and on the task that reads the
/// acknowledgements, let go however the session ends (an error, or the
/// stream removed while it runs).
struct Session {
    ob: Arc<Outbox>,
    reader: tokio::task::AbortHandle,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
        // Unacknowledged records are no longer in flight.
        self.ob.set_sent(0);
    }
}

impl Node {
    /// One session of records: batches out, acknowledgements in. It ends
    /// once everything is acknowledged and nothing new came for a while.
    pub(super) async fn deliver_records(&self, ob: &Arc<Outbox>) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        let name = ob.def.name.clone();
        let mut s = self.open_service(&ob.device, SERVICE, Flow::Any).await?;
        wire::write(
            &mut s,
            &Up::Open {
                name: name.clone(),
                content: ob.def.content.clone(),
            },
        )
        .await?;
        let last = match wire::read::<_, Down>(&mut s).await? {
            Down::Opened { last } => last.unwrap_or(0),
            Down::Refused { why } => bail!("refused: {why}"),
            other => bail!("unexpected {other:?}"),
        };
        ob.ack(last)?;
        update(&self.home, &name, |s| {
            s.connected = true;
            s.last_error = None;
        });
        let acked = Arc::new(AtomicU64::new(last));
        let (mut rd, mut wr) = tokio::io::split(s);
        // Acknowledgements, as they come.
        let reader = {
            let (ob, acked, home, name) =
                (ob.clone(), acked.clone(), self.home.clone(), name.clone());
            tokio::spawn(async move {
                loop {
                    match wire::read::<_, Down>(&mut rd).await {
                        Ok(Down::Acked { through }) => {
                            acked.fetch_max(through, Ordering::Relaxed);
                            if let Err(e) = ob.ack(through) {
                                return (rd, Err::<(), anyhow::Error>(e));
                            }
                            // What still waits, as it shrinks (not only as the
                            // connection began: a backlog showed as waiting
                            // after it was delivered).
                            let held = ob.held();
                            update(&home, &name, |s| {
                                s.delivered = through;
                                s.last_delivery_ms = chrono::Utc::now().timestamp_millis();
                                s.backlog_files = held.memory_items + held.disk_records;
                                s.backlog_bytes = held.memory_bytes + held.disk_bytes;
                                s.dropped = held.dropped;
                            });
                            ob.arrived.notify_one();
                        }
                        Ok(other) => return (rd, Err(anyhow::anyhow!("unexpected {other:?}"))),
                        Err(e) => return (rd, Err(e)),
                    }
                }
            })
        };
        let session = Session {
            ob: ob.clone(),
            reader: reader.abort_handle(),
        };
        let mut sent = last;
        ob.set_sent(sent);
        let mut pace = Pace::new(rate_of(self, &name));
        // Records in flight: (last number of a batch, its bytes).
        let mut flight: std::collections::VecDeque<(u64, u64)> = Default::default();
        let mut flight_bytes = 0u64;
        let mut idle_since = std::time::Instant::now();
        let result: Result<()> = loop {
            if reader.is_finished() {
                break Err(anyhow::anyhow!("the receiver disconnected"));
            }
            for (from, to) in ob.take_dropped() {
                wire::write(&mut wr, &Up::Dropped { from, to }).await?;
            }
            let acked_now = acked.load(Ordering::Relaxed);
            while flight.front().is_some_and(|&(last, _)| last <= acked_now) {
                flight_bytes -= flight.pop_front().map_or(0, |(_, b)| b);
            }
            if sent.saturating_sub(acked_now) >= WINDOW || flight_bytes >= WINDOW_BYTES {
                let _ = tokio::time::timeout(Duration::from_secs(1), ob.arrived.notified()).await;
                continue;
            }
            let mut batch = ob.records_after(sent, BATCH_RECORDS, BATCH_BYTES)?;
            if batch.is_empty() {
                // Everything sent: done once acknowledged, quiet, and no
                // program is connected to feed more.
                if acked_now >= sent && !ob.fed() && idle_since.elapsed() > IDLE_CLOSE {
                    break Ok(());
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), ob.arrived.notified()).await;
                continue;
            }
            let size =
                |b: &[crate::stream::outbox::Rec]| b.iter().map(|r| r.data.len()).sum::<usize>();
            if batch.len() < BATCH_RECORDS && size(&batch) < BATCH_BYTES {
                // A moment for more, so records travel together.
                tokio::time::sleep(BATCH_WAIT).await;
                batch = ob.records_after(sent, BATCH_RECORDS, BATCH_BYTES)?;
            }
            // None left: they were dropped meanwhile, to make room.
            let Some(first) = batch.first().map(|r| r.seq) else {
                continue;
            };
            idle_since = std::time::Instant::now();
            // Numbers in a row (a dropped range ends a batch).
            let run: Vec<_> = batch
                .iter()
                .enumerate()
                .take_while(|(i, r)| r.seq == first + *i as u64)
                .map(|(_, r)| r.clone())
                .collect();
            let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut z, &crate::stream::outbox::encode_records(&run))?;
            let z = z.finish()?;
            wire::write(
                &mut wr,
                &Up::Batch {
                    first,
                    count: run.len() as u32,
                    bytes: z.len() as u32,
                },
            )
            .await?;
            wr.write_all(&z).await?;
            wr.flush().await?;
            sent = run.last().map_or(sent, |r| r.seq);
            ob.set_sent(sent);
            pace.after(z.len() as u64).await;
            let bytes = size(&run) as u64;
            flight.push_back((sent, bytes));
            flight_bytes += bytes;
        };
        wire::write(&mut wr, &Up::Done).await.ok();
        // The last acknowledgements before closing.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while acked.load(Ordering::Relaxed) < sent && !reader.is_finished() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        drop(session);
        if let Ok((rd, _)) = reader.await {
            rd.unsplit(wr).finish().await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However a session ends, its outbox no longer counts records as in
    /// flight, and nothing waits for their acknowledgements.
    #[tokio::test]
    async fn a_session_lets_go_of_its_outbox() {
        let dir = tempfile::tempdir().unwrap();
        use remotesync_stream::proto::{Boundary, Format, Open};
        let def = Open::records("nas", "log", Format::Jsonl, Boundary::Hour);
        let ob = Outbox::open(dir.path().to_path_buf(), def, "id".into()).unwrap();
        let reader = tokio::spawn(std::future::pending::<()>());
        let session = Session {
            ob: ob.clone(),
            reader: reader.abort_handle(),
        };
        ob.set_sent(5);
        drop(session);
        assert_eq!(ob.sent(), 0);
        assert!(reader.await.unwrap_err().is_cancelled());
    }
}
