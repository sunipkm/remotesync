//! RemoteSync's coordination protocol, usable without the app:
//!
//! - [`proto`]: the messages between a device and the coordination server
//!   (one WebSocket per device, JSON).
//! - [`endorse`]: signed device endorsements and the trust-chain check that
//!   keeps the server from adding devices to an account on its own.
//! - [`client`]: a device's side: signs in, keeps the connection up,
//!   publishes presence, and reports what the server says as events.

pub mod client;
pub mod endorse;
pub mod proto;

pub use remotesync_net::remote::PeerAddr;
