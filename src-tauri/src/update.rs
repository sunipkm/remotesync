//! Self-update from the project's GitHub releases.
//!
//! The release workflow publishes `latest.json` with each official release
//! (pre-releases and drafts never become GitHub's "latest"). Every update
//! file is signed with the project's updater key, and the plugin installs
//! nothing whose signature doesn't match the public key in tauri.conf.json,
//! wherever it was downloaded from. The update is installed the way the app
//! was: a .deb or .rpm on Linux (asking for an administrator password), the
//! app bundle on macOS, the installer on Windows.

use remotesync_core::Locked;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotesync_core::node::{Node, TransferState};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

/// The first check, a little after start (not while everything connects).
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// The longest a check may take. Without it, a request that never answers
/// leaves the check busy, and every later check returns at once.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// What the Settings screen shows; sent as the `update` event on change.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDto {
    pub current: String,
    /// The commit this build is from (short ID, "-dirty" with local changes).
    pub commit: String,
    /// The protocols this build speaks: with other devices, with the server.
    pub device_protocol: String,
    pub server_protocol: String,
    /// A newer version on offer.
    pub available: Option<String>,
    /// Its release notes.
    pub notes: Option<String>,
    /// "checking", "downloading" or "installing".
    pub busy: Option<&'static str>,
    /// While downloading, 0 to 1 (when the size is known).
    pub progress: Option<f64>,
    pub error: Option<String>,
    pub checked_ms: Option<i64>,
}

/// This build's version, from the `v*` tags (see build-support/commit.rs).
pub const VERSION: &str = env!("REMOTESYNC_VERSION");

#[derive(Default)]
pub struct Updates {
    state: Mutex<UpdateDto>,
    pending: Mutex<Option<Update>>,
}

impl Updates {
    pub fn new(current: String) -> Updates {
        Updates {
            state: Mutex::new(UpdateDto {
                current,
                commit: env!("REMOTESYNC_COMMIT").to_string(),
                device_protocol: remotesync_core::protocol::PROTOCOL.current.to_string(),
                server_protocol: remotesync_coord::proto::PROTOCOL.current.to_string(),
                ..Default::default()
            }),
            pending: Mutex::new(None),
        }
    }

    pub fn get(&self) -> UpdateDto {
        self.state.locked().clone()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Changes the state and tells the window.
fn publish(app: &AppHandle, f: impl FnOnce(&mut UpdateDto)) -> UpdateDto {
    let state = {
        let updates = app.state::<Updates>();
        let mut s = updates.state.locked();
        f(&mut s);
        s.clone()
    };
    let _ = app.emit("update", state.clone());
    state
}

/// Asks GitHub whether there's a newer release.
pub async fn check(app: &AppHandle) -> UpdateDto {
    if app.state::<Updates>().get().busy.is_some() {
        return app.state::<Updates>().get();
    }
    publish(app, |s| {
        s.busy = Some("checking");
        s.error = None;
    });
    let node = app.state::<crate::commands::AppState>().node.clone();
    let found = tokio::time::timeout(CHECK_TIMEOUT, async {
        app.updater_builder()
            // This build's own version (a test build's is past the release
            // it follows), not the bundle's.
            .version_comparator(|_, release| {
                semver::Version::parse(VERSION).is_ok_and(|v| release.version > v)
            })
            .on_before_exit(before_exit(node))
            .build()?
            .check()
            .await
    })
    .await
    .unwrap_or_else(|_| {
        Err(tauri_plugin_updater::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer in {} seconds", CHECK_TIMEOUT.as_secs()),
        )))
    });
    match found {
        Ok(found) => {
            let (version, notes) = match &found {
                Some(u) => (Some(u.version.clone()), u.body.clone()),
                None => (None, None),
            };
            if let Some(v) = &version {
                log::info!("update available: {v}");
            }
            *app.state::<Updates>().pending.locked() = found;
            publish(app, |s| {
                s.busy = None;
                s.available = version;
                s.notes = notes.filter(|n| !n.trim().is_empty());
                s.checked_ms = Some(now_ms());
            })
        }
        Err(e) => {
            log::warn!("update check: {e}");
            publish(app, |s| {
                s.busy = None;
                s.error = Some(format!("Could not check for updates: {e}"));
                s.checked_ms = Some(now_ms());
            })
        }
    }
}

