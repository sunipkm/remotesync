//! Tests of the GitHub provider, on a stand-in for GitHub.

use super::*;
use axum::extract::Form;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use std::collections::HashMap;

/// A stand-in for GitHub: refresh token `r-good` renews to `fresh`;
/// tokens `good` and `fresh` are members, `gone` isn't, the rest are
/// rejected (401).
async fn fake_github() -> GitHub {
    async fn token(Form(f): Form<HashMap<String, String>>) -> axum::Json<serde_json::Value> {
        // The device flow: the device code says how it goes.
        if f.get("grant_type").map(String::as_str)
            == Some("urn:ietf:params:oauth:grant-type:device_code")
        {
            return axum::Json(match f.get("device_code").map(String::as_str) {
                Some("pending") => serde_json::json!({"error": "authorization_pending"}),
                Some("slow") => serde_json::json!({"error": "slow_down"}),
                Some("ok") => serde_json::json!({"access_token": "good"}),
                _ => serde_json::json!({"error": "access_denied"}),
            });
        }
        let ok = f.get("grant_type").map(String::as_str) == Some("refresh_token")
            && f.get("refresh_token").map(String::as_str) == Some("r-good")
            && f.get("client_secret").map(String::as_str) == Some("secret");
        axum::Json(if ok {
            serde_json::json!({"access_token": "fresh", "refresh_token": "r-next", "expires_in": 28800})
        } else {
            serde_json::json!({"error": "bad_refresh_token", "error_description": "The refresh token passed is incorrect or expired."})
        })
    }
    async fn membership(h: HeaderMap) -> (StatusCode, String) {
        match h.get("authorization").and_then(|v| v.to_str().ok()) {
            Some("Bearer good" | "Bearer fresh") => (
                StatusCode::OK,
                r#"{"state":"active","role":"admin"}"#.into(),
            ),
            Some("Bearer gone") => (StatusCode::NOT_FOUND, r#"{"message":"Not Found"}"#.into()),
            _ => (
                StatusCode::UNAUTHORIZED,
                r#"{"message":"Bad credentials"}"#.into(),
            ),
        }
    }
    async fn device_code() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({
            "device_code": "ok", "user_code": "WDJB-MJHT",
            "verification_uri": "https://github.com/login/device",
            "expires_in": 900, "interval": 5
        }))
    }
    async fn user(h: HeaderMap) -> axum::response::Response {
        use axum::response::IntoResponse;
        let ann = r#"{"id":7,"login":"ann","name":null}"#;
        // What GitHub says a classic token may do (a fine-grained one,
        // "fine", says nothing).
        let scopes = |s: &'static str| (StatusCode::OK, [("x-oauth-scopes", s)], ann);
        match h.get("authorization").and_then(|v| v.to_str().ok()) {
            Some("Bearer good" | "Bearer gone") => scopes("read:org, read:user").into_response(),
            Some("Bearer broad") => scopes("repo, read:org").into_response(),
            Some("Bearer fine") => (StatusCode::OK, ann).into_response(),
            _ => (StatusCode::UNAUTHORIZED, r#"{"message":"Bad credentials"}"#).into_response(),
        }
    }
    let router = axum::Router::new()
        .route("/login/device/code", post(device_code))
        .route("/user", get(user))
        .route("/login/oauth/access_token", post(token))
        .route("/user/memberships/orgs/lab", get(membership))
        .route(
            "/users/{login}",
            get(
                |axum::extract::Path(login): axum::extract::Path<String>,
                 h: axum::http::HeaderMap| async move {
                    let auth = h
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    match (auth, login.as_str()) {
                        ("", _) => (StatusCode::FORBIDDEN, "{}".to_string()),
                        ("Bearer good", "octo") => (
                            StatusCode::OK,
                            r#"{"id":583231,"login":"octocat","type":"User"}"#.into(),
                        ),
                        ("Bearer good", "lab") => (
                            StatusCode::OK,
                            r#"{"id":1,"login":"lab","type":"Organization"}"#.into(),
                        ),
                        ("Bearer good", _) => (StatusCode::NOT_FOUND, "{}".into()),
                        _ => (StatusCode::UNAUTHORIZED, "{}".into()),
                    }
                },
            ),
        )
        // Another organization, of which no one is a member.
        .route(
            "/user/memberships/orgs/other",
            get(|| async { (StatusCode::NOT_FOUND, r#"{"message":"Not Found"}"#) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    GitHub {
        client_id: "id".into(),
        client_secret: "secret".into(),
        orgs: std::sync::RwLock::new(vec![Org {
            id: 1,
            login: "lab".into(),
        }]),
        callback: String::new(),
        lookup_token: std::env::temp_dir().join(format!("rs-lookup-{}", rand_suffix())),
        http: reqwest::Client::new(),
        web: base.clone(),
        api: base,
    }
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    u64::from(std::process::id()) * 1000 + N.fetch_add(1, Ordering::Relaxed)
}

#[tokio::test]
async fn users_are_looked_up_with_the_first_token_that_works() {
    let gh = fake_github().await;
    // Without a token, the mock refuses (GitHub's hourly limit).
    assert!(gh.find_user("octo", None).await.is_err());
    // The account's token works.
    let u = gh.find_user("octo", Some("good")).await.unwrap().unwrap();
    assert_eq!((u.id, u.login.as_str()), (583231, "octocat"));
    // A rejected one falls back to the server's.
    assert!(gh.find_user("octo", Some("bad")).await.is_err());
    std::fs::write(&gh.lookup_token, "good\n").unwrap();
    assert!(gh.find_user("octo", Some("bad")).await.unwrap().is_some());
    // Unknown users and organizations are none.
    assert!(
        gh.find_user("nobody", Some("good"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(gh.find_user("lab", Some("good")).await.unwrap().is_none());
    let _ = std::fs::remove_file(&gh.lookup_token);
}

fn token(access: &str, refresh: Option<&str>, expires_in_ms: Option<i64>) -> GhToken {
    GhToken {
        access: access.into(),
        refresh: refresh.map(String::from),
        expires_ms: expires_in_ms.map(|d| crate::db::now_ms() + d),
    }
}

#[tokio::test]
async fn signs_in_with_a_code_or_a_token() {
    let gh = fake_github().await;
    let code = gh.device_start().await.unwrap();
    assert_eq!(code.user_code, "WDJB-MJHT");
    assert_eq!(code.device_code, "ok");
    assert!(matches!(
        gh.device_poll("pending").await.unwrap(),
        DevicePoll::Pending
    ));
    assert!(matches!(
        gh.device_poll("slow").await.unwrap(),
        DevicePoll::SlowDown
    ));
    let DevicePoll::Done(id) = gh.device_poll("ok").await.unwrap() else {
        panic!("not signed in");
    };
    assert_eq!(id.account.login, "ann");
    // Kept for the organisation's membership checks.
    assert_eq!(id.token.unwrap().access, "good");
    let e = gh.device_poll("no").await.err().unwrap();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");

    let id = gh.with_token("good").await.unwrap();
    assert_eq!(id.account.id, 7);
    let e = gh.with_token("gone").await.err().unwrap();
    assert!(format!("{e:#}").contains("not a member of lab"), "{e:#}");
    assert!(format!("{e:#}").contains("read:org"), "{e:#}");
    assert!(gh.with_token("nonsense").await.is_err());
    // Kept (an organisation is set): only a token that can just read.
    let e = gh.with_token("broad").await.err().unwrap();
    assert!(format!("{e:#}").contains("repo"), "{e:#}");
    assert!(gh.with_token("fine").await.is_err());
}

/// With two organizations, a member of one signs in (its owner role
/// read); one of neither is told, for each, why not.
#[tokio::test]
async fn any_organization_lets_one_sign_in() {
    let gh = fake_github().await;
    gh.set_orgs(vec![
        Org {
            id: 1,
            login: "lab".into(),
        },
        Org {
            id: 2,
            login: "other".into(),
        },
    ]);
    let id = gh.with_token("good").await.unwrap();
    assert_eq!(
        id.orgs,
        [OrgCheck {
            org: 1,
            membership: Membership::Member,
            owner: true,
        }]
    );
    assert!(id.token.is_some(), "kept for the re-checks");
    let e = format!("{:#}", gh.with_token("gone").await.err().unwrap());
    assert!(
        e.contains("not a member of lab") && e.contains("not a member of other"),
        "{e}"
    );
    // No organization: anyone, and no token kept.
    gh.set_orgs(vec![]);
    let id = gh.with_token("gone").await.unwrap();
    assert!(id.token.is_none() && id.orgs.is_empty());
}

/// A re-check of the one organization, `lab`: its finding.
async fn recheck_lab(gh: &GitHub, t: &GhToken) -> (Membership, Option<GhToken>) {
    let (checks, renewed) = gh.recheck_with(t).await;
    let [one] = <[OrgCheck; 1]>::try_from(checks).unwrap();
    (one.membership, renewed)
}

#[tokio::test]
async fn rechecks_renew_expiring_tokens_and_tell_bad_tokens_from_leaving() {
    let gh = fake_github().await;
    let hour = 3_600_000;

    // A lasting, valid token: a member, nothing renewed.
    assert_eq!(
        recheck_lab(&gh, &token("good", None, None)).await,
        (Membership::Member, None)
    );

    // Expired by the clock: renewed first, then checked with the new one.
    let (m, renewed) = recheck_lab(&gh, &token("stale", Some("r-good"), Some(-hour))).await;
    assert_eq!(m, Membership::Member);
    let renewed = renewed.unwrap();
    assert_eq!(
        (renewed.access.as_str(), renewed.refresh.as_deref()),
        ("fresh", Some("r-next"))
    );
    assert!(renewed.expires_ms.unwrap() > crate::db::now_ms() + 7 * hour);

    // Not due yet, but GitHub rejects it: renewed once, then a member.
    let (m, renewed) = recheck_lab(&gh, &token("revoked", Some("r-good"), Some(5 * hour))).await;
    assert_eq!(
        (m, renewed.map(|t| t.access)),
        (Membership::Member, Some("fresh".into()))
    );

    // Rejected and can't be renewed: a bad token, never "not a member".
    assert_eq!(
        recheck_lab(&gh, &token("revoked", None, None)).await,
        (Membership::BadToken, None)
    );
    assert_eq!(
        recheck_lab(&gh, &token("stale", Some("r-dead"), Some(-hour))).await,
        (Membership::BadToken, None)
    );

    // Actually gone from the organisation: still ends access.
    assert!(matches!(
        recheck_lab(&gh, &token("gone", None, None)).await,
        (Membership::NotMember(_), None)
    ));
}
