//! A stream's datagrams: unreliable messages beside it, on its connection.

use anyhow::{Result, anyhow};
use bytes::Bytes;

/// Datagrams' routes: by connection and stream, the receivers waiting for
/// them; and the connections whose datagrams are read.
#[derive(Default)]
struct Routes {
    to: std::collections::HashMap<(usize, u64), tokio::sync::mpsc::Sender<Bytes>>,
    reading: std::collections::HashSet<usize>,
}

static ROUTES: std::sync::Mutex<Option<Routes>> = std::sync::Mutex::new(None);

fn routes<T>(f: impl FnOnce(&mut Routes) -> T) -> T {
    let mut r = ROUTES.lock().unwrap_or_else(|e| e.into_inner());
    f(r.get_or_insert_with(Routes::default))
}

/// A stream's datagrams (see [`Stream::datagrams`](super::Stream::datagrams)): each carries the
/// stream's ID first (8 bytes, big-endian), since several streams share a
/// connection.
pub struct Datagrams {
    conn: iroh::endpoint::Connection,
    tag: u64,
    arrived: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Bytes>>,
}

impl Datagrams {
    pub(super) fn open(
        conn: iroh::endpoint::Connection,
        tag: u64,
        rt: &tokio::runtime::Handle,
    ) -> Option<Datagrams> {
        let id = conn.stable_id();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let start = routes(|r| {
            r.to.insert((id, tag), tx);
            r.reading.insert(id)
        });
        if start {
            let reader = conn.clone();
            rt.spawn(async move {
                while let Ok(d) = reader.read_datagram().await {
                    let Some((head, body)) = d.split_first_chunk::<8>() else {
                        continue;
                    };
                    let tag = u64::from_be_bytes(*head);
                    let to = routes(|r| r.to.get(&(id, tag)).cloned());
                    if let Some(to) = to {
                        // Dropped when the reader is behind: a datagram.
                        let _ = to.try_send(Bytes::copy_from_slice(body));
                    }
                }
                routes(|r| {
                    r.reading.remove(&id);
                    r.to.retain(|(c, _), _| *c != id);
                });
            });
        }
        Some(Datagrams {
            conn,
            tag,
            arrived: tokio::sync::Mutex::new(rx),
        })
    }

    /// Sends one datagram (dropped, not queued, when the path is full).
    pub fn send(&self, data: &[u8]) -> Result<()> {
        let mut d = Vec::with_capacity(8 + data.len());
        d.extend_from_slice(&self.tag.to_be_bytes());
        d.extend_from_slice(data);
        self.conn
            .send_datagram(Bytes::from(d))
            .map_err(|e| anyhow!("a datagram: {e}"))
    }

    /// The next datagram for this stream; `None` once the connection ends.
    pub async fn recv(&self) -> Option<Bytes> {
        self.arrived.lock().await.recv().await
    }
}

impl Drop for Datagrams {
    fn drop(&mut self) {
        let id = self.conn.stable_id();
        routes(|r| r.to.remove(&(id, self.tag)));
    }
}
