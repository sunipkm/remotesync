//! Commands the frontend invokes. Network operations run on the node's own
//! runtime; errors come back as one plain sentence for the UI (see
//! `node::describe_failure`).

use std::path::PathBuf;
use std::sync::Arc;

use remotesync_core::config::Relation;
use remotesync_core::node::{Answer, Node, SyncOpts, Target, progress_key};
use remotesync_core::{config, discovery, identity, integration, profile};
use tauri::State;

use crate::dto::{
    self, DirEntryDto, MessageDto, SearchDto, SearchHitDto, Settings, Snapshot, TargetDto,
};

pub struct AppState {
    pub node: Arc<Node>,
    pub ready: Arc<std::sync::atomic::AtomicBool>,
}

type Res<T> = Result<T, String>;

fn label(node: &Node, t: &Target) -> String {
    node.target_label(t)
}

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

#[tauri::command]
pub async fn pair(state: State<'_, AppState>, target: TargetDto, contact: bool) -> Res<String> {
    let node = state.node.clone();
    let target: Target = target.into();
    let who = label(&node, &target);
    let n = node.clone();
    let relation = if contact {
        Relation::Contact
    } else {
        Relation::Device
    };
    on_node(&node, who, async move { n.pair(&target, relation).await }).await
}

/// Treats a paired device as a contact from now on: no more access to
/// this device's files. (Becoming one of the user's devices again takes
/// pairing anew, which the other side has to confirm too.)
#[tauri::command]
pub fn make_contact(state: State<AppState>, id: String) -> Res<()> {
    let node = &state.node;
    {
        let mut cfg = node.config.lock().unwrap();
        if let Some(p) = cfg.peer_mut(&id) {
            p.relation = Relation::Contact;
        }
        cfg.touch(&id);
    }
    node.save_config().map_err(|e| format!("{e:#}"))?;
    node.notify();
    node.contacts_changed();
    Ok(())
}

#[tauri::command]
pub fn unpair(state: State<AppState>, id: String) -> Res<()> {
    state.node.unpair(&id).map_err(|e| format!("{e:#}"))?;
    state.node.contacts_changed();
    Ok(())
}

/// Syncs with every paired device now (the same exchange that runs every
/// minute); returns (reachable, paired).
#[tauri::command]
pub async fn sync_now(state: State<'_, AppState>) -> Res<(usize, usize)> {
    let node = state.node.clone();
    let n = node.clone();
    node.rt
        .spawn(async move { n.sync_all().await })
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_address(state: State<AppState>, id: String, address: String) -> Res<()> {
    let node = &state.node;
    if let Some(p) = node.config.lock().unwrap().peer_mut(&id) {
        let a = address.trim();
        p.manual_addr = (!a.is_empty()).then(|| a.to_string());
    }
    node.save_config().map_err(|e| format!("{e:#}"))?;
    node.notify();
    Ok(())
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
    state.node.start_push(target.into(), paths, dest, opts).id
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
    node.transfers
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .cloned()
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
        .and_then(|t| t.place.lock().unwrap().clone())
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
    state
        .node
        .transfers
        .lock()
        .unwrap()
        .retain(|t| !t.is_finished());
    state.node.notify();
}

#[tauri::command]
pub fn answer_prompt(
    state: State<AppState>,
    id: u64,
    accept: bool,
    dest: Option<String>,
    as_contact: bool,
) {
    let answer = match (accept, as_contact) {
        (false, _) => Answer::Reject,
        (true, true) => Answer::AcceptAsContact,
        (true, false) => Answer::Accept(dest.map(PathBuf::from)),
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
    let cfg = node.config.lock().unwrap();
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
/// each of a person's devices: shown as delivered once any device has it,
/// failed only if every copy failed.
fn rank(status: &str) -> u8 {
    match status {
        "sending" => 5,
        "sent" => 4,
        "awaiting" => 3,
        "declined" => 2,
        _ => 1,
    }
}

#[tauri::command]
pub fn chat_messages(state: State<AppState>, peer: String) -> Vec<MessageDto> {
    let node = &state.node;
    let progress = node.chat_progress.lock().unwrap().clone();
    let mut out: Vec<MessageDto> = Vec::new();
    let mut outgoing: std::collections::HashMap<String, usize> = Default::default();
    for device in devices_of(node, &peer) {
        let msgs = node.chat.lock().unwrap().messages(&device).clone();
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
            .lock()
            .unwrap()
            .get(&device, &id)
            .is_some_and(|m| matches!(m.status, remotesync_core::chat::Status::Failed(_)));
        if failed {
            node.chat_retry(&device, &id);
        }
    }
}

#[tauri::command]
pub fn chat_delete(state: State<AppState>, peer: String, id: String) {
    for device in devices_of(&state.node, &peer) {
        let _ = state.node.chat.lock().unwrap().delete(&device, &id);
    }
    state.node.notify();
}

#[tauri::command]
pub fn chat_delete_chat(state: State<AppState>, peer: String) -> Res<()> {
    let mut r = Ok(());
    for device in devices_of(&state.node, &peer) {
        if let Err(e) = state.node.chat.lock().unwrap().delete_chat(&device) {
            r = Err(format!("{e:#}"));
        }
    }
    state.node.notify();
    r
}

#[tauri::command]
pub fn chat_mark_read(state: State<AppState>, peer: String) {
    let mut changed = false;
    for device in devices_of(&state.node, &peer) {
        changed |= state
            .node
            .chat
            .lock()
            .unwrap()
            .unread
            .remove(&device)
            .is_some();
    }
    if changed {
        state.node.notify();
    }
}

/// Groups a contact under a person (by name; created if new), or ungroups
/// it (`person: null`).
#[tauri::command]
pub fn set_person(state: State<AppState>, device: String, person: Option<String>) -> Res<()> {
    let node = &state.node;
    {
        let mut cfg = node.config.lock().unwrap();
        if person.is_some() && cfg.relation(&device) != Some(Relation::Contact) {
            return Err("Only contacts can be grouped under a person".into());
        }
        cfg.set_person(&device, person.as_deref());
        cfg.touch(&device);
    }
    node.save_config().map_err(|e| format!("{e:#}"))?;
    node.notify();
    node.contacts_changed();
    Ok(())
}

#[tauri::command]
pub fn rename_person(state: State<AppState>, id: String, name: String) -> Res<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err("The name can't be empty".into());
    }
    let node = &state.node;
    {
        let mut cfg = node.config.lock().unwrap();
        if cfg
            .people
            .iter()
            .any(|p| p.id != id && p.name.eq_ignore_ascii_case(name))
        {
            return Err(format!("There's already someone called {name}"));
        }
        let devices = match cfg.people.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.name = name.to_string();
                p.devices.clone()
            }
            None => Vec::new(),
        };
        // The person's name travels with each device's entry.
        for d in &devices {
            cfg.touch(d);
        }
    }
    node.save_config().map_err(|e| format!("{e:#}"))?;
    node.notify();
    node.contacts_changed();
    Ok(())
}

