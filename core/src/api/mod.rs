//! What a front end (the app, the CLI, later a TUI) asks of the engine, as
//! one interface: a command's name and its arguments as JSON in, its
//! result as JSON out ([`call`]), plus the state to show ([`dto::snapshot`])
//! and the events to act on (see [`events`]). The app runs it in-process
//! against its own node, or through the user's `remotesync daemon` over the
//! local control socket ([`client`]); either way the same code answers.
//!
//! Arguments come as the frontend sends them: an object with camelCase
//! names. Errors come back as one plain sentence.

pub mod client;
pub mod dto;
pub mod events;

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::Locked;
use crate::node::{Answer, Node, SyncOpts, Target, progress_key};
use crate::{config, discovery};
use dto::{
    DirEntryDto, DirectoryDto, MemberDto, MessageDto, OrgSettingsDto, SearchDto, SearchHitDto,
    Settings, TargetDto,
};

pub type Res<T> = Result<T, String>;

/// Runs `fut` on the node's runtime and turns failures into a sentence.
async fn on_node<T: Send + 'static>(
    node: &Arc<Node>,
    who: String,
    fut: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Res<T> {
    match node.rt.spawn(fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(crate::node::describe_failure(&e, &who)),
        Err(e) => Err(e.to_string()),
    }
}

fn plain(e: anyhow::Error) -> String {
    format!("{e:#}")
}

// ───────────────────────────── devices ─────────────────────────────

/// Which ways this device can reach `device_id` (LAN UDP/TCP, internet
/// direct or relay). Ends within 20 s; refused within a minute of the last
/// test of the same device.
async fn test_connection(node: &Arc<Node>, device_id: String) -> Res<crate::conntest::ConnTest> {
    node.test_connection(&device_id).await.map_err(plain)
}

/// Do not disturb for `minutes` with an optional reason, or no longer.
fn set_busy(node: &Arc<Node>, minutes: Option<u32>, reason: Option<String>) -> Res<()> {
    node.set_busy(minutes, reason).map_err(plain)
}

/// Sets the account's away time (all its devices), in minutes.
async fn org_directory(node: &Arc<Node>, org: u64, query: String, page: u32) -> Res<DirectoryDto> {
    let p = node.directory(org, &query, page).await.map_err(plain)?;
    Ok(DirectoryDto {
        members: p.members.iter().map(MemberDto::from).collect(),
        more: p.more,
    })
}

async fn org_invite(node: &Arc<Node>, org: u64, invitee: String) -> Res<bool> {
    node.invite_member(org, &invitee).await.map_err(plain)
}

async fn org_decide(node: &Arc<Node>, request: u64, approve: bool) -> Res<()> {
    node.decide(request, approve).await.map_err(plain)
}

/// `role`: admin, inviter, or none.
fn org_set_role(node: &Arc<Node>, org: u64, account: u64, role: Option<String>) -> Res<()> {
    use remotesync_coord::proto::OrgRole;
    let role = match role.as_deref() {
        Some("admin") => Some(OrgRole::Admin),
        Some("inviter") => Some(OrgRole::Inviter),
        None | Some("none") => None,
        Some(r) => return Err(format!("no such role: {r}")),
    };
    node.set_role(org, account, role).map_err(plain)
}

async fn org_converse(node: &Arc<Node>, account: u64, org: u64) -> Res<()> {
    node.converse(account, org).await.map_err(plain)
}

fn set_org_settings(node: &Arc<Node>, org: u64, settings: OrgSettingsDto) -> Res<()> {
    node.set_org_settings(org, settings.into()).map_err(plain)
}

fn account_set_name(node: &Arc<Node>, name: Option<String>) -> Res<()> {
    node.set_display_name(name).map_err(plain)
}

fn set_away_minutes(node: &Arc<Node>, minutes: u32) -> Res<()> {
    node.set_away_minutes(minutes).map_err(plain)
}

/// The speed test running to `device_id`, if one is.
fn speed_progress(_node: &Arc<Node>, device_id: String) -> Res<Option<crate::speed::Progress>> {
    Ok(crate::speed::progress(&device_id))
}

