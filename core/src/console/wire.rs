//! The pipe's messages, as the service reads them: it starts nodes, and
//! otherwise relays frames between a node and the agent without looking
//! inside. The desktop crate has the same enums with the input types
//! (`remotesync_desktop::console`; a test there checks they match):
//! postcard numbers variants by place, so the order is shared. Here the
//! input payloads are an empty stand-in.

use std::io::{Read, Write};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use stand_in::{Access, Bounds, Event, Exit, Measured};

/// The input types, here: no values at all.
mod stand_in {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Copy, Serialize, Deserialize)]
    pub enum Never {}

    pub type Access = Never;
    pub type Bounds = Never;
    pub type Event = Never;
    pub type Exit = Never;
    pub type Measured = Never;
}

/// This protocol's version: the agent and the node must speak the same.
pub const VERSION: u32 = 2;
/// Largest frame (a clipboard's text is the big one).
const FRAME_MAX: usize = 4 << 20;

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
    /// To the service, from a process of the console's user (remote
    /// desktop on a computer with no display turned on): a virtual display
    /// of this size, for as long as this connection stays open.
    VirtualDisplay {
        width: u32,
        height: u32,
    },
    /// To the agent: from now on this line carries a remote desktop
    /// session the agent hosts for the node (the desktop crate's `remote`
    /// protocol, the node relaying the viewer of `peer`).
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

pub fn write_frame<T: Serialize>(w: &mut impl Write, v: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(v)?;
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<T: for<'a> Deserialize<'a>>(r: &mut impl Read) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).map_err(crate::protocol::closed)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > FRAME_MAX {
        bail!("frame of {len} bytes");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).map_err(crate::protocol::closed)?;
    Ok(postcard::from_bytes(&buf)?)
}
