//! `remotesync probe`: the connection to a device through the account.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};

use super::{find_device, require_online};
use crate::node::Node;
use crate::term::outln;

/// `remotesync probe`: connects through the account only and reports the
/// path and throughput, for comparing networks (see docs/NAT-TESTING.md).
pub(crate) async fn probe(node: &Arc<Node>, query: &str, mb: u64) -> Result<()> {
    use crate::protocol::{Msg, Request, read_msg};
    use tokio::io::AsyncWriteExt;

    require_online(node)?;
    let d = find_device(node, query)?;
    if !d.online {
        bail!("{} is offline", d.name);
    }
    let relay_only = std::env::var_os("REMOTESYNC_RELAY_ONLY").is_some();
    outln!(
        "Probing {} ({}) through the account{}",
        d.name,
        d.platform,
        if relay_only { ", relay only" } else { "" }
    );
    let t0 = std::time::Instant::now();
    // A path of our own first (see `punched.rs`), as connections go;
    // REMOTESYNC_PROBE_IROH=1 measures iroh's.
    let own = if relay_only || std::env::var_os("REMOTESYNC_PROBE_IROH").is_some() {
        None
    } else {
        match node.connect_punched(&d.key).await {
            Ok(s) => Some(s),
            Err(e) => {
                outln!("no direct path: {e:#}");
                None
            }
        }
    };
    let mut s = match own {
        Some(s) => s,
        None => node.connect_remote(&d.key).await?,
    };
    let probe = s.path();
    outln!(
        "connected in {:.2} s over {}",
        t0.elapsed().as_secs_f64(),
        probe.kind()
    );

    let total = mb << 20;
    crate::protocol::write_request(&mut s, Request::Probe { bytes: total }).await?;
    let chunk = vec![0x5au8; 256 << 10];
    let start = std::time::Instant::now();
    let (mut sent, mut tick_bytes, mut tick) = (0u64, 0u64, std::time::Instant::now());
    let mut first_direct: Option<f64> = None;
    let mut per_path: std::collections::BTreeMap<String, (u64, f64)> = Default::default();
    while sent < total {
        let n = chunk.len().min((total - sent) as usize);
        s.write_all(chunk.get(..n).unwrap_or_default()).await?;
        sent += n as u64;
        tick_bytes += n as u64;
        let dt = tick.elapsed().as_secs_f64();
        if dt >= 1.0 || sent == total {
            let kind = probe.kind().to_string();
            if (kind == "direct" || kind == "punched") && first_direct.is_none() {
                first_direct = Some(t0.elapsed().as_secs_f64());
            }
            let e = per_path.entry(kind.clone()).or_default();
            e.0 += tick_bytes;
            e.1 += dt;
            outln!(
                "  {:>5.1} s  {:>8.1} MB  {:>7.1} Mbit/s  {kind}",
                start.elapsed().as_secs_f64(),
                sent as f64 / 1e6,
                tick_bytes as f64 * 8.0 / dt / 1e6
            );
            tick_bytes = 0;
            tick = std::time::Instant::now();
        }
    }
    match tokio::time::timeout(Duration::from_secs(60), read_msg(&mut s)).await {
        Ok(Ok(Msg::Accepted)) => {}
        Ok(Ok(Msg::Rejected(r))) | Ok(Ok(Msg::Error(r))) => bail!("{} refused: {r}", d.name),
        Ok(Ok(other)) => bail!("unexpected reply {other:?}"),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no answer after sending"),
    }
    let secs = start.elapsed().as_secs_f64();
    s.finish().await;
    outln!(
        "\n{} MB in {secs:.1} s: {:.1} Mbit/s average",
        mb,
        total as f64 * 8.0 / secs / 1e6
    );
    match first_direct {
        Some(t) => outln!("direct path from {t:.1} s after starting to connect"),
        None => outln!("no direct path formed"),
    }
    for (path, (bytes, t)) in per_path {
        outln!(
            "  {path}: {:.1} Mbit/s over {t:.1} s",
            bytes as f64 * 8.0 / t / 1e6
        );
    }
    Ok(())
}
