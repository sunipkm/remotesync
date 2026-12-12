//! One HTTPS listener for the API and the relay, so a server needs one
//! hostname, one port (443) and one certificate.
//!
//! Each connection is served by hyper as iroh-relay's `MaybeTlsStream`
//! (its WebSocket upgrade at `/relay` needs exactly that type); requests
//! for `/relay` go to the relay service, everything else to the API router.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh_relay::http::RELAY_RELATIVE_PATH;
use iroh_relay::server::http_server::{RelayService, RelayServiceWithNotify};
use iroh_relay::server::streams::MaybeTlsStream;
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

/// A client gets this long to finish its TLS handshake, and to send a
/// request's headers.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Handshakes in progress at once.
const MAX_HANDSHAKES: usize = 256;

/// Serves the API and the relay on `listener` (with TLS if `tls`) until
/// the process ends.
pub fn serve(
    listener: TcpListener,
    tls: Option<rustls::ServerConfig>,
    router: axum::Router,
    relay: RelayService,
) {
    let acceptor = tls.map(|mut cfg| {
        // WebSockets (the devices' API connection and the relay) upgrade
        // over HTTP/1.1.
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        TlsAcceptor::from(Arc::new(cfg))
    });
    let slots = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    tokio::spawn(async move {
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    log::debug!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let Ok(slot) = slots.clone().acquire_owned().await else {
                return;
            };
            let (acceptor, router, relay) = (acceptor.clone(), router.clone(), relay.clone());
            tokio::spawn(async move {
                let stream = match acceptor {
                    Some(a) => match tokio::time::timeout(HANDSHAKE_TIMEOUT, a.accept(tcp)).await {
                        Ok(Ok(s)) => MaybeTlsStream::Tls(s),
                        _ => return,
                    },
                    None => MaybeTlsStream::Plain(tcp),
                };
                drop(slot);
                if let Err(e) = connection(stream, peer, router, relay).await {
                    log::debug!("{peer}: {e}");
                }
            });
        }
    });
}

async fn connection(
    stream: MaybeTlsStream,
    peer: SocketAddr,
    router: axum::Router,
    relay: RelayService,
) -> Result<(), hyper::Error> {
    let relay = RelayServiceWithNotify::new(relay, Arc::new(Notify::new()));
    let service = hyper::service::service_fn(move |mut req: hyper::Request<Incoming>| {
        let (relay, router) = (relay.clone(), router.clone());
        async move {
            let resp = if req.uri().path().strip_prefix('/') == Some(RELAY_RELATIVE_PATH) {
                match hyper::service::Service::call(&relay, req).await {
                    Ok(r) => r.map(axum::body::Body::new),
                    Err(e) => {
                        log::debug!("relay request: {e}");
                        StatusCode::INTERNAL_SERVER_ERROR.into_response()
                    }
                }
            } else {
                req.extensions_mut().insert(ConnectInfo(peer));
                router.oneshot(req).await.unwrap_or_else(|e| match e {})
            };
            Ok::<_, std::convert::Infallible>(resp)
        }
    });
    hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HANDSHAKE_TIMEOUT)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await
}

/// The relay's latency probe.
pub async fn ping() -> Response {
    ([(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")], StatusCode::OK).into_response()
}

/// Captive-portal check: 204, echoing a well-formed challenge.
pub async fn no_content(headers: HeaderMap) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Some(c) = headers
        .get("x-iroh-challenge")
        .and_then(|v| v.to_str().ok())
        && !c.is_empty()
        && c.len() < 64
        && c.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && let Ok(v) = HeaderValue::from_str(&format!("response {c}"))
    {
        resp.headers_mut().insert("x-iroh-response", v);
    }
    resp
}
