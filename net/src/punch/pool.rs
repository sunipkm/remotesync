//! The sockets behind a hard NAT, shared by every attempt under way: at
//! most [`POOL`] open, however many devices are tried at once, and none
//! while no attempt runs. Each probe names its attempt, so any socket
//! serves them all. The one an attempt gets through on leaves to carry
//! its connection, and another takes its place for the attempts left.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;

use super::rendezvous::{probe_session, socket};

/// Sockets opened behind a hard NAT. The other side tries ports without
/// repeating any: with this many open, about 4500 tries meet one in 99 of
/// 100 attempts (1.5 s; fewer sockets need more tries).
pub const POOL: usize = 64;

/// The socket a probe got through on, and where the probe came from.
pub type Won = (Arc<UdpSocket>, SocketAddr);

/// The shared sockets (clones share them too).
#[derive(Clone, Default)]
pub struct Pool {
    state: Arc<Mutex<State>>,
    /// Held by the attempt that is trying ports of a device behind a hard
    /// NAT: one at a time.
    sweeping: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct State {
    open: Vec<Open>,
    /// Attempts under way, by session.
    waiting: HashMap<u64, oneshot::Sender<Won>>,
    next: u64,
}

struct Open {
    id: u64,
    sock: Arc<UdpSocket>,
    reader: tokio::task::AbortHandle,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pool {
    /// Sockets open now.
    pub fn open(&self) -> usize {
        lock(&self.state).open.len()
    }

    /// Joins the attempt `session` to the pool, opening it for the first.
    /// The attempt has the sockets until the lease is dropped.
    pub(super) fn join(&self, session: u64) -> Result<Lease> {
        let (tx, won) = oneshot::channel();
        let mut st = lock(&self.state);
        if st.waiting.contains_key(&session) {
            bail!("an attempt of that session is under way");
        }
        st.waiting.insert(session, tx);
        fill(&self.state, &mut st);
        drop(st);
        Ok(Lease {
            pool: self.clone(),
            session,
            won,
        })
    }

    pub(super) fn sockets(&self) -> Vec<Arc<UdpSocket>> {
        lock(&self.state)
            .open
            .iter()
            .map(|o| o.sock.clone())
            .collect()
    }

    /// Waits for this attempt's turn to try ports, which lasts until the
    /// guard is dropped.
    pub(super) async fn sweeps(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.sweeping.lock().await
    }
}

/// Opens sockets up to [`POOL`]; as many as the system allows.
fn fill(pool: &Arc<Mutex<State>>, st: &mut State) {
    while st.open.len() < POOL {
        let sock = match socket() {
            Ok(s) => Arc::new(s),
            Err(e) => {
                log::info!("punch: {} of {POOL} sockets: {e:#}", st.open.len());
                return;
            }
        };
        st.next += 1;
        let id = st.next;
        let reader = tokio::spawn(read(Arc::downgrade(pool), id, sock.clone())).abort_handle();
        st.open.push(Open { id, sock, reader });
    }
}

/// Waits on one socket for a probe of any attempt, and hands it the socket.
async fn read(pool: Weak<Mutex<State>>, id: u64, sock: Arc<UdpSocket>) {
    let mut buf = vec![0u8; 2048];
    loop {
        let (n, from) = match sock.recv_from(&mut buf).await {
            Ok(r) => r,
            // An ICMP error from an earlier probe (Windows), mostly.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
        };
        let Some(session) = probe_session(&mut buf, n) else {
            continue;
        };
        let Some(pool) = pool.upgrade() else { return };
        let tx = {
            let mut st = lock(&pool);
            let Some(tx) = st.waiting.remove(&session) else {
                continue; // over, or already through on another socket
            };
            st.open.retain(|o| o.id != id);
            if !st.waiting.is_empty() {
                fill(&pool, &mut st);
            }
            tx
        };
        // Given up meanwhile: the socket closes.
        let _ = tx.send((sock, from));
        return;
    }
}

/// An attempt's part in the pool; the last one to go closes it.
pub(super) struct Lease {
    pool: Pool,
    session: u64,
    /// The socket it got through on.
    pub(super) won: oneshot::Receiver<Won>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut st = lock(&self.pool.state);
        st.waiting.remove(&self.session);
        if st.waiting.is_empty() {
            for o in st.open.drain(..) {
                o.reader.abort();
            }
        }
    }
}
