//! Server configuration (`server.toml`). Every setting is explained in
//! `packaging/server/server.example.toml`; `remotesync-server setup` writes
//! one (see `setup::render_config`).

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub public_url: String,
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    pub database: PathBuf,
    #[serde(default)]
    pub behind_cloudflare: bool,
    /// TLS certificate and key for the API (PEM). Without them the API
    /// speaks plain HTTP, for use behind a proxy or tunnel on loopback.
    #[serde(default)]
    pub cert: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<PathBuf>,
    pub github: Option<GitHub>,
    pub relay: Option<Relay>,
    #[serde(default)]
    pub limits: Limits,
    /// The admin socket `remotesync-server tui` attaches to (Unix only).
    #[serde(default = "default_admin_socket")]
    pub admin_socket: Option<PathBuf>,
    /// The GitHub repository ("owner/repo") whose latest release the
    /// landing page and `/install` offer; "" for none.
    #[serde(default = "default_releases")]
    pub releases: String,
}

fn default_releases() -> String {
    "sunipkm/remotesync".into()
}

fn default_admin_socket() -> Option<PathBuf> {
    Some(crate::admin::DEFAULT_SOCKET.into())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHub {
    pub client_id: String,
    pub client_secret_file: PathBuf,
    #[serde(default)]
    pub org: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relay {
    /// What devices connect to. With `listen` unset, the relay is served on
    /// the API's own listener (at `/relay`), so this is the same origin as
    /// `public_url` (without its path).
    pub url: String,
    /// A listener of its own (with its own `cert`/`key`), instead of the
    /// API's: for an API behind a proxy, since the relay must be reached
    /// directly.
    #[serde(default)]
    pub listen: Option<SocketAddr>,
    #[serde(default)]
    pub cert: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<PathBuf>,
    #[serde(default)]
    pub quic_listen: Option<SocketAddr>,
    #[serde(default)]
    pub client_rate: Option<u32>,
    /// The address responder for devices' own punched paths (see
    /// `remotesync_net::punch`): two UDP addresses, so a device can tell
    /// whether its router changes ports per destination. Unset: UDP 3478
    /// and 3479; `[]` turns it off.
    #[serde(default)]
    pub punch_listen: Option<Vec<SocketAddr>>,
}

impl Relay {
    pub fn punch_addrs(&self) -> Vec<SocketAddr> {
        self.punch_listen.clone().unwrap_or_else(|| {
            PUNCH_PORTS
                .iter()
                .map(|&p| SocketAddr::from((Ipv6Addr::UNSPECIFIED, p)))
                .collect()
        })
    }
}

/// The address responder's default UDP ports.
pub const PUNCH_PORTS: [u16; 2] = [3478, 3479];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Devices per account.
    pub devices_per_account: usize,
    /// Devices per service account (instruments add up).
    pub devices_per_service: usize,
    /// New WebSocket connections per client address per minute.
    pub connects_per_minute: u32,
    /// Sign-ins waiting for the browser, server-wide.
    pub pending_logins: usize,
    /// Messages per connection per minute.
    pub messages_per_minute: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            devices_per_account: 32,
            devices_per_service: 1000,
            connects_per_minute: 30,
            pending_logins: 200,
            messages_per_minute: 600,
        }
    }
}

/// A socket on `addr`. On `[::]` it takes IPv4 too (dual stack), whatever
/// the system's default.
fn socket(addr: SocketAddr, ty: socket2::Type) -> std::io::Result<socket2::Socket> {
    let s = socket2::Socket::new(socket2::Domain::for_address(addr), ty, None)?;
    if addr.is_ipv6() {
        s.set_only_v6(false)?;
    }
    if ty == socket2::Type::STREAM {
        s.set_reuse_address(true)?;
    }
    s.bind(&addr.into())?;
    Ok(s)
}

pub fn bind_udp(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    socket(addr, socket2::Type::DGRAM).map(Into::into)
}

pub fn bind_tcp(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let s = socket(addr, socket2::Type::STREAM)?;
    s.listen(1024)?;
    s.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(s.into())
}

