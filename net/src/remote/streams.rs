//! The connections kept to each device, and the streams operations run over on
//! them: opened, accepted, and tied to the device's certificate.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use iroh::endpoint::{ConnectOptions, Connection, RecvStream, SendStream};
use tokio::io::AsyncReadExt;

use super::addr::endpoint_id;
use super::{CONNECT_TIMEOUT, Remote, selected_addr};
use crate::transport::{ACCEPT_WAIT, Inner, POOL_IDLE, Preference, STREAM_ACCEPTED, Stream};
use crate::{Locked, identity};

/// How long a connection over the local path may take before the other
/// paths are tried (a local path that doesn't answer: a firewall).
const LOCAL_ATTEMPT: Duration = Duration::from_secs(3);

/// Serves a stream another device opened.
pub type StreamFn = Arc<dyn Fn(Stream) + Send + Sync>;

/// A connection kept for the next operations to a device, with that
/// device's ID (verified on its first stream) and when it was last used.
pub(super) struct Kept {
    pub(super) conn: Connection,
    peer_id: String,
    pub(super) used: Instant,
    /// Each stream on it holds a clone (see `Inner::Iroh`).
    lease: Arc<()>,
}

impl Kept {
    pub(super) fn new(conn: Connection, peer_id: String) -> Kept {
        Kept {
            conn,
            peer_id,
            used: Instant::now(),
            lease: Arc::new(()),
        }
    }
}

/// One connection attempt to a device: those starting meanwhile wait for it.
pub(super) type Attempt = Arc<tokio::sync::Mutex<()>>;

