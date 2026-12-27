//! The remote desktop portal: consent, and the session input from
//! elsewhere is injected through.

use std::path::PathBuf;

use anyhow::{Result, bail};
use ashpd::desktop::remote_desktop::{self as rd, DeviceType, RemoteDesktop};
use ashpd::desktop::screencast::{Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};

use crate::Bounds;

/// Where the remote desktop portal's restore token is kept.
pub(super) fn token_path() -> Option<PathBuf> {
    Some(
        dirs_config()?
            .join("remotesync")
            .join("wayland-remote-desktop-token"),
    )
}

fn dirs_config() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// Starts the remote desktop portal's session, with every monitor's
/// screen cast for placing the pointer. `ask`: the user asked; otherwise
/// only with consent remembered.
pub(super) async fn start_remote_desktop(
    ask: bool,
) -> Result<(RemoteDesktop, Session<RemoteDesktop>, Vec<(u32, Bounds)>)> {
    let path = token_path();
    let token = path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if token.is_none() && !ask {
        bail!("permission has not been granted");
    }
    let proxy = RemoteDesktop::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    proxy
        .select_devices(
            &session,
            rd::SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?
        .response()?;
    Screencast::new()
        .await?
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_multiple(true),
        )
        .await?
        .response()?;
    let started = proxy
        .start(&session, None, Default::default())
        .await?
        .response()?;
    if !started.devices().contains(DeviceType::POINTER) {
        bail!("permission to use the pointer was declined");
    }
    if let (Some(path), Some(t)) = (path, started.restore_token()) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, t);
    }
    let streams = started
        .streams()
        .iter()
        .filter_map(|s| {
            let (x, y) = s.position()?;
            let (width, height) = s.size()?;
            Some((
                s.pipe_wire_node_id(),
                Bounds {
                    x,
                    y,
                    width,
                    height,
                },
            ))
        })
        .collect::<Vec<_>>();
    if streams.is_empty() {
        bail!("no monitors were shared");
    }
    Ok((proxy, session, streams))
}
