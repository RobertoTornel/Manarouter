use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use manarouter_relay::activity::ActivityLog;
use manarouter_relay::batch::BatchLane;
use manarouter_relay::jobs::JobLane;
use manarouter_relay::kaggle_wake::KaggleWaker;
use manarouter_relay::kv_budget::AdmissionPool;
use manarouter_relay::modal_wake::ModalWaker;
use manarouter_relay::quota::QuotaManager;
use manarouter_relay::select::Health;
use manarouter_relay::server::{router, AppState};
use manarouter_relay::state::{AccountInflight, RelayState};
use manarouter_relay::sticky::StickySuccess;
use manarouter_relay::upstream::Upstream;
use mr_core::config::{Config, RentalCooldownConfig};
use mr_core::secret::Vault;
use mr_core::snapshot::RoutingSnapshot;
use mr_core::store::Store;
use tower::ServiceExt;

fn test_state(token: &str) -> AppState {
    let config = Config::default();
    let snapshot = RoutingSnapshot::compile(&config).unwrap();
    let upstream = Upstream::new(Duration::from_secs(30), 2).unwrap();
    let relay = Arc::new(RelayState::new(&config, snapshot, upstream));
    let store = Arc::new(Store::open_in_memory().unwrap());
    let kv_usage = Arc::new(AdmissionPool::new());
    AppState {
        relay,
        no_key_required: false,
        health: Arc::new(Health::new()),
        account_inflight: Arc::new(AccountInflight::default()),
        vault: Arc::new(Vault::in_memory()),
        oauth_refreshers: Arc::new(std::collections::HashMap::new()),
        oauth_store: Arc::clone(&store),
        quota_store: Arc::clone(&store),
        quota: Arc::new(QuotaManager::new(Arc::clone(&store))),
        sticky_success: Arc::new(StickySuccess::default()),
        activity: Arc::new(ActivityLog::new()),
        kv_usage,
        batch: BatchLane::inert(),
        jobs: Arc::new(JobLane::inert()),
        auto_start_rentals: false,
        waker: Arc::new(ModalWaker::new(std::env::temp_dir())),
        kaggle_waker: Arc::new(KaggleWaker::new()),
        rental_cooldown: RentalCooldownConfig {
            enabled: false,
            ..RentalCooldownConfig::default()
        },
        control_token: Arc::from(token),
    }
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    peer: SocketAddr,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header(mr_core::control_auth::HEADER, token);
    }
    let mut request = builder.body(Body::from(body.to_owned())).unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

#[tokio::test]
async fn control_endpoints_require_loopback_and_shared_token_before_body_parse() {
    let token = "b".repeat(64);
    let app = router(test_state(&token));
    let loopback = SocketAddr::from(([127, 0, 0, 1], 40001));
    let remote = SocketAddr::from(([192, 0, 2, 10], 40001));
    let wrong = "c".repeat(64);

    // Unauthenticated callers are refused before malformed JSON can be parsed.
    for (method, path) in [
        ("POST", "/control/probe"),
        ("POST", "/control/rental-death"),
    ] {
        let (status, body) = send(&app, method, path, loopback, None, "{not json").await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let (status, body) = send(&app, method, path, loopback, Some(&wrong), "{not json").await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let (status, body) = send(&app, method, path, remote, Some(&token), "{not json").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }

    // A matching token in the query string does not authenticate; only the header does.
    let query_path = format!(
        "/control/activity?{}={token}",
        mr_core::control_auth::HEADER
    );
    let (status, _) = send(&app, "GET", &query_path, loopback, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send(&app, "GET", "/control/activity", loopback, None, "").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (status, body) = send(&app, "GET", "/control/activity", loopback, Some(&token), "").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(payload
        .get("entries")
        .is_some_and(serde_json::Value::is_array));
    assert!(payload.get("cooldowns").is_some());

    // Authenticated requests reach body parsing (400 for malformed JSON), not the auth refusal.
    for (method, path) in [
        ("POST", "/control/probe"),
        ("POST", "/control/rental-death"),
    ] {
        let (status, body) = send(&app, method, path, loopback, Some(&token), "{not json").await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }

    // A valid authenticated rental-death request reaches the handler.
    let (status, body) = send(
        &app,
        "POST",
        "/control/rental-death",
        loopback,
        Some(&token),
        r#"{"platform":"kaggle"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["parked"], false);
}
