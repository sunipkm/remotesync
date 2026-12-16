//! The console agent's protocol. On Windows a user's node can run as a
//! service, in session 0, which has no desktop: the supervisor (see
//! `winservice.rs`) starts an agent in the console session, as SYSTEM, which
//! does the keyboard and mouse there, administrator windows and UAC prompts
//! included. To the node it's a [`Desktop`] like any other: [`AgentDesktop`]
//! forwards each call to the agent, which runs it on the real desktop
//! ([`serve`]) and sends captured input back as it comes.
//!
//! On the wire: frames of a little-endian `u32` length and a postcard
//! message, a [`Call`] from the node, a [`Msg`] back (an answer, in order,
//! or a captured [`Event`] at any time).

mod wire;
pub use wire::{Call, Msg, VERSION, read_frame, write_frame};

#[cfg(feature = "desktop")]
mod agent;
#[cfg(feature = "desktop")]
pub use agent::*;
