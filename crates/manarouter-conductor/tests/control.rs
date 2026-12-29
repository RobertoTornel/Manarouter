use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    Router,
};
use manarouter_conductor::{
    api::router,
    auth::{hash_password, PanelAuth},
    state::{AppState, ServeDirs, StateFiles},
};
use mr_core::config::Config;
use serde_json::{json, Value};
use tower::ServiceExt;

fn app(dir: &tempfile::TempDir, password: Option<&str>) -> Router {
    router(test_state(dir, password))
}

fn test_state(dir: &tempfile::TempDir, password: Option<&str>) -> AppState {
    let mut config = Config::default();
    config.control.password_hash = password.map(|p| hash_password(p).unwrap());
    let auth =
        PanelAuth::resolve("127.0.0.1", config.control.password_hash.clone(), false).unwrap();
    let path = dir.path();
    AppState::new(
        config,
        StateFiles {
            config_path: path.join("config.json"),
            snapshot_path: path.join("snapshot"),
            database_path: path.join("state.sqlite"),
            dirs: ServeDirs::default(),
        },
        auth,
        20900,
        20901,
    )
    .unwrap()
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    payload: Value,
    cookie: Option<&str>,
) -> (StatusCode, Value, Option<String>) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(payload.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let cookie = response.headers().get(header::SET_COOKIE).map(|value| {
        value
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    });
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (status, body, cookie)
}

