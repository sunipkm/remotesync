//! The relay: iroh's relay service, embedded so that admission is decided
//! by this server's database and removed devices can be cut off at once.
//!
//! A device is admitted only if the relay handshake proves its key *and*
//! it presents the relay token of a live session of that same device. The
//! relay only ever sees end-to-end encrypted QUIC packets.
//!
//! Optionally also runs QUIC address discovery (UDP), which tells devices
//! their public address so hole punching can work. It needs a TLS
//! certificate for the relay's hostname, and must be reachable directly.

use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use iroh_relay::server::{Access, AccessControl, ClientRateLimit, ClientRequest};
use remotesync_net::remote::hex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::app::App;
use crate::config;

#[derive(Debug)]
struct Gate(Weak<App>);

impl AccessControl for Gate {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let Some(app) = self.0.upgrade() else {
            return Access::Deny { reason: None };
        };
        let key = hex(req.endpoint_id().as_bytes());
        let token = req.auth_token();
        let ok = token
            .as_ref()
            .is_some_and(|t| app.db.relay_allowed(&key, t).unwrap_or(false));
        if ok {
            if let Some(t) = token {
                app.admitted
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_default()
                    .insert(crate::db::hash_token(&t));
            }
            Access::Allow
        } else {
            log::debug!("relay: refused {}", &key[..8]);
            Access::Deny {
                reason: Some("not signed in".into()),
            }
        }
    }
}

pub struct Running {
    /// Where the relay serves (HTTPS if a certificate is configured).
    pub addr: SocketAddr,
    _server: iroh_relay::server::Server,
}

fn tls_config(cert: &std::path::Path, key: &std::path::Path) -> Result<rustls::ServerConfig> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("reading {}", cert.display()))?
        .collect::<Result<_, _>>()?;
    let key =
        PrivateKeyDer::from_pem_file(key).with_context(|| format!("reading {}", key.display()))?;
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?)
}

/// Runs iroh's relay server (relay, latency probes, and QUIC address
/// discovery if configured) with admission decided by [`Gate`].
pub async fn start(app: &Arc<App>, cfg: &config::Relay) -> Result<Running> {
    use iroh_relay::server::{CertConfig, QuicConfig, RelayConfig, ServerConfig, TlsConfig};

    let tls = match (&cfg.cert, &cfg.key) {
        (Some(c), Some(k)) => Some(tls_config(c, k)?),
        _ => None,
    };
    // With a certificate the relay is served on `listen` over HTTPS; its
    // plain-HTTP side then only listens on loopback.
    let mut relay = match &tls {
        Some(t) => {
            let mut r = RelayConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
            r.tls = Some(TlsConfig::new(
                cfg.listen,
                CertConfig::Manual {
                    server_config: t.clone(),
                },
            ));
            r
        }
        None => RelayConfig::new(cfg.listen),
    };
    relay.access = Arc::new(Gate(Arc::downgrade(app)));
    relay.relay_urls = Some(iroh_relay::server::RelayUrls::new([cfg.url.parse()?])?);
    if let Some(rate) = cfg.client_rate.and_then(std::num::NonZeroU32::new) {
        relay.limits.client_rx = Some(ClientRateLimit::new(rate));
    }

    let mut sc = ServerConfig::default();
    sc.relay = Some(relay);
    if let (Some(bind), Some(t)) = (cfg.quic_listen, tls) {
        let mut qc = QuicConfig::new(bind);
        qc.server_config = Some(t);
        sc.quic = Some(qc);
    }
    let server = iroh_relay::server::Server::spawn(sc)
        .await
        .context("starting the relay")?;
    if let Some(svc) = server.relay_service() {
        let _ = app.relay.set(svc.clone());
    }
    let addr = server
        .https_addr()
        .or(server.http_addr())
        .context("relay has no address")?;
    log::info!("relay on {addr} ({})", cfg.url);
    if let Some(q) = server.quic_addr() {
        log::info!("QUIC address discovery on UDP {q}");
    }
    Ok(Running {
        addr,
        _server: server,
    })
}
