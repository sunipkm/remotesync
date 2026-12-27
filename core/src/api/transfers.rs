//! Commands on transfers, the questions they ask, and a device's files.

use std::path::PathBuf;
use std::sync::Arc;

use super::dto::{DirEntryDto, SearchDto, SearchHitDto, TargetDto};
use super::{Res, on_node};
use crate::Locked;
use crate::node::{Answer, Node, SyncOpts, Target};

pub(super) fn send_files(
    node: &Arc<Node>,
    target: TargetDto,
    paths: Vec<String>,
    dest: Option<String>,
    delete: bool,
    include_ignored: bool,
) -> Res<u64> {
    let paths = paths.into_iter().map(PathBuf::from).collect();
    let opts = SyncOpts {
        delete,
        include_ignored,
    };
    let target = match target {
        TargetDto::Device(id) => Target::Device(id),
        TargetDto::Person(id) => Target::Person(id),
    };
    Ok(node.start_push(target, paths, dest, opts).id)
}

pub(super) fn pull(
    node: &Arc<Node>,
    peer: String,
    paths: Vec<String>,
    dest: String,
    delete: bool,
    include_ignored: bool,
) -> Res<u64> {
    let opts = SyncOpts {
        delete,
        include_ignored,
    };
    Ok(node.start_pull(peer, paths, PathBuf::from(dest), opts).id)
}

fn find_transfer(node: &Node, id: u64) -> Option<Arc<crate::node::Transfer>> {
    node.transfers.locked().iter().find(|t| t.id == id).cloned()
}

pub(super) fn cancel_transfer(node: &Arc<Node>, id: u64) -> Res<()> {
    if let Some(t) = find_transfer(node, id) {
        t.progress
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

pub(super) fn resume_transfer(node: &Arc<Node>, id: u64) -> Res<()> {
    if let Some(t) = find_transfer(node, id) {
        node.resume_transfer(&t);
    }
    Ok(())
}

pub(super) fn discard_transfer(node: &Arc<Node>, id: u64) -> Res<usize> {
    Ok(find_transfer(node, id).map_or(0, |t| node.discard_transfer(&t)))
}

/// Where a transfer's item is (for the app to show it in the file
/// manager).
pub(super) fn transfer_place(node: &Arc<Node>, id: u64) -> Res<String> {
    find_transfer(node, id)
        .and_then(|t| t.place.locked().clone())
        .map(|p| p.display().to_string())
        .ok_or_else(|| "Nothing to show for this transfer".into())
}

pub(super) fn clear_finished(node: &Arc<Node>) -> Res<()> {
    node.transfers.locked().retain(|t| !t.is_finished());
    node.notify();
    Ok(())
}

pub(super) fn answer_prompt(
    node: &Arc<Node>,
    id: u64,
    accept: bool,
    dest: Option<String>,
) -> Res<()> {
    let answer = if accept {
        Answer::Accept(dest.map(PathBuf::from))
    } else {
        Answer::Reject
    };
    node.answer(id, answer);
    Ok(())
}

pub(super) async fn list_dir(
    node: &Arc<Node>,
    peer: String,
    path: String,
) -> Res<Vec<DirEntryDto>> {
    let who = node.device_name(&peer).unwrap_or_default();
    let n = node.clone();
    let entries = on_node(node, who, async move { n.list(&peer, &path).await }).await?;
    Ok(entries.into_iter().map(Into::into).collect())
}

pub(super) async fn search(
    node: &Arc<Node>,
    peer: String,
    path: String,
    query: String,
    hidden: bool,
) -> Res<SearchDto> {
    let who = node.device_name(&peer).unwrap_or_default();
    let n = node.clone();
    let (hits, truncated) = on_node(node, who, async move {
        n.search(&peer, &path, &query, hidden).await
    })
    .await?;
    Ok(SearchDto {
        hits: hits
            .into_iter()
            .map(|h| SearchHitDto {
                path: h.path,
                entry: h.entry.into(),
            })
            .collect(),
        truncated,
    })
}
