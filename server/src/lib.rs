//! RemoteSync's coordination server and relay. See `docs/DESIGN.md` and
//! the README's "Running the server" section.

pub mod admin;
pub mod app;
pub mod auth;
pub mod config;
pub mod db;
pub mod logbuf;
pub mod relay;
#[cfg(unix)]
pub mod setup;
pub mod tls;
#[cfg(unix)]
pub mod tui;
pub mod web;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use serde::Deserialize;

pub use app::App;

pub struct Running {
    pub app: Arc<App>,
    pub api_addr: SocketAddr,
    pub relay: Option<relay::Running>,
}

/// Starts the API, the relay (if configured) and the periodic membership
/// check. Returns once everything listens.
pub async fn start(app: Arc<App>) -> Result<Running> {
    let api_tls = match (&app.cfg.cert, &app.cfg.key) {
        (Some(cert), Some(key)) => Some(tls::server_config(cert, key)?),
        _ => None,
    };
    // The relay on the API's own listener (one port, one certificate), or
    // on a listener of its own.
    let (embedded, relay) = match app.cfg.relay.clone() {
        Some(r) => match r.listen {
            Some(listen) => (None, Some(relay::start(&app, &r, listen).await?)),
            None => {
                let (svc, running) = relay::embedded(&app, &r, api_tls.clone()).await?;
                (Some(svc), Some(running))
            }
        },
        None => (None, None),
    };
    let mut router = axum::Router::new()
        .route("/v1/ws", get(ws))
        .route("/v1/login/{state}", get(login))
        .route("/v1/oauth/github", get(callback))
        .route("/healthz", get(|| async { "ok" }));
    if embedded.is_some() {
        router = router
            .route("/ping", get(web::ping))
            .route("/generate_204", get(web::no_content));
    }
    let router = router.with_state(app.clone());
    let listener = tokio::net::TcpListener::bind(app.cfg.listen)
        .await
        .with_context(|| format!("binding {}", app.cfg.listen))?;
    let api_addr = listener.local_addr()?;
    if let Some(relay) = embedded {
        web::serve(listener, api_tls, router, relay);
    } else {
        serve_api(listener, api_tls, router);
    }
    // The admin commands edit the database from another process; apply
    // what they did within a fraction of a second.
    {
        let app = Arc::downgrade(&app);
        tokio::spawn(async move {
            let mut seen = None;
            let mut last = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let Some(app) = app.upgrade() else { return };
                // A change committed by another process, or, as a backstop
                // where that isn't seen, every 10 s regardless.
                let changed = match app.db.data_version() {
                    Ok(v) => {
                        let changed = seen.is_some_and(|s| s != v);
                        seen = Some(v);
                        changed
                    }
                    Err(e) => {
                        log::warn!("database: {e:#}");
                        false
                    }
                };
                if changed || last.elapsed() >= Duration::from_secs(10) {
                    last = tokio::time::Instant::now();
                    if let Err(e) = app.reconcile() {
                        log::warn!("applying database changes: {e:#}");
                    }
                }
            }
        });
    }
    if app.provider.org().is_some() {
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                app.recheck_members(Duration::from_secs(6 * 3600)).await;
            }
        });
    }
    #[cfg(unix)]
    if let Some(path) = &app.cfg.admin_socket {
        admin::listen(&app, path).await?;
    }
    log::info!("API on {api_addr} ({})", app.cfg.public_url);
    Ok(Running {
        app,
        api_addr,
        relay,
    })
}

/// The API alone (the relay has a listener of its own).
fn serve_api(
    listener: tokio::net::TcpListener,
    tls: Option<rustls::ServerConfig>,
    router: axum::Router,
) {
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    match tls {
        Some(cfg) => {
            use axum::serve::ListenerExt;
            let Ok(tls) = tls::Listener::new(listener, cfg) else {
                log::error!("API listener lost its address");
                return;
            };
            // (Wrapped so axum passes the client address through.)
            let tls = tls.tap_io(|_| ());
            tokio::spawn(async move {
                if let Err(e) = axum::serve(tls, service).await {
                    log::error!("API server stopped: {e}");
                }
            });
        }
        None => {
            tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, service).await {
                    log::error!("API server stopped: {e}");
                }
            });
        }
    }
}

async fn ws(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let ip = app.client_ip(peer, &headers);
    if !app.allow_connect(ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response();
    }
    upgrade
        .max_message_size(remotesync_coord::proto::MAX_FRAME)
        .on_upgrade(move |socket| app.serve_socket(socket, ip))
}

async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(state): Path<String>,
) -> Response {
    if !app.allow_connect(app.client_ip(peer, &headers)) {
        return (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response();
    }
    match app.login_redirect(&state) {
        Some(url) => secure(Redirect::to(&url).into_response()),
        None => page(
            StatusCode::NOT_FOUND,
            "This sign-in link has expired or was already used. Start again from the app.",
        ),
    }
}

#[derive(Deserialize)]
struct Callback {
    state: Option<String>,
    code: Option<String>,
    error_description: Option<String>,
}

async fn callback(State(app): State<Arc<App>>, Query(q): Query<Callback>) -> Response {
    let (Some(state), Some(code)) = (q.state, q.code) else {
        let why = q
            .error_description
            .unwrap_or_else(|| "missing parameters".into());
        return page(StatusCode::BAD_REQUEST, &format!("Sign-in failed: {why}"));
    };
    match app.login_callback(&state, &code).await {
        Ok(msg) => page(StatusCode::OK, &msg),
        Err(msg) => page(StatusCode::FORBIDDEN, &msg),
    }
}

fn secure(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    r
}

fn page(status: StatusCode, text: &str) -> Response {
    let body = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <title>RemoteSync</title><body style='font:16px system-ui;max-width:32em;margin:4em auto;padding:0 1em'>\
         <h1 style='font-size:1.3em'>RemoteSync</h1><p>{}</p></body>",
        escape(text)
    );
    secure(
        (
            status,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response(),
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
