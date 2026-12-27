//! `remotesync stream`: the settings and state of streams, and sending from
//! the command line.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use remotesync_stream::proto::Every;

#[cfg(unix)]
use super::handover;
use super::{Watch, check_name, receive, room, send};
use crate::Locked;
use crate::cli::StreamCmd;
use crate::config::Config;
use crate::node::Node;
use crate::term::{errln, outln};

/// `remotesync stream upload`: sends a folder's files once, and keeps them.
pub(crate) async fn upload(node: &Node, device: &str, name: &str, folder: PathBuf) -> Result<()> {
    check_name(name)?;
    let id = node
        .config
        .locked()
        .find_device(device)
        .ok_or_else(|| anyhow::anyhow!("no device {device:?}"))?;
    let folder = crate::term::absolute(folder)?;
    if !folder.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    let w = Watch {
        device: id,
        name: name.to_string(),
        folder,
        every: Every::None,
        sent: None,
        gps_clock: false,
        settle_seconds: 0,
    };
    let mut told = std::time::Instant::now();
    let done = node
        .upload(&w, |u, files, bytes| {
            if told.elapsed().as_secs() >= 5 {
                told = std::time::Instant::now();
                errln!(
                    "{} of {files} files, {} of {} MB",
                    u.files.len(),
                    u.bytes / 1_000_000,
                    bytes / 1_000_000
                );
            }
        })
        .await?;
    outln!(
        "{} files, {:.1} MB: {device} has received all of them",
        done.files.len(),
        done.bytes as f64 / 1e6
    );
    Ok(())
}

/// `remotesync stream`.
pub(crate) fn cli(node: &Arc<Node>, cmd: StreamCmd) -> Result<()> {
    match cmd {
        StreamCmd::Status => {}
        StreamCmd::Repository { folder, off } => set_repository(node, folder, off)?,
        StreamCmd::Staging { folder } => {
            let folder = folder.map(crate::term::absolute).transpose()?;
            node.config.locked().streams.staging = folder;
            node.save_config()?;
        }
        StreamCmd::Room {
            name,
            mib,
            priority,
            off,
        } => set_room(node, name, mib, priority, off)?,
        StreamCmd::Rate { name, kib, off } => set_rate(node, name, kib, off)?,
        StreamCmd::Handover { state } => {
            node.config.locked().streams.handover = state == "on";
            node.save_config()?;
        }
        StreamCmd::Memory { mib } => {
            if mib == Some(0) {
                bail!("at least 1 MiB");
            }
            node.config.locked().streams.memory_max_mib = mib;
            node.save_config()?;
        }
        StreamCmd::Watch {
            device,
            name,
            folder,
            every,
            sent,
            gps_clock,
            settle,
        } => add_watch(
            node,
            Watch {
                device,
                name,
                folder,
                every,
                sent,
                gps_clock,
                settle_seconds: settle,
            },
        )?,
        StreamCmd::Send {
            device,
            name,
            format,
            every,
            pack,
            gps_clock,
        } => return send_stdin(&device, &name, &format, &every, pack, gps_clock),
        StreamCmd::Upload { .. } => bail!("an upload is not a setting"),
        StreamCmd::Unwatch { name } => unwatch(node, &name)?,
    }
    show(node);
    Ok(())
}

/// `stream repository`: where incoming streams go, or nowhere.
fn set_repository(node: &Arc<Node>, folder: Option<PathBuf>, off: bool) -> Result<()> {
    let folder = match (folder, off) {
        (_, true) => None,
        (Some(f), false) => {
            let f = crate::term::absolute(f)?;
            std::fs::create_dir_all(&f)?;
            Some(f)
        }
        (None, false) => bail!("a folder, or --off"),
    };
    node.config.locked().streams.repository = folder;
    node.save_config()?;

    Ok(())
}

/// `stream room`: the space a stream keeps free on its disk.
fn set_room(
    node: &Arc<Node>,
    name: String,
    mib: Option<u64>,
    priority: u8,
    off: bool,
) -> Result<()> {
    check_name(&name)?;
    let keep = match (mib, off) {
        (_, true) => None,
        (Some(m), false) if m > 0 => Some(m),
        _ => bail!("a size in MiB, or --off"),
    };
    let mut cfg = node.config.locked();
    let o = cfg.streams.options.entry(name.clone()).or_default();
    o.keep_free_mib = keep;
    o.priority = if keep.is_some() { priority } else { 0 };
    if *o == room::StreamOptions::default() {
        cfg.streams.options.remove(&name);
    }
    drop(cfg);
    node.save_config()?;

    Ok(())
}