/// Cancels the speed test running to `device_id`.
fn speed_cancel(_node: &Arc<Node>, device_id: String) -> Res<()> {
    crate::speed::cancel(&device_id);
    Ok(())
}

/// Speed and latency to one of the account's devices, `mb` each way.
async fn speed_test(node: &Arc<Node>, device_id: String, mb: u64) -> Res<crate::speed::SpeedTest> {
    node.speed_test(&device_id, mb.clamp(1, 4096) << 20)
        .await
        .map_err(plain)
}

/// Checks every known device now; (reachable, known).
async fn sync_now(node: &Arc<Node>) -> Res<(usize, usize)> {
    let n = node.clone();
    node.rt
        .spawn(async move { n.sync_all().await })
        .await
        .map_err(|e| e.to_string())
}

// ──────────────────────────── transfers ────────────────────────────

fn send_files(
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

fn pull(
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

fn cancel_transfer(node: &Arc<Node>, id: u64) -> Res<()> {
    if let Some(t) = find_transfer(node, id) {
        t.progress
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

fn resume_transfer(node: &Arc<Node>, id: u64) -> Res<()> {
    if let Some(t) = find_transfer(node, id) {
        node.resume_transfer(&t);
    }
    Ok(())
}

fn discard_transfer(node: &Arc<Node>, id: u64) -> Res<usize> {
    Ok(find_transfer(node, id).map_or(0, |t| node.discard_transfer(&t)))
}

/// Where a transfer's item is (for the app to show it in the file
/// manager).
fn transfer_place(node: &Arc<Node>, id: u64) -> Res<String> {
    find_transfer(node, id)
        .and_then(|t| t.place.locked().clone())
        .map(|p| p.display().to_string())
        .ok_or_else(|| "Nothing to show for this transfer".into())
}

fn clear_finished(node: &Arc<Node>) -> Res<()> {
    node.transfers.locked().retain(|t| !t.is_finished());
    node.notify();
    Ok(())
}

fn answer_prompt(node: &Arc<Node>, id: u64, accept: bool, dest: Option<String>) -> Res<()> {
    let answer = if accept {
        Answer::Accept(dest.map(PathBuf::from))
    } else {
        Answer::Reject
    };
    node.answer(id, answer);
    Ok(())
}

// ───────────────────────────── browse ─────────────────────────────

async fn list_dir(node: &Arc<Node>, peer: String, path: String) -> Res<Vec<DirEntryDto>> {
    let who = node.device_name(&peer).unwrap_or_default();
    let n = node.clone();
    let entries = on_node(node, who, async move { n.list(&peer, &path).await }).await?;
    Ok(entries.into_iter().map(Into::into).collect())
}

async fn search(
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

// ────────────────────────────── chat ──────────────────────────────

/// A conversation: a device ID, or `person:<id>` for every device of a
/// person (see `config::Person`).
const PERSON: &str = "person:";

/// The devices a conversation goes to.
fn devices_of(node: &Node, conv: &str) -> Vec<String> {
    let cfg = node.config.locked();
    match conv.strip_prefix(PERSON) {
        Some(id) => cfg
            .people
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.devices.clone())
            .unwrap_or_default(),
        None => vec![conv.to_string()],
    }
}

/// How far along an outgoing message is, for merging the copies sent to
/// each of a person's devices: read or delivered once any device has it,
/// failed only if every copy failed.
fn rank(status: &str) -> u8 {
    match status {
        "read" => 7,
        "delivered" => 6,
        "awaiting" => 5,
        "declined" => 4,
        "sending" => 3,
        "waiting" => 2,
        _ => 1,
    }
}

fn chat_messages(node: &Arc<Node>, peer: String) -> Res<Vec<MessageDto>> {
    let progress = node.chat_progress.locked().clone();
    let mut out: Vec<MessageDto> = Vec::new();
    let mut outgoing: std::collections::HashMap<String, usize> = Default::default();
    for device in devices_of(node, &peer) {
        let msgs = node.chat.locked().messages(&device).clone();
        for m in &msgs {
            let p = progress.get(&progress_key(&device, &m.id));
            let dto = dto::message(m, p.map(|p| p.as_ref()), &device);
            if m.outgoing {
                if let Some(&i) = outgoing.get(&m.id) {
                    if rank(dto.status) > rank(out[i].status) {
                        out[i] = dto;
                    }
                    continue;
                }
                outgoing.insert(m.id.clone(), out.len());
            }
            out.push(dto);
        }
    }
    out.sort_by_key(|m| m.ts);
    Ok(out)
}

fn chat_send_text(node: &Arc<Node>, peer: String, text: String) -> Res<()> {
    let text = text.trim().to_string();
    if !text.is_empty() {
        let devices = devices_of(node, &peer);
        node.chat_send_text(&devices, text);
    }
    Ok(())
}

/// How many paths were skipped (folders can't be attachments).
fn chat_send_files(node: &Arc<Node>, peer: String, paths: Vec<String>) -> Res<usize> {
    let devices = devices_of(node, &peer);
    Ok(node.chat_send_files(&devices, paths.into_iter().map(PathBuf::from).collect()))
}

/// Sends pasted media (`data`: its bytes in base64) as an attachment.
fn chat_send_pasted(node: &Arc<Node>, peer: String, name: String, data: String) -> Res<()> {
    use base64::Engine;
    // Base64 takes 4 characters for every 3 bytes.
    if data.len() as u64 / 4 * 3 > crate::chat::PASTE_MAX {
        return Err("too large to paste: attach the file instead".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .map_err(|e| format!("pasted data: {e}"))?;
    let devices = devices_of(node, &peer);
    node.chat_send_pasted(&devices, &name, &bytes)
        .map_err(plain)
}

/// Retries the copies that weren't delivered.
fn chat_retry(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    for device in devices_of(node, &peer) {
        let failed = node
            .chat
            .locked()
            .get(&device, &id)
            .is_some_and(|m| matches!(m.status, crate::chat::Status::Failed(_)));
        if failed {
            node.chat_retry(&device, &id);
        }
    }
    Ok(())
}

// Deletions apply here and on the account's other devices (see
// `Node::share_deletions`).

fn chat_delete(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let devices = devices_of(node, &peer);
    node.chat_delete_message(&devices, &id).map_err(plain)
}

fn chat_delete_chat(node: &Arc<Node>, peer: String) -> Res<()> {
    let devices = devices_of(node, &peer);
    node.chat_delete_chat(&devices).map_err(plain)
}

/// Deletes the conversation's messages sent from `from` up to `to` (ms).
fn chat_delete_range(node: &Arc<Node>, peer: String, from: i64, to: i64) -> Res<()> {
    let devices = devices_of(node, &peer);
    node.chat_delete_range(&devices, from, to).map_err(plain)
}

fn chat_mark_read(node: &Arc<Node>, peer: String) -> Res<()> {
    // Seen: read here, and the senders are told (read receipts).
    node.chat_seen(&devices_of(node, &peer));
    Ok(())
}

/// Mutes conversation `convo` until `until` (ms since the epoch; 0: until
/// unmuted), or unmutes it (`None`).
fn chat_mute(node: &Arc<Node>, convo: String, until: Option<i64>) -> Res<()> {
    {
        let mut c = node.config.locked();
        match until {
            Some(t) => {
                c.notifications.muted.insert(convo, t.max(0));
            }
            None => {
                c.notifications.muted.remove(&convo);
            }
        }
        let now = crate::chat::now_ms();
        c.notifications.muted = c.notifications.live_mutes(now);
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// The local file of a chat attachment: looked up by message, never taken
/// from the frontend, so the webview can only reach files chat references.
pub fn message_file(node: &Node, peer: &str, id: &str) -> Option<PathBuf> {
    node.chat
        .locked()
        .messages(peer)
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.path.clone())
        .filter(|p| p.is_file())
}

/// An attachment's file, for the app to open or show.
fn chat_file(node: &Arc<Node>, peer: String, id: String) -> Res<String> {
    message_file(node, &peer, &id)
        .map(|p| p.display().to_string())
        .ok_or_else(|| "File not available".into())
}

/// Downloads a file a contact offered in chat.
async fn chat_accept_file(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let n = node.clone();
    node.rt
        .spawn(async move { n.chat_accept(&peer, &id).await })
        .await
        .map_err(|e| e.to_string())?
        .map_err(plain)
}

/// Turns down a file a contact offered in chat.
async fn chat_decline_file(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let n = node.clone();
    node.rt
        .spawn(async move { n.chat_decline(&peer, &id).await })
        .await
        .map_err(|e| e.to_string())?
        .map_err(plain)
}

/// Gets an attachment of a message copied from another of the account's
/// devices, from whichever of them has it.
async fn chat_fetch_copy(node: &Arc<Node>, peer: String, id: String) -> Res<()> {
    let n = node.clone();
    on_node(node, "your other devices".into(), async move {
        n.chat_fetch_copy(&peer, &id).await
    })
    .await
}

/// Space chat takes on this device.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStorageDto {
    /// The history database.
    pub messages: u64,
    /// Received attachments.
    pub attachments: u64,
}

fn chat_storage(node: &Arc<Node>) -> Res<ChatStorageDto> {
    let (messages, attachments) = node.chat.locked().usage();
    Ok(ChatStorageDto {
        messages,
        attachments,
    })
}

// ──────────────────────────── settings ────────────────────────────

fn save_settings(node: &Arc<Node>, settings: Settings) -> Res<()> {
    if settings.name.trim().is_empty() {
        return Err("A device name must not be empty".into());
    }
    let mut names = std::collections::HashSet::new();
    for s in &settings.shares {
        if s.name.is_empty() || s.name.contains('/') || !names.insert(s.name.clone()) {
            return Err("Share names must be unique and must not contain '/'".into());
        }
    }
    let old_name = {
        let mut c = node.config.locked();
        let old = c.name.clone();
        c.name = settings.name.trim().to_string();
        c.port = settings.port;
        c.download_dir = PathBuf::from(settings.download_dir.trim());
        c.close_to_tray = settings.close_to_tray;
        c.read_receipts = settings.read_receipts;
        c.chat_keep_days = settings.chat_keep_days;
        c.transport = settings.transport;
        c.respect_gitignore = settings.respect_gitignore;
        settings.notifications.apply(&mut c.notifications);
        c.shares = settings
            .shares
            .iter()
            .map(|s| config::Share {
                name: s.name.clone(),
                path: PathBuf::from(&s.path),
                writable: s.writable,
            })
            .collect();
        old
    };
    node.save_config().map_err(plain)?;
    if old_name != settings.name.trim() {
        discovery::readvertise(node, &old_name);
        node.publish_name(settings.name.trim());
    }
    node.notify();
    Ok(())
}

/// Something changed for the front end (it shows a fresh state).
fn refresh(node: &Arc<Node>) -> Res<()> {
    node.notify();
    Ok(())
}

// ───────────────────────────── account ─────────────────────────────

fn account_sign_in(node: &Arc<Node>, server: String) -> Res<()> {
    node.sign_in(&server).map_err(plain)
}

fn account_sign_out(node: &Arc<Node>) -> Res<()> {
    node.sign_out();
    Ok(())
}

/// The pending sign-in link (for the app to open again).
fn account_sign_in_url(node: &Arc<Node>) -> Res<String> {
    match &node.account.locked().status {
        crate::account::Status::SignIn(u) => Ok(u.clone()),
        _ => Err("No sign-in in progress".into()),
    }
}

fn account_approve(node: &Arc<Node>, key: String) -> Res<()> {
    node.approve_account_device(&key).map_err(plain)
}

fn account_remove(node: &Arc<Node>, key: String) -> Res<()> {
    node.remove_account_device(&key).map_err(plain)
}

/// Renames one of the account's devices: this one here, another by asking
/// it (it has to be online).
async fn account_rename(node: &Arc<Node>, key: String, name: String) -> Res<()> {
    node.rename_device(&key, &name).await.map_err(plain)
}

fn account_invite(node: &Arc<Node>, login: String) -> Res<()> {
    node.invite_contact(&login).map_err(plain)
}

fn account_answer(node: &Arc<Node>, account_id: u64, accept: bool) -> Res<()> {
    node.answer_invite(account_id, accept).map_err(plain)
}

fn account_uncontact(node: &Arc<Node>, account_id: u64) -> Res<()> {
    node.remove_contact_account(account_id).map_err(plain)
}

fn account_block(node: &Arc<Node>, account_id: u64) -> Res<()> {
    node.block_account(account_id).map_err(plain)
}

fn account_unblock(node: &Arc<Node>, account_id: u64) -> Res<()> {
    node.unblock_account(account_id).map_err(plain)
}

/// A key for a managed device: never without capabilities.
fn account_create_key(
    node: &Arc<Node>,
    name: String,
    hours: u32,
    caps: remotesync_coord::caps::Caps,
) -> Res<()> {
    node.create_enroll_key(&name, hours, caps.role(), Some(caps))
        .map_err(plain)
}

fn take_over_device(node: &Arc<Node>, key: String) -> Res<()> {
    node.take_over_device(&key).map_err(plain)
}

fn set_device_caps(node: &Arc<Node>, key: String, caps: remotesync_coord::caps::Caps) -> Res<()> {
    node.set_device_caps(&key, caps).map_err(plain)
}

fn account_revoke_key(node: &Arc<Node>, id: String) -> Res<()> {
    node.revoke_enroll_key(&id).map_err(plain)
}

fn account_clear_new_key(node: &Arc<Node>) -> Res<()> {
    node.account.locked().new_key = None;
    // The window shows it until told.
    node.notify();
    Ok(())
}

// ─────────────────────── keyboard, mouse, tunnels ───────────────────────

/// Places `device`'s screen with its top-left at (x, y) in the keyboard
/// and mouse arrangement (this computer's screen at 0, 0), or takes it out
/// (no position): in the desk `desk`, or (none) the desk in use.
fn place_screen(
    node: &Arc<Node>,
    device: String,
    x: Option<i32>,
    y: Option<i32>,
    desk: Option<String>,
) -> Res<()> {
    match desk {
        Some(d) => node.place_screen_in(&d, &device, x.zip(y)),
        None => node.place_screen(&device, x.zip(y)),
    }
    .map_err(plain)
}

/// Saves the desk in use as a new desk named `name`, and uses it: its ID.
fn save_desk_as(node: &Arc<Node>, name: String) -> Res<String> {
    node.save_desk_as(&name).map_err(plain)
}

/// Creates an empty desk named `name`, not in use: its ID.
fn new_desk(node: &Arc<Node>, name: String) -> Res<String> {
    node.new_desk(&name).map_err(plain)
}

fn rename_desk(node: &Arc<Node>, id: String, name: String) -> Res<()> {
    node.rename_desk(&id, &name).map_err(plain)
}

/// Chooses the desk `id`, on all its devices.
fn use_desk(node: &Arc<Node>, id: String) -> Res<()> {
    node.use_desk(&id).map_err(plain)
}

/// Disconnects this computer from all desks, until a device of another desk
/// connects or a desk is chosen.
fn disconnect_desks(node: &Arc<Node>) -> Res<()> {
    node.disconnect_desks().map_err(plain)
}

/// Deletes the desk `id`, on all its devices.
fn delete_desk(node: &Arc<Node>, id: String) -> Res<()> {
    node.delete_desk(&id).map_err(plain)
}

/// Keep this screen on while another device at the desk is used.
fn set_keep_screens_on(node: &Arc<Node>, on: bool) -> Res<()> {
    node.set_keep_screens_on(on).map_err(plain)
}

fn set_keyboard_mouse(
    node: &Arc<Node>,
    allow_control: bool,
    natural_mouse: bool,
    natural_trackpad: bool,
) -> Res<()> {
    node.set_keyboard_mouse_options(allow_control, natural_mouse, natural_trackpad)
        .map_err(plain)
}

/// Whether the account's other devices may view and control this screen
/// (sessions running end when not), and whether it locks after they did.
fn set_remote_desktop(node: &Arc<Node>, allow: bool, lock_on_disconnect: bool) -> Res<()> {
    {
        let mut cfg = node.config.locked();
        cfg.remote_desktop.allow = allow;
        cfg.remote_desktop.lock_on_disconnect = lock_on_disconnect;
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// The bitrates (kbit/s) this device asks of the ones it views, from the
/// next session on.
fn set_remote_desktop_bitrates(node: &Arc<Node>, video_kbps: u32, audio_kbps: u32) -> Res<()> {
    use crate::config::RemoteDesktop;
    if !RemoteDesktop::VIDEO_KBPS.contains(&video_kbps)
        || !RemoteDesktop::AUDIO_KBPS.contains(&audio_kbps)
    {
        return Err("Bitrate out of range".into());
    }
    {
        let mut cfg = node.config.locked();
        cfg.remote_desktop.video_kbps = video_kbps;
        cfg.remote_desktop.audio_kbps = audio_kbps;
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// The frame rate this device asks of the ones it views, from the next
/// session on.
fn set_remote_desktop_frame_rate(node: &Arc<Node>, fps: u32) -> Res<()> {
    if !crate::config::RemoteDesktop::FPS.contains(&fps) {
        return Err("Frame rate out of range".into());
    }
    node.config.locked().remote_desktop.fps = fps;
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// What calls use here as `kind` (`microphone`, `speakers`, `camera`): a
/// device (its ID and name), or the system's default. A call in progress
/// follows.
fn set_call_device(
    node: &Arc<Node>,
    kind: String,
    id: Option<String>,
    name: Option<String>,
) -> Res<()> {
    let device = id.map(|id| crate::config::CallDevice {
        name: name.unwrap_or_else(|| id.clone()),
        id,
    });
    {
        let mut cfg = node.config.locked();
        match kind.as_str() {
            "microphone" => cfg.calls.microphone = device,
            "speakers" => cfg.calls.speakers = device,
            "camera" => cfg.calls.camera = device,
            _ => return Err(format!("Unknown kind of device: {kind}")),
        }
    }
    node.save_config().map_err(plain)?;
    node.notify();
    Ok(())
}

/// Asks the system for the permissions remote desktop to this device needs
/// (macOS).
fn request_remote_desktop_access(node: &Arc<Node>) -> Res<()> {
    if let Some(p) = crate::desktop::part() {
        p.request_remote_desktop_permission();
    }
    node.notify();
    Ok(())
}

/// Asks the system for the permissions sharing needs (macOS).
fn request_input_access(node: &Arc<Node>) -> Res<()> {
    node.request_keyboard_mouse_access();
    node.notify();
    Ok(())
}

/// Writes the ssh entries for the account's devices (`<name>.rs`, through
/// RemoteSync), as `remotesync ssh-config` does: what it did, to show.
fn write_ssh_config(node: &Arc<Node>) -> Res<String> {
    let hosts = node.ssh_hosts().map_err(plain)?;
    Ok(match hosts.first() {
        None => "No devices yet".into(),
        Some(first) => format!("Added {}. To connect, run: ssh {first}", hosts.join(", ")),
    })
}

/// Lets the account's other devices tunnel here (ssh, port forwards), or not.
fn set_tunnel_allow(node: &Arc<Node>, allow: bool) -> Res<()> {
    let what = if allow { "on" } else { "off" };
    node.tunnel_settings(&[what.to_string()], true)
        .map(|_| ())
        .map_err(plain)
}

/// Sets the listening ports here (or, `listen`, the incoming ones):
/// `none`, `any`, or `22, 5432, 8000-8100` (`udp/53` for UDP).
fn set_tunnel_ports(node: &Arc<Node>, listen: bool, ports: String) -> Res<()> {
    node.set_tunnel_ports(listen, &ports).map_err(plain)
}

/// The collaborators let in to `device` (an ID), a user device of the
/// account: this one, or another while it's online.
async fn device_guests(node: &Arc<Node>, device: String) -> Res<Vec<crate::guests::Guest>> {
    node.device_guests(&device).await.map_err(plain)
}

/// Lets the collaborator `account_id` in to `device`: over SSH, to `ports`
/// (`5432, 8000-8100, udp/53`), or both. The list after.
async fn give_access(
    node: &Arc<Node>,
    device: String,
    account_id: u64,
    ssh: bool,
    ports: String,
) -> Res<Vec<crate::guests::Guest>> {
    node.give_access(&device, account_id, ssh, &ports)
        .await
        .map_err(plain)
}

/// Takes the collaborator's access to `device` away. The list after.
async fn remove_access(
    node: &Arc<Node>,
    device: String,
    account_id: u64,
) -> Res<Vec<crate::guests::Guest>> {
    node.remove_access(&device, account_id).await.map_err(plain)
}

/// The app's desktop session (its display variables), for a daemon to
/// share the keyboard and mouse there: whether it restarts to take it on.
fn desktop_session(node: &Arc<Node>, env: std::collections::BTreeMap<String, String>) -> Res<bool> {
    Ok(crate::desktop::adopt(node, env))
}

fn get_state(node: &Arc<Node>) -> Res<dto::Snapshot> {
    Ok(dto::snapshot(node))
}

/// The commands, by name: `name(arg: Type, …)`, with `.await` for the
/// asynchronous ones. Arguments are read from a JSON object with camelCase
/// names (as the frontend sends them).
macro_rules! commands {
    ($node:ident, $cmd:ident, $args:ident; $( $name:literal => $f:ident ( $( $arg:ident : $ty:ty ),* ) $( . $aw:ident )? ; )*) => {
        match $cmd {
            $(
                $name => {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    #[allow(dead_code)]
                    struct Args { $( $arg: $ty ),* }
                    let Args { $( $arg ),* } = if $args.is_null() {
                        serde_json::from_value::<Args>(Value::Object(Default::default()))
                    } else {
                        serde_json::from_value::<Args>($args)
                    }
                    .map_err(|e| format!("{}: {e}", $name))?;
                    let r = $f($node, $( $arg ),*) $( . $aw )?;
                    serde_json::to_value(r?).map_err(|e| e.to_string())
                }
            )*
            other => Err(format!("no command {other:?}")),
        }
    };
}

/// Runs the command `cmd` with `args` (a JSON object) against `node`.
pub async fn call(node: &Arc<Node>, cmd: &str, args: Value) -> Res<Value> {
    commands! { node, cmd, args;
        "get_state" => get_state();
        "test_connection" => test_connection(device_id: String).await;
        "speed_test" => speed_test(device_id: String, mb: u64).await;
        "speed_progress" => speed_progress(device_id: String);
        "speed_cancel" => speed_cancel(device_id: String);
        "set_away_minutes" => set_away_minutes(minutes: u32);
        "account_set_name" => account_set_name(name: Option<String>);
        "org_directory" => org_directory(org: u64, query: String, page: u32).await;
        "set_org_settings" => set_org_settings(org: u64, settings: OrgSettingsDto);
        "org_converse" => org_converse(account: u64, org: u64).await;
        "org_invite" => org_invite(org: u64, invitee: String).await;
        "org_decide" => org_decide(request: u64, approve: bool).await;
        "org_set_role" => org_set_role(org: u64, account: u64, role: Option<String>);
        "set_busy" => set_busy(minutes: Option<u32>, reason: Option<String>);
        "sync_now" => sync_now().await;
        "send_files" => send_files(target: TargetDto, paths: Vec<String>, dest: Option<String>, delete: bool, include_ignored: bool);
        "pull" => pull(peer: String, paths: Vec<String>, dest: String, delete: bool, include_ignored: bool);
        "cancel_transfer" => cancel_transfer(id: u64);
        "resume_transfer" => resume_transfer(id: u64);
        "discard_transfer" => discard_transfer(id: u64);
        "transfer_place" => transfer_place(id: u64);
        "clear_finished" => clear_finished();
        "answer_prompt" => answer_prompt(id: u64, accept: bool, dest: Option<String>);
        "list_dir" => list_dir(peer: String, path: String).await;
        "search" => search(peer: String, path: String, query: String, hidden: bool).await;
        "chat_messages" => chat_messages(peer: String);
        "chat_send_text" => chat_send_text(peer: String, text: String);
        "chat_send_files" => chat_send_files(peer: String, paths: Vec<String>);
        "chat_send_pasted" => chat_send_pasted(peer: String, name: String, data: String);
        "chat_retry" => chat_retry(peer: String, id: String);
        "chat_delete" => chat_delete(peer: String, id: String);
        "chat_delete_chat" => chat_delete_chat(peer: String);
        "chat_delete_range" => chat_delete_range(peer: String, from: i64, to: i64);
        "chat_mark_read" => chat_mark_read(peer: String);
        "chat_mute" => chat_mute(convo: String, until: Option<i64>);
        "chat_file" => chat_file(peer: String, id: String);
        "chat_accept_file" => chat_accept_file(peer: String, id: String).await;
        "chat_decline_file" => chat_decline_file(peer: String, id: String).await;
        "chat_fetch_copy" => chat_fetch_copy(peer: String, id: String).await;
        "chat_storage" => chat_storage();
        "save_settings" => save_settings(settings: Settings);
        "refresh" => refresh();
        "account_sign_in" => account_sign_in(server: String);
        "account_sign_out" => account_sign_out();
        "account_sign_in_url" => account_sign_in_url();
        "account_remove" => account_remove(key: String);
        "account_approve" => account_approve(key: String);
        "account_rename" => account_rename(key: String, name: String).await;
        "account_invite" => account_invite(login: String);
        "account_answer" => account_answer(account_id: u64, accept: bool);
        "account_uncontact" => account_uncontact(account_id: u64);
        "account_block" => account_block(account_id: u64);
        "account_unblock" => account_unblock(account_id: u64);
        "account_create_key" => account_create_key(name: String, hours: u32, caps: remotesync_coord::caps::Caps);
        "set_device_caps" => set_device_caps(key: String, caps: remotesync_coord::caps::Caps);
        "take_over_device" => take_over_device(key: String);
        "account_revoke_key" => account_revoke_key(id: String);
        "account_clear_new_key" => account_clear_new_key();
        "place_screen" => place_screen(device: String, x: Option<i32>, y: Option<i32>, desk: Option<String>);
        "save_desk_as" => save_desk_as(name: String);
        "new_desk" => new_desk(name: String);
        "rename_desk" => rename_desk(id: String, name: String);
        "use_desk" => use_desk(id: String);
        "disconnect_desks" => disconnect_desks();
        "delete_desk" => delete_desk(id: String);
        "set_keyboard_mouse" => set_keyboard_mouse(allow_control: bool, natural_mouse: bool, natural_trackpad: bool);
        "set_keep_screens_on" => set_keep_screens_on(on: bool);
        "request_remote_desktop_access" => request_remote_desktop_access();
        "set_remote_desktop_bitrates" => set_remote_desktop_bitrates(video_kbps: u32, audio_kbps: u32);
        "set_remote_desktop_frame_rate" => set_remote_desktop_frame_rate(fps: u32);
        "set_call_device" => set_call_device(kind: String, id: Option<String>, name: Option<String>);
        "set_remote_desktop" => set_remote_desktop(allow: bool, lock_on_disconnect: bool);
        "request_input_access" => request_input_access();
        "write_ssh_config" => write_ssh_config();
        "set_tunnel_allow" => set_tunnel_allow(allow: bool);
        "set_tunnel_ports" => set_tunnel_ports(listen: bool, ports: String);
        "device_guests" => device_guests(device: String).await;
        "give_access" => give_access(device: String, account_id: u64, ssh: bool, ports: String).await;
        "remove_access" => remove_access(device: String, account_id: u64).await;
        "desktop_session" => desktop_session(env: std::collections::BTreeMap<String, String>);
    }
}
