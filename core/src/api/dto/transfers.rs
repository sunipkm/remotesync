//! Transfers, the offers waiting for an answer, and the files of a device.

use std::sync::atomic::Ordering::Relaxed;

use serde::{Deserialize, Serialize};

use crate::Locked;
use crate::identity::short_id;
use crate::node::{Direction, Node, PromptKind, TransferState};
use crate::protocol::DirEntry;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TransferDto {
    pub id: u64,
    /// When it started (ms since 1970).
    pub started_ms: i64,
    /// "outgoing" | "incoming"
    pub direction: &'static str,
    pub peer: String,
    /// The other device's ID, once connected (groups "By device").
    pub peer_id: Option<String>,
    pub label: String,
    /// "waiting" | "running" | "done" | "failed"
    pub state: &'static str,
    /// Waiting reason, or failure description.
    pub message: Option<String>,
    pub transport: Option<String>,
    pub fraction: f32,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: u64,
    pub total_files: u64,
    pub rate: Option<f64>,
    pub eta_secs: Option<f64>,
    pub current: String,
    pub elapsed_secs: Option<f64>,
    pub average_rate: Option<f64>,
    pub summary: Option<SummaryDto>,
    pub can_resume: bool,
    pub can_discard: bool,
    /// Its item (received, downloaded or sent) or that item's folder is on
    /// this device, so it can be shown in the file manager.
    pub can_show: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SummaryDto {
    pub files_total: u64,
    pub files_transferred: u64,
    pub files_failed: u64,
    pub bytes_sent: u64,
    pub bytes_logical: u64,
    pub deleted: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum PromptDto {
    #[serde(rename_all = "camelCase")]
    Offer {
        id: u64,
        peer_name: String,
        short_id: String,
        items: Vec<String>,
        total_files: u64,
        total_bytes: u64,
        default_dest: String,
    },
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DirEntryDto {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub hidden: bool,
}

impl From<DirEntry> for DirEntryDto {
    fn from(e: DirEntry) -> Self {
        DirEntryDto {
            name: e.name,
            is_dir: e.is_dir,
            size: e.size,
            mtime: e.mtime,
            hidden: e.hidden,
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SearchHitDto {
    pub path: String,
    pub entry: DirEntryDto,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SearchDto {
    pub hits: Vec<SearchHitDto>,
    pub truncated: bool,
}

/// Where to send: one known device by ID, or a person (account ID): all
/// their devices are offered it, and the first to accept takes it.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub enum TargetDto {
    Device(String),
    Person(String),
}

/// The transfers, latest first.
pub(super) fn transfers(node: &Node) -> Vec<TransferDto> {
    node.transfers
        .locked()
        .iter()
        .rev()
        .map(|t| {
            let p = &t.progress;
            let (state, message, summary) = match t.state() {
                TransferState::Waiting(m) => ("waiting", Some(m), None),
                TransferState::Running => ("running", None, None),
                TransferState::Done(s) => (
                    "done",
                    None,
                    Some(SummaryDto {
                        files_total: s.files_total,
                        files_transferred: s.files_transferred,
                        files_failed: s.files_failed,
                        bytes_sent: s.bytes_sent,
                        bytes_logical: s.bytes_logical,
                        deleted: s.deleted,
                    }),
                ),
                TransferState::Failed(e) => ("failed", Some(e), None),
            };
            let failed = state == "failed";
            TransferDto {
                id: t.id,
                peer_id: t.peer_id.lock().ok().and_then(|g| g.clone()),
                started_ms: t.started_ms,
                direction: match t.direction {
                    Direction::Outgoing => "outgoing",
                    Direction::Incoming => "incoming",
                },
                peer: t.peer.clone(),
                label: t.label.clone(),
                state,
                message,
                // The probe taken out first: `path_kind` locks `path` too.
                transport: {
                    let probe = t.path.locked().clone();
                    probe
                        .map(|p| p.reach().to_string())
                        .or_else(|| t.path_kind().map(|k| k.to_string()))
                },
                fraction: p.fraction(),
                done_bytes: p.done_bytes.load(Relaxed),
                total_bytes: p.total_bytes.load(Relaxed),
                done_files: p.done_files.load(Relaxed),
                total_files: p.total_files.load(Relaxed),
                rate: (state == "running").then(|| p.rate()).flatten(),
                eta_secs: (state == "running")
                    .then(|| p.eta().map(|d| d.as_secs_f64()))
                    .flatten(),
                current: p.current.locked().clone(),
                elapsed_secs: p.elapsed().map(|d| d.as_secs_f64()),
                average_rate: p.average_rate(),
                summary,
                can_resume: failed && t.resume.is_some(),
                can_discard: failed && !t.journal.locked().is_empty(),
                can_show: t
                    .place
                    .locked()
                    .as_ref()
                    .is_some_and(|p| p.exists() || p.parent().is_some_and(|d| d.is_dir())),
            }
        })
        .collect()
}

/// The questions waiting for the user's answer.
pub(super) fn prompts(node: &Node) -> Vec<PromptDto> {
    node.prompts
        .locked()
        .iter()
        .map(|p| match &p.kind {
            PromptKind::IncomingOffer {
                peer_name,
                peer_id,
                items,
                total_files,
                total_bytes,
                default_dest,
            } => PromptDto::Offer {
                id: p.id,
                peer_name: peer_name.clone(),
                short_id: short_id(peer_id),
                items: items.clone(),
                total_files: *total_files,
                total_bytes: *total_bytes,
                default_dest: default_dest.display().to_string(),
            },
        })
        .collect()
}
