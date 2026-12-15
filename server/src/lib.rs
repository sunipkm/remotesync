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
pub mod site;
pub mod stats;
pub mod tls;
#[cfg(unix)]
pub mod tui;
pub mod update;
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

/// This build's version, from the `server-v*` tags (see
/// build-support/commit.rs): `0.1.1` at a release, `0.1.2-dev.3+g4a29770`
/// after it.
pub const VERSION: &str = env!("REMOTESYNC_VERSION");
/// The commit this server was built from.
pub const COMMIT: &str = env!("REMOTESYNC_COMMIT");

/// What `--version`, the log and the admin screen say: the build and the
/// protocol, e.g. `0.1.1 (e149b2b) · protocol 1.1`.
pub fn version_text() -> String {
    format!(
        "{} · protocol {}",
        env!("REMOTESYNC_BUILD"),
        remotesync_coord::proto::PROTOCOL.current
    )
}

pub struct Running {
    pub app: Arc<App>,
    pub api_addr: SocketAddr,
    pub relay: Option<relay::Running>,
}

/// Starts the API, the relay (if configured) and the periodic membership
/// check. Returns once everything listens.
pub async fn start(app: Arc<App>) -> Result<Running> {
    for sock in std::mem::take(&mut *remotesync_net::Locked::locked(&app.punch)) {
        let at = sock.local_addr().ok();
        let served = sock
            .set_nonblocking(true)
            .and_then(|()| tokio::net::UdpSocket::from_std(sock));
        match served {
            Ok(s) => {
                log::info!(
                    "address responder on UDP {}",
                    at.map(|a| a.to_string()).unwrap_or_default()
                );
                tokio::spawn(remotesync_net::punch::serve_whoami(s));
            }
            Err(e) => log::warn!("address responder: {e}"),
        }
    }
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
        .route("/healthz", get(|| async { "ok" }))
        .route("/", get(landing))
        .route("/install", get(install))
        .route("/download/{kind}", get(download));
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
    stats::spawn_sampler(app.clone());
    update::spawn_checks(app.clone());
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
    log::info!("remotesync-server {}", version_text());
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
        None => page(StatusCode::NOT_FOUND, Page::Expired),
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
        return page(StatusCode::BAD_REQUEST, Page::Failed { why });
    };
    match app.login_callback(&state, &code).await {
        Ok(login) => page(StatusCode::OK, Page::SignedIn { login }),
        Err(app::LoginError::Expired) => page(StatusCode::NOT_FOUND, Page::Expired),
        Err(app::LoginError::Refused(why)) => page(StatusCode::FORBIDDEN, Page::Failed { why }),
    }
}

// ───────────────────────────── for people ─────────────────────────────

fn html(body: String) -> Response {
    secure(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response())
}

async fn landing(State(app): State<Arc<App>>) -> Response {
    html(app.site.landing(&app.cfg.public_url))
}

async fn install(State(app): State<Arc<App>>) -> Response {
    match app
        .site
        .install_script(app.cfg.public_url.trim_end_matches('/'))
    {
        Some(script) => secure(
            (
                [(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
                script,
            )
                .into_response(),
        ),
        None => (StatusCode::NOT_FOUND, "no installer on this server\n").into_response(),
    }
}

async fn download(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(kind): Path<String>,
) -> Response {
    // A lookup may ask GitHub: limited like sign-in links.
    if !app.allow_connect(app.client_ip(peer, &headers)) {
        return (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response();
    }
    let Some(kind) = site::Kind::parse(&kind) else {
        return (StatusCode::NOT_FOUND, "no such download\n").into_response();
    };
    match app.site.download_url(kind).await {
        Some(url) => secure(Redirect::temporary(&url).into_response()),
        None => (StatusCode::NOT_FOUND, "no downloads on this server\n").into_response(),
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

/// The pages a browser sees during sign-in (`page.html`): no scripts and
/// nothing loaded from elsewhere, light or dark as the system is.
enum Page {
    SignedIn { login: String },
    Expired,
    Failed { why: String },
}

fn page(status: StatusCode, p: Page) -> Response {
    let (tone, icon, title, body, hint) = match p {
        Page::SignedIn { login } => (
            "ok",
            "check",
            "You're signed in",
            format!(
                "Signed in as <b>@{}</b>. This device is now on your account.",
                escape(&login)
            ),
            "You can close this tab and go back to RemoteSync.",
        ),
        Page::Expired => (
            "bad",
            "clock",
            "This link has expired",
            "Sign-in links work once, for 15 minutes.".to_string(),
            "Start again from RemoteSync.",
        ),
        Page::Failed { why } => (
            "bad",
            "cross",
            "Sign-in didn't work",
            escape(&why),
            "Go back to RemoteSync to try again.",
        ),
    };
    let body = site::signin(tone, icon, title, hint, &body);
    secure(
        (
            status,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response(),
    )
}

use site::escape;

#[cfg(test)]
mod page_tests {
    use super::*;

    async fn html(p: Page) -> (StatusCode, String) {
        let r = page(StatusCode::OK, p);
        let status = r.status();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(b.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn sign_in_pages_fill_in_and_escape() {
        let (_, ok) = html(Page::SignedIn {
            login: "ann".into(),
        })
        .await;
        assert!(ok.contains("<b>@ann</b>") && ok.contains(r#"<main class="ok">"#));
        assert!(!ok.contains("{{"), "a placeholder was left");

        // Text from GitHub is shown, never run; and can't fill placeholders.
        let why = "<script>x</script> {{title}}".to_string();
        let (_, bad) = html(Page::Failed { why }).await;
        assert!(bad.contains("&lt;script&gt;x&lt;/script&gt; {{title}}"));
        assert!(!bad.contains("<script>"));
        assert!(bad.contains(r#"<main class="bad">"#));

        let (_, gone) = html(Page::Expired).await;
        assert!(gone.contains("This link has expired"));
        // The brand and the status icon, in the page itself.
        for p in [&ok, &bad, &gone] {
            assert_eq!(p.matches("<svg ").count(), 2);
        }
        // (The refused page shows "{{title}}" from GitHub's text, as text.)
        assert!(!ok.contains("{{") && !gone.contains("{{"));
    }
}
