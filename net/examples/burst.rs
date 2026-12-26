//! Measures a connection with RemoteSync's traffic patterns, between two
//! computers: `burst serve <dir> <port>` on one prints its address (key and
//! direct addresses), and answers each stream: bulk data with one byte once
//! it has read it all, frames by sending back each one's number once it has
//! it. On the other:
//!
//! - `burst send <dir> <address> <bursts> <MiB> <gap s>`: bursts after quiet
//!   spells, as transfers make them, each on a new stream of one connection,
//!   and how long each took.
//! - `burst video <dir> <address> <seconds> <kbps> <keyframe KB> <keyframe
//!   every s>`: a remote desktop's pattern (30 frames a second at `kbps`, a
//!   large keyframe now and then), real-time, and how late each frame's
//!   acknowledgement came.
//! - `burst mixed <dir> <address> <seconds> <kbps> <keyframe KB> <keyframe
//!   every s> <MiB> <gap s>`: the remote desktop's pattern, an instrument's
//!   files (1 MB every 2 s) and bursts of bulk data, at once on one
//!   connection.
//!
//! The congestion control comes from `REMOTESYNC_CC`, as in RemoteSync
//! (`bbr3`, `cubic`, `newreno`; by default by traffic class).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use remotesync_net::identity::Identity;
use remotesync_net::remote::{PeerAddr, Remote, RemoteConfig};
use remotesync_net::transport::Class;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn config(port: u16) -> RemoteConfig {
    RemoteConfig {
        port,
        alpns: vec![b"burst/1".to_vec()],
        ..Default::default()
    }
}

/// `key ip:port,…`, as `serve` prints it.
fn address(arg: &str) -> Result<PeerAddr> {
    let (k, list) = arg.split_once(' ').context("address: key ip:port,…")?;
    Ok(PeerAddr {
        key: k.to_string(),
        relay: None,
        direct: list.split(',').filter_map(|a| a.parse().ok()).collect(),
        local_port: None,
    })
}

/// Bulk bursts after quiet spells: how long each took.
async fn bursts(
    r: &Remote,
    key: &[u8; 32],
    n: u32,
    mib: usize,
    gap: Duration,
) -> Result<Vec<Duration>> {
    let chunk = vec![7u8; 1 << 20];
    let mut took = Vec::new();
    for i in 0..n {
        if i > 0 {
            tokio::time::sleep(gap).await;
        }
        let mut s = r.connect(key).await?;
        s.set_class(Class::Bulk);
        let t = Instant::now();
        s.write_all(b"B").await?;
        for _ in 0..mib {
            s.write_all(&chunk).await?;
        }
        // The send side ends; the answer comes once all is read.
        s.shutdown().await?;
        let mut ack = [0u8; 1];
        s.read_exact(&mut ack).await?;
        took.push(t.elapsed());
        s.finish().await;
    }
    Ok(took)
}

/// What happened to a stream's frames: each delivered frame's delay, and
/// how many were dropped.
struct Frames {
    delays: Vec<Duration>,
    dropped: usize,
    /// Sent, and not acknowledged by the end.
    lost: usize,
}