/// The local file of a chat attachment: looked up by message, never taken
/// from the frontend, so the webview can only reach files chat references.
pub fn message_file(node: &Node, peer: &str, id: &str) -> Option<PathBuf> {
    node.chat
        .lock()
        .unwrap()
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
        let mut c = node.config.lock().unwrap();
        let old = c.name.clone();
        c.name = settings.name.trim().to_string();
        c.port = settings.port;
        c.download_dir = PathBuf::from(settings.download_dir.trim());
        c.accept_unpaired = settings.accept_unpaired;
        c.close_to_tray = settings.close_to_tray;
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

// ───────────────────────────── identity ─────────────────────────────

/// Runs CPU-heavy work (the passphrase KDF) off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Res<T> {
    match tauri::async_runtime::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub async fn export_identity(
    state: State<'_, AppState>,
    path: String,
    passphrase: String,
) -> Res<()> {
    let node = state.node.clone();
    blocking(move || {
        let cfg = node.config.lock().unwrap().clone();
        let p = profile::Profile::current(&node.home, &cfg)?;
        profile::export_to(std::path::Path::new(&path), &p, &passphrase)
    })
    .await
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct IdentityPreview {
    pub name: String,
    pub short_id: String,
    pub peers: usize,
    /// Already this device's identity.
    pub current: bool,
}

#[tauri::command]
pub async fn inspect_identity(
    state: State<'_, AppState>,
    path: String,
    passphrase: String,
) -> Res<IdentityPreview> {
    let own = state.node.id().to_string();
    blocking(move || {
        let p = profile::read_from(std::path::Path::new(&path), &passphrase)?;
        let id = p.id()?;
        Ok(IdentityPreview {
            name: p.name,
            short_id: identity::short_id(&id),
            peers: p.peers.len(),
            current: id == own,
        })
    })
    .await
}

/// Installs the identity, then restarts the app to use it.
#[tauri::command]
pub async fn import_identity(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    path: String,
    passphrase: String,
) -> Res<()> {
    let node = state.node.clone();
    let imported = blocking(move || {
        let p = profile::read_from(std::path::Path::new(&path), &passphrase)?;
        let r = {
            let mut cfg = node.config.lock().unwrap();
            profile::apply(&node.home, &mut cfg, &p)?
        };
        Ok((node, r))
    })
    .await?;
    let (node, r) = imported;
    log::info!(
        "identity imported: {} -> {}; restarting",
        identity::short_id(&r.previous_id),
        identity::short_id(&r.id)
    );
    // Reply first so the UI can say it's restarting.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        crate::app::restart(&app, &node);
    });
    Ok(())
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
/// offers separate "Add Files…" and "Add Folders…".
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
    let url = match &state.node.account.lock().unwrap().status {
        remotesync_core::account::Status::SignIn(u) => u.clone(),
        _ => return Err("No sign-in in progress".into()),
    };
    tauri_plugin_opener::open_url(&url, None::<&str>).map_err(|e| e.to_string())
}

/// Approves a new device of the account: pairs with it (both screens show
/// a code to confirm), then vouches for it.
#[tauri::command]
pub async fn account_approve(state: State<'_, AppState>, key: String) -> Res<()> {
    let node = state.node.clone();
    let n = node.clone();
    on_node(&node, "that device".into(), async move {
        n.approve_device(&key).await
    })
    .await
}

#[tauri::command]
pub fn account_remove(state: State<AppState>, key: String) -> Res<()> {
    state
        .node
        .remove_account_device(&key)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_rename(state: State<AppState>, key: String, name: String) -> Res<()> {
    state
        .node
        .rename_account_device(&key, &name)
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
pub fn account_create_key(state: State<AppState>, label: String, uses: u32, hours: u32) -> Res<()> {
    state
        .node
        .create_enroll_key(&label, uses, hours)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_revoke_key(state: State<AppState>, id: String) -> Res<()> {
    state
        .node
        .revoke_enroll_key(&id)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn account_clear_new_key(state: State<AppState>) {
    state.node.account.lock().unwrap().new_key = None;
}
