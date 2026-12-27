//! The commands about files: `ls`, `find`, `push`, `pull` and `share`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};

use super::args::ShareCmd;
use super::one_shot::{paired_id, resolve_target, wait_for};
use crate::Locked;
use crate::node::{self, Node};
use crate::term::{errln, errp, outln};
use crate::{config, fsutil};

/// `remotesync find`.
pub(super) async fn find(
    node: &Arc<Node>,
    device: &str,
    query: &str,
    path: &str,
    all: bool,
) -> Result<()> {
    let id = paired_id(node, device)?;
    wait_for(node, &id, 1.0).await;
    let (hits, truncated) = node.search(&id, path, query, all).await?;
    for h in &hits {
        let size = if h.entry.is_dir {
            String::new()
        } else {
            fsutil::human_bytes(h.entry.size)
        };
        let slash = if h.entry.is_dir { "/" } else { "" };
        outln!("{size:>10}  {}{slash}", h.path);
    }
    if truncated {
        errln!("(stopped after {} matches)", hits.len());
    }
    Ok(())
}

/// `remotesync ls`.
pub(super) async fn ls(node: &Arc<Node>, device: &str, path: &str, all: bool) -> Result<()> {
    let id = paired_id(node, device)?;
    wait_for(node, &id, 1.0).await;
    for e in node
        .list(&id, path)
        .await?
        .into_iter()
        .filter(|e| all || !e.hidden)
    {
        if e.is_dir {
            outln!("{:>10}  {}/", "", e.name);
        } else {
            outln!("{:>10}  {}", fsutil::human_bytes(e.size), e.name);
        }
    }
    Ok(())
}

/// `remotesync push`.
pub(super) async fn push(
    node: &Arc<Node>,
    target: &str,
    paths: Vec<PathBuf>,
    to: Option<String>,
    opts: node::SyncOpts,
) -> Result<()> {
    let t = resolve_target(node, target).await?;
    let paths = paths
        .into_iter()
        .map(crate::term::absolute)
        .collect::<std::io::Result<Vec<_>>>()?;
    let transfer = node.start_push(t, paths, to, opts);
    report(&transfer).await?;
    Ok(())
}

/// `remotesync pull`.
pub(super) async fn pull(
    node: &Arc<Node>,
    device: &str,
    paths: Vec<String>,
    to: Option<PathBuf>,
    opts: node::SyncOpts,
) -> Result<()> {
    let id = paired_id(node, device)?;
    wait_for(node, &id, 1.0).await;
    let dest = crate::term::absolute(to.unwrap_or_else(|| PathBuf::from(".")))?;
    let transfer = node.start_pull(id, paths, dest, opts);
    report(&transfer).await?;
    Ok(())
}

/// `remotesync share …`.
pub(super) fn share(node: &Node, cmd: ShareCmd) -> Result<()> {
    {
        let mut cfg = node.config.locked();
        match cmd {
            ShareCmd::List => {}
            ShareCmd::Add {
                name,
                path,
                read_only,
            } => {
                if name.contains('/') || name.is_empty() {
                    bail!("a share name must not be empty or contain '/'");
                }
                let path = crate::term::absolute(path)?;
                cfg.shares.retain(|s| s.name != name);
                cfg.shares.push(config::Share {
                    name,
                    path,
                    writable: !read_only,
                });
            }
            ShareCmd::Rm { name } => cfg.shares.retain(|s| s.name != name),
        }
        for s in &cfg.shares {
            outln!(
                "{:<16} {} {}",
                s.name,
                s.path.display(),
                if s.writable { "" } else { "(read-only)" }
            );
        }
    }
    node.save_config()?;
    Ok(())
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Prints transfer progress on one updating line until it finishes.
async fn report(t: &node::Transfer) -> Result<()> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut last_waiting = String::new();
    // Ctrl-C cancels gracefully (the other side is told) instead of
    // killing the process mid-stream.
    // In the user's session for a CLI elsewhere: that CLI going away is its
    // Ctrl-C (checked below).
    let cancel = t.progress.clone();
    let local = !crate::term::remote();
    let ctrl_c = tokio::spawn(async move {
        if local && tokio::signal::ctrl_c().await.is_ok() {
            errln!("\nCancelling…");
            cancel
                .cancelled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let _abort_on_return = AbortOnDrop(ctrl_c);
    loop {
        if crate::term::gone() {
            t.progress.cancelled.store(true, Relaxed);
        }
        match t.state() {
            node::TransferState::Waiting(msg) => {
                if msg != last_waiting {
                    errln!("{msg}");
                    last_waiting = msg;
                }
            }
            node::TransferState::Running => {
                let p = &t.progress;
                let rate = p
                    .rate()
                    .map(fsutil::human_rate)
                    .unwrap_or_else(|| "—".into());
                let eta = p
                    .eta()
                    .map(fsutil::human_duration)
                    .unwrap_or_else(|| "—".into());
                errp!(
                    "\r{:>5.1}%  {} / {}  {:>11}  ETA {:>7}  {}/{} files  {:<32.32}",
                    p.fraction() * 100.0,
                    fsutil::human_bytes(p.done_bytes.load(Relaxed)),
                    fsutil::human_bytes(p.total_bytes.load(Relaxed)),
                    rate,
                    eta,
                    p.done_files.load(Relaxed),
                    p.total_files.load(Relaxed),
                    p.current.locked()
                );
            }
            node::TransferState::Done(s) => {
                let avg = t
                    .progress
                    .average_rate()
                    .map(|r| format!(" at {}", fsutil::human_rate(r)))
                    .unwrap_or_default();
                errln!(
                    "\rDone: {} of {} files updated, {} sent{avg}{}{}.{:60}",
                    s.files_transferred,
                    s.files_total,
                    fsutil::human_bytes(s.bytes_sent),
                    if s.deleted > 0 {
                        format!(", {} deleted", s.deleted)
                    } else {
                        String::new()
                    },
                    if s.files_failed > 0 {
                        format!(", {} failed", s.files_failed)
                    } else {
                        String::new()
                    },
                    ""
                );
                if s.files_failed > 0 {
                    bail!("{} files failed", s.files_failed);
                }
                return Ok(());
            }
            node::TransferState::Failed(e) => {
                errln!();
                bail!("{e}");
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}
