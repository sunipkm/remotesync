//! RemoteSync's transport layer, usable on its own (no app logic):
//!
//! - [`identity`]: the device key (Ed25519), its self-signed certificate,
//!   device IDs, and the TLS configs both transports use.
//! - [`transport`]: tuned QUIC (quinn) with TCP fallback, for the LAN and
//!   `host:port`; works with no server at all.
//! - [`remote`]: an iroh endpoint for devices anywhere: hole-punched QUIC,
//!   or a relay when no direct path forms. Uses only the relays it's given.
//!
//! Every connection yields a [`transport::Stream`] that says which
//! [`transport::PathKind`] it went over.

pub mod identity;
pub mod remote;
pub mod transport;
