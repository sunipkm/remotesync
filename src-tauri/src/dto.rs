//! The JSON shapes the frontend sees (`ui/src/types.ts` mirrors these).
//!
//! The UI is driven by one [`Snapshot`] of everything on screen except
//! chat histories and remote listings, which are fetched on demand. The
//! backend pushes a fresh snapshot as the `state` event whenever something
//! changes (see `app.rs`).

use std::sync::atomic::Ordering::Relaxed;

use remotesync_core::chat;
use remotesync_core::config::Share;
use remotesync_core::identity::short_id;
use remotesync_core::node::{Direction, Node, PromptKind, TransferState};
use remotesync_core::protocol::DirEntry;
use remotesync_core::transport::Preference;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub me: Me,
    pub settings: Settings,
    pub peers: Vec<PeerDto>,
    pub nearby: Vec<NearbyDto>,
    pub transfers: Vec<TransferDto>,
    pub prompts: Vec<PromptDto>,
    pub chats: Vec<ChatSummary>,
    /// Contacts grouped under one name (one conversation each).
    pub people: Vec<PersonDto>,
    pub log: Vec<String>,
    pub integration_installed: bool,
    /// Starts at login (see `autostart.rs`).
    pub autostart: bool,
    pub account: AccountDto,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountDto {
    /// "signedOut" | "connecting" | "signIn" | "online" | "offline" | "denied"
    pub status: &'static str,
    /// The sign-in URL, or why it's offline / denied.
    pub detail: Option<String>,
    pub server: Option<String>,
    pub login: Option<String>,
    pub org: Option<String>,
    /// This device waits for approval from another of the account's.
    pub pending: bool,
    pub devices: Vec<AccountDeviceDto>,
    pub contacts: Vec<AccountContactDto>,
    pub invites_in: Vec<AccountRefDto>,
    pub invites_out: Vec<AccountRefDto>,
    pub keys: Vec<KeyDto>,
    /// An enrollment key just created (shown once).
    pub new_key: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountDeviceDto {
    pub key: String,
    pub short_id: String,
    pub name: String,
    pub platform: String,
    pub pending: bool,
    /// Approved through a chain this device verifies (or this device).
    pub trusted: bool,
    pub online: bool,
    pub last_seen_ms: i64,
    pub is_me: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountContactDto {
    pub account_id: u64,
    pub login: String,
    pub devices: usize,
    pub online: usize,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccountRefDto {
    pub account_id: u64,
    pub login: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct KeyDto {
    pub id: String,
    pub label: String,
    pub uses_left: u32,
    pub expires_ms: i64,
}

pub fn account(node: &Node) -> AccountDto {
    use remotesync_coord::endorse;
    use remotesync_coord::proto::DeviceStatus;
    use remotesync_core::account::Status;
    let st = node.account.lock().unwrap();
    let (status, detail) = match &st.status {
        Status::SignedOut => ("signedOut", None),
        Status::Connecting => ("connecting", None),
        Status::SignIn(u) => ("signIn", Some(u.clone())),
        Status::Online => ("online", None),
        Status::Offline(e) => ("offline", Some(e.clone())),
        Status::Denied(r) => ("denied", Some(r.clone())),
    };
    let me = st.me.as_ref().map(|m| m.key.clone()).unwrap_or_default();
    let r = |a: &remotesync_coord::proto::Account| AccountRefDto {
        account_id: a.id,
        login: a.login.clone(),
    };
    AccountDto {
        status,
        detail,
        server: st.server.clone(),
        login: st.account.as_ref().map(|a| a.login.clone()),
        org: st.info.as_ref().and_then(|i| i.github_org.clone()),
        pending: st
            .me
            .as_ref()
            .is_some_and(|m| m.status == DeviceStatus::Pending),
        devices: st
            .devices
            .iter()
            .map(|d| AccountDeviceDto {
                key: d.key.clone(),
                short_id: short_id(&endorse::device_id(d).unwrap_or_default()),
                name: d.name.clone(),
                platform: d.platform.clone(),
                pending: d.status == DeviceStatus::Pending,
                trusted: d.key == me || st.trusted.contains(&d.key),
                online: d.online,
                last_seen_ms: d.last_seen_ms,
                is_me: d.key == me,
            })
            .collect(),
        contacts: st
            .contacts
            .accepted
            .iter()
            .map(|c| AccountContactDto {
                account_id: c.account.id,
                login: c.account.login.clone(),
                devices: c.devices.len(),
                online: c.devices.iter().filter(|d| d.online).count(),
            })
            .collect(),
        invites_in: st.contacts.invites_in.iter().map(r).collect(),
        invites_out: st.contacts.invites_out.iter().map(r).collect(),
        keys: st
            .keys
            .iter()
            .map(|k| KeyDto {
                id: k.id.clone(),
                label: k.label.clone(),
                uses_left: k.uses_left,
                expires_ms: k.expires_ms,
            })
            .collect(),
        new_key: st.new_key.clone(),
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub name: String,
    pub id: String,
    pub short_id: String,
    pub port: u16,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub name: String,
    pub port: u16,
    pub download_dir: String,
    pub accept_unpaired: bool,
    pub close_to_tray: bool,
    /// "auto" | "quic" | "tcp"
    pub transport: Preference,
    pub respect_gitignore: bool,
    pub shares: Vec<ShareDto>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ShareDto {
    pub name: String,
    pub path: String,
    pub writable: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PeerDto {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub online: bool,
    /// Where it's reachable: the mDNS address, the manual address, or the
    /// last known one.
    pub address: Option<String>,
    pub manual_addr: Option<String>,
    /// Someone else's device (chat and offers only), not one of the user's.
    pub contact: bool,
    /// Reachable through the account (anywhere), not only on the LAN.
    pub via_account: bool,
    /// A contact the server introduced whose code nobody compared yet.
    pub unverified: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NearbyDto {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub address: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TransferDto {
    pub id: u64,
    /// "outgoing" | "incoming"
    pub direction: &'static str,
    pub peer: String,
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
    PairIn {
        id: u64,
        peer_name: String,
        short_id: String,
        code: String,
        /// They ask to be added as a contact, not as one of our devices.
        contact: bool,
    },
    #[serde(rename_all = "camelCase")]
    PairOut {
        id: u64,
        peer_name: String,
        short_id: String,
        code: String,
        contact: bool,
    },
    #[serde(rename_all = "camelCase")]
    Offer {
        id: u64,
        peer_name: String,
        short_id: String,
        /// From a contact (else an unpaired device).
        contact: bool,
        code: String,
        items: Vec<String>,
        total_files: u64,
        total_bytes: u64,
        default_dest: String,
    },
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PersonDto {
    pub id: String,
    pub name: String,
    pub devices: Vec<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    pub peer: String,
    pub unread: usize,
    pub last: Option<LastMessage>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LastMessage {
    pub preview: String,
    pub ts: i64,
    pub outgoing: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MessageDto {
    pub id: String,
    /// The device this copy is with: where an incoming message came from
    /// (its attachment is fetched, opened and accepted there).
    pub device: String,
    pub ts: i64,
    pub outgoing: bool,
    pub text: Option<String>,
    pub file: Option<FileDto>,
    /// "sending" | "sent" | "failed" | "received" | "awaiting" |
    /// "offered" | "receiving" | "declined"
    pub status: &'static str,
    pub error: Option<String>,
    /// Upload progress of an attachment being sent.
    pub progress: Option<f32>,
    pub rate: Option<f64>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FileDto {
    pub name: String,
    pub size: u64,
    /// "image" | "video" | "audio" | "document"
    pub kind: &'static str,
    /// The file is on disk here (can be shown, opened, revealed).
    pub available: bool,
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

/// A device to talk to: a known one by ID, or a raw `host[:port]`.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub enum TargetDto {
    Device(String),
    Addr(String),
}

impl From<TargetDto> for remotesync_core::node::Target {
    fn from(t: TargetDto) -> Self {
        match t {
            TargetDto::Device(id) => remotesync_core::node::Target::Device(id),
            TargetDto::Addr(a) => remotesync_core::node::Target::Addr(a),
        }
    }
}

pub fn settings(node: &Node) -> Settings {
    let c = node.config.lock().unwrap();
    Settings {
        name: c.name.clone(),
        port: c.port,
        download_dir: c.download_dir.display().to_string(),
        accept_unpaired: c.accept_unpaired,
        close_to_tray: c.close_to_tray,
        transport: c.transport,
        respect_gitignore: c.respect_gitignore,
        shares: c
            .shares
            .iter()
            .map(|s: &Share| ShareDto {
                name: s.name.clone(),
                path: s.path.display().to_string(),
                writable: s.writable,
            })
            .collect(),
    }
}

pub fn snapshot(node: &Node) -> Snapshot {
    let cfg = node.config.lock().unwrap().clone();
    let disc = node.discovered.lock().unwrap().clone();
    let port = node.listen_port.lock().unwrap().unwrap_or(cfg.port);

    let peers = cfg
        .peers
        .iter()
        .map(|p| {
            let found = disc.get(&p.id);
            PeerDto {
                id: p.id.clone(),
                short_id: short_id(&p.id),
                name: p.name.clone(),
                // Seen over mDNS, answered a sync (see Node::sync_all), or
                // online on the account.
                online: found.is_some()
                    || node.is_reachable(&p.id)
                    || node.online_via_account(&p.id),
                address: found
                    .map(|d| d.addrs[0].to_string())
                    .or(p.manual_addr.clone())
                    .or(p.last_addrs.first().map(|a| a.to_string())),
                manual_addr: p.manual_addr.clone(),
                contact: p.relation == remotesync_core::config::Relation::Contact,
                via_account: p.key.is_some(),
                unverified: !p.verified,
            }
        })
        .collect();
    let nearby = disc
        .values()
        .filter(|d| !cfg.is_paired(&d.id))
        .map(|d| NearbyDto {
            id: d.id.clone(),
            short_id: short_id(&d.id),
            name: d.name.clone(),
            address: d.addrs[0].to_string(),
        })
        .collect();

    let transfers = node
        .transfers
        .lock()
        .unwrap()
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
                direction: match t.direction {
                    Direction::Outgoing => "outgoing",
                    Direction::Incoming => "incoming",
                },
                peer: t.peer.clone(),
                label: t.label.clone(),
                state,
                message,
                transport: t.path_kind().map(|k| k.to_string()),
                fraction: p.fraction(),
                done_bytes: p.done_bytes.load(Relaxed),
                total_bytes: p.total_bytes.load(Relaxed),
                done_files: p.done_files.load(Relaxed),
                total_files: p.total_files.load(Relaxed),
                rate: (state == "running").then(|| p.rate()).flatten(),
                eta_secs: (state == "running")
                    .then(|| p.eta().map(|d| d.as_secs_f64()))
                    .flatten(),
                current: p.current.lock().unwrap().clone(),
                elapsed_secs: p.elapsed().map(|d| d.as_secs_f64()),
                average_rate: p.average_rate(),
                summary,
                can_resume: failed && t.resume.is_some(),
                can_discard: failed && !t.journal.lock().unwrap().is_empty(),
                can_show: t
                    .place
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|p| p.exists() || p.parent().is_some_and(|d| d.is_dir())),
            }
        })
        .collect();

    let prompts = node
        .prompts
        .lock()
        .unwrap()
        .iter()
        .map(|p| match &p.kind {
            PromptKind::IncomingPair {
                peer_name,
                peer_id,
                code,
                relation,
            } => PromptDto::PairIn {
                id: p.id,
                peer_name: peer_name.clone(),
                short_id: short_id(peer_id),
                code: code.clone(),
                contact: *relation == remotesync_core::config::Relation::Contact,
            },
            PromptKind::OutgoingPair {
                peer_name,
                peer_id,
                code,
                relation,
            } => PromptDto::PairOut {
                id: p.id,
                peer_name: peer_name.clone(),
                short_id: short_id(peer_id),
                code: code.clone(),
                contact: *relation == remotesync_core::config::Relation::Contact,
            },
            PromptKind::IncomingOffer {
                peer_name,
                peer_id,
                contact,
                code,
                items,
                total_files,
                total_bytes,
                default_dest,
            } => PromptDto::Offer {
                id: p.id,
                peer_name: peer_name.clone(),
                short_id: short_id(peer_id),
                contact: *contact,
                code: code.clone(),
                items: items.clone(),
                total_files: *total_files,
                total_bytes: *total_bytes,
                default_dest: default_dest.display().to_string(),
            },
        })
        .collect();

    let chats = {
        let mut store = node.chat.lock().unwrap();
        cfg.peers
            .iter()
            .map(|p| ChatSummary {
                peer: p.id.clone(),
                unread: store.unread.get(&p.id).copied().unwrap_or(0),
                last: store.last(&p.id).map(|m| LastMessage {
                    preview: m.preview(),
                    ts: m.ts,
                    outgoing: m.outgoing,
                }),
            })
            .collect()
    };

    Snapshot {
        me: Me {
            name: cfg.name.clone(),
            id: node.id().to_string(),
            short_id: short_id(node.id()),
            port,
        },
        settings: settings(node),
        peers,
        nearby,
        transfers,
        prompts,
        chats,
        people: cfg
            .people
            .iter()
            .map(|p| PersonDto {
                id: p.id.clone(),
                name: p.name.clone(),
                devices: p.devices.clone(),
            })
            .collect(),
        log: node.log.lock().unwrap().iter().rev().cloned().collect(),
        integration_installed: remotesync_core::integration::is_installed(),
        autostart: remotesync_core::autostart::is_enabled(),
        account: account(node),
    }
}

pub fn message(
    m: &chat::Message,
    progress: Option<&remotesync_core::sync::Progress>,
    device: &str,
) -> MessageDto {
    let (status, error) = match &m.status {
        chat::Status::Sending => ("sending", None),
        chat::Status::Sent => ("sent", None),
        chat::Status::Failed(e) => ("failed", Some(e.clone())),
        chat::Status::Received => ("received", None),
        chat::Status::Awaiting => ("awaiting", None),
        chat::Status::Offered => ("offered", None),
        chat::Status::Receiving => ("receiving", None),
        chat::Status::Declined => ("declined", None),
    };
    let (text, file) = match &m.body {
        chat::Body::Text(t) => (Some(t.clone()), None),
        chat::Body::File { name, size, kind } => (
            None,
            Some(FileDto {
                name: name.clone(),
                size: *size,
                kind: match kind {
                    chat::FileKind::Image => "image",
                    chat::FileKind::Video => "video",
                    chat::FileKind::Audio => "audio",
                    chat::FileKind::Document => "document",
                },
                available: m.path.as_ref().is_some_and(|p| p.exists()),
            }),
        ),
    };
    let sending = matches!(m.status, chat::Status::Sending | chat::Status::Receiving);
    MessageDto {
        id: m.id.clone(),
        device: device.to_string(),
        ts: m.ts,
        outgoing: m.outgoing,
        text,
        file,
        status,
        error,
        progress: progress.filter(|_| sending).map(|p| p.fraction()),
        rate: progress.filter(|_| sending).and_then(|p| p.rate()),
    }
}
