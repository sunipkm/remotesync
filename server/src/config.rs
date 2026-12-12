//! Server configuration (`server.toml`).
//!
//! ```toml
//! # The address devices and browsers use for the API (through the
//! # Cloudflare Tunnel). GitHub's callback URL is <public_url>/v1/oauth/github.
//! public_url = "https://sync.example.org"
//! # Where the API listens; keep it on loopback and publish it with the tunnel.
//! listen = "127.0.0.1:8080"
//! database = "/var/lib/remotesync/server.db"
//! # Take the client address from CF-Connecting-IP (only for connections
//! # from loopback, i.e. from cloudflared).
//! behind_cloudflare = true
//! # The admin socket for `remotesync-server tui` (owner-only; default).
//! admin_socket = "/run/remotesync/admin.sock"
//!
//! [github]
//! client_id = "Iv1.0123456789abcdef"
//! client_secret_file = "/etc/remotesync/github-client-secret"
//! # Optional: only members of this organisation may sign in.
//! org = "my-lab"
//!
//! [relay]
//! # What devices connect to. Its DNS name must point straight at this
//! # host (not proxied by Cloudflare): QUIC address discovery uses it too.
//! url = "https://relay.example.org"
//! listen = "0.0.0.0:443"
//! cert = "/etc/letsencrypt/live/relay.example.org/fullchain.pem"
//! key = "/etc/letsencrypt/live/relay.example.org/privkey.pem"
//! # QUIC address discovery (UDP); needs cert/key. Omit to disable.
//! quic_listen = "0.0.0.0:7842"
//! # Per-device relay bandwidth cap, bytes/s (omit for none).
//! client_rate = 12500000
//! ```

use std::net::SocketAddr;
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
    pub github: Option<GitHub>,
    pub relay: Option<Relay>,
    #[serde(default)]
    pub limits: Limits,
    /// The admin socket `remotesync-server tui` attaches to (Unix only).
    #[serde(default = "default_admin_socket")]
    pub admin_socket: Option<PathBuf>,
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
    pub url: String,
    pub listen: SocketAddr,
    #[serde(default)]
    pub cert: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<PathBuf>,
    #[serde(default)]
    pub quic_listen: Option<SocketAddr>,
    #[serde(default)]
    pub client_rate: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Devices per account.
    pub devices_per_account: usize,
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
            connects_per_minute: 30,
            pending_logins: 200,
            messages_per_minute: 600,
        }
    }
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
        Ok(cfg)
    }

    pub fn check(&self) -> Result<()> {
        if !self.public_url.starts_with("https://") && !self.public_url.starts_with("http://") {
            bail!("public_url must be an http(s) URL");
        }
        if let Some(r) = &self.relay {
            if r.cert.is_some() != r.key.is_some() {
                bail!("relay: give both cert and key, or neither");
            }
            if r.quic_listen.is_some() && r.cert.is_none() {
                bail!("relay: quic_listen (address discovery) needs cert and key");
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
}
