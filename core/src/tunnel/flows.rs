//! The bytes and datagrams of a tunnel's stream, to and from the sockets of
//! this device.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;

use super::UDP_IDLE;
use remotesync_net::transport::Stream;

async fn write_datagram<W: AsyncWrite + Unpin>(w: &mut W, d: &[u8]) -> Result<()> {
    let len = u16::try_from(d.len()).context("datagram too large")?;
    w.write_u16(len).await?;
    w.write_all(d).await?;
    w.flush().await?;
    Ok(())
}

/// The next datagram; None at the end of the stream.
async fn read_datagram<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>> {
    let len = match r.read_u16().await {
        Ok(n) => n as usize,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

pub(super) fn localhost(port: u16) -> [SocketAddr; 2] {
    [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
    ]
}

/// A TCP connection to `port` on this device's localhost (IPv4, then
/// IPv6).
pub(super) async fn connect_local(port: u16) -> Result<TcpStream> {
    let mut last = None;
    for a in localhost(port) {
        match TcpStream::connect(a).await {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(|| anyhow!("no address"), Into::into))
}

/// A UDP socket that sends to `port` on this device's localhost.
pub(super) async fn udp_local(port: u16) -> Result<UdpSocket> {
    let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    s.connect((Ipv4Addr::LOCALHOST, port)).await?;
    Ok(s)
}

/// One UDP flow: datagrams from `stream` to `socket` (connected) and back,
/// until either ends or it's idle for [`UDP_IDLE`].
pub(super) async fn udp_flow(stream: Stream, socket: UdpSocket) {
    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut buf = vec![0u8; 65535];
    loop {
        tokio::select! {
            d = read_datagram(&mut rd) => match d {
                Ok(Some(d)) => {
                    let _ = socket.send(&d).await;
                }
                _ => break,
            },
            n = socket.recv(&mut buf) => match n {
                Ok(n) => {
                    if write_datagram(&mut wr, buf.get(..n).unwrap_or_default()).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            },
            _ = tokio::time::sleep(UDP_IDLE) => break,
        }
    }
    let _ = wr.shutdown().await;
}

/// A UDP port shared by many senders: each sender gets a stream of its own
/// (from `open`), its replies go back to it.
pub(super) async fn udp_serve<F, Fut>(socket: Arc<UdpSocket>, open: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Stream>> + Send + 'static,
{
    let open = Arc::new(open);
    let mut flows: HashMap<SocketAddr, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut buf = vec![0u8; 65535];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            continue;
        };
        let d = buf.get(..n).unwrap_or_default().to_vec();
        if let Some(tx) = flows.get(&from) {
            match tx.try_send(d) {
                Ok(()) => continue,
                Err(mpsc::error::TrySendError::Full(_)) => continue, // dropped, as UDP may
                Err(mpsc::error::TrySendError::Closed(d)) => {
                    flows.remove(&from);
                    flows.insert(from, start_flow(&socket, &open, from, d));
                }
            }
        } else {
            // Senders come and go for as long as the forward runs.
            flows.retain(|_, tx| !tx.is_closed());
            flows.insert(from, start_flow(&socket, &open, from, d));
        }
    }
}

fn start_flow<F, Fut>(
    socket: &Arc<UdpSocket>,
    open: &Arc<F>,
    from: SocketAddr,
    first: Vec<u8>,
) -> mpsc::Sender<Vec<u8>>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Stream>> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
    let _ = tx.try_send(first);
    let socket = socket.clone();
    let open = open.clone();
    tokio::spawn(async move {
        let stream = match open().await {
            Ok(s) => s,
            Err(e) => {
                log::info!("tunnel: UDP from {from}: {e:#}");
                return;
            }
        };
        let (mut rd, mut wr) = tokio::io::split(stream);
        loop {
            tokio::select! {
                d = rx.recv() => match d {
                    Some(d) => {
                        if write_datagram(&mut wr, &d).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                d = read_datagram(&mut rd) => match d {
                    Ok(Some(d)) => {
                        let _ = socket.send_to(&d, from).await;
                    }
                    _ => break,
                },
                _ = tokio::time::sleep(UDP_IDLE) => break,
            }
        }
        let _ = wr.shutdown().await;
    });
    tx
}

/// Whether the local service on `tcp` greets as an ssh server does
/// (`SSH-`), within a moment; one that waits for the client says nothing.
pub(super) async fn speaks_ssh(tcp: &TcpStream) -> bool {
    let mut buf = [0u8; 4];
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, tcp.peek(&mut buf)).await {
            Ok(Ok(n)) if n >= 4 => return &buf == b"SSH-",
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    false
}

/// Copies both ways between a tunnel and a TCP connection until both ends
/// are done (one side finishing carries over as a half-close).
pub(super) async fn tcp_join(stream: Stream, mut tcp: TcpStream) {
    let mut stream = stream;
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
}