/// `stream rate`: a stream's rate limit.
fn set_rate(node: &Arc<Node>, name: String, kib: Option<u64>, off: bool) -> Result<()> {
    check_name(&name)?;
    let rate = match (kib, off) {
        (_, true) => None,
        (Some(k), false) if k > 0 => Some(k),
        _ => bail!("a rate in KiB/s, or --off"),
    };
    let mut cfg = node.config.locked();
    let o = cfg.streams.options.entry(name.clone()).or_default();
    o.rate_kib = rate;
    if *o == room::StreamOptions::default() {
        cfg.streams.options.remove(&name);
    }
    drop(cfg);
    node.save_config()?;

    Ok(())
}

/// `stream watch`: sends a folder's files as they come. `w` names its device
/// and folders as typed.
fn add_watch(node: &Arc<Node>, mut w: Watch) -> Result<()> {
    check_name(&w.name)?;
    w.device = node
        .config
        .locked()
        .find_device(&w.device)
        .ok_or_else(|| anyhow::anyhow!("no device {:?}", w.device))?;
    w.folder = crate::term::absolute(w.folder)?;
    if !w.folder.is_dir() {
        bail!("{} is not a folder", w.folder.display());
    }
    w.sent = w.sent.map(crate::term::absolute).transpose()?;
    if let Some(s) = &w.sent {
        std::fs::create_dir_all(s)?;
    }
    let mut cfg = node.config.locked();
    cfg.streams.watches.retain(|x| x.name != w.name);
    cfg.streams.watches.push(w);
    drop(cfg);
    node.save_config()?;

    Ok(())
}

/// `stream unwatch`: stops sending a folder.
fn unwatch(node: &Arc<Node>, name: &str) -> Result<()> {
    let mut cfg = node.config.locked();
    let before = cfg.streams.watches.len();
    cfg.streams.watches.retain(|x| x.name != name);
    if cfg.streams.watches.len() == before {
        bail!("no stream {name:?}");
    }
    drop(cfg);
    node.save_config()?;

    Ok(())
}

/// `remotesync stream status`: the settings, and each stream's state.
fn show(node: &Arc<Node>) {
    let cfg = node.config.locked().clone();
    show_settings(node, &cfg);
    show_outgoing(node, &cfg);
    show_incoming(node, &cfg);
}

/// Where incoming streams go, and the memory limit.
fn show_settings(node: &Node, cfg: &Config) {
    if cfg.streams.handover {
        let connected = taker_connected(node);
        outln!(
            "Incoming streams: handed over to the program taking them ({})",
            if connected {
                "connected"
            } else {
                "none connected: streams are held"
            }
        );
    } else {
        match &cfg.streams.repository {
            Some(r) => outln!(
                "Incoming streams: {} (staging {})",
                r.display(),
                cfg.streams.staging_dir().unwrap_or_default().display()
            ),
            None => outln!("Incoming streams: rejected (no repository)"),
        }
    }
    outln!(
        "Program streams: up to {} MiB of memory each",
        cfg.streams.memory_max() >> 20
    );
}

/// Whether a program takes the incoming streams now.
#[cfg(unix)]
fn taker_connected(node: &Node) -> bool {
    handover::link(&node.home).is_some()
}

#[cfg(not(unix))]
fn taker_connected(_: &Node) -> bool {
    false
}

/// A device's name.
fn peer_name(cfg: &Config, id: &str) -> String {
    cfg.peer(id)
        .map_or_else(|| id.to_string(), |p| p.name.clone())
}

