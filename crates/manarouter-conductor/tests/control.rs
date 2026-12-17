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
    let mut config = Config::default();
    config.control.password_hash = password.map(|p| hash_password(p).unwrap());
    let auth =
        PanelAuth::resolve("127.0.0.1", config.control.password_hash.clone(), false).unwrap();
    let path = dir.path();
    router(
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
        .unwrap(),
    )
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
