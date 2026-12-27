//! Receiving files: staged, checked, and put into the repository.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use remotesync_stream::records::place;
use tokio::io::AsyncReadExt;

use super::stream_dir;
use crate::Locked;
use crate::node::Node;
use crate::stream::wire::{Down, Offer, Up};
use crate::stream::{Every, relative_path, wire};

impl Node {
    pub(super) async fn receive_files(
        &self,
        s: &mut remotesync_net::transport::Stream,
        peer: &str,
        peer_name: &str,
        name: &str,
        every: Every,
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
        std::fs::create_dir_all(&staging)?;
        let mut delivered = Delivered::open(&self.home, peer, name)?;
        wire::write(s, &Down::Opened { last: None }).await?;
        log::info!("stream {name} from {peer_name}: open");
        loop {
            let offer = match wire::read::<_, Up>(s).await {
                Ok(Up::Offer(o)) => o,
                Ok(Up::Done) => return Ok(()),
                Ok(Up::Lost { files }) => {
                    let dir = self.home.join("streams").join("in").join(peer);
                    let mut f = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join(format!("{name}.lost")))?;
                    for l in &files {
                        log::warn!(
                            "stream {name} from {peer_name}: the sender deleted {} ({} bytes) to make room",
                            l.path,
                            l.size
                        );
                        writeln!(f, "{}", serde_json::to_string(l)?)?;
                    }
                    continue;
                }
                Ok(other @ (Up::Open { .. } | Up::Batch { .. } | Up::Dropped { .. })) => {
                    bail!("unexpected {other:?}")
                }
                // The sender went away; it offers again later.
                Err(_) => return Ok(()),
            };
            // A failure mid-file ends the session (the sender's bytes
            // can't be told apart from its next message); it offers again.
            let reply = self
                .receive_file(s, &offer, &staging, &dir, every, &mut delivered)
                .await
                .with_context(|| format!("stream {name} from {peer_name}: {}", offer.path))?;
            if let Some(reply) = reply {
                if let Down::Fail { why, .. } = &reply {
                    log::warn!("stream {name} from {peer_name}: {}: {why}", offer.path);
                }
                wire::write(s, &reply).await?;
            }
        }
    }

    /// Takes one offered file; the reply still to send (after its data, or
    /// instead of it), if any.
    async fn receive_file(
        &self,
        s: &mut remotesync_net::transport::Stream,
        offer: &Offer,
        staging: &Path,
        dir: &Path,
        every: Every,
        delivered: &mut Delivered,
    ) -> Result<Option<Down>> {
        let rel = match relative_path(&offer.path) {
            Ok(r) => r,
            Err(e) => {
                return Ok(Some(Down::Fail {
                    why: e.to_string(),
                    retry: false,
                }));
            }
        };
        if offer.hash.len() != 64 || !offer.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Some(Down::Fail {
                why: "malformed hash".into(),
                retry: false,
            }));
        }
        if delivered.has(offer) {
            return Ok(Some(Down::Have));
        }
        // Partial files are named by their content: one offered again
        // continues where it stopped.
        let part = staging.join(format!(".{}.part", offer.hash.to_ascii_lowercase()));
        let have = std::fs::metadata(&part).map_or(0, |m| m.len());
        let have = if have > offer.size {
            std::fs::remove_file(&part)?;
            0
        } else {
            have
        };
        wire::write(s, &Down::From { offset: have }).await?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .await?;
        let want = offer.size - have;
        let got = tokio::io::copy(&mut (&mut *s).take(want), &mut file).await?;
        file.sync_all().await?;
        drop(file);
        if got != want {
            bail!("connection lost after {got} of {want} bytes");
        }
        let (part2, hash) = (part.clone(), offer.hash.to_ascii_lowercase());
        let ok =
            tokio::task::spawn_blocking(move || hash_file(&part2).map(|h| h == hash)).await??;
        if !ok {
            std::fs::remove_file(&part)?;
            return Ok(Some(Down::Fail {
                why: "its content does not match its hash".into(),
                retry: true,
            }));
        }
        // Grouped by the sender's time when its clock is known, else by
        // arrival.
        let time = if offer.clock.known() {
            offer.time_ms
        } else {
            chrono::Utc::now().timestamp_millis()
        };
        let dest = dir.join(crate::stream::folder(every, time)).join(&rel);
        let mtime = offer.mtime_ms;
        let placed =
            tokio::task::spawn_blocking(move || place(&part, &dest, Some(mtime))).await??;
        delivered.add(offer)?;
        log::info!("stream: {} in {}", offer.path, placed.display());
        Ok(Some(Down::Ack))
    }
}

/// BLAKE3 of a file, hex.
pub(in crate::stream) fn hash_file(path: &Path) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_reader(std::fs::File::open(path)?)?;
    Ok(h.finalize().to_hex().to_string())
}

/// The files a stream has delivered (hash, size, path), kept on disk so a
/// file sent again after a lost acknowledgement is stored once.
pub(in crate::stream) struct Delivered {
    path: PathBuf,
    seen: HashSet<(String, u64, String)>,
}

impl Delivered {
    pub(in crate::stream) fn open(home: &Path, peer: &str, name: &str) -> Result<Delivered> {
        let dir = home.join("streams").join("in").join(peer);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{name}.delivered"));
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let seen = text
            .lines()
            .filter_map(|l| {
                let mut p = l.splitn(3, ' ');
                Some((p.next()?.into(), p.next()?.parse().ok()?, p.next()?.into()))
            })
            .collect();
        Ok(Delivered { path, seen })
    }

    fn has(&self, o: &Offer) -> bool {
        self.seen
            .contains(&(o.hash.to_ascii_lowercase(), o.size, o.path.clone()))
    }

    fn add(&mut self, o: &Offer) -> Result<()> {
        let entry = (o.hash.to_ascii_lowercase(), o.size, o.path.clone());
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| anyhow!("{}: {e}", self.path.display()))?;
        writeln!(f, "{} {} {}", entry.0, entry.1, entry.2)?;
        f.sync_all()?;
        self.seen.insert(entry);
        Ok(())
    }
}
