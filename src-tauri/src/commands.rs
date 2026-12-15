//! Commands the frontend invokes. Network operations run on the node's own
//! runtime; errors come back as one plain sentence for the UI (see
//! `node::describe_failure`).

// `#[tauri::command]` expands async commands with `unreachable!()`; none is
// written here.
#![allow(clippy::unreachable)]

use remotesync_core::Locked;
use std::path::PathBuf;
use std::sync::Arc;

use remotesync_core::node::{Answer, Node, SyncOpts, Target, progress_key};
use remotesync_core::{config, discovery, integration};
use tauri::State;

use crate::dto::{
    self, DirEntryDto, MessageDto, SearchDto, SearchHitDto, Settings, Snapshot, TargetDto,
};

pub struct AppState {
    pub node: Arc<Node>,
    pub ready: Arc<std::sync::atomic::AtomicBool>,
}

type Res<T> = Result<T, String>;

/// Runs `fut` on the node's runtime and turns failures into a sentence.
async fn on_node<T: Send + 'static>(
    node: &Arc<Node>,
    who: String,
    fut: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Res<T> {
    match node.rt.spawn(fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(remotesync_core::node::describe_failure(&e, &who)),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub fn get_state(state: State<AppState>) -> Snapshot {
    dto::snapshot(&state.node)
}

// ───────────────────────────── devices ─────────────────────────────

/// Checks every known device now (the same exchange that runs every
/// minute); returns (reachable, known).
/// Which ways this device can reach `device_id` (LAN UDP/TCP, internet
/// direct or relay). Async: the UI stays responsive; it ends within 20 s
/// and is refused within a minute of the last test of the same device.
#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    device_id: String,
) -> Res<remotesync_core::conntest::ConnTest> {
    state
        .node
        .test_connection(&device_id)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn sync_now(state: State<'_, AppState>) -> Res<(usize, usize)> {
    let node = state.node.clone();
    let n = node.clone();
    node.rt
        .spawn(async move { n.sync_all().await })
        .await
        .map_err(|e| e.to_string())
}

// ──────────────────────────── transfers ────────────────────────────

#[tauri::command]
pub fn send_files(
    state: State<AppState>,
    target: TargetDto,
    paths: Vec<String>,
    dest: Option<String>,
    delete: bool,
    include_ignored: bool,
) -> u64 {
    let paths = paths.into_iter().map(PathBuf::from).collect();
    let opts = SyncOpts {
        delete,
        include_ignored,
    };
    let target = match target {
        TargetDto::Device(id) => Target::Device(id),
        TargetDto::Person(id) => Target::Person(id),
    };
    state.node.start_push(target, paths, dest, opts).id
}

#[tauri::command]
pub fn pull(
    state: State<AppState>,
    peer: String,
    paths: Vec<String>,
    dest: String,
    delete: bool,
    include_ignored: bool,
) -> u64 {
    let opts = SyncOpts {
        delete,
        include_ignored,
    };
    state
        .node
        .start_pull(peer, paths, PathBuf::from(dest), opts)
        .id
}

fn find_transfer(node: &Node, id: u64) -> Option<Arc<remotesync_core::node::Transfer>> {
    node.transfers.locked().iter().find(|t| t.id == id).cloned()
}

#[tauri::command]
pub fn cancel_transfer(state: State<AppState>, id: u64) {
    if let Some(t) = find_transfer(&state.node, id) {
        t.progress
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[tauri::command]
pub fn resume_transfer(state: State<AppState>, id: u64) {
    if let Some(t) = find_transfer(&state.node, id) {
        state.node.resume_transfer(&t);
    }
}

#[tauri::command]
pub fn discard_transfer(state: State<AppState>, id: u64) -> usize {
    find_transfer(&state.node, id).map_or(0, |t| state.node.discard_transfer(&t))
}

/// Shows a transfer's item in the file manager (selected in its folder);
/// if the item is gone (moved, discarded), opens the folder it was in.
#[tauri::command]
pub fn show_transfer(state: State<AppState>, id: u64) -> Res<()> {
    let place = find_transfer(&state.node, id)
        .and_then(|t| t.place.locked().clone())
        .ok_or("Nothing to show for this transfer")?;
    if place.exists() {
        return tauri_plugin_opener::reveal_item_in_dir(&place).map_err(|e| e.to_string());
    }
    match place.parent().filter(|d| d.is_dir()) {
        Some(dir) => tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| e.to_string()),
        None => Err(format!("{} is no longer there", place.display())),
    }
}

#[tauri::command]
pub fn clear_finished(state: State<AppState>) {
    state.node.transfers.locked().retain(|t| !t.is_finished());
    state.node.notify();
}

#[tauri::command]
pub fn answer_prompt(state: State<AppState>, id: u64, accept: bool, dest: Option<String>) {
    let answer = if accept {
        Answer::Accept(dest.map(PathBuf::from))
    } else {
        Answer::Reject
    };
    state.node.answer(id, answer);
}

// ───────────────────────────── browse ─────────────────────────────

#[tauri::command]
pub async fn list_dir(
    state: State<'_, AppState>,
    peer: String,
    path: String,
) -> Res<Vec<DirEntryDto>> {
    let node = state.node.clone();
    let who = node.device_name(&peer).unwrap_or_default();
    let n = node.clone();
    let entries = on_node(&node, who, async move { n.list(&peer, &path).await }).await?;
    Ok(entries.into_iter().map(Into::into).collect())
}

#[tauri::command]
pub async fn search(
    state: State<'_, AppState>,
    peer: String,
    path: String,
    query: String,
    hidden: bool,
) -> Res<SearchDto> {
    let node = state.node.clone();
    let who = node.device_name(&peer).unwrap_or_default();
    let n = node.clone();
    let (hits, truncated) = on_node(&node, who, async move {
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

#[tauri::command]
pub fn chat_messages(state: State<AppState>, peer: String) -> Vec<MessageDto> {
    let node = &state.node;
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
    out
}

#[tauri::command]
pub fn chat_send_text(state: State<AppState>, peer: String, text: String) {
    let text = text.trim().to_string();
    if !text.is_empty() {
        let devices = devices_of(&state.node, &peer);
        state.node.chat_send_text(&devices, text);
    }
}

/// Returns how many paths were skipped (folders can't be attachments).
#[tauri::command]
pub fn chat_send_files(state: State<AppState>, peer: String, paths: Vec<String>) -> usize {
    let devices = devices_of(&state.node, &peer);
    state
        .node
        .chat_send_files(&devices, paths.into_iter().map(PathBuf::from).collect())
}

/// Retries the copies that weren't delivered.
#[tauri::command]
pub fn chat_retry(state: State<AppState>, peer: String, id: String) {
    let node = &state.node;
    for device in devices_of(node, &peer) {
        let failed = node
            .chat
            .locked()
            .get(&device, &id)
            .is_some_and(|m| matches!(m.status, remotesync_core::chat::Status::Failed(_)));
        if failed {
            node.chat_retry(&device, &id);
        }
    }
}

// Deletions apply here and on the account's other devices (see
// `Node::share_deletions`).

#[tauri::command]
pub fn chat_delete(state: State<AppState>, peer: String, id: String) -> Res<()> {
    let devices = devices_of(&state.node, &peer);
    state
        .node
        .chat_delete_message(&devices, &id)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn chat_delete_chat(state: State<AppState>, peer: String) -> Res<()> {
    let devices = devices_of(&state.node, &peer);
    state
        .node
        .chat_delete_chat(&devices)
        .map_err(|e| format!("{e:#}"))
}

/// Deletes the conversation's messages sent from `from` up to `to` (ms).
#[tauri::command]
pub fn chat_delete_range(state: State<AppState>, peer: String, from: i64, to: i64) -> Res<()> {
    let devices = devices_of(&state.node, &peer);
    state
        .node
        .chat_delete_range(&devices, from, to)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn chat_mark_read(state: State<AppState>, peer: String) {
    // Seen: read here, and the senders are told (read receipts).
    state.node.chat_seen(&devices_of(&state.node, &peer));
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

#[tauri::command]
pub fn chat_open_file(state: State<AppState>, peer: String, id: String) -> Res<()> {
    let path = message_file(&state.node, &peer, &id).ok_or("File not available")?;
    tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn chat_reveal_file(state: State<AppState>, peer: String, id: String) -> Res<()> {
    let path = message_file(&state.node, &peer, &id).ok_or("File not available")?;
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(|e| e.to_string())
}

// ──────────────────────────── settings ────────────────────────────

#[tauri::command]
pub fn save_settings(state: State<AppState>, settings: Settings) -> Res<()> {
    let node = &state.node;
    if settings.name.trim().is_empty() {
        return Err("Device name can't be empty".into());
    }
    let mut names = std::collections::HashSet::new();
    for s in &settings.shares {
        if s.name.is_empty() || s.name.contains('/') || !names.insert(s.name.clone()) {
            return Err("Share names must be unique and can't contain '/'".into());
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
    node.save_config().map_err(|e| format!("{e:#}"))?;
    if old_name != settings.name.trim() {
        discovery::readvertise(node, &old_name);
        node.publish_name(settings.name.trim());
    }
    node.notify();
    Ok(())
}

#[tauri::command]
pub fn set_integration(install: bool) -> Res<String> {
    let r = if install {
        integration::install()
    } else {
        integration::uninstall()
    };
    r.map_err(|e| format!("{e:#}"))
}

/// The frontend calls this once its event listeners are set up; queued UI
/// events (e.g. a context-menu Send that started the app) are delivered
/// from then on, so none are lost while the page loads.
/// Which of these local paths are folders (for icons in the Send dialog).
#[tauri::command]
pub fn paths_info(paths: Vec<String>) -> Vec<bool> {
    paths
        .iter()
        .map(|p| std::path::Path::new(p).is_dir())
        .collect()
}

#[tauri::command]
pub fn ui_ready(state: State<AppState>) {
    log::info!("frontend ready");
    state
        .ready
        .store(true, std::sync::atomic::Ordering::Relaxed);
    state.node.notify();
}

#[tauri::command]
pub fn set_autostart(state: State<AppState>, enabled: bool) -> Res<String> {
    let r = remotesync_core::autostart::set(enabled).map_err(|e| format!("{e:#}"));
    state.node.notify();
    r
}

/// Downloads a file a contact offered in chat.
#[tauri::command]
pub async fn chat_accept_file(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let node = state.node.clone();
    let n = node.clone();
    node.rt
        .spawn(async move { n.chat_accept(&peer, &id).await })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// Turns down a file a contact offered in chat.
#[tauri::command]
pub async fn chat_decline_file(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let node = state.node.clone();
    let n = node.clone();
    node.rt
        .spawn(async move { n.chat_decline(&peer, &id).await })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// macOS: a native open panel that picks files and folders together.
/// Elsewhere `None`: the native pickers there can't mix the two, so the UI
/// uses its built-in picker (LocalPicker) for a mix.
#[tauri::command]
pub async fn pick_items(app: tauri::AppHandle) -> Res<Option<Vec<String>>> {
    #[cfg(target_os = "macos")]
    let picked = {
        // AppKit panels live on the main thread.
        let (tx, rx) = std::sync::mpsc::channel();
        app.run_on_main_thread(move || {
            let _ = tx.send(open_panel());
        })
        .map_err(|e| e.to_string())?;
        let paths = tauri::async_runtime::spawn_blocking(move || rx.recv())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Some(paths)
    };
    #[cfg(not(target_os = "macos"))]
    let picked = {
        let _ = app;
        None
    };
    Ok(picked)
}

#[cfg(target_os = "macos")]
fn open_panel() -> Vec<String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSOpenPanel;
    use objc2_foundation::NSString;
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(true);
    panel.setCanChooseDirectories(true);
    panel.setAllowsMultipleSelection(true);
    panel.setPrompt(Some(&NSString::from_str("Choose")));
    // NSModalResponseOK
    if panel.runModal() != 1 {
        return Vec::new();
    }
    panel
        .URLs()
        .iter()
        .filter_map(|u| u.path().map(|p| p.to_string()))
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPlace {
    pub name: String,
    pub path: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalListing {
    /// The folder listed (absolute).
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<DirEntryDto>,
    /// Shortcuts: home, standard folders, drives (Windows) or `/`.
    pub places: Vec<LocalPlace>,
}

/// Lists a folder on this computer for the built-in picker (files and
/// folders, any number of each), used where the OS picker can't mix them.
/// `None`: the home folder.
#[tauri::command]
pub async fn list_local(path: Option<String>) -> Res<LocalListing> {
    tauri::async_runtime::spawn_blocking(move || {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let dir = path.map(PathBuf::from).unwrap_or_else(|| home.clone());
        let entries = remotesync_core::fsutil::list_dir(&dir).map_err(|e| format!("{e:#}"))?;
        let mut places = vec![LocalPlace {
            name: "Home".into(),
            path: home.display().to_string(),
        }];
        for (name, p) in [
            ("Desktop", dirs::desktop_dir()),
            ("Documents", dirs::document_dir()),
            ("Downloads", dirs::download_dir()),
            ("Pictures", dirs::picture_dir()),
            ("Videos", dirs::video_dir()),
            ("Music", dirs::audio_dir()),
        ] {
            if let Some(p) = p.filter(|p| p.is_dir()) {
                places.push(LocalPlace {
                    name: name.into(),
                    path: p.display().to_string(),
                });
            }
        }
        #[cfg(windows)]
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if std::path::Path::new(&root).is_dir() {
                places.push(LocalPlace {
                    name: format!("{}:", letter as char),
                    path: root,
                });
            }
        }
        #[cfg(not(windows))]
        places.push(LocalPlace {
            name: "Computer".into(),
            path: "/".into(),
        });
        Ok(LocalListing {
            path: dir.display().to_string(),
            parent: dir.parent().map(|p| p.display().to_string()),
            entries: entries.into_iter().map(DirEntryDto::from).collect(),
            places,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ───────────────────────────── account ─────────────────────────────

#[tauri::command]
pub fn account_sign_in(state: State<AppState>, server: String) -> Res<()> {
    state.node.sign_in(&server).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_sign_out(state: State<AppState>) {
    state.node.sign_out();
}

/// Opens the pending sign-in link again (e.g. the browser tab was closed).
#[tauri::command]
pub fn account_open_sign_in(state: State<AppState>) -> Res<()> {
    let url = match &state.node.account.locked().status {
        remotesync_core::account::Status::SignIn(u) => u.clone(),
        _ => return Err("No sign-in in progress".into()),
    };
    tauri_plugin_opener::open_url(&url, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn account_remove(state: State<AppState>, key: String) -> Res<()> {
    state
        .node
        .remove_account_device(&key)
        .map_err(|e| format!("{e:#}"))
}

/// Renames one of the account's devices: this one here, another by asking
/// it (it has to be online).
#[tauri::command]
pub async fn account_rename(state: State<'_, AppState>, key: String, name: String) -> Res<()> {
    state
        .node
        .rename_device(&key, &name)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_invite(state: State<AppState>, login: String) -> Res<()> {
    state
        .node
        .invite_contact(&login)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_answer(state: State<AppState>, account_id: u64, accept: bool) -> Res<()> {
    state
        .node
        .answer_invite(account_id, accept)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_uncontact(state: State<AppState>, account_id: u64) -> Res<()> {
    state
        .node
        .remove_contact_account(account_id)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_block(state: State<AppState>, account_id: u64) -> Res<()> {
    state
        .node
        .block_account(account_id)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_unblock(state: State<AppState>, account_id: u64) -> Res<()> {
    state
        .node
        .unblock_account(account_id)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_create_key(
    state: State<AppState>,
    name: String,
    hours: u32,
    role: Option<String>,
) -> Res<()> {
    let role = match role {
        Some(r) => r.parse()?,
        None => Default::default(),
    };
    state
        .node
        .create_enroll_key(&name, hours, role)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_revoke_key(state: State<AppState>, id: String) -> Res<()> {
    state
        .node
        .revoke_enroll_key(&id)
        .map_err(|e| format!("{e:#}"))
}

/// Gets an attachment of a message copied from another of the account's
/// devices, from whichever of them has it.
#[tauri::command]
pub async fn chat_fetch_copy(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let node = state.node.clone();
    let n = node.clone();
    on_node(&node, "your other devices".into(), async move {
        n.chat_fetch_copy(&peer, &id).await
    })
    .await
}

#[tauri::command]
pub fn account_clear_new_key(state: State<AppState>) {
    state.node.account.locked().new_key = None;
}

// ────────────────────────────── updates ──────────────────────────────

#[tauri::command]
pub fn update_state(updates: State<crate::update::Updates>) -> crate::update::UpdateDto {
    updates.get()
}

#[tauri::command]
pub async fn update_check(app: tauri::AppHandle) -> crate::update::UpdateDto {
    crate::update::check(&app).await
}

#[tauri::command]
pub async fn update_install(app: tauri::AppHandle, state: State<'_, AppState>) -> Res<()> {
    let node = state.node.clone();
    crate::update::install(&app, &node).await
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

#[tauri::command]
pub fn chat_storage(state: State<AppState>) -> ChatStorageDto {
    let (messages, attachments) = state.node.chat.locked().usage();
    ChatStorageDto {
        messages,
        attachments,
    }
}

/// The app's icons in the chosen accent, drawn by the UI (see `appicon`).
#[tauri::command]
pub fn set_app_icons(
    app: tauri::AppHandle,
    accent: String,
    tray: Vec<u8>,
    window: Vec<u8>,
    app_icon: Vec<Vec<u8>>,
) -> Res<()> {
    crate::appicon::set(&app, &accent, tray, window, app_icon)
}

// ─────────────────────────── keyboard and mouse ───────────────────────────

/// Places `device`'s screen with its top-left at (x, y) in the keyboard
/// and mouse arrangement (this computer's screen at 0, 0), or takes it out
/// (no position).
#[tauri::command]
pub fn place_screen(
    state: State<AppState>,
    device: String,
    x: Option<i32>,
    y: Option<i32>,
) -> Res<()> {
    let at = x.zip(y);
    state
        .node
        .place_screen(&device, at)
        .map_err(|e| e.to_string())
}

/// Writes the ssh entries for the account's devices (`<name>.rs`, through
/// RemoteSync), as `remotesync ssh-config` does: what it did, to show.
#[tauri::command]
pub fn write_ssh_config(state: State<AppState>) -> Res<String> {
    let hosts = state.node.ssh_hosts().map_err(|e| e.to_string())?;
    Ok(match hosts.first() {
        None => "No devices yet".into(),
        Some(first) => format!("Added {}. Try: ssh {first}", hosts.join(", ")),
    })
}

/// Lets the account's other devices tunnel here (ssh, port forwards), or not.
#[tauri::command]
pub fn set_tunnel_allow(state: State<AppState>, allow: bool) -> Res<()> {
    let what = if allow { "on" } else { "off" };
    state
        .node
        .tunnel_settings(&[what.to_string()], true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_keyboard_mouse(
    state: State<AppState>,
    allow_control: bool,
    natural_mouse: bool,
    natural_trackpad: bool,
) -> Res<()> {
    state
        .node
        .set_keyboard_mouse_options(allow_control, natural_mouse, natural_trackpad)
        .map_err(|e| e.to_string())
}

/// Asks the system for the permissions sharing needs (macOS).
#[tauri::command]
pub fn request_input_access(state: State<AppState>) {
    state.node.request_keyboard_mouse_access();
    state.node.notify();
}

/// The keyboard and mouse arrangement in a window of its own, for when the
/// app's window is too narrow to drag screens around in. Brought to the
/// front if it's open already. Async: on Windows, a window built from a
/// synchronous command (run on the main thread, which WebView2 needs to set
/// the window up) stays blank.
#[tauri::command]
pub async fn open_arrange_window(app: tauri::AppHandle) -> Res<()> {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("arrange") {
        let _ = w.unminimize();
        w.show().map_err(|e| e.to_string())?;
        return w.set_focus().map_err(|e| e.to_string());
    }
    tauri::WebviewWindowBuilder::new(
        &app,
        "arrange",
        tauri::WebviewUrl::App("index.html?window=arrange".into()),
    )
    .title("Arrange screens")
    .inner_size(760.0, 520.0)
    .min_inner_size(520.0, 380.0)
    .center()
    .build()
    .map_err(|e| e.to_string())?;
    Ok(())
}