/// How long ago `ms` was, in words.
fn ago(ms: i64) -> String {
    if ms <= 0 {
        return "never".to_string();
    }
    let s = ((chrono::Utc::now().timestamp_millis() - ms) / 1000).max(0);
    match s {
        0..60 => format!("{s} s ago"),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

fn show_outgoing(node: &Node, cfg: &Config) {
    let mut states = send::status(node);
    // Watched folders not yet looked at.
    for w in &cfg.streams.watches {
        if !states.iter().any(|s| s.name == w.name) {
            states.push(send::Status {
                name: w.name.clone(),
                device: w.device.clone(),
                ..Default::default()
            });
        }
    }
    states.sort_by(|a, b| a.name.cmp(&b.name));
    if !states.is_empty() || !cfg.streams.options.is_empty() {
        outln!("\nOutgoing:");
    }
    for s in &states {
        let source = match cfg.streams.watches.iter().find(|w| w.name == s.name) {
            Some(w) => w.folder.display().to_string(),
            None => "from programs".to_string(),
        };
        outln!("  {} → {} ({source})", s.name, peer_name(cfg, &s.device));
        outln!(
            "    {}; waiting {} item(s), {} bytes{}; delivered {}, last {}",
            if s.connected { "Sending" } else { "Idle" },
            s.backlog_files,
            s.backlog_bytes,
            if s.oldest_ms > 0 {
                format!(" (oldest {})", ago(s.oldest_ms))
            } else {
                String::new()
            },
            s.delivered,
            ago(s.last_delivery_ms)
        );
        if s.dropped > 0 || s.lost > 0 {
            outln!(
                "    Dropped {} record(s); deleted {} file(s) to make room",
                s.dropped,
                s.lost
            );
        }
        if let Some(o) = cfg.streams.options.get(&s.name) {
            for line in room::describe(o) {
                outln!("    {line}");
            }
        }
        if let Some(e) = &s.last_error {
            outln!("    Last error: {e}");
        }
    }
    for (name, o) in &cfg.streams.options {
        if !states.iter().any(|s| &s.name == name) {
            outln!("  {name} (not running): {}", room::describe(o).join("; "));
        }
    }
}

fn show_incoming(node: &Node, cfg: &Config) {
    let incoming = receive::in_status(node);
    if !incoming.is_empty() {
        outln!("\nIncoming:");
    }
    for s in &incoming {
        outln!(
            "  {} ← {}: {}; {}, last {}",
            s.name,
            peer_name(cfg, &s.device),
            if s.connected { "Receiving" } else { "Idle" },
            if s.records {
                format!("records through {}", s.received)
            } else {
                format!("{} file(s)", s.received)
            },
            ago(s.last_ms)
        );
        if s.dropped > 0 || s.lost > 0 {
            outln!(
                "    The sender dropped {} record(s) and deleted {} file(s)",
                s.dropped,
                s.lost
            );
        }
        if let Some(e) = &s.last_error {
            outln!("    Last error: {e}");
        }
    }
}

/// `remotesync stream send`: standard input's lines as records.
#[cfg(unix)]
fn send_stdin(
    device: &str,
    name: &str,
    format: &str,
    every: &str,
    pack: bool,
    gps_clock: bool,
) -> Result<()> {
    use remotesync_stream::proto::{Boundary, Content, Format, Open};
    use std::io::BufRead;
    let format = match format {
        "jsonl" => Format::Jsonl,
        "raw" => Format::Raw,
        "binary" => Format::Binary,
        other => bail!("--format {other:?}: jsonl, raw or binary"),
    };
    let boundary = match every.split_once(':') {
        None if every == "hour" => Boundary::Hour,
        None if every == "day" => Boundary::Day,
        None if every == "each" => Boundary::Each,
        Some(("records", n)) => Boundary::Records(n.parse()?),
        Some(("bytes", n)) => Boundary::Bytes(n.parse()?),
        _ => bail!("--every {every:?}: hour, day, records:N, bytes:N or each"),
    };
    let mut open = Open::records(device, name, format, boundary);
    open.gps_clock = gps_clock;
    if let Content::Records { pack: p, .. } = &mut open.content {
        *p = pack;
    }
    let mut s = remotesync_stream::Stream::open(&open)
        .map_err(|e| anyhow::anyhow!("{e} (RemoteSync may not be running)"))?;
    for line in std::io::stdin().lock().split(b'\n') {
        let mut line = line?;
        if format == Format::Raw {
            line.push(b'\n');
        } else if line.is_empty() {
            continue;
        }
        s.record(&line)?;
    }
    s.flush()?;
    Ok(())
}

#[cfg(not(unix))]
fn send_stdin(_: &str, _: &str, _: &str, _: &str, _: bool, _: bool) -> Result<()> {
    bail!("stream send requires the stream socket, which is not supported on this system")
}