/// Frames of `size(n)` bytes every `every`, for `seconds`, on one stream of
/// `class`. With `keyframe` (a remote desktop), they wait in a queue of 4
/// for the connection, as in RemoteSync's host: when it is full, frames are
/// dropped until the next keyframe, and a keyframe of that size follows.
/// Without, every frame waits its turn.
async fn frames(
    r: &Remote,
    key: &[u8; 32],
    class: Class,
    seconds: u64,
    every: Duration,
    size: impl Fn(u64) -> usize,
    keyframe: Option<usize>,
) -> Result<Frames> {
    let mut s = r.connect(key).await?;
    s.set_class(class);
    let (mut rd, mut wr) = tokio::io::split(s);
    wr.write_all(b"V").await?;
    let sent: Arc<Mutex<Vec<Option<Instant>>>> = Arc::default();
    let late: Arc<Mutex<Vec<Duration>>> = Arc::default();
    {
        let (sent, late) = (sent.clone(), late.clone());
        tokio::spawn(async move {
            let mut num = [0u8; 8];
            while rd.read_exact(&mut num).await.is_ok() {
                let n = u64::from_be_bytes(num) as usize;
                let at = sent.lock().ok().and_then(|v| v.get(n).copied().flatten());
                if let (Some(at), Ok(mut l)) = (at, late.lock()) {
                    l.push(at.elapsed());
                }
            }
        });
    }
    // The writer: frames in turn, as the connection takes them.
    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<Vec<u8>>(if keyframe.is_some() { 4 } else { 1 << 16 });
    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if wr.write_all(&frame).await.is_err() {
                break;
            }
        }
        wr.shutdown().await.ok();
    });
    let start = Instant::now();
    let mut tick = tokio::time::interval(every);
    let (mut n, mut dropped, mut dropping) = (0u64, 0usize, false);
    // As the host: a keyframe at most every 250 ms after drops.
    let mut last_key: Option<Instant> = None;
    let mut delivered = 0u64;
    while start.elapsed() < Duration::from_secs(seconds) {
        tick.tick().await;
        let planned = size(n);
        // After a drop, a keyframe: the host asks its encoder for one.
        let key_now =
            dropping && last_key.is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
        let len = match keyframe {
            Some(k) if key_now => {
                last_key = Some(Instant::now());
                k
            }
            // Still waiting for room after a drop: dropped like the others.
            Some(_) if dropping => {
                dropped += 1;
                if let Ok(mut v) = sent.lock() {
                    v.push(None);
                }
                n += 1;
                continue;
            }
            _ => planned,
        }
        .max(12);
        let mut frame = vec![7u8; len];
        frame.splice(
            ..12,
            (len as u32)
                .to_be_bytes()
                .into_iter()
                .chain(n.to_be_bytes()),
        );
        match tx.try_send(frame) {
            Ok(()) => {
                dropping = false;
                delivered += 1;
                if let Ok(mut v) = sent.lock() {
                    v.push(Some(Instant::now()));
                }
            }
            Err(_) => {
                dropped += 1;
                dropping = keyframe.is_some();
                if let Ok(mut v) = sent.lock() {
                    v.push(None);
                }
            }
        }
        n += 1;
    }
    drop(tx);
    let wait = Instant::now();
    while late.lock().map(|l| l.len() as u64).unwrap_or(delivered) < delivered
        && wait.elapsed() < Duration::from_secs(15)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    writer.abort();
    let delays = late.lock().map(|l| l.clone()).unwrap_or_default();
    let lost = (delivered as usize).saturating_sub(delays.len());
    Ok(Frames {
        delays,
        dropped,
        lost,
    })
}

/// One line about frame delays.
fn frame_line(what: &str, f: Frames) -> String {
    let Frames {
        mut delays,
        dropped,
        lost,
    } = f;
    delays.sort();
    let n = delays.len();
    let at = |q: f64| {
        delays
            .get(((n as f64 * q) as usize).min(n.saturating_sub(1)))
            .map_or(0, |d| d.as_millis())
    };
    let over = |ms: u128| delays.iter().filter(|d| d.as_millis() > ms).count();
    format!(
        "{what}: {n} frames acknowledged, {dropped} dropped, {lost} unacknowledged; median {} ms, 99 % {} ms, longest {} ms; {} over 250 ms, {} over 1 s",
        at(0.5),
        at(0.99),
        delays.last().map_or(0, |d| d.as_millis()),
        over(250),
        over(1000)
    )
}

/// One line about bursts.
fn burst_line(mib: usize, took: &[Duration]) -> String {
    let each: Vec<String> = took
        .iter()
        .map(|t| format!("{:.2}", t.as_secs_f64()))
        .collect();
    format!(
        "bulk: {} bursts of {mib} MiB, in {} s",
        took.len(),
        each.join(", ")
    )
}

/// The remote desktop's frames: a keyframe of `key_kb` every `key_every`
/// seconds, the rest at `kbps`.
fn desktop_sizes(kbps: usize, key_kb: usize, key_every: u64) -> impl Fn(u64) -> usize {
    let frame = kbps * 1000 / 8 / 30;
    move |n| {
        if n.is_multiple_of(30 * key_every) {
            key_kb * 1000
        } else {
            frame
        }
    }
}

