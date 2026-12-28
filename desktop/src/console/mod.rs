//! The console agent (Windows): the agent's side ([`serve`]) and the node's
//! ([`AgentDesktop`]), over the service's pipe (see
//! `remotesync_core::console`, which has the same messages without the
//! input types: a test below checks they match).

mod agent;
#[cfg(target_os = "linux")]
mod login;
#[cfg(target_os = "linux")]
pub use login::{
    CLIPBOARD_COMMAND, LOOK_COMMAND, NOTIFY_COMMAND, SCREEN_COMMAND, SOUND_COMMAND, announce,
    command_as, run_login_helper, show_notification,
};

#[cfg(windows)]
mod notice;
#[cfg(windows)]
pub use notice::{NOTIFY_COMMAND, announce, show_notification};

pub use agent::*;

/// What a host device tells the user at the computer: the viewer `peer`
/// started a session (`Some(controls)`) or ended it (`None`).
#[cfg(any(windows, target_os = "linux"))]
fn announcement(peer: &str, controls: Option<bool>) -> String {
    match controls {
        Some(true) => format!("{peer} is controlling this computer."),
        Some(false) => format!("{peer} is viewing this screen."),
        None => format!("{peer} ended the remote desktop session."),
    }
}

use remotesync_input::{Access, Bounds, Event, Exit, Measured};
use serde::{Deserialize, Serialize};

pub use remotesync_core::console::{VERSION, read_frame, write_frame};

#[derive(Debug, Serialize, Deserialize)]
pub enum Call {
    Hello {
        version: u32,
    },
    Bounds,
    Displays,
    Pointer,
    Warp {
        x: i32,
        y: i32,
    },
    Inject(Event),
    ReleaseAll,
    Access,
    RequestAccess,
    SetExits(Vec<Exit>),
    Capture,
    /// Ends the capture, with the pointer put at `to` if given.
    Uncapture {
        to: Option<(i32, i32)>,
    },
    ClipboardGet,
    ClipboardSet(String),
    /// To the service, from the user's app or installer (not to the agent):
    /// start `user`'s RemoteSync that runs from startup, now.
    StartNode {
        user: String,
    },
    /// To the service: don't start it again for a while (an installer is
    /// replacing the program).
    HoldNode {
        user: String,
    },
    /// Whether no one has used the console for `secs` (see
    /// `remotesync_input::idle`).
    IdleFor {
        secs: u64,
    },
    /// Keep the console's display on, or not (see `remotesync_input::awake`).
    KeepAwake(bool),
    /// Input from elsewhere arrived.
    UserActive,
    /// To the service, from the user's app: keep this user's RemoteSync
    /// running when logged out. The service takes the device's key from
    /// `home` (the user's RemoteSync home, read as the user) into its own
    /// keeping, and starts their node.
    Enroll {
        home: String,
    },
    /// To the service: stop, and give the key back to the user's home.
    Leave,
    /// The displays with their physical sizes.
    Measured,
    /// To the service: a virtual display while the line stays open.
    VirtualDisplay {
        width: u32,
        height: u32,
    },
    /// To the agent: from now on this line carries a remote desktop
    /// session (see `remote::host::serve_in_agent`).
    Screen {
        peer: String,
    },
    /// To the agent: lock the console, as Windows+L does.
    Lock,
    /// To Linux's login-screen helper, first on a connection: have a
    /// display on, for a remote desktop session about to start.
    Display,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Msg {
    Done,
    Bounds(Bounds),
    Displays(Vec<Bounds>),
    Point((i32, i32)),
    Access(Access),
    /// Whether ending the capture put the pointer where asked.
    Released(bool),
    Text(Option<String>),
    Failed(String),
    /// Captured input, not an answer.
    Event(Event),
    Idle(Option<bool>),
    Measured(Vec<Measured>),
}

/// `remotesync agent`: the console's desktop, for the service's line on
/// stdin and stdout, until the service closes it.
#[cfg(windows)]
pub fn run_agent() -> anyhow::Result<()> {
    remotesync_input::follow_input_desktop();
    let desktop = remotesync_input::open()?;
    log::info!("console agent: serving");
    let r = serve(&*desktop, std::io::stdin().lock(), std::io::stdout());
    log::info!("console agent: done");
    match r? {
        // The node's line now carries a remote desktop session.
        Some(peer) => {
            drop(desktop);
            log::info!("console agent: hosting the screen for {peer}");
            crate::remote::host_in_agent(peer)
        }
        None => Ok(()),
    }
}

#[cfg(not(windows))]
pub fn run_agent() -> anyhow::Result<()> {
    anyhow::bail!("the console agent is for Windows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use remotesync_core::console as service;

    /// The service reads what nodes send, and the other way round.
    #[test]
    fn matches_the_services_messages() {
        let user = || "someone".to_string();
        let ours = [
            Call::Hello { version: VERSION },
            Call::StartNode { user: user() },
            Call::HoldNode { user: user() },
            Call::Enroll { home: user() },
            Call::Leave,
            Call::Measured,
            Call::VirtualDisplay {
                width: 1920,
                height: 1080,
            },
            Call::Screen { peer: user() },
            Call::Lock,
            Call::Display,
        ];
        for c in ours {
            let bytes = postcard::to_stdvec(&c).unwrap();
            let theirs: service::Call = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(format!("{c:?}"), format!("{theirs:?}"));
        }
        for m in [service::Msg::Done, service::Msg::Failed("no".into())] {
            let bytes = postcard::to_stdvec(&m).unwrap();
            let ours: Msg = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(format!("{m:?}"), format!("{ours:?}"));
        }
    }
}
