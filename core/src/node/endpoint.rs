//! The iroh endpoint every connection to another device goes through (see
//! `remotesync_net::remote`): bound once, with its local path on the
//! listening port, and given the account's relay once signed in
//! (`account.rs`). TCP remains beside it for networks that block UDP.

use crate::Locked;
use std::sync::Arc;

use anyhow::Result;
use remotesync_net::remote::{Remote, RemoteConfig};
use remotesync_net::transport::Stream;

use super::*;

impl Node {
    /// The endpoint, if it is bound.
    pub(crate) fn remote(&self) -> Option<Remote> {
        self.endpoint.locked().clone()
    }

    /// The endpoint, bound now if it isn't yet: its local path on the
    /// listening port (an OS-assigned one for a one-off command), and, unless
    /// this is a one-off command, the connections other devices open served.
    pub(crate) async fn bind_endpoint(self: &Arc<Self>) -> Result<Remote> {
        let _one = self.binding.lock().await;
        if let Some(r) = self.remote() {
            return Ok(r);
        }
        let port = self.listen_port.locked().unwrap_or(0);
        let allow = self.allow.clone();
        let cfg = RemoteConfig {
            relay_url: None,
            relay_token: None,
            relay_quic_port: None,
            port: 0,
            loopback: false,
            // Testing: no direct paths at all (measures the relay alone).
            relay_only: std::env::var_os("REMOTESYNC_RELAY_ONLY").is_some(),
            alpns: crate::protocol::alpns(),
            // Testing: REMOTESYNC_NO_LOCAL_PATH leaves the local path out.
            local: (std::env::var_os("REMOTESYNC_NO_LOCAL_PATH").is_none()
                && !self
                    .no_local_path
                    .load(std::sync::atomic::Ordering::Relaxed))
            .then_some(port),
            punched: true,
        };
        // The account's devices and collaborators', as the server lists them,
        // or as recorded from before (the server may be out of reach).
        let me = Arc::downgrade(self);
        let remote = Remote::bind(
            &self.identity,
            cfg,
            Arc::new(move |k| {
                allow.locked().contains(k) || me.upgrade().is_some_and(|n| n.knows_key(k))
            }),
        )
        .await?;
        // The account server, for the transport's punches.
        remote.set_signal(Arc::new(crate::punched::AccountSignal(Arc::downgrade(
            self,
        ))));
        // Streams the other devices open on connections this one opened.
        let me = Arc::downgrade(self);
        remote.on_stream(Arc::new(move |s: Stream| {
            if let Some(node) = me.upgrade() {
                tokio::spawn(async move {
                    if let Err(e) = node.handle_stream(s).await {
                        log::debug!("stream: {e:#}");
                    }
                });
            }
        }));
        *self.endpoint.locked() = Some(remote.clone());
        if !self.account.locked().passive {
            self.accept_connections(remote.clone());
        }
        self.local_paths();
        Ok(remote)
    }

    /// Whether a device with this key is on record.
    fn knows_key(&self, key: &[u8; 32]) -> bool {
        let hex = remotesync_net::remote::hex(key);
        self.config
            .locked()
            .peers
            .iter()
            .any(|p| p.key.as_deref() == Some(hex.as_str()))
    }

    /// Serves the connections other devices open, each stream as it comes.
    fn accept_connections(self: &Arc<Self>, remote: Remote) {
        let node = self.clone();
        self.rt.spawn(async move {
            while let Some(res) = remote.accept().await {
                let node = node.clone();
                tokio::spawn(async move {
                    let first = match res {
                        Ok(s) => s,
                        Err(e) => return log::debug!("connection: {e:#}"),
                    };
                    // The other device keeps the connection for its next
                    // operations: each a stream, served as it comes.
                    let conn = first.iroh_connection();
                    let peer_id = first.peer_id.clone();
                    let serve = |stream: Stream| {
                        let node = node.clone();
                        tokio::spawn(async move {
                            if let Err(e) = node.handle_stream(stream).await {
                                log::debug!("connection: {e:#}");
                            }
                        });
                    };
                    serve(first);
                    if let Some(conn) = conn {
                        loop {
                            match remotesync_net::remote::next_stream(&conn, &peer_id).await {
                                Ok(stream) => serve(stream),
                                // One stream gone wrong: the next ones still come.
                                Err(e) if conn.close_reason().is_none() => {
                                    log::debug!("stream: {e:#}");
                                }
                                Err(_) => break,
                            }
                        }
                    }
                });
            }
        });
    }

    /// Leaves the local path out of the endpoint, when it is bound (before
    /// signing in or serving): for comparison, and for tests of the other
    /// paths between devices on one computer.
    pub fn without_local_path(&self) {
        self.no_local_path
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The network may have changed (woken up): the endpoint looks again.
    pub(crate) fn network_changed(&self) {
        if let Some(r) = self.remote() {
            self.rt.spawn(async move { r.network_change().await });
        }
    }
}
