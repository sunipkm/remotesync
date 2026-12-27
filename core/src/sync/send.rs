//! The sending side: the manifest, then the data of each file asked for.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use super::{Progress, finish_file, notify_cancel, recv};
use crate::fsutil::Manifest;
use crate::protocol::{CHUNK, EntryKind, FileEntry, Msg, Summary, XferMode, write_msg};

const MANIFEST_BATCH: usize = 512;

/// Borrows the stream so the caller can close it gracefully afterwards,
/// whatever the outcome.
pub async fn send<S>(stream: &mut S, manifest: Manifest, prog: Arc<Progress>) -> Result<Summary>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let res = send_inner(stream, manifest, &prog).await;
    if res.is_err() && prog.is_cancelled() {
        notify_cancel(stream).await;
    }
    res
}

async fn send_inner<S>(stream: &mut S, manifest: Manifest, prog: &Progress) -> Result<Summary>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for batch in manifest.entries.chunks(MANIFEST_BATCH) {
        write_msg(&mut *stream, &Msg::Entries(batch.to_vec())).await?;
    }
    write_msg(&mut *stream, &Msg::EntriesEnd).await?;

    let mut bytes_sent = 0u64;
    loop {
        prog.check()?;
        match recv(&mut *stream, prog).await? {
            Msg::Plan { files, bytes } => {
                prog.total_files.store(files, Ordering::Relaxed);
                prog.total_bytes.store(bytes, Ordering::Relaxed);
                prog.mark_started();
            }
            Msg::NeedFull { idx } => {
                let (entry, local) = lookup(&manifest, idx)?;
                prog.set_current(&entry.path);
                bytes_sent += send_full(&mut *stream, idx, entry, local, prog).await?;
            }
            Msg::NeedDelta { idx, signature } => {
                let (entry, local) = lookup(&manifest, idx)?;
                prog.set_current(&entry.path);
                bytes_sent += send_delta(&mut *stream, idx, local, signature).await?;
                finish_file(prog, entry.size);
            }
            Msg::NeedBlocks {
                idx,
                block_size,
                hashes,
            } => {
                let (entry, local) = lookup(&manifest, idx)?;
                prog.set_current(&entry.path);
                bytes_sent += send_blocks(
                    &mut *stream,
                    idx,
                    entry.size,
                    local,
                    block_size,
                    &hashes,
                    prog,
                )
                .await?;
            }
            Msg::NeedsEnd => break,
            other => bail!("unexpected message from receiver: {other:?}"),
        }
    }
    write_msg(&mut *stream, &Msg::Done).await?;
    match recv(&mut *stream, prog).await? {
        Msg::Summary(mut s) => {
            s.bytes_sent = s.bytes_sent.max(bytes_sent);
            Ok(s)
        }
        other => bail!("expected summary, got {other:?}"),
    }
}

fn lookup(m: &Manifest, idx: u32) -> Result<(&FileEntry, &Path)> {
    let i = idx as usize;
    match (m.entries.get(i), m.local.get(i)) {
        (Some(e), Some(l)) if e.kind == EntryKind::File => Ok((e, l.as_path())),
        _ => bail!("receiver asked for invalid entry {idx}"),
    }
}

async fn send_full<S: AsyncWrite + Unpin>(
    stream: &mut S,
    idx: u32,
    entry: &FileEntry,
    local: &Path,
    prog: &Progress,
) -> Result<u64> {
    let mut file = match tokio::fs::File::open(local).await {
        Ok(f) => f,
        Err(e) => {
            write_msg(
                stream,
                &Msg::FileFailed {
                    idx,
                    reason: e.to_string(),
                },
            )
            .await?;
            finish_file(prog, entry.size);
            return Ok(0);
        }
    };
    write_msg(
        stream,
        &Msg::FileBegin {
            idx,
            mode: XferMode::Full,
        },
    )
    .await?;
    let mut hasher = blake3::Hasher::new();
    let mut sent = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        prog.check()?;
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let data = buf.get(..n).unwrap_or_default();
        hasher.update(data);
        write_msg(stream, &Msg::Data(data.to_vec())).await?;
        sent += n as u64;
        prog.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    write_msg(
        stream,
        &Msg::FileEnd {
            hash: *hasher.finalize().as_bytes(),
        },
    )
    .await?;
    // Reconcile progress if the file changed size since the manifest.
    if entry.size > sent {
        prog.done_bytes
            .fetch_add(entry.size - sent, Ordering::Relaxed);
    }
    prog.done_files.fetch_add(1, Ordering::Relaxed);
    Ok(sent)
}

