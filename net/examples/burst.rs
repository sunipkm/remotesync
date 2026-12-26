//! Bursts after quiet spells, as RemoteSync's transfers make them:
//! `burst serve <dir> <port>` prints its address and answers each stream
//! with one byte once it has read it all; `burst send <dir> <address>
//! <bursts> <MB> <gap seconds>` sends the bursts, each on a new stream of
//! one connection, and prints how long each took. `burst video <dir>
//! <address> <seconds> <kbps> <keyframe KB> <keyframe every s>` sends a
//! remote desktop's pattern instead (30 frames a second at `kbps`, a large
//! keyframe now and then), each frame acknowledged, and prints how late
//! the acknowledgements came. The congestion control comes from
//! `REMOTESYNC_CC`, as in RemoteSync (cubic, newreno; else Bbr3).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use remotesync_net::identity::Identity;
use remotesync_net::remote::{PeerAddr, Remote, RemoteConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn config(port: u16) -> RemoteConfig {
    RemoteConfig {
        port,
        alpns: vec![b"burst/1".to_vec()],
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or_default();
    match arg(1) {
        "serve" => {
            let id = Identity::load_or_create(std::path::Path::new(arg(2)))?;
            let port: u16 = arg(3).parse().context("port")?;
            let r = Remote::bind(&id, config(port), Arc::new(|_| true)).await?;
            let addr = r.addr();
            let direct: Vec<String> = addr.direct.iter().map(|a| a.to_string()).collect();
            println!("{} {}", addr.key, direct.join(","));
            while let Some(s) = r.accept().await {
                let mut s = s?;
                tokio::spawn(async move {
                    let mut kind = [0u8; 1];
                    if s.read_exact(&mut kind).await.is_err() {
                        return;
                    }
                    if kind == *b"V" {
                        // Frames: a 4-byte length and an 8-byte number, then
                        // the rest; each number goes back once all is read.
                        let mut head = [0u8; 12];
                        let mut body = vec![0u8; 4 << 20];
                        while s.read_exact(&mut head).await.is_ok() {
                            let (len, num) = head.split_at(4);
                            let len =
                                u32::from_be_bytes(len.try_into().unwrap_or_default()) as usize;
                            let Some(rest) = body.get_mut(..len.saturating_sub(12)) else {
                                return;
                            };
                            if s.read_exact(rest).await.is_err() || s.write_all(num).await.is_err()
                            {
                                return;
                            }
                        }
                        return;
                    }
                    let mut buf = vec![0u8; 1 << 20];
                    let mut total = 0u64;
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => total += n as u64,
                        }
                    }
                    let _ = s.write_all(&[1]).await;
                    s.finish().await;
                    eprintln!("read {} MB", total / 1_000_000);
                });
            }
        }
        "send" => {
            let id = Identity::load_or_create(std::path::Path::new(arg(2)))?;
            let (k, list) = arg(3).split_once(' ').context("address: key ip:port,…")?;
            let addr = PeerAddr {
                key: k.to_string(),
                relay: None,
                direct: list.split(',').filter_map(|a| a.parse().ok()).collect(),
                local_port: None,
            };
            let bursts: u32 = arg(4).parse().context("bursts")?;
            let mb: usize = arg(5).parse().context("MB")?;
            let gap = Duration::from_secs(arg(6).parse().context("gap")?);
            let r = Remote::bind(&id, config(0), Arc::new(|_| true)).await?;
            r.add_peer(&addr)?;
            let key = remotesync_net::remote::parse_key(&addr.key)?;
            let chunk = vec![7u8; 1 << 20];
            println!(
                "congestion control: {}",
                std::env::var("REMOTESYNC_CC").unwrap_or_else(|_| "bbr3".into())
            );
            for i in 0..bursts {
                if i > 0 {
                    tokio::time::sleep(gap).await;
                }
                let mut s = r.connect(&key).await?;
                let t = Instant::now();
                s.write_all(b"B").await?;
                for _ in 0..mb {
                    s.write_all(&chunk).await?;
                }
                // The send side ends; the answer comes once all is read.
                s.shutdown().await?;
                let mut ack = [0u8; 1];
                s.read_exact(&mut ack).await?;
                let took = t.elapsed();
                let kind = s.kind();
                s.finish().await;
                println!(
                    "burst {}: {mb} MiB in {:.2} s ({:.0} MB/s), path {:?}",
                    i + 1,
                    took.as_secs_f64(),
                    (mb as f64 * 1.048_576) / took.as_secs_f64(),
                    kind
                );
            }
        }
        "video" => {
            let id = Identity::load_or_create(std::path::Path::new(arg(2)))?;
            let (k, list) = arg(3).split_once(' ').context("address: key ip:port,…")?;
            let addr = PeerAddr {
                key: k.to_string(),
                relay: None,
                direct: list.split(',').filter_map(|a| a.parse().ok()).collect(),
                local_port: None,
            };
            let seconds: u64 = arg(4).parse().context("seconds")?;
            let kbps: usize = arg(5).parse().context("kbps")?;
            let key_kb: usize = arg(6).parse().context("keyframe KB")?;
            let key_every: u64 = arg(7).parse().context("keyframe every")?;
            let r = Remote::bind(&id, config(0), Arc::new(|_| true)).await?;
            r.add_peer(&addr)?;
            let key = remotesync_net::remote::parse_key(&addr.key)?;
            println!(
                "congestion control: {}",
                std::env::var("REMOTESYNC_CC").unwrap_or_else(|_| "bbr3".into())
            );
            let s = r.connect(&key).await?;
            let (mut rd, mut wr) = tokio::io::split(s);
            wr.write_all(b"V").await?;
            let sent: Arc<std::sync::Mutex<Vec<Instant>>> = Arc::default();
            // Each acknowledged frame: when it was sent (since the start),
            // and how long its acknowledgement took.
            let late: Arc<std::sync::Mutex<Vec<(Duration, Duration)>>> = Arc::default();
            let start = Instant::now();
            {
                let (sent, late) = (sent.clone(), late.clone());
                tokio::spawn(async move {
                    let mut num = [0u8; 8];
                    while rd.read_exact(&mut num).await.is_ok() {
                        let n = u64::from_be_bytes(num) as usize;
                        let at = sent.lock().ok().and_then(|v| v.get(n).copied());
                        if let (Some(at), Ok(mut l)) = (at, late.lock()) {
                            l.push((at.duration_since(start), at.elapsed()));
                        }
                    }
                });
            }
            let frame_bytes = kbps * 1000 / 8 / 30;
            let mut tick = tokio::time::interval(Duration::from_micros(33_333));
            let mut n: u64 = 0;
            while start.elapsed() < Duration::from_secs(seconds) {
                tick.tick().await;
                let keyframe = n.is_multiple_of(30 * key_every);
                let size = if keyframe { key_kb * 1000 } else { frame_bytes }.max(12);
                let mut frame = vec![7u8; size];
                frame.splice(
                    ..12,
                    (size as u32)
                        .to_be_bytes()
                        .into_iter()
                        .chain(n.to_be_bytes()),
                );
                if let Ok(mut v) = sent.lock() {
                    v.push(Instant::now());
                }
                wr.write_all(&frame).await?;
                n += 1;
            }
            let wait = Instant::now();
            while late.lock().map(|l| l.len() as u64).unwrap_or(n) < n
                && wait.elapsed() < Duration::from_secs(15)
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let mut delays: Vec<Duration> = late
                .lock()
                .map(|l| l.iter().map(|(_, d)| *d).collect())
                .unwrap_or_default();
            let acked = delays.len();
            delays.sort();
            let at = |q: f64| {
                delays
                    .get(((acked as f64 * q) as usize).min(acked.saturating_sub(1)))
                    .map_or(0, |d| d.as_millis())
            };
            let over = |ms: u128| delays.iter().filter(|d| d.as_millis() > ms).count();
            println!(
                "{n} frames, {acked} acknowledged: median {} ms, 99 % {} ms, longest {} ms; {} over 250 ms, {} over 1 s",
                at(0.5),
                at(0.99),
                delays.last().map_or(0, |d| d.as_millis()),
                over(250),
                over(1000)
            );
        }
        _ => bail!(
            "burst serve <dir> <port> | burst send <dir> <address> <bursts> <MB> <gap s> | burst video <dir> <address> <seconds> <kbps> <keyframe KB> <keyframe every s>"
        ),
    }
    Ok(())
}
