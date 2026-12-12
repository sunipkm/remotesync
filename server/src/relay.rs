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

use remotesync_net::Locked;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use iroh_relay::server::{Access, AccessControl, ClientRateLimit, ClientRequest};
use remotesync_net::remote::hex;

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
                    .locked()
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
    /// Where the relay serves, when it has a listener of its own.
    pub addr: Option<SocketAddr>,
    /// iroh's server: the relay on its own listener, and/or QUIC address
    /// discovery.
    _server: Option<iroh_relay::server::Server>,
}

/// The relay served on the API's listener (see `web.rs`): iroh's relay
/// service, admitted by [`Gate`], and iroh's server for QUIC address
/// discovery only. `tls`: the API's certificate, which address discovery
/// uses too.
pub async fn embedded(
    app: &Arc<App>,
    cfg: &config::Relay,
    tls: Option<rustls::ServerConfig>,
) -> Result<(iroh_relay::server::http_server::RelayService, Running)> {
    use iroh_relay::server::http_server::RelayService;
    use iroh_relay::server::{QuicConfig, ServerConfig};

    let metrics = Arc::new(iroh_relay::server::Metrics::default());
    app.stats.set_relay(metrics.clone());
    let mut builder = RelayService::builder()
        .metrics(metrics)
        .access(Arc::new(Gate(Arc::downgrade(app))))
        .relay_urls(iroh_relay::server::RelayUrls::new([cfg.url.parse()?])?);
    if let Some(rate) = cfg.client_rate.and_then(std::num::NonZeroU32::new) {
        builder = builder.client_rx_ratelimit(ClientRateLimit::new(rate));
    }
    let service = builder.build()?;
    let _ = app.relay.set(service.clone());

    let server = match (cfg.quic_listen, tls) {
        (Some(bind), Some(t)) => {
            let mut qc = QuicConfig::new(bind);
            qc.server_config = Some(t);
            let mut sc = ServerConfig::default();
            sc.quic = Some(qc);
            let server = iroh_relay::server::Server::spawn(sc)
                .await
                .context("starting QUIC address discovery")?;
            if let Some(q) = server.quic_addr() {
                log::info!("QUIC address discovery on UDP {q}");
            }
            Some(server)
        }
        _ => None,
    };
    log::info!("relay at {}", cfg.url);
    Ok((
        service,
        Running {
            addr: None,
            _server: server,
        },
    ))
}

/// Runs iroh's relay server on a listener of its own (relay, latency
/// probes, and QUIC address discovery if configured) with admission
/// decided by [`Gate`].
pub async fn start(app: &Arc<App>, cfg: &config::Relay, listen: SocketAddr) -> Result<Running> {
    use iroh_relay::server::{CertConfig, QuicConfig, RelayConfig, ServerConfig, TlsConfig};

    let tls = match (&cfg.cert, &cfg.key) {
        (Some(c), Some(k)) => Some(crate::tls::server_config(c, k)?),
        _ => None,
    };
    // With a certificate the relay is served on `listen` over HTTPS; its
    // plain-HTTP side then only listens on loopback.
    let mut relay = match &tls {
        Some(t) => {
            let mut r = RelayConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
            r.tls = Some(TlsConfig::new(
                listen,
                CertConfig::Manual {
                    server_config: t.clone(),
                },
            ));
            r
        }
        None => RelayConfig::new(listen),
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
    app.stats.set_relay(server.metrics().server.clone());
    let addr = server
        .https_addr()
        .or(server.http_addr())
        .context("relay has no address")?;
    log::info!("relay on {addr} ({})", cfg.url);
    if let Some(q) = server.quic_addr() {
        log::info!("QUIC address discovery on UDP {q}");
    }
    Ok(Running {
        addr: Some(addr),
        _server: Some(server),
    })
}
