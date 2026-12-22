//! RemoteSync's desktop features, for the app (the headless client
//! doesn't have them): keyboard and mouse sharing across a desk
//! ([`kvm`]), remote desktop ([`remote`]), keeping screens on while the desk is used, idle time for
//! Away, and Windows' console agent ([`console`]). Built on
//! `remotesync-input`, the platform layer; plugged into the engine with
//! [`install`] (see `remotesync_core::desktop::Part`).

pub mod call;
pub mod console;
pub mod kvm;
pub mod remote;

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
        // Every new node comes here once: the screen is shared from here
        // too.
        remote::share(node);
        call::register(node);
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

    fn remote_desktop_permitted(&self) -> Option<bool> {
        remote::permitted()
    }

    fn request_remote_desktop_permission(&self) {
        remote::request_permission();
    }

    #[cfg(windows)]
    fn virtual_display(&self, size: Option<(u32, u32)>) -> anyhow::Result<()> {
        remote::vdisplay::set(size)
    }
}
