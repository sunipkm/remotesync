//! RemoteSync's desktop features, for the app (the terminal-only client
//! doesn't have them): keyboard and mouse sharing across a desk
//! ([`kvm`]), keeping screens on while the desk is used, idle time for
//! Away, and Windows' console agent ([`console`]). Built on
//! `remotesync-input`, the platform layer; plugged into the engine with
//! [`install`] (see `remotesync_core::desktop::Part`).

pub mod console;
pub mod kvm;

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::desktop::Part;
use remotesync_core::kvm::Sharing;
use remotesync_core::node::Node;

/// Adds the desktop features to the engine: call before it starts.
pub fn install() {
    remotesync_core::desktop::install(Desktop);
}

struct Desktop;

impl Part for Desktop {
    fn sharing(&self, node: &Arc<Node>) -> Arc<dyn Sharing> {
        kvm::Kvm::new(node)
    }

    fn idle_for(&self, threshold: Duration) -> Option<bool> {
        console::idle_for(threshold)
    }

    fn run_agent(&self) -> anyhow::Result<()> {
        console::run_agent()
    }

    #[cfg(target_os = "linux")]
    fn run_login_helper(&self) -> anyhow::Result<()> {
        console::run_login_helper()
    }
}
