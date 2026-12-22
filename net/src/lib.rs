//! RemoteSync's transport layer, usable on its own (no app logic):
//!
//! - [`identity`]: the device key (Ed25519), its self-signed certificate,
//!   device IDs, and the TLS configs both transports use.
//! - [`transport`]: tuned QUIC (quinn) with TCP fallback, for the LAN and
//!   `host:port`; works with no server at all.
//! - [`remote`]: an iroh endpoint for devices anywhere: hole-punched QUIC,
//!   or a relay when no direct path forms. Uses only the relays it's given.
//! - [`local`]: the local path of an iroh connection, on a socket of our
//!   own, which iroh prefers to every other path while it answers.
//! - [`punch`]: direct paths of our own where iroh's can't form (networks
//!   that drop QUIC, or change ports per destination): scrambled UDP,
//!   punched with the account server's help, carrying our QUIC.
//!
//! Every connection yields a [`transport::Stream`] that says which
//! [`transport::PathKind`] it went over.

mod congestion;
pub mod identity;
pub mod local;
pub mod punch;
pub mod remote;
mod restart;
pub mod transport;

/// Locks a mutex, carrying on if a thread panicked while holding it: the
/// data is still there, and one crash shouldn't make every later lock
/// crash too (instead of `lock().unwrap()`).
pub trait Locked<T> {
    fn locked(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> Locked<T> for std::sync::Mutex<T> {
    fn locked(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
