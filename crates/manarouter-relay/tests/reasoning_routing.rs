use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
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
use mr_core::dialect::{Capability, Dialect};
use mr_core::model::{Account, ModelEntry, Provider};
use mr_core::secret::Vault;
use mr_core::snapshot::RoutingSnapshot;
use mr_core::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct CapturedUpstream {
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn fake_freecode_messages(
    State(captured): State<CapturedUpstream>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).expect("upstream receives valid JSON");
    let wants_stream = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    captured.bodies.lock().unwrap().push(parsed);

    if wants_stream {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"gemini-neon\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"[freecode:neon-summary]\\n\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"[freecode:neon-summary]\\nChecking the route.\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done.\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(sse))
            .unwrap()
    } else {
        let reply = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "gemini-neon",
            "content": [
                {"type": "thinking", "thinking": "[freecode:neon-summary]\nChecking the route."},
                {"type": "text", "text": "Done."}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(reply.to_string()))
            .unwrap()
    }
}

async fn start_fake_upstream() -> (SocketAddr, CapturedUpstream) {
    let captured = CapturedUpstream::default();
    let app = Router::new()
        .route("/api/workspace/inference/v1/messages", post(fake_freecode_messages))
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, captured)
}

fn relay_for_freecode(upstream_addr: SocketAddr) -> Router {
    let mut config = Config::default();
    let mut provider = Provider::new(
        "freecode",
        Dialect::Freecode,
        format!("http://{upstream_addr}/api/workspace/inference/v1"),
    );
    provider.capabilities = vec![
        Capability::Chat,
        Capability::Messages,
        Capability::Reasoning,
    ];
    let entry: ModelEntry = serde_json::from_value(json!({"id": "gemini-neon"})).unwrap();
    provider.models.push(entry);
    let mut account = Account::new("test");
    account.secret_ref = Some("freecode-test".to_owned());
    provider.accounts.push(account);
    config.providers.push(provider);

    let mut vault = Vault::in_memory();
    vault.put("freecode-test", "synthetic-test-token").unwrap();

    let snapshot = RoutingSnapshot::compile(&config).unwrap();
    let upstream = Upstream::new(Duration::from_secs(10), 2).unwrap();
    let relay = Arc::new(RelayState::new(&config, snapshot, upstream));
    let store = Arc::new(Store::open_in_memory().unwrap());
    let state = AppState {
        relay,
        no_key_required: true,
        health: Arc::new(Health::new()),
        account_inflight: Arc::new(AccountInflight::default()),
        vault: Arc::new(vault),
        oauth_refreshers: Arc::new(std::collections::HashMap::new()),
        oauth_store: Arc::clone(&store),
        quota_store: Arc::clone(&store),
        quota: Arc::new(QuotaManager::new(Arc::clone(&store))),
        sticky_success: Arc::new(StickySuccess::default()),
        activity: Arc::new(ActivityLog::new()),
        kv_usage: Arc::new(AdmissionPool::new()),
        batch: BatchLane::inert(),
        jobs: Arc::new(JobLane::inert()),
        auto_start_rentals: false,
        waker: Arc::new(ModalWaker::new(std::env::temp_dir())),
        kaggle_waker: Arc::new(KaggleWaker::new()),
        rental_cooldown: RentalCooldownConfig {
            enabled: false,
            ..RentalCooldownConfig::default()
        },
        control_token: Arc::from("x".repeat(64)),
    };
    router(state)
}

async fn post_json(app: &Router, path: &str, body: Value) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45000))));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

