//! Files and folders: transfers and attachments shown, pickers, and the
//! folders of this computer.

use remotesync_core::api::{Res, dto::DirEntryDto};
use serde_json::json;
use std::path::PathBuf;
use tauri::State;

use super::AppState;

/// Shows a transfer's item in the file manager (see [`reveal`]).
#[tauri::command]
pub async fn show_transfer(state: State<'_, AppState>, id: u64) -> Res<()> {
    let place = state
        .engine
        .text("transfer_place", json!({ "id": id }))
        .await?;
    reveal(std::path::Path::new(&place))
}

/// Shows `place` in the file manager, selected in its folder; if it's gone
/// (moved, discarded), opens the folder it was in.
pub fn reveal(place: &std::path::Path) -> Res<()> {
    if place.exists() {
        return tauri_plugin_opener::reveal_item_in_dir(place).map_err(|e| e.to_string());
    }
    match place.parent().filter(|d| d.is_dir()) {
        Some(dir) => tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| e.to_string()),
        None => Err(format!("{} no longer exists", place.display())),
    }
}

async fn chat_file(state: &AppState, peer: String, id: String) -> Res<PathBuf> {
    let path = state
        .engine
        .text("chat_file", json!({ "peer": peer, "id": id }))
        .await?;
    Ok(PathBuf::from(path))
}

#[tauri::command]
pub async fn chat_open_file(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let path = chat_file(&state, peer, id).await?;
    tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn chat_reveal_file(state: State<'_, AppState>, peer: String, id: String) -> Res<()> {
    let path = chat_file(&state, peer, id).await?;
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(|e| e.to_string())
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