#[tokio::test]
async fn panel_authentication_gates_admin_reads_and_logout_revokes_the_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&dir, Some("fixture dashboard password"));
    let (status, _, _) = send(&app, "GET", "/api/keys", Value::Null, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for (candidate, code) in [
        ("wrong", StatusCode::UNAUTHORIZED),
        ("fixture dashboard password", StatusCode::OK),
    ] {
        let (status, _, cookie) = send(
            &app,
            "POST",
            "/api/login",
            json!({"password": candidate}),
            None,
        )
        .await;
        assert_eq!(status, code);
        if let Some(cookie) = cookie {
            assert_eq!(
                send(&app, "GET", "/api/keys", Value::Null, Some(&cookie))
                    .await
                    .0,
                StatusCode::OK
            );
            assert!(
                send(&app, "POST", "/api/logout", Value::Null, Some(&cookie))
                    .await
                    .0
                    .is_success()
            );
            assert_eq!(
                send(&app, "GET", "/api/keys", Value::Null, Some(&cookie))
                    .await
                    .0,
                StatusCode::UNAUTHORIZED
            );
        } else {
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
    }
}

#[tokio::test]
async fn profile_updates_detect_stale_edits_and_key_listing_omits_secret_material() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&dir, None);
    let profiles = "/api/account-profiles";
    let created = send(
        &app,
        "PUT",
        profiles,
        json!({"previous": [], "profiles": [{"tag":"operator"}]}),
        None,
    )
    .await;
    assert_eq!(created.0, StatusCode::OK, "{}", created.1);
    let stale = send(
        &app,
        "PUT",
        profiles,
        json!({"previous": [], "profiles": []}),
        None,
    )
    .await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    let (status, created, _) = send(
        &app,
        "POST",
        "/api/keys",
        json!({"label":"fixture","owner":"operator"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(created["key"].as_str().unwrap().starts_with("mr-"));
    let (status, keys, _) = send(&app, "GET", "/api/keys", Value::Null, None).await;
    assert_eq!(status, StatusCode::OK);
    let key = keys["keys"][0].as_object().unwrap();
    assert_eq!(key["owner"], "operator");
    for field in ["key", "key_hash"] {
        assert!(!key.contains_key(field));
    }
}

#[tokio::test]
async fn colab_cancel_interrupts_completion_and_releases_the_callback_port() {
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        time::timeout,
    };

    const LOGIN: &str = "/api/gpu/lanes/colab/login";
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir, None);
    let vault = state.vault.clone();
    let app = router(state);
    timeout(Duration::from_secs(5), async {
        let start = || send(&app, "POST", LOGIN, json!({}), None);
        let (status, attempt, _) = start().await;
        assert_eq!(status, StatusCode::OK);
        let id = attempt["session_id"].as_str().unwrap();
        let authorize: axum::http::Uri = attempt["authorization_url"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let callback = mr_core::oauth::flow::parse_query(authorize.query().unwrap())
            .into_iter()
            .find(|(key, _)| key == "redirect_uri")
            .unwrap()
            .1;
        let callback_uri: axum::http::Uri = callback.parse().unwrap();
        let address = callback_uri.authority().unwrap().as_str();
        let complete_path = format!("{LOGIN}/complete");
        let cancel_path = format!("{LOGIN}?session_id={id}");
        let (completion, _) = tokio::join!(
            send(
                &app,
                "POST",
                &complete_path,
                json!({"session_id": id}),
                None
            ),
            async {
                let mut connection = TcpStream::connect(address).await.unwrap();
                connection
                    .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .await
                    .unwrap();
                let mut response = Vec::new();
                connection.read_to_end(&mut response).await.unwrap();
                assert!(response.starts_with(b"HTTP/1.1 404"));
                let cancelled = send(&app, "DELETE", &cancel_path, Value::Null, None).await;
                assert_eq!(cancelled.1["cancelled"], true);
                assert!(TcpStream::connect(address).await.is_err());
            },
        );
        assert!(!completion.0.is_success());
        assert!(completion.1["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cancelled"));

        let (status, retry, _) = start().await;
        assert_eq!(status, StatusCode::OK);
        let retry_id = retry["session_id"].as_str().unwrap();
        assert_ne!(retry_id, id);
        let stale_cancel = send(&app, "DELETE", &cancel_path, Value::Null, None).await;
        assert_eq!(stale_cancel.1["cancelled"], false);
        let rejected = send(
            &app,
            "POST",
            &format!("{LOGIN}/redirect"),
            json!({
                "session_id": retry_id,
                "url": format!("{callback}?code=fixture&state=belongs-to-another-attempt"),
            }),
            None,
        )
        .await;
        assert_eq!(rejected.0, StatusCode::BAD_REQUEST);
        let end = send(
            &app,
            "DELETE",
            &format!("{LOGIN}?session_id={retry_id}"),
            Value::Null,
            None,
        )
        .await;
        assert_eq!(end.1["cancelled"], true);
        let stored = vault.lock().await.get("colab:oauth").unwrap();
        assert!(stored.is_none());
    })
    .await
    .expect("Colab cancellation did not release its listener");
}

#[tokio::test]
async fn modal_api_and_proxy_credentials_are_stored_separately() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir, None);
    let vault = state.vault.clone();
    let app = router(state);
    let (status, body, _) = send(
        &app,
        "POST",
        "/api/gpu/apply",
        json!({
            "action": "create-account",
            "account": {
                "id": "test-modal", "platform": "modal", "workspace": "test-workspace",
                "token_id": "wk-fake", "token_secret": "ws-fake",
                "api_token_id": "ak-fake", "api_token_secret": "as-fake"
            }
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["account"]["has_credential"] == true && body["account"]["has_api_credential"] == true
    );
    assert!(!body.to_string().contains("-fake"));
    let vault = vault.lock().await;
    assert_eq!(
        vault.get("rental:test-modal").unwrap().as_deref(),
        Some("wk-fake.ws-fake")
    );
    assert_eq!(
        vault.get("rental:test-modal:api").unwrap().as_deref(),
        Some("ak-fake.as-fake")
    );
}

#[tokio::test]
async fn updating_colab_quota_project_preserves_the_saved_grant() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir, None);
    let vault = state.vault.clone();
    let app = router(state);
    let (created, _, _) = send(
        &app,
        "POST",
        "/api/gpu/apply",
        json!({
            "action": "create-account",
            "account": {
                "id": "test-colab",
                "platform": "colab",
                "oauth_grant": {
                    "access_token": "fixture-grant",
                    "refresh_token": "fixture-refresh",
                    "quota_project": "fixture-initial"
                }
            }
        }),
        None,
    )
    .await;
    assert_eq!(created, StatusCode::OK);
    let read = || async {
        let saved = vault.lock().await.get("colab:oauth").unwrap().unwrap();
        serde_json::from_str::<Value>(&saved).unwrap()
    };
    let mut expected = read().await;
    assert_eq!(expected["quota_project"], "fixture-initial");
    let (updated, body, _) = send(
        &app,
        "POST",
        "/api/gpu/apply",
        json!({
            "action": "update-account",
            "account": {"id": "test-colab", "oauth_grant": {"quota_project": "fixture-revised"}}
        }),
        None,
    )
    .await;
    assert_eq!(updated, StatusCode::OK);
    expected["quota_project"] = json!("fixture-revised");
    assert_eq!(read().await, expected);
    assert!(!body.to_string().contains("fixture-grant"));
    assert!(!body.to_string().contains("fixture-refresh"));
}

