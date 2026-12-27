//! Speed tests between two of the account's devices: latency with nothing
//! else going on, then upload and download speed with the latency measured
//! meanwhile on another stream ("under load": how much a full transfer
//! delays everything else, e.g. an ssh session or keyboard and mouse).
//!
//! Over the path operations use (LAN, punched, iroh's direct or relay),
//! which the result names. The other device answers `Echo` (latency),
//! `Probe` (upload) and `Fill` (download), protocol 1.1.
//!
//! A running test shows its [`Progress`] ([`progress`]), can be cancelled
//! ([`cancel`]), and ends by itself if nothing moves for [`STALL`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use remotesync_net::Locked;

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::node::{Node, Target};
use crate::protocol::{Msg, Request, expect_msg};

/// The default amount each way.
pub const DEFAULT_MB: u64 = 10;
/// Pings with nothing else going on.
const IDLE_PINGS: usize = 10;
/// Between pings under load.
const LOADED_EVERY: Duration = Duration::from_millis(100);
/// Nothing moving for this long: the test ends.
const STALL: Duration = Duration::from_secs(15);

/// Where a running test is.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    /// `latency`, `upload` or `download`.
    pub step: &'static str,
    /// Of the step: pings or bytes.
    pub done: u64,
    pub total: u64,
    /// The step's speed so far (upload and download).
    pub mbps: f64,
    /// The last round trip (ms), if one came back in this step.
    pub latency_ms: Option<f64>,
}

struct Run {
    progress: Mutex<Progress>,
    /// When the step started, and when anything last moved.
    started: Mutex<Instant>,
    moved: Mutex<Instant>,
    cancel: tokio::sync::Notify,
}

impl Run {
    fn step(&self, step: &'static str, total: u64) {
        *self.progress.locked() = Progress {
            step,
            done: 0,
            total,
            mbps: 0.0,
            latency_ms: None,
        };
        *self.started.locked() = Instant::now();
        *self.moved.locked() = Instant::now();
    }

    fn add(&self, n: u64) {
        let secs = self.started.locked().elapsed().as_secs_f64();
        let mut p = self.progress.locked();
        p.done = (p.done + n).min(p.total);
        if p.step != "latency" {
            p.mbps = p.done as f64 * 8.0 / secs.max(1e-3) / 1e6;
        }
        *self.moved.locked() = Instant::now();
    }
}

/// The tests running, by device.
fn runs() -> &'static Mutex<HashMap<String, Arc<Run>>> {
    static RUNS: OnceLock<Mutex<HashMap<String, Arc<Run>>>> = OnceLock::new();
    RUNS.get_or_init(Default::default)
}

/// The progress of the test running to `device`, if one is.
pub fn progress(device: &str) -> Option<Progress> {
    runs()
        .locked()
        .get(device)
        .map(|r| r.progress.locked().clone())
}

/// Cancels the test running to `device`; false if none was.
pub fn cancel(device: &str) -> bool {
    match runs().locked().get(device) {
        Some(r) => {
            r.cancel.notify_one();
            true
        }
        None => false,
    }
}

/// Takes the test off the list when it ends, however.
struct Registered(String);

impl Drop for Registered {
    fn drop(&mut self) {
        runs().locked().remove(&self.0);
    }
}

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
    run: Arc<Run>,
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
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        *self.run.moved.locked() = Instant::now();
        self.run.progress.locked().latency_ms = Some(ms);
        Ok(ms)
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
        crate::protocol::write_request(&mut s, req).await?;
        Ok(s)
    }

    /// Tests the connection to device `id` with `bytes` each way: one
    /// test per device at a time; cancelled by [`cancel`], or ended when
    /// nothing moves for [`STALL`].
    pub async fn speed_test(self: &Arc<Self>, id: &str, bytes: u64) -> Result<SpeedTest> {
        let run = Arc::new(Run {
            progress: Mutex::new(Progress {
                step: "latency",
                total: IDLE_PINGS as u64,
                ..Default::default()
            }),
            started: Mutex::new(Instant::now()),
            moved: Mutex::new(Instant::now()),
            cancel: tokio::sync::Notify::new(),
        });
        {
            let mut runs = runs().locked();
            if runs.contains_key(id) {
                bail!("a speed test to it is already running");
            }
            runs.insert(id.to_string(), run.clone());
        }
        let _registered = Registered(id.to_string());
        let stalled = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if run.moved.locked().elapsed() > STALL {
                    return;
                }
            }
        };
        tokio::select! {
            r = self.speed_test_run(id, bytes, run.clone()) => r,
            _ = run.cancel.notified() => bail!("cancelled"),
            _ = stalled => bail!("the test stalled: no data was transferred for {} s", STALL.as_secs()),
        }
    }

    async fn speed_test_run(
        self: &Arc<Self>,
        id: &str,
        bytes: u64,
        run: Arc<Run>,
    ) -> Result<SpeedTest> {
        let device = self.target_label(&Target::Device(id.to_string()));
        let mut echo = self.speed_stream(id, Request::Echo).await?;
        match expect_msg(&mut echo).await? {
            Msg::Accepted => {}
            other => bail!("unexpected answer {other:?}"),
        }
        let path = echo.reach().to_string();
        run.step("latency", IDLE_PINGS as u64);
        let mut pinger = Pinger {
            s: echo,
            seq: 0,
            run: run.clone(),
        };
        let mut idle = Vec::new();
        for _ in 0..IDLE_PINGS {
            idle.push(pinger.ping().await?);
            run.add(1);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Upload: `bytes` out, until the other side says it has them all.
        let upload = async {
            let mut s = self.speed_stream(id, Request::Probe { bytes }).await?;
            let chunk = vec![0x5Au8; 64 << 10];
            run.step("upload", bytes);
            let t = Instant::now();
            let mut left = bytes;
            while left > 0 {
                let n = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                s.write_all(chunk.get(..n).unwrap_or_default()).await?;
                left -= n as u64;
                run.add(n as u64);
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
            run.step("download", bytes);
            let t = Instant::now();
            let mut buf = vec![0u8; 64 << 10];
            let mut n = 0u64;
            while n < bytes {
                let want = buf
                    .len()
                    .min(usize::try_from(bytes - n).unwrap_or(usize::MAX));
                let got = s.read(buf.get_mut(..want).unwrap_or_default()).await?;
                if got == 0 {
                    bail!("the download stopped after {n} bytes");
                }
                n += got as u64;
                run.add(got as u64);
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

/// A running test, on one line, for the CLI.
pub fn progress_line(p: &Progress) -> String {
    let pct = p.done as f64 * 100.0 / p.total.max(1) as f64;
    let lat = p
        .latency_ms
        .map(|ms| format!("  {ms:.0} ms"))
        .unwrap_or_default();
    match p.step {
        "latency" => format!("Latency  {}/{}{lat}", p.done, p.total),
        step => {
            let mut rest = step.chars();
            let first = rest.next().map(|c| c.to_ascii_uppercase());
            format!(
                "{}{}  {pct:5.1}%  {:.0} Mbit/s{lat}",
                first.map(String::from).unwrap_or_default(),
                rest.as_str(),
                p.mbps
            )
        }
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