impl Remote {
    /// Connects to the device with this key, by any path iroh can find.
    pub async fn connect(&self, key: &[u8; 32]) -> Result<Stream> {
        self.close_unused();
        // A connection either device opened: one per pair of devices.
        if let Some(s) = self.shared_stream(key).await {
            return Ok(s);
        }
        // Operations starting together wait for one connection, and share it.
        let one = self.connecting.locked().entry(*key).or_default().clone();
        let _one = one.lock().await;
        if let Some(s) = self.shared_stream(key).await {
            return Ok(s);
        }
        let id = endpoint_id(key)?;
        // Through the account server: both devices start iroh's hole punching.
        if self.listed_online(key)
            && let Some(signal) = self.signal()
        {
            signal.introduce(key);
        }
        let (first, rest) = self
            .alpns
            .split_first()
            .ok_or_else(|| anyhow!("no protocol to offer"))?;
        let opts = ConnectOptions::new().with_additional_alpns(rest.to_vec());
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, async {
            self.ep
                .connect_with_opts(id, first, opts)
                .await
                .map_err(|e| anyhow!("{e}"))?
                .await
                .map_err(|e| anyhow!("{e}"))
        })
        .await
        .map_err(|_| anyhow!("connection timed out"))??;
        let (mut send, mut recv) = conn.open_bi().await?;
        let peer_id = exchange_certs(&mut send, &mut recv, &self.cert, &conn).await?;
        let lease = {
            let kept = Kept::new(conn.clone(), peer_id.clone());
            let lease = kept.lease.clone();
            self.pool.locked().insert(*key, kept);
            lease
        };
        // The other device opens streams on it too.
        self.serve_streams(conn.clone(), peer_id.clone(), &lease);
        self.watch_path(&conn, *key, peer_id.clone(), true);
        // The account server may have listed the device meanwhile.
        self.relay_too(key);
        Ok(iroh_stream(conn, send, recv, peer_id, Some(lease)))
    }

    /// Opens a stream to the device with this key, by the best path that
    /// forms: a connection open to it (either device's), or a new one, over
    /// the local path first when the device may be on this network (briefly,
    /// so that one that doesn't answer leaves time for the rest), then,
    /// while the account server lists it online, a punched path of our own
    /// when it isn't on this network, iroh's own paths and the relay; then
    /// TCP to its addresses on this network, where UDP doesn't get through.
    /// Fails with every attempt's error, for the caller to tell the user
    /// (none when there was nothing to try).
    pub async fn open(
        &self,
        key: &[u8; 32],
        pref: Preference,
    ) -> std::result::Result<Stream, Vec<anyhow::Error>> {
        let label = self.label(key);
        let mut errors = Vec::new();
        let (online, on_this_network, tcp) = {
            let peers = self.peers.locked();
            let known = peers.get(key);
            let mut tcp: Vec<SocketAddr> = known
                .map(|k| k.found.iter().chain(&k.remembered).copied().collect())
                .unwrap_or_default();
            tcp.sort_by_key(SocketAddr::is_ipv6);
            tcp.dedup();
            (
                known.is_some_and(|k| k.online),
                known.is_some_and(|k| !k.found.is_empty()),
                tcp,
            )
        };
        if pref != Preference::Tcp {
            if self.has_local(key) {
                match tokio::time::timeout(LOCAL_ATTEMPT, self.connect(key)).await {
                    Ok(Ok(s)) => return Ok(s),
                    Ok(Err(e)) => {
                        log::debug!("no local path to {label}: {e:#}");
                        errors.push(e);
                    }
                    Err(_) => {
                        log::debug!("no local path to {label}: timed out");
                        errors.push(anyhow!("the local path timed out"));
                    }
                }
            }
            if online {
                if !on_this_network && let Err(e) = self.punched_path_to(key).await {
                    log::debug!("no punched path to {label}: {e:#}");
                }
                match self.connect(key).await {
                    Ok(s) => return Ok(s),
                    Err(e) => {
                        log::debug!("connecting to {label} through the account: {e:#}");
                        errors.push(e);
                    }
                }
            }
        }
        if pref != Preference::Quic {
            for addr in tcp {
                match self.tcp.connect(addr).await {
                    Ok(s) => return Ok(s),
                    Err(e) => {
                        log::debug!("connecting to {label} at {addr} over TCP: {e:#}");
                        errors.push(e);
                    }
                }
            }
        }
        // Empty: nothing to try (not online, and no address on this network).
        Err(errors)
    }

    /// A stream on a connection either device opened. When both opened one
    /// (at the same moment), both use the one the device with the lower key
    /// opened, and the other closes once unused (see `close_unused`).
    async fn shared_stream(&self, key: &[u8; 32]) -> Option<Stream> {
        if self.key() < *key {
            if let Some(s) = self.kept_stream(&self.pool, key, true).await {
                return Some(s);
            }
            self.kept_stream(&self.accepted, key, false).await
        } else {
            if let Some(s) = self.kept_stream(&self.accepted, key, false).await {
                return Some(s);
            }
            self.kept_stream(&self.pool, key, true).await
        }
    }

    /// Closes the connection this device opened to the device with this key,
    /// if no stream runs on it. (One the other device opened doesn't count
    /// its streams here, and stays: if it is dead, the next operation finds
    /// out within [`ACCEPT_WAIT`].)
    pub(super) fn close_idle(&self, key: &[u8; 32]) {
        let mut pool = self.pool.locked();
        if pool
            .get(key)
            .is_some_and(|k| Arc::strong_count(&k.lease) == 1)
            && let Some(k) = pool.remove(key)
        {
            log::debug!(
                "connection to {}: closed, idle and the device went offline",
                identity::short_id(&k.peer_id)
            );
            k.conn.close(0u32.into(), b"offline");
        }
    }

    /// Closes the connections this device opened that have been unused for
    /// [`POOL_IDLE`] and carry no stream any more (telling the other device),
    /// so that a pair of devices doesn't keep two.
    pub(super) fn close_unused(&self) {
        let now = Instant::now();
        self.pool.locked().retain(|_, k| {
            if k.conn.close_reason().is_some() {
                return false;
            }
            let unused =
                now.duration_since(k.used) >= POOL_IDLE && Arc::strong_count(&k.lease) == 1;
            if unused {
                k.conn.close(0u32.into(), b"unused");
            }
            !unused
        });
    }

    /// Serves the streams the other device opens on a connection this one
    /// opened, through [`Remote::on_stream`], until it closes.
    fn serve_streams(&self, conn: Connection, peer_id: String, lease: &Arc<()>) {
        let on_stream = self.on_stream.clone();
        // Weak: waiting for the next stream holds no lease.
        let lease = Arc::downgrade(lease);
        self.rt.spawn(async move {
            loop {
                match leased_stream(&conn, &peer_id, Some(&lease)).await {
                    Ok(s) => {
                        let f = on_stream.locked().clone();
                        match f {
                            Some(f) => f(s),
                            None => drop(s),
                        }
                    }
                    Err(_) if conn.close_reason().is_none() => {}
                    Err(_) => break,
                }
            }
        });
    }

    /// Who serves the streams other devices open on connections this one
    /// opened (those on connections they opened come through
    /// [`Remote::accept`] and [`next_stream`]).
    pub fn on_stream(&self, f: StreamFn) {
        *self.on_stream.locked() = Some(f);
    }

    /// A new stream on a kept connection to the device with this key, from
    /// `pool` (this device opened it, if `ours`), if there is one that takes
    /// it.
    async fn kept_stream(
        &self,
        pool: &std::sync::Mutex<HashMap<[u8; 32], Kept>>,
        key: &[u8; 32],
        ours: bool,
    ) -> Option<Stream> {
        let (conn, peer_id, lease) = {
            let mut pool = pool.locked();
            pool.retain(|_, k| k.conn.close_reason().is_none());
            let k = pool.get_mut(key)?;
            k.used = Instant::now();
            (
                k.conn.clone(),
                k.peer_id.clone(),
                ours.then(|| k.lease.clone()),
            )
        };
        match later_stream(&conn).await {
            Ok((send, recv)) => Some(iroh_stream(conn, send, recv, peer_id, lease)),
            Err(e) => {
                log::debug!(
                    "kept connection to {}: {e:#}; connecting again",
                    identity::short_id(&peer_id)
                );
                let mut pool = pool.locked();
                if pool
                    .get(key)
                    .is_some_and(|k| k.conn.stable_id() == conn.stable_id())
                {
                    pool.remove(key);
                }
                None
            }
        }
    }

    /// Accepts the next incoming connection and its operation stream.
    /// `None` once the endpoint is closed.
    pub async fn accept(&self) -> Option<Result<Stream>> {
        let incoming = self.ep.accept().await?;
        let cert = self.cert.clone();
        let accepted = self.accepted.clone();
        let me = self.clone();
        Some(
            async move {
                let conn = tokio::time::timeout(Duration::from_secs(20), incoming)
                    .await
                    .map_err(|_| anyhow!("handshake timed out"))?
                    .map_err(|e| anyhow!("{e}"))?;
                let (mut send, mut recv) =
                    tokio::time::timeout(Duration::from_secs(30), conn.accept_bi()).await??;
                let peer_id = exchange_certs(&mut send, &mut recv, &cert, &conn).await?;
                // Operations from this device to it use it too.
                let key = *conn.remote_id().as_bytes();
                accepted
                    .locked()
                    .insert(key, Kept::new(conn.clone(), peer_id.clone()));
                // (The device that opened it keeps looking for a better path.)
                me.watch_path(&conn, key, peer_id.clone(), false);
                Ok(iroh_stream(conn, send, recv, peer_id, None))
            }
            .await,
        )
    }
}