async fn send_delta<S: AsyncWrite + Unpin>(
    stream: &mut S,
    idx: u32,
    local: &Path,
    signature: Vec<u8>,
) -> Result<u64> {
    let local = local.to_path_buf();
    let computed = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, [u8; 32])> {
        let data = std::fs::read(&local)?;
        let sig = fast_rsync::Signature::deserialize(signature)
            .map_err(|e| anyhow!("bad signature from receiver: {e}"))?;
        let mut delta = Vec::new();
        fast_rsync::diff(&sig.index(), &data, &mut delta)
            .map_err(|e| anyhow!("computing delta: {e}"))?;
        Ok((delta, *blake3::hash(&data).as_bytes()))
    })
    .await?;
    let (delta, hash) = match computed {
        Ok(v) => v,
        Err(e) => {
            write_msg(
                stream,
                &Msg::FileFailed {
                    idx,
                    reason: e.to_string(),
                },
            )
            .await?;
            return Ok(0);
        }
    };
    write_msg(
        stream,
        &Msg::FileBegin {
            idx,
            mode: XferMode::Delta,
        },
    )
    .await?;
    for chunk in delta.chunks(CHUNK) {
        write_msg(stream, &Msg::Data(chunk.to_vec())).await?;
    }
    write_msg(stream, &Msg::FileEnd { hash }).await?;
    Ok(delta.len() as u64)
}

/// Sends the blocks that differ from the receiver's `hashes`. Progress
/// advances per block, sent or not: a resumed multi-GB file would
/// otherwise sit at 0% until it's done.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_blocks<S: AsyncWrite + Unpin>(
    stream: &mut S,
    idx: u32,
    size: u64,
    local: &Path,
    block_size: u32,
    hashes: &[[u8; 32]],
    prog: &Progress,
) -> Result<u64> {
    if block_size == 0 || block_size > 64 * 1024 * 1024 {
        bail!("receiver sent an invalid block size {block_size}");
    }
    let mut file = match tokio::fs::File::open(local).await {
        Ok(f) => f,
        Err(e) => {
            write_msg(
                stream,
                &Msg::FileFailed {
                    idx,
                    reason: e.to_string(),
                },
            )
            .await?;
            finish_file(prog, size);
            return Ok(0);
        }
    };
    write_msg(
        stream,
        &Msg::FileBegin {
            idx,
            mode: XferMode::Blocks,
        },
    )
    .await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; block_size as usize];
    let mut offset = 0u64;
    let mut sent = 0u64;
    let mut i = 0usize;
    loop {
        prog.check()?;
        let n = read_full(&mut file, &mut buf).await?;
        if n == 0 {
            break;
        }
        let block = buf.get(..n).unwrap_or_default();
        hasher.update(block);
        let same = hashes
            .get(i)
            .is_some_and(|h| h == blake3::hash(block).as_bytes());
        if !same {
            for (j, piece) in block.chunks(CHUNK).enumerate() {
                write_msg(
                    stream,
                    &Msg::Block {
                        offset: offset + (j * CHUNK) as u64,
                        data: piece.to_vec(),
                    },
                )
                .await?;
            }
            sent += n as u64;
        }
        offset += n as u64;
        let counted = offset.min(size);
        prog.done_bytes
            .fetch_add(counted - (offset - n as u64).min(size), Ordering::Relaxed);
        i += 1;
        if n < buf.len() {
            break;
        }
    }
    write_msg(
        stream,
        &Msg::FileEnd {
            hash: *hasher.finalize().as_bytes(),
        },
    )
    .await?;
    // The file may have shrunk or grown since the manifest.
    prog.done_bytes
        .fetch_add(size.saturating_sub(offset), Ordering::Relaxed);
    prog.done_files.fetch_add(1, Ordering::Relaxed);
    Ok(sent)
}

async fn read_full<R: AsyncRead + Unpin>(r: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while let Some(rest) = buf.get_mut(filled..).filter(|b| !b.is_empty()) {
        let n = r.read(rest).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}