#[tokio::test]
async fn freecode_reasoning_honors_direct_suffixes_client_effort_and_response_pruning() {
    let (addr, captured) = start_fake_upstream().await;
    let app = relay_for_freecode(addr);

    // 1. Direct `-low`, `-medium`, `-high`, `-none` suffixes on OpenAI `/v1/chat/completions`.
    for (model, expected_thinking, expected_min_max) in [
        ("freecode/gemini-neon-low", Some(1024u64), 8192u64),
        ("freecode/gemini-neon-medium", Some(10240), 14336),
        ("freecode/gemini-neon-high", Some(27904), 32000),
        ("freecode/gemini-neon-none", None, 8192),
    ] {
        let (status, raw) = post_json(
            &app,
            "/v1/chat/completions",
            json!({
                "model": model,
                "messages": [{"role": "user", "content": "Hello"}]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{model}: {}", String::from_utf8_lossy(&raw));
        let answer: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            answer["choices"][0]["message"]["reasoning_content"],
            "Checking the route."
        );
        assert_eq!(answer["choices"][0]["message"]["content"], "Done.");

        let sent = captured.bodies.lock().unwrap().pop().unwrap();
        assert_eq!(sent["model"], "gemini-neon");
        match expected_thinking {
            Some(budget) => {
                assert_eq!(sent["thinking"]["type"], "enabled", "{model}");
                assert_eq!(sent["thinking"]["budget_tokens"], budget, "{model}");
                assert!(sent["max_tokens"].as_u64().unwrap() >= expected_min_max, "{model}");
            }
            None => assert!(sent.get("thinking").is_none(), "{model}: {sent}"),
        }
    }

    // 2. Client `reasoning_effort` on OpenAI `/v1/chat/completions` overrides default level
    //    (including `none` -> `thinking: {type: "disabled"}` without budget splicing).
    let (status, _) = post_json(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "freecode/gemini-neon",
            "reasoning_effort": "low",
            "messages": [{"role": "user", "content": "Hello"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sent = captured.bodies.lock().unwrap().pop().unwrap();
    assert_eq!(sent["thinking"], json!({"type": "enabled", "budget_tokens": 1024}));

    let (status, _) = post_json(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "freecode/gemini-neon",
            "reasoning_effort": "none",
            "messages": [{"role": "user", "content": "Hello"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sent = captured.bodies.lock().unwrap().pop().unwrap();
    assert_eq!(sent["thinking"], json!({"type": "disabled"}));

    // 3. Streaming OpenAI `/v1/chat/completions` -> Freecode preserves cleaned `reasoning_content`.
    let (status, raw) = post_json(
        &app,
        "/v1/chat/completions",
        json!({
            "model": "freecode/gemini-neon-high",
            "stream": true,
            "messages": [{"role": "user", "content": "Hello"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sse = String::from_utf8(raw).unwrap();
    assert!(sse.contains("\"reasoning_content\":\"Checking the route.\""), "{sse}");
    assert!(!sse.contains("[freecode:neon-summary]"), "{sse}");
    assert!(sse.contains("\"content\":\"Done.\""), "{sse}");

    // 4. Streaming Anthropic `/v1/messages` -> Freecode prunes `[freecode:neon-summary]` while
    //    preserving Anthropic `event:` framing and direct `-low` suffix.
    let (status, raw) = post_json(
        &app,
        "/v1/messages",
        json!({
            "model": "freecode/gemini-neon-low",
            "max_tokens": 8192,
            "stream": true,
            "messages": [{"role": "user", "content": "Hello"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sent = captured.bodies.lock().unwrap().pop().unwrap();
    assert_eq!(sent["thinking"], json!({"type": "enabled", "budget_tokens": 1024}));
    let sse = String::from_utf8(raw).unwrap();
    assert!(sse.contains("event: content_block_delta\n"), "{sse}");
    assert!(sse.contains("\"thinking\":\"Checking the route.\""), "{sse}");
    assert!(!sse.contains("[freecode:neon-summary]"), "{sse}");
}

#[tokio::test]
async fn per_ip_rate_limits_and_cache_hit_reporting_end_to_end() {
    use mr_core::model::{ClientKey, KeyLimits};

    async fn fake_sealion_chat() -> Response {
        let reply = json!({
            "id": "chatcmpl_sealion",
            "object": "chat.completion",
            "model": "sea-lion-v4",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 600,
                "completion_tokens": 25,
                "prompt_cache_hit_tokens": 420
            }
        });
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(reply.to_string()))
            .unwrap()
    }

    async fn fake_freecode_cached_stream() -> Response {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_c\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"free\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":50,\"output_tokens\":0,\"cache_read_input_tokens\":900,\"cache_creation_input_tokens\":100}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cached\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12,\"cache_read_input_tokens\":0}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(sse))
            .unwrap()
    }

    let upstream_app = Router::new()
        .route("/sealion/v1/chat/completions", post(fake_sealion_chat))
        .route(
            "/freecode/api/workspace/inference/v1/messages",
            post(fake_freecode_cached_stream),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, upstream_app).await.unwrap();
    });

    let mut config = Config::default();

    let mut sealion = Provider::new("sea-lion", Dialect::OpenAi, format!("http://{addr}/sealion/v1"));
    sealion.capabilities = vec![Capability::Chat];
    sealion
        .models
        .push(serde_json::from_value(json!({"id": "sea-lion-v4"})).unwrap());
    let mut sl_acc = Account::new("sl-1");
    sl_acc.secret_ref = Some("sl-secret".to_owned());
    sealion.accounts.push(sl_acc);
    config.providers.push(sealion);

    let mut freecode = Provider::new(
        "freecode",
        Dialect::Freecode,
        format!("http://{addr}/freecode/api/workspace/inference/v1"),
    );
    freecode.capabilities = vec![Capability::Chat, Capability::Messages];
    freecode
        .models
        .push(serde_json::from_value(json!({"id": "free"})).unwrap());
    let mut fc_acc = Account::new("fc-1");
    fc_acc.secret_ref = Some("fc-secret".to_owned());
    freecode.accounts.push(fc_acc);
    config.providers.push(freecode);

    let plaintext = "mr-synthetic-test-key-for-rate-limit-check";
    let key_hash = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(plaintext.as_bytes()))
    };
    let key = ClientKey {
        id: mr_core::ids::ClientKeyId::from_raw("key-soggymug-test"),
        label: "soggymug-test".into(),
        owner: None,
        key_hash,
        prefix: Some("mr-synt".into()),
        enabled: true,
        allow_models: vec![],
        allow_routes: vec![],
        allow_combos: vec![],
        limit_requests: 0,
        limits: KeyLimits {
            rpm: 2,
            per_ip: true,
            ..KeyLimits::default()
        },
        note: None,
    };
    let key_id = key.id.to_string();
    config.client_keys.push(key);

    let mut vault = Vault::in_memory();
    vault.put("sl-secret", "synthetic-sl").unwrap();
    vault.put("fc-secret", "synthetic-fc").unwrap();

    let snapshot = RoutingSnapshot::compile(&config).unwrap();
    let upstream = Upstream::new(Duration::from_secs(10), 2).unwrap();
    let relay = Arc::new(RelayState::new(&config, snapshot, upstream));
    let store = Arc::new(Store::open_in_memory().unwrap());
    let state = AppState {
        relay,
        no_key_required: false,
        health: Arc::new(Health::new()),
        account_inflight: Arc::new(AccountInflight::default()),
        vault: Arc::new(vault),
        oauth_refreshers: Arc::new(std::collections::HashMap::new()),
        oauth_store: Arc::clone(&store),
        quota_store: Arc::clone(&store),
        quota: Arc::new(QuotaManager::new(Arc::clone(&store))),
        sticky_success: Arc::new(StickySuccess::default()),
        activity: Arc::new(ActivityLog::new()),
        kv_usage: Arc::new(AdmissionPool::new()),
        batch: BatchLane::inert(),
        jobs: Arc::new(JobLane::inert()),
        auto_start_rentals: false,
        waker: Arc::new(ModalWaker::new(std::env::temp_dir())),
        kaggle_waker: Arc::new(KaggleWaker::new()),
        rental_cooldown: RentalCooldownConfig {
            enabled: false,
            ..RentalCooldownConfig::default()
        },
        control_token: Arc::from("x".repeat(64)),
    };
    let app = router(state);

    let send_from = |peer: SocketAddr, xff: Option<&str>, body: Value| {
        let app = app.clone();
        let auth = format!("Bearer {plaintext}");
        let xff = xff.map(str::to_owned);
        async move {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, auth);
            if let Some(val) = xff {
                builder = builder.header("x-forwarded-for", val);
            }
            let mut req = builder.body(Body::from(body.to_string())).unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let retry_after = resp.headers().get(header::RETRY_AFTER).cloned();
            let bytes = to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec();
            (status, retry_after, bytes)
        }
    };

    let loopback = SocketAddr::from(([127, 0, 0, 1], 45001));

    // Request 1 from IP A -> sea-lion (verifies normalized cached_tokens in OpenAI response).
    let (s1, _, b1) = send_from(
        loopback,
        Some("10.0.0.1, 198.51.100.1"),
        json!({"model": "sea-lion/sea-lion-v4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(s1, StatusCode::OK, "{}", String::from_utf8_lossy(&b1));
    let v1: Value = serde_json::from_slice(&b1).unwrap();
    assert_eq!(v1["usage"]["prompt_tokens_details"]["cached_tokens"], 420);

    // Request 2 from IP A -> freecode streaming (verifies cache hits survive trailing 0 delta).
    let (s2, _, b2) = send_from(
        loopback,
        Some("198.51.100.1"),
        json!({"model": "freecode/free", "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(s2, StatusCode::OK, "{}", String::from_utf8_lossy(&b2));
    let sse = String::from_utf8(b2).unwrap();
    assert!(sse.contains("\"cached_tokens\":900"), "{sse}");

    // Request 3 from IP A (even with a spoofed leftmost XFF) exceeds 2 RPM -> 429 + Retry-After.
    let (s3, retry3, _) = send_from(
        loopback,
        Some("9.9.9.9, 198.51.100.1"),
        json!({"model": "sea-lion/sea-lion-v4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(s3, StatusCode::TOO_MANY_REQUESTS);
    assert!(retry3.is_some(), "expected Retry-After header on 429");

    // Request from IP B under the same key has its own independent 2 RPM bucket -> 200 OK.
    let (s4, _, _) = send_from(
        loopback,
        Some("198.51.100.2"),
        json!({"model": "sea-lion/sea-lion-v4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(s4, StatusCode::OK);

    // Direct non-proxy peer cannot bypass its per-IP bucket by spoofing X-Forwarded-For.
    let direct_peer = SocketAddr::from(([203, 0, 113, 5], 50000));
    let (d1, _, _) = send_from(
        direct_peer,
        Some("198.51.100.77"),
        json!({"model": "sea-lion/sea-lion-v4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    let (d2, _, _) = send_from(
        direct_peer,
        Some("198.51.100.88"),
        json!({"model": "sea-lion/sea-lion-v4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    let (d3, _, _) = send_from(
        direct_peer,
        Some("198.51.100.99"),
        json!({"model": "sea-lion/sea-lion-v4", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(d1, StatusCode::OK);
    assert_eq!(d2, StatusCode::OK);
    assert_eq!(d3, StatusCode::TOO_MANY_REQUESTS);

    // Verify usage ledger persisted both Sea-Lion (420) and Freecode (900) cache hits!
    let ledger = store.recent_key_usage(20, Some(&key_id)).unwrap();
    let cached_counts: Vec<Option<u64>> = ledger.iter().map(|r| r.cached_tokens).collect();
    assert!(
        cached_counts.contains(&Some(420)),
        "sea-lion cached_tokens missing from ledger: {cached_counts:?}"
    );
    assert!(
        cached_counts.contains(&Some(900)),
        "freecode cached_tokens missing from ledger: {cached_counts:?}"
    );
}
