//! RemoteSync's engine, shared by the desktop app (`src-tauri`) and the CLI:
//! device identity and pairing, mDNS discovery, QUIC/TCP transport, the
//! rsync-style sync engine, chat, notifications and OS integration.
//!
//! [`cli::main`] is the program entry point; the desktop app passes its UI
//! as a callback, run when the program starts in GUI mode.

pub mod account;
mod account_cli;
pub mod autostart;
pub mod chat;
pub mod cli;
pub mod config;
pub mod discovery;
pub mod fsutil;
pub use remotesync_net::identity;
pub mod integration;
pub mod ipc;
pub mod node;
pub mod notify;
pub mod power;
pub mod protocol;
pub mod service;
pub mod sync;
pub use remotesync_net::Locked;
pub use remotesync_net::transport;

/// The app icon (generated into `src-tauri/icons` by `cargo tauri icon`),
/// for places the OS needs a file: Linux launcher icons, notification icons.
pub const ICON_256: &[u8] = include_bytes!("../../src-tauri/icons/128x128@2x.png");
pub const ICONS: [(u32, &[u8]); 5] = [
    (32, include_bytes!("../../src-tauri/icons/32x32.png")),
    (64, include_bytes!("../../src-tauri/icons/64x64.png")),
    (128, include_bytes!("../../src-tauri/icons/128x128.png")),
    (256, include_bytes!("../../src-tauri/icons/128x128@2x.png")),
    (512, include_bytes!("../../src-tauri/icons/icon.png")),
];
