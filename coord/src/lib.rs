//! RemoteSync's coordination protocol, usable without the app:
//!
//! - [`proto`]: the messages between a device and the coordination server
//!   (one WebSocket per device, JSON).
//! - [`caps`]: what may be done with a command-line device, signed by the
//!   server.
//! - [`ids`]: checking a listed device's ID against its key.
//! - [`client`]: a device's side: signs in, keeps the connection up,
//!   publishes presence, and reports what the server says as events.

pub mod caps;
pub mod client;
pub mod ids;
pub mod keys;
pub mod names;
pub mod proto;
pub mod version;

pub use remotesync_net::remote::PeerAddr;