/// Checks a minute after start and every few hours (release builds only:
/// a development build would always be "older").
pub fn spawn_checks(app: AppHandle) {
    if cfg!(debug_assertions) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            check(&app).await;
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

/// Whether pacman installed RemoteSync: its package (`remotesync`, as the
/// installer builds it) is in pacman's database of installed packages.
fn pacman_installed() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    std::fs::read_dir("/var/lib/pacman/local").is_ok_and(|entries| {
        entries.flatten().any(|e| {
            // Each entry is "<name>-<version>-<release>".
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.rsplitn(3, '-').nth(2) == Some("remotesync")
        })
    })
}

fn transfers_running(node: &Node) -> bool {
    node.transfers.locked().iter().any(|t| {
        matches!(
            t.state(),
            TransferState::Running | TransferState::Waiting(_)
        )
    })
}

/// Downloads, verifies and installs the latest release, then restarts.
/// Refused while files are moving: restarting would cut them off.
pub async fn install(
    app: &AppHandle,
    node: &Arc<Node>,
    engine: &crate::commands::Engine,
) -> Result<(), String> {
    // A daemon's transfers carry on while the app restarts.
    if matches!(engine, crate::commands::Engine::Local(_)) && transfers_running(node) {
        return Err("Transfers are running. Update after they finish, or cancel them.".into());
    }
    // Installed by pacman (the installer on Arch Linux and its
    // derivatives repackages the .deb): the updater would install the .deb
    // with dpkg, which pacman's systems lack.
    if pacman_installed() {
        let server = node
            .config
            .locked()
            .account
            .as_ref()
            .map(|a| a.server.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://<server>".into());
        return Err(format!(
            "RemoteSync was installed with pacman. Update it by running the installer again: curl -fsSL {server}/install | sh"
        ));
    }
    if app.state::<Updates>().get().busy.is_some() {
        return Err("An update is already in progress.".into());
    }
    // Checked again: the offer may be hours old (days, on a computer that
    // slept), and installing it would leave a newer release for the next
    // update.
    if let Some(e) = check(app).await.error {
        return Err(e);
    }
    let Some(update) = app.state::<Updates>().pending.locked().clone() else {
        return Err("The installed version is the latest.".into());
    };
    publish(app, |s| {
        s.busy = Some("downloading");
        s.progress = None;
        s.error = None;
    });
    let mut got = 0u64;
    let handle = app.clone();
    let done = app.clone();
    let result = update
        .download_and_install(
            move |chunk, total| {
                got += chunk as u64;
                if let Some(total) = total.filter(|t| *t > 0) {
                    let p = got as f64 / total as f64;
                    let last = handle.state::<Updates>().get().progress.unwrap_or(0.0);
                    // Every percent is plenty.
                    if p - last >= 0.01 || p >= 1.0 {
                        publish(&handle, |s| s.progress = Some(p.min(1.0)));
                    }
                }
            },
            move || {
                publish(&done, |s| {
                    s.busy = Some("installing");
                    s.progress = None;
                });
            },
        )
        .await;
    if let Err(e) = result {
        log::warn!("update install: {e}");
        let msg = format!("The update failed: {e}");
        publish(app, |s| {
            s.busy = None;
            s.error = Some(msg.clone());
        });
        return Err(msg);
    }
    // Windows doesn't get here: the installer takes over and starts the new
    // version itself.
    log::info!("updated to {}; restarting", update.version);
    restart(app, node);
    Ok(())
}

/// Starts the installed version and quits this one. The new process waits
/// for this one's single-instance socket (`RESTART_ENV`). Started directly
/// rather than through Tauri's restart, which on macOS goes through `open`
/// and so can't pass that on.
pub fn restart(app: &AppHandle, node: &Arc<Node>) {
    remotesync_core::discovery::shutdown(node);
    // A package manager replaced the binary under us, so on Linux the
    // running one's path reads "<path> (deleted)": start the new file. On
    // macOS the path is inside the bundle, which now holds the new version.
    let exe = remotesync_core::fsutil::current_exe();
    match exe {
        Ok(exe) => {
            let args: Vec<_> = std::env::args_os().skip(1).collect();
            if let Err(e) = std::process::Command::new(&exe)
                .args(args)
                .env(remotesync_core::cli::RESTART_ENV, "1")
                .spawn()
            {
                log::error!("couldn't start {}: {e}", exe.display());
            }
        }
        Err(e) => log::error!("couldn't find the app to restart: {e}"),
    }
    app.exit(0);
}

/// Windows: the installer is started and this process exits at once;
/// say goodbye on the network first.
pub fn before_exit(node: Arc<Node>) -> impl Fn() + Send + Sync + 'static {
    move || remotesync_core::discovery::shutdown(&node)
}
