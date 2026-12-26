//! RemoteSync's transport layer, usable on its own (no app logic):
//!
//! - [`identity`]: the device key (Ed25519), its self-signed certificate,
//!   device IDs, and the TLS configs both transports use.
//! - [`transport`]: the streams every operation runs over, and TCP+TLS for
//!   networks that block UDP and for a first contact.
//! - [`remote`]: the iroh endpoint every connection goes through: a local
//!   path, punched and hole-punched paths, or a relay when no direct path
//!   forms, moving between them while it runs. Uses only the relay it's
//!   given, and works without one.
//! - [`local`]: the local path of an iroh connection, on a socket of our
//!   own, which iroh prefers to every other path while it answers.
//! - [`punch`]: direct paths of our own where iroh's can't form (networks
//!   that drop QUIC, or change ports per destination): scrambled UDP,
//!   punched with the account server's help, as paths of iroh connections.
//!
//! Every connection yields a [`transport::Stream`] that says which
//! [`transport::PathKind`] it went over.

mod classes;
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
