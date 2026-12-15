//! Speed tests between two of the account's devices: latency with nothing
//! else going on, then upload and download speed with the latency measured
//! meanwhile on another stream ("under load": how much a full transfer
//! delays everything else, e.g. an ssh session or keyboard and mouse).
//!
//! Over the path operations use (LAN, punched, iroh's direct or relay),
//! which the result names. The other device answers `Echo` (latency),
//! `Probe` (upload) and `Fill` (download), protocol 1.1.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::node::{Node, Target};
use crate::protocol::{Msg, Request, expect_msg, write_msg};

/// The default amount each way.
pub const DEFAULT_MB: u64 = 10;
/// Pings with nothing else going on.
const IDLE_PINGS: usize = 10;
/// Between pings under load.
const LOADED_EVERY: Duration = Duration::from_millis(100);

/// Round trips, in milliseconds.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Latency {
    pub min_ms: f64,
    pub median_ms: f64,
    pub samples: usize,
}

impl Latency {
    fn of(mut ms: Vec<f64>) -> Latency {
        ms.sort_by(f64::total_cmp);
        Latency {
            min_ms: ms.first().copied().unwrap_or_default(),
            median_ms: ms.get(ms.len() / 2).copied().unwrap_or_default(),
            samples: ms.len(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedTest {
    pub device: String,
    /// The path, as transfers name it (`QUIC`, `punched`, `relay`, …).
    pub path: String,
    /// Bytes each way.
    pub bytes: u64,
    pub idle: Latency,
    pub up_mbps: f64,
    pub up_loaded: Latency,
    pub down_mbps: f64,
    pub down_loaded: Latency,
}

/// A stream that echoes 8-byte pings.
struct Pinger {
    s: remotesync_net::transport::Stream,
    seq: u64,
}

impl Pinger {
    async fn ping(&mut self) -> Result<f64> {
        self.seq += 1;
        let t = Instant::now();
        self.s.write_all(&self.seq.to_be_bytes()).await?;
        self.s.flush().await?;
        // A ping given up on (its transfer ended first) may still be on
        // its way back: past it, to this one's.
        let mine = async {
            let mut back = [0u8; 8];
            loop {
                self.s.read_exact(&mut back).await?;
                let seq = u64::from_be_bytes(back);
                if seq == self.seq {
                    return Ok::<_, anyhow::Error>(());
                }
                if seq > self.seq {
                    bail!("an echo of a ping not sent");
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), mine).await??;
        Ok(t.elapsed().as_secs_f64() * 1000.0)
    }

    /// Pings every [`LOADED_EVERY`] until `done` resolves; its output and
    /// the round trips.
    async fn while_running<T>(
        &mut self,
        done: impl std::future::Future<Output = Result<T>>,
    ) -> Result<(T, Vec<f64>)> {
        tokio::pin!(done);
        let mut rtts = Vec::new();
        loop {
            tokio::select! {
                r = &mut done => return Ok((r?, rtts)),
                p = async {
                    tokio::time::sleep(LOADED_EVERY).await;
                    self.ping().await
                } => rtts.push(p?),
            }
        }
    }
}

impl Node {
    /// A stream for request `req` to device `id`, past its `Accepted`.
    async fn speed_stream(
        &self,
        id: &str,
        req: Request,
    ) -> Result<remotesync_net::transport::Stream> {
        let mut s = self.connect(&Target::Device(id.to_string())).await?;
        write_msg(&mut s, &Msg::Request(req)).await?;
        Ok(s)
    }

    /// Tests the connection to device `id` with `bytes` each way.
    pub async fn speed_test(self: &Arc<Self>, id: &str, bytes: u64) -> Result<SpeedTest> {
        let device = self.target_label(&Target::Device(id.to_string()));
        let mut echo = self.speed_stream(id, Request::Echo).await?;
        match expect_msg(&mut echo).await? {
            Msg::Accepted => {}
            other => bail!("unexpected answer {other:?}"),
        }
        let path = echo.kind().to_string();
        let mut pinger = Pinger { s: echo, seq: 0 };
        let mut idle = Vec::new();
        for _ in 0..IDLE_PINGS {
            idle.push(pinger.ping().await?);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Upload: `bytes` out, until the other side says it has them all.
        let upload = async {
            let mut s = self.speed_stream(id, Request::Probe { bytes }).await?;
            let chunk = vec![0x5Au8; 256 << 10];
            let t = Instant::now();
            let mut left = bytes;
            while left > 0 {
                let n = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                s.write_all(&chunk[..n]).await?;
                left -= n as u64;
            }
            s.flush().await?;
            match expect_msg(&mut s).await? {
                Msg::Accepted => {}
                other => bail!("unexpected answer {other:?}"),
            }
            let secs = t.elapsed().as_secs_f64();
            s.finish().await;
            Ok(secs)
        };
        let (up_secs, up_rtts) = pinger.while_running(upload).await?;

        // Download: `bytes` in.
        let download = async {
            let mut s = self.speed_stream(id, Request::Fill { bytes }).await?;
            match expect_msg(&mut s).await? {
                Msg::Accepted => {}
                other => bail!("unexpected answer {other:?}"),
            }
            let t = Instant::now();
            let n = tokio::io::copy(&mut (&mut s).take(bytes), &mut tokio::io::sink()).await?;
            if n != bytes {
                bail!("the download stopped after {n} bytes");
            }
            let secs = t.elapsed().as_secs_f64();
            s.finish().await;
            Ok(secs)
        };
        let (down_secs, down_rtts) = pinger.while_running(download).await?;
        pinger.s.finish().await;

        let mbps = |secs: f64| bytes as f64 * 8.0 / secs.max(1e-6) / 1e6;
        Ok(SpeedTest {
            device,
            path,
            bytes,
            idle: Latency::of(idle),
            up_mbps: mbps(up_secs),
            up_loaded: Latency::of(up_rtts),
            down_mbps: mbps(down_secs),
            down_loaded: Latency::of(down_rtts),
        })
    }
}

/// A result as text, for the CLI.
pub fn report(t: &SpeedTest) -> String {
    let lat = |l: &Latency| {
        if l.samples == 0 {
            "—".to_string()
        } else {
            format!("{:.1} ms", l.median_ms)
        }
    };
    format!(
        "Speed test with {} over {} ({} each way)\n\
         Latency, idle:      {} (best {:.1} ms)\n\
         Upload:             {:.1} Mbit/s   latency under load {}\n\
         Download:           {:.1} Mbit/s   latency under load {}",
        t.device,
        t.path,
        crate::fsutil::human_bytes(t.bytes),
        lat(&t.idle),
        t.idle.min_ms,
        t.up_mbps,
        lat(&t.up_loaded),
        t.down_mbps,
        lat(&t.down_loaded),
    )
}