async fn serve(dir: &str, port: u16) -> Result<()> {
    let id = Identity::load_or_create(std::path::Path::new(dir))?;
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
                // Frames: a 4-byte length and an 8-byte number, then the
                // rest; each number goes back once all is read.
                let mut head = [0u8; 12];
                let mut body = vec![0u8; 4 << 20];
                while s.read_exact(&mut head).await.is_ok() {
                    let (len, num) = head.split_at(4);
                    let len = u32::from_be_bytes(len.try_into().unwrap_or_default()) as usize;
                    let Some(rest) = body.get_mut(..len.saturating_sub(12)) else {
                        return;
                    };
                    if s.read_exact(rest).await.is_err() || s.write_all(num).await.is_err() {
                        return;
                    }
                }
                return;
            }
            let mut buf = vec![0u8; 1 << 20];
            loop {
                match s.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = s.write_all(&[1]).await;
            s.finish().await;
        });
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or_default();
    let num =
        |i: usize, what: &str| -> Result<u64> { arg(i).parse().with_context(|| what.to_string()) };
    if arg(1) == "serve" {
        return serve(arg(2), num(3, "port")? as u16).await;
    }
    let id = Identity::load_or_create(std::path::Path::new(arg(2)))?;
    let addr = address(arg(3))?;
    let r = Remote::bind(&id, config(0), Arc::new(|_| true)).await?;
    r.add_peer(&addr)?;
    let key = remotesync_net::remote::parse_key(&addr.key)?;
    println!(
        "congestion control: {}",
        std::env::var("REMOTESYNC_CC").unwrap_or_else(|_| "by traffic class".into())
    );
    match arg(1) {
        "send" => {
            let mib = num(5, "MiB")? as usize;
            let took = bursts(
                &r,
                &key,
                num(4, "bursts")? as u32,
                mib,
                Duration::from_secs(num(6, "gap")?),
            )
            .await?;
            println!("{}", burst_line(mib, &took));
        }
        "video" => {
            let key_kb = num(6, "keyframe KB")? as usize;
            let sizes = desktop_sizes(num(5, "kbps")? as usize, key_kb, num(7, "keyframe every")?);
            let delays = frames(
                &r,
                &key,
                Class::RealTime,
                num(4, "seconds")?,
                Duration::from_micros(33_333),
                sizes,
                Some(key_kb * 1000),
            )
            .await?;
            println!("{}", frame_line("remote desktop", delays));
        }
        "mixed" => {
            let seconds = num(4, "seconds")?;
            let key_kb = num(6, "keyframe KB")? as usize;
            let sizes = desktop_sizes(num(5, "kbps")? as usize, key_kb, num(7, "keyframe every")?);
            let mib = num(8, "MiB")? as usize;
            let gap = Duration::from_secs(num(9, "gap")?);
            // Bursts through the whole run.
            let n = u32::try_from(seconds / (gap.as_secs() + 2).max(1))
                .unwrap_or(1)
                .max(1);
            let (video, instrument, bulk) = tokio::join!(
                frames(
                    &r,
                    &key,
                    Class::RealTime,
                    seconds,
                    Duration::from_micros(33_333),
                    sizes,
                    Some(key_kb * 1000)
                ),
                frames(
                    &r,
                    &key,
                    Class::Instrument,
                    seconds,
                    Duration::from_secs(2),
                    |_| 1_000_000,
                    None
                ),
                bursts(&r, &key, n, mib, gap),
            );
            println!("{}", frame_line("remote desktop", video?));
            println!("{}", frame_line("instrument files", instrument?));
            println!("{}", burst_line(mib, &bulk?));
        }
        _ => bail!(
            "burst serve <dir> <port> | send <dir> <address> <bursts> <MiB> <gap s> | video <dir> <address> <seconds> <kbps> <keyframe KB> <keyframe every s> | mixed <dir> <address> <seconds> <kbps> <keyframe KB> <keyframe every s> <MiB> <gap s>"
        ),
    }
    Ok(())
}
