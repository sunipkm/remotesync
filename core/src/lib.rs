//! RemoteSync's engine, shared by the desktop app (`src-tauri`) and the CLI:
//! device identity and pairing, mDNS discovery, QUIC/TCP transport, the
//! rsync-style sync engine, chat, notifications and OS integration.
//!
//! [`cli::main`] is the program entry point; the desktop app passes its UI
//! as a callback, run when the program starts in GUI mode.

pub mod account;
mod account_cli;
pub mod api;
pub mod autostart;
#[cfg(unix)]
pub mod bus;
pub mod busy;
pub mod chat;
pub mod cli;
pub mod cli_tool;
pub mod cliservice;
pub mod config;
pub mod conntest;
pub mod console;
pub mod desktop;
pub mod discovery;
pub mod docs;
pub mod enroll;
pub mod fsutil;
pub mod guests;
pub use remotesync_net::identity;
pub mod away;
pub mod integration;
pub mod ipc;
pub mod kvm;
#[cfg(target_os = "linux")]
pub mod loginscreen;
pub mod naming;
pub mod node;
pub mod notifications;
pub mod notify;
pub mod power;
pub mod proof;
pub mod protocol;
pub mod punched;
#[cfg(target_os = "linux")]
pub mod received;
pub mod rss;
pub mod service;
#[cfg(any(windows, test))]
pub mod signin;
pub mod sleep;
pub mod speed;
pub mod sshkey;
pub mod sshport;
pub mod state;
pub mod stream;
pub mod sync;
pub mod term;
#[cfg(feature = "tui")]
pub mod tui;
pub mod tunnel;
#[cfg(feature = "update")]
mod update;
#[cfg(windows)]
pub mod wincli;
#[cfg(windows)]
pub mod winservice;
pub use remotesync_net::Locked;
pub use remotesync_net::transport;

/// The app icon, for places the OS needs a file: Linux launcher icons,
/// notification icons. Copies of `src-tauri/icons` (made by `cargo tauri
/// icon`), kept in this crate so it packages on its own; CI checks they
/// match.
pub const ICON_256: &[u8] = include_bytes!("../icons/128x128@2x.png");
pub const ICONS: [(u32, &[u8]); 5] = [
    (32, include_bytes!("../icons/32x32.png")),
    (64, include_bytes!("../icons/64x64.png")),
    (128, include_bytes!("../icons/128x128.png")),
    (256, include_bytes!("../icons/128x128@2x.png")),
    (512, include_bytes!("../icons/icon.png")),
];