/// Whether this host can listen on IPv6 (it may be disabled entirely).
pub fn ipv6_available() -> bool {
    std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).is_ok()
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8080))
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.check()?;
        Ok(cfg.fit_to_host(ipv6_available()))
    }

    /// Listeners on every IPv6 address (`[::]`, which also takes IPv4)
    /// fall back to every IPv4 address when this host has no IPv6.
    pub fn fit_to_host(mut self, ipv6: bool) -> Config {
        if ipv6 {
            return self;
        }
        let fit = |a: &mut SocketAddr| {
            if a.ip() == Ipv6Addr::UNSPECIFIED {
                *a = SocketAddr::from((Ipv4Addr::UNSPECIFIED, a.port()));
            }
        };
        fit(&mut self.listen);
        if let Some(r) = &mut self.relay {
            r.listen.iter_mut().for_each(fit);
            r.quic_listen.iter_mut().for_each(fit);
            let mut punch = r.punch_addrs();
            punch.iter_mut().for_each(fit);
            r.punch_listen = Some(punch);
        }
        self
    }

    pub fn check(&self) -> Result<()> {
        if !self.public_url.starts_with("https://") && !self.public_url.starts_with("http://") {
            bail!("public_url must be an http(s) URL");
        }
        if self.cert.is_some() != self.key.is_some() {
            bail!("give both cert and key for the API, or neither");
        }
        let repo_ok = |s: &str| {
            let mut parts = s.split('/');
            let ok = |p: Option<&str>| {
                p.is_some_and(|p| {
                    !p.is_empty()
                        && p.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
                })
            };
            ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
        };
        if !self.releases.is_empty() && !repo_ok(&self.releases) {
            bail!("releases must be a GitHub repository, owner/repo (or \"\" for none)");
        }
        if let Some(r) = &self.relay {
            if r.cert.is_some() != r.key.is_some() {
                bail!("relay: give both cert and key, or neither");
            }
            let has_cert = if r.listen.is_some() {
                r.cert.is_some()
            } else {
                self.cert.is_some()
            };
            if r.quic_listen.is_some() && !has_cert {
                bail!("relay: quic_listen (address discovery) needs a certificate");
            }
        }
        Ok(())
    }

    pub fn callback_url(&self) -> String {
        format!("{}/v1/oauth/github", self.public_url.trim_end_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn example_config_parses() {
        let text = include_str!("../../packaging/server/server.example.toml");
        let cfg: super::Config = toml::from_str(text).unwrap();
        cfg.check().unwrap();
        assert_eq!(
            cfg.callback_url(),
            "https://sync.example.org/v1/oauth/github"
        );
        assert_eq!(cfg.relay.unwrap().quic_listen.unwrap().port(), 7842);
    }

    /// `[::]` listeners stay on IPv6 (and IPv4) where the host has IPv6,
    /// and become IPv4 listeners where it hasn't; specific addresses stay.
    #[test]
    fn listeners_fit_the_host() {
        let text = include_str!("../../packaging/server/server.example.toml");
        let cfg: super::Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.listen.to_string(), "[::]:443");
        let with = cfg.clone().fit_to_host(true);
        assert_eq!(with.listen.to_string(), "[::]:443");
        let without = cfg.fit_to_host(false);
        assert_eq!(without.listen.to_string(), "0.0.0.0:443");
        let r = without.relay.unwrap();
        assert_eq!(r.quic_listen.unwrap().to_string(), "0.0.0.0:7842");
        assert_eq!(
            r.punch_addrs()
                .iter()
                .map(|a| a.to_string())
                .collect::<Vec<_>>(),
            ["0.0.0.0:3478", "0.0.0.0:3479"]
        );
        let mut local: super::Config = toml::from_str(text).unwrap();
        local.listen = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(
            local.fit_to_host(false).listen.to_string(),
            "127.0.0.1:8080"
        );
    }

    /// A listener on `[::]` takes IPv4 connections too.
    #[tokio::test]
    async fn a_dual_stack_listener_takes_ipv4() {
        if !super::ipv6_available() {
            return;
        }
        let tcp = super::bind_tcp("[::]:0".parse().unwrap()).unwrap();
        let port = tcp.local_addr().unwrap().port();
        let (c, a) = tokio::join!(
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
            tcp.accept()
        );
        c.unwrap();
        let peer = a.unwrap().1;
        assert_eq!(peer.ip().to_canonical().to_string(), "127.0.0.1");
        let udp = super::bind_udp("[::]:0".parse().unwrap()).unwrap();
        let port = udp.local_addr().unwrap().port();
        let me = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        me.send_to(b"hi", ("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 2];
        let (_, from) = udp.recv_from(&mut buf).unwrap();
        assert_eq!(from.ip().to_canonical(), me.local_addr().unwrap().ip());
    }
}