#[tokio::test]
async fn quota_display_update_preserves_the_latest_config() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&dir, None);
    let (status, mut config, _) = send(&app, "GET", "/api/config", Value::Null, None).await;
    assert_eq!(status, StatusCode::OK);
    config["quota"]["display"]["chunks"] = json!(17);
    config["relay"]["port"] = json!(21900);
    let (status, mut expected, _) = send(&app, "PUT", "/api/config", config, None).await;
    assert_eq!(status, StatusCode::OK, "{expected}");

    let (status, body, _) = send(
        &app,
        "PUT",
        "/api/config/quota/display",
        json!({"reset_on_load": true}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"reset_on_load": true}));

    expected["quota"]["display"]["reset_on_load"] = json!(true);
    let (status, actual, _) = send(&app, "GET", "/api/config", Value::Null, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(actual, expected);

    let stored: Config =
        serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap()).unwrap();
    assert!(stored.quota.display.reset_on_load);
    assert_eq!(stored.quota.display.chunks, 17);
    assert_eq!(stored.relay.port, 21900);
}

#[tokio::test]
async fn provider_rename_and_delete_cascade_across_combos_vault_and_store() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&dir, None);

    let (status, _, _) = send(
        &app,
        "POST",
        "/api/providers",
        json!({
            "id": "old-prov",
            "dialect": "open-ai",
            "base_url": "https://a.example/v1",
            "models": [{"id": "m1"}],
            "accounts": [{"id": "acc1", "secret": "secret-val-1"}]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send(
        &app,
        "POST",
        "/api/providers",
        json!({
            "id": "keep-prov",
            "dialect": "open-ai",
            "base_url": "https://b.example/v1",
            "models": [{"id": "m2"}],
            "accounts": [{"id": "acc2", "secret": "secret-val-2"}]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send(
        &app,
        "POST",
        "/api/combos",
        json!({
            "name": "combo-both",
            "steps": [
                {"provider": "old-prov", "model": "m1"},
                {"provider": "keep-prov", "model": "m2"}
            ]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send(
        &app,
        "POST",
        "/api/combos",
        json!({
            "name": "combo-only-old",
            "steps": [{"provider": "old-prov", "model": "m1"}]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, renamed, _) = send(
        &app,
        "PUT",
        "/api/providers/old-prov",
        json!({"id": "new-prov", "label": "Renamed Provider"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["id"], "new-prov");

    let (status, cfg, _) = send(&app, "GET", "/api/config", Value::Null, None).await;
    assert_eq!(status, StatusCode::OK);
    let combos = cfg["combos"].as_array().unwrap();
    let both = combos.iter().find(|c| c["name"] == "combo-both").unwrap();
    assert_eq!(both["steps"][0]["provider"], "new-prov");
    let only = combos
        .iter()
        .find(|c| c["name"] == "combo-only-old")
        .unwrap();
    assert_eq!(only["steps"][0]["provider"], "new-prov");

    let vault = mr_core::secret::Vault::open(dir.path()).unwrap();
    assert_eq!(
        vault
            .get("provider/new-prov/account/acc1")
            .unwrap()
            .as_deref(),
        Some("secret-val-1")
    );
    assert!(vault.get("provider/old-prov/account/acc1").unwrap().is_none());

    let (status, deleted, _) = send(&app, "DELETE", "/api/providers/new-prov", Value::Null, None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], "new-prov");
    assert_eq!(deleted["removed"]["dropped_steps"], 2);
    assert_eq!(deleted["removed"]["dropped_combos"], json!(["combo-only-old"]));

    let (status, cfg_after, _) = send(&app, "GET", "/api/config", Value::Null, None).await;
    assert_eq!(status, StatusCode::OK);
    let combos_after = cfg_after["combos"].as_array().unwrap();
    assert_eq!(combos_after.len(), 1);
    assert_eq!(combos_after[0]["name"], "combo-both");
    assert_eq!(combos_after[0]["steps"].as_array().unwrap().len(), 1);
    assert_eq!(combos_after[0]["steps"][0]["provider"], "keep-prov");
}
