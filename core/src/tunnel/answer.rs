//! Answering the tunnels other devices open to this one.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};

use super::flows::{
    connect_local, localhost, speaks_ssh, tcp_join, udp_flow, udp_local, udp_serve,
};
use super::{Answer, Open, Port, read_frame, write_frame};
use crate::Locked;
use crate::node::Node;
use crate::service::ServiceConn;
use remotesync_net::transport::Stream;
use remotesync_stream::proto::Caller;

pub(super) type Callers = Arc<std::sync::Mutex<HashMap<SocketAddr, Caller>>>;

/// A connection in [`super::State::callers`], until it ends.
struct Known(Callers, SocketAddr);

impl Drop for Known {
    fn drop(&mut self) {
        self.0.locked().remove(&self.1);
    }
}

impl Node {
    /// [`connect_local`] for `device`, which [`Node::tunnel_caller`] states
    /// until the result's second part is dropped. It does so before the
    /// service accepts the connection: one that asks immediately would
    /// otherwise take it for one of this device.
    async fn connect_for(&self, device: &str, name: &str, port: u16) -> Result<(TcpStream, Known)> {
        let caller = Caller {
            device: device.into(),
            device_name: name.into(),
            person: self.config.locked().person_behind(device),
        };
        let mut last = None;
        for to in localhost(port) {
            let socket = if to.is_ipv4() {
                TcpSocket::new_v4()
            } else {
                TcpSocket::new_v6()
            }?;
            // This system may have no IPv6.
            let from = socket
                .bind(SocketAddr::new(to.ip(), 0))
                .and_then(|()| socket.local_addr());
            let from = match from {
                Ok(a) => a,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            let callers = self.tunnel.callers.clone();
            callers.locked().insert(from, caller.clone());
            let known = Known(callers, from);
            match socket.connect(to).await {
                Ok(s) => return Ok((s, known)),
                Err(e) => last = Some(e),
            }
        }
        Err(last.map_or_else(|| anyhow!("no address"), Into::into))
    }

    /// The other side of [`Node::open_tunnel`].
    pub(super) async fn answer_tunnel(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let device = conn.peer_id.clone();
        let who = if conn.peer_name.is_empty() {
            crate::identity::short_id(&device).to_string()
        } else {
            conn.peer_name.clone()
        };
        let mut s = conn.stream;
        let open: Open = read_frame(&mut s).await?;
        match open {
            Open::Connect { port } => self.answer_connect(s, &device, &who, port).await,
            Open::Listen { port, lan, id } => {
                self.answer_listen(s, device, &who, port, lan, id).await
            }
            Open::Back { id } => self.answer_back(s, &device, &who, id).await,
        }
    }

    /// Answers [`Open::Connect`] from `device` (called `who` in the log).
    async fn answer_connect(
        &self,
        mut s: Stream,
        device: &str,
        who: &str,
        port: Port,
    ) -> Result<()> {
        if let Some(why) = self.tunnel_refusal(device, port, false) {
            log::info!("tunnel: refused {who} port {port}: {why}");
            write_frame(&mut s, &Answer::Refused(why)).await?;
            s.finish().await;
            return Ok(());
        }
        if port.udp {
            let socket = udp_local(port.number).await?;
            write_frame(&mut s, &Answer::Ok).await?;
            log::info!("tunnel: {who} to port {port} here");
            tokio::select! {
                _ = udp_flow(s, socket) => {}
                _ = self.until_refused(device, port, false, false) => {}
            }
        } else if port.number == 22 {
            // This device's ssh, wherever it listens (see
            // `sshport.rs`).
            let ports = crate::sshport::ports();
            let tcp = match crate::sshport::connect(&ports, connect_local).await {
                Ok((t, at)) => {
                    if at != 22 {
                        log::info!("tunnel: ssh is on port {at} here");
                    }
                    t
                }
                Err(_) => {
                    let why = crate::sshport::none_here(&self.name());
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
            };
            write_frame(&mut s, &Answer::Ok).await?;
            log::info!("tunnel: {who} to ssh here");
            let _open = self.open.ssh.one();
            tokio::select! {
                _ = tcp_join(s, tcp) => {}
                _ = self.until_refused(device, port, false, true) => {}
            }
        } else {
            let (tcp, _known) = match self.connect_for(device, who, port.number).await {
                Ok(t) => t,
                Err(_) => {
                    let why = format!("Nothing is listening on port {port} there");
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
            };
            // An ssh server on a port its settings don't name is
            // still SSH, where that's given apart (a device with
            // capabilities, a collaborator): sshd speaks first.
            let apart = {
                let cfg = self.config.locked();
                cfg.my_caps().is_some()
                    || cfg.relation(device) == Some(crate::config::Relation::Contact)
            };
            let ssh = apart && speaks_ssh(&tcp).await;
            if ssh && let Some(why) = self.refusal(device, port, false, true) {
                log::info!("tunnel: refused {who} port {port} (ssh): {why}");
                write_frame(&mut s, &Answer::Refused(why)).await?;
                s.finish().await;
                return Ok(());
            }
            write_frame(&mut s, &Answer::Ok).await?;
            log::info!("tunnel: {who} to port {port} here");
            let _open = ssh.then(|| self.open.ssh.one());
            tokio::select! {
                _ = tcp_join(s, tcp) => {}
                _ = self.until_refused(device, port, false, ssh) => {}
            }
            log::info!("tunnel: {who} to port {port} here: closed");
        }
        Ok(())
    }

    /// Answers [`Open::Listen`]: listens here until the forward ends.
    async fn answer_listen(
        self: &Arc<Self>,
        mut s: Stream,
        device: String,
        who: &str,
        port: Port,
        lan: bool,
        id: u64,
    ) -> Result<()> {
        let device_for_rules = device.clone();
        if let Some(why) = self.tunnel_refusal(&device, port, true) {
            log::info!("tunnel: refused {who} listening on {port}: {why}");
            write_frame(&mut s, &Answer::Refused(why)).await?;
            s.finish().await;
            return Ok(());
        }
        let ip: IpAddr = if lan {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        };
        let node = self.clone();
        let back = move || {
            let node = node.clone();
            let device = device.clone();
            async move { node.open_tunnel(&device, Open::Back { id }).await }
        };
        let serving: tokio::task::JoinHandle<()> = if port.udp {
            let socket = match UdpSocket::bind((ip, port.number)).await {
                Ok(u) => Arc::new(u),
                Err(e) => {
                    let why = format!("Port {port} is in use there ({e})");
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
            };
            tokio::spawn(udp_serve(socket, back))
        } else {
            let listener = match TcpListener::bind((ip, port.number)).await {
                Ok(l) => l,
                Err(e) => {
                    let why = format!("Port {port} is in use there ({e})");
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
            };
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let back = back.clone();
                    tokio::spawn(async move {
                        match back().await {
                            Ok(stream) => tcp_join(stream, tcp).await,
                            Err(e) => log::info!("tunnel: back: {e:#}"),
                        }
                    });
                }
            })
        };
        write_frame(&mut s, &Answer::Ok).await?;
        log::info!(
            "tunnel: {who}'s service on port {port} here{}",
            if lan { " (open to the network)" } else { "" }
        );
        // Until the forward ends (the stream closes), or the rules
        // no longer allow it.
        let mut sink = [0u8; 64];
        tokio::select! {
            _ = async { while matches!(s.read(&mut sink).await, Ok(n) if n > 0) {} } => {}
            _ = self.until_refused(&device_for_rules, port, true, false) => {}
        }
        serving.abort();
        log::info!("tunnel: {who}'s service on port {port} here: stopped");
        Ok(())
    }

    /// Answers [`Open::Back`]: a connection to a service this device shows
    /// on `device`.
    async fn answer_back(&self, mut s: Stream, device: &str, who: &str, id: u64) -> Result<()> {
        let found = self.tunnel.backs.locked().get(&id).cloned();
        let Some((owner, port)) = found.filter(|(d, _)| *d == device) else {
            write_frame(&mut s, &Answer::Refused("Invalid endpoint".into())).await?;
            s.finish().await;
            return Ok(());
        };
        let _ = owner;
        if port.udp {
            let socket = udp_local(port.number).await?;
            write_frame(&mut s, &Answer::Ok).await?;
            udp_flow(s, socket).await;
        } else {
            let (tcp, _known) = match self.connect_for(device, who, port.number).await {
                Ok(t) => t,
                Err(_) => {
                    let why = format!("Nothing is listening on port {port} here");
                    log::info!("tunnel: {who}: {why}");
                    write_frame(&mut s, &Answer::Refused(why)).await?;
                    s.finish().await;
                    return Ok(());
                }
            };
            write_frame(&mut s, &Answer::Ok).await?;
            tcp_join(s, tcp).await;
        }
        Ok(())
    }
}