fn iroh_stream(
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    peer_id: String,
    lease: Option<Arc<()>>,
) -> Stream {
    let peer_addr = selected_addr(&conn).unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)));
    // Every stream starts as bulk data, until its operation says otherwise
    // (QUIC's default priority, 0, would rank it below bulk).
    let _ = send.set_priority(crate::transport::Class::Bulk.priority());
    Stream {
        alpn: conn.alpn().to_vec(),
        peer_key: Some(*conn.remote_id().as_bytes()),
        meter: None,
        inner: Inner::Iroh {
            send,
            recv,
            conn,
            _lease: lease,
        },
        peer_id,
        peer_addr,
    }
}

/// Client side: a later operation stream on a kept connection. The two
/// devices first exchange [`STREAM_ACCEPTED`]: a device that takes a single
/// stream per connection (an earlier build) never accepts this one, and this
/// fails within [`ACCEPT_WAIT`] for the caller to connect afresh, before
/// anything of the operation is sent.
async fn later_stream(conn: &Connection) -> Result<(SendStream, RecvStream)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&[STREAM_ACCEPTED]).await?;
    let mut byte = [0u8; 1];
    tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte))
        .await
        .map_err(|_| anyhow!("the other device did not accept a second stream"))??;
    if byte[0] != STREAM_ACCEPTED {
        bail!("unexpected answer {} on a kept connection", byte[0]);
    }
    Ok((send, recv))
}

/// Server side: the next operation stream on a connection the other device
/// keeps (its first stream came through [`Remote::accept`]); an error once
/// the connection closed. The other device sends [`STREAM_ACCEPTED`] first,
/// and gets it back. `peer_id` is the device verified on the first stream.
pub async fn next_stream(conn: &Connection, peer_id: &str) -> Result<Stream> {
    leased_stream(conn, peer_id, None).await
}

/// [`next_stream`], the stream holding a lease of `lease` (on a connection
/// this device opened), taken once the stream has come.
async fn leased_stream(
    conn: &Connection,
    peer_id: &str,
    lease: Option<&std::sync::Weak<()>>,
) -> Result<Stream> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let mut byte = [0u8; 1];
    tokio::time::timeout(ACCEPT_WAIT, recv.read_exact(&mut byte)).await??;
    if byte[0] != STREAM_ACCEPTED {
        bail!("unexpected first byte {} on a kept connection", byte[0]);
    }
    send.write_all(&[STREAM_ACCEPTED]).await?;
    let lease = lease.and_then(std::sync::Weak::upgrade);
    Ok(iroh_stream(
        conn.clone(),
        send,
        recv,
        peer_id.to_string(),
        lease,
    ))
}

const MAX_CERT: usize = 16 << 10;

/// Both sides send their device certificate (length-prefixed DER) and check
/// the other's against the key iroh authenticated. Returns the peer's
/// device ID.
async fn exchange_certs(
    send: &mut SendStream,
    recv: &mut RecvStream,
    mine: &[u8],
    conn: &Connection,
) -> Result<String> {
    send.write_all(&(mine.len() as u32).to_be_bytes()).await?;
    send.write_all(mine).await?;
    let len = tokio::time::timeout(Duration::from_secs(20), recv.read_u32())
        .await
        .map_err(|_| anyhow!("peer sent no certificate"))?? as usize;
    if len > MAX_CERT {
        bail!("peer certificate too large");
    }
    let mut cert = vec![0u8; len];
    recv.read_exact(&mut cert).await?;
    let key = identity::cert_public_key(&cert)
        .ok_or_else(|| anyhow!("the peer's certificate is not Ed25519"))?;
    if key != *conn.remote_id().as_bytes() {
        bail!("the peer's certificate does not match its key");
    }
    Ok(identity::fingerprint(&cert.into()))
}
