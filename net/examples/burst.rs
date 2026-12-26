//! Bursts after quiet spells, as RemoteSync's transfers make them:
//! `burst serve <dir> <port>` prints its address and answers each stream
//! with one byte once it has read it all; `burst send <dir> <address>
//! <bursts> <MB> <gap seconds>` sends the bursts, each on a new stream of
//! one connection, and prints how long each took. The congestion control
//! comes from `REMOTESYNC_CC`, as in RemoteSync (bbr3, newreno; else
//! Cubic).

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
                std::env::var("REMOTESYNC_CC").unwrap_or_else(|_| "cubic".into())
            );
            for i in 0..bursts {
                if i > 0 {
                    tokio::time::sleep(gap).await;
                }
                let mut s = r.connect(&key).await?;
                let t = Instant::now();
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
        _ => bail!("burst serve <dir> <port> | burst send <dir> <address> <bursts> <MB> <gap s>"),
    }
    Ok(())
}
