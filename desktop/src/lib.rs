//! RemoteSync's desktop features, for the app (the headless client
//! doesn't have them): keyboard and mouse sharing across a desk
//! ([`kvm`]), remote desktop ([`remote`]), keeping screens on while the desk is used, idle time for
//! Away, and Windows' console agent ([`console`]). Built on
//! `remotesync-input`, the platform layer; plugged into the engine with
//! [`install`] (see `remotesync_core::desktop::Part`).

#[cfg(feature = "viewer")]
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
    remotesync_core::desktop::install(Desktop { host: false });
}

/// Adds what a host device has (`remotesync-host`): remote desktop of the
/// console, without keyboard and mouse sharing or calls. Call before the
/// engine starts.
pub fn install_host() {
    remotesync_core::desktop::install(Desktop { host: true });
}

struct Desktop {
    host: bool,
}

impl Part for Desktop {
    fn sharing(&self, node: &Arc<Node>) -> Option<Arc<dyn Sharing>> {
        // Every new node comes here once: the screen is shared from here
        // too.
        remote::share(node);
        if self.host {
            return None;
        }
        #[cfg(feature = "viewer")]
        call::register(node);
        Some(kvm::Kvm::new(node))
    }

    fn host(&self) -> bool {
        self.host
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
