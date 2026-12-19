use std::{fs, path::Path};

use mr_core::{
    config::Config,
    file_signature::FileSignature,
    model::ModelEntry,
    pricing::apply_reference_price,
    secret::Vault,
    snapshot::{Resolution, RoutingSnapshot, SnapshotHandle},
};
use serde_json::{json, Value};

fn catalog() -> Value {
    json!({
        "providers": [{
            "id": "local", "base_url": "http://127.0.0.1:1", "dialect": "open-ai",
            "auth": {"type": "bearer"}, "proxy": "provider",
            "models": [{"id": "public"}, {"id": "hidden", "hidden": true}],
            "accounts": [{"id": "fixture", "label": " Agent "}]
        }],
        "people": [{"tag": "operator", "aliases": ["agent"], "proxy": "home"}],
        "proxies": [
            {"id": "provider", "url": "http://127.0.0.1:2"},
            {"id": "home", "url": "http://127.0.0.1:3"},
            {"id": "disabled", "url": "http://127.0.0.1:4", "enabled": false}
        ],
        "combos": [{"id": "work", "name": "work", "steps": [{"provider": "local", "model": "public"}]}]
    })
}

fn config(document: Value) -> Config {
    Config::from_json(&document.to_string(), Path::new("fixture.json")).unwrap()
}

#[test]
fn config_and_snapshot_round_trip_public_routes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let loaded = config(catalog());
    loaded.save(&path).unwrap();
    let snapshot = RoutingSnapshot::compile(&Config::load(path).unwrap()).unwrap();
    let bytes = snapshot.encode().unwrap();
    let restored = RoutingSnapshot::decode(&bytes).unwrap();
    assert_eq!(restored.digest(), loaded.routing_digest());
    assert!(matches!(restored.resolve("work"), Resolution::Combo { .. }));
    assert!(matches!(
        restored.resolve("local/public"),
        Resolution::Direct { .. }
    ));
    for model in ["local/hidden", "unknown/public", "local/absent"] {
        assert!(
            matches!(restored.resolve(model), Resolution::NotFound { .. }),
            "{model}"
        );
    }
    let handle = SnapshotHandle::new(restored);
    let broken = dir.path().join("broken.snapshot");
    fs::write(&broken, &bytes[..bytes.len() / 2]).unwrap();
    assert!(handle.reload_from(&broken).is_err());
    assert_eq!(handle.current().digest(), snapshot.digest());
}

#[test]
fn ownership_and_proxy_precedence_keep_disabled_assignments_visible() {
    for (owner, override_proxy, expected_owner, assigned, enabled) in [
        (None, None, Some("operator"), "home", true),
        (Some(""), None, None, "provider", true),
        (None, Some("disabled"), Some("operator"), "disabled", false),
        (Some(""), Some("home"), None, "home", true),
    ] {
        let mut document = catalog();
        document["providers"][0]["accounts"][0]["owner"] = json!(owner);
        document["providers"][0]["accounts"][0]["proxy"] = json!(override_proxy);
        let config = config(document);
        let provider = config.provider("local").unwrap();
        let account = &provider.accounts[0];
        assert_eq!(
            config.person_for_account(account).map(|p| p.tag.as_str()),
            expected_owner
        );
        assert_eq!(
            config.assigned_proxy(provider, Some(account)),
            Some(assigned)
        );
        assert_eq!(
            config.effective_proxy(provider, Some(account)).is_some(),
            enabled
        );
    }
}

#[test]
fn pricing_alias_keeps_manual_overrides() {
    let mut model: ModelEntry = serde_json::from_value(json!({
        "id": "nickname", "pricing_model": "z-ai/glm-5.3-flash"
    }))
    .unwrap();
    assert!(apply_reference_price("local", &mut model));
    let mut manual: ModelEntry = serde_json::from_value(json!({
        "id": "nickname", "pricing_model": "z-ai/glm-5.3-flash",
        "pricing": {"source": "manual", "input_per_mtok": 0.125}
    }))
    .unwrap();
    assert!(!apply_reference_price("local", &mut manual));
    assert_eq!(
        serde_json::to_value(manual).unwrap()["pricing"]["input_per_mtok"],
        0.125
    );
}

#[cfg(unix)]
#[test]
fn atomic_replacement_is_visible_even_with_equal_length_and_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let candidate = dir.path().join("candidate");
    fs::write(&path, "old").unwrap();
    let before = FileSignature::read(&path).unwrap();
    fs::write(&candidate, "new").unwrap();
    fs::File::open(&candidate)
        .unwrap()
        .set_modified(fs::metadata(&path).unwrap().modified().unwrap())
        .unwrap();
    fs::rename(candidate, &path).unwrap();
    assert_ne!(FileSignature::read(&path), Some(before));
}

#[cfg(unix)]
#[test]
fn vault_merges_concurrent_writes_and_guards_key_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = Vault::open(dir.path()).unwrap();
    let mut second = Vault::open(dir.path()).unwrap();
    first.put("acct/a", "fixture α").unwrap();
    second.put("acct/b", "fixture β").unwrap();
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            ready.wait();
            first.flush().unwrap();
        });
        ready.wait();
        second.flush().unwrap();
        worker.join().unwrap();
    });
    let text = fs::read_to_string(dir.path().join("vault.enc")).unwrap();
    assert!(!text.contains("fixture"));
    assert_eq!(first.get("acct/b").unwrap().as_deref(), Some("fixture β"));
    first.rekey(&[81; 32]).unwrap();
    assert!(second.put_and_flush("acct/b", "stale").is_err());
    let fresh = Vault::open(dir.path()).unwrap();
    assert_eq!(fresh.get("acct/a").unwrap().as_deref(), Some("fixture α"));
    assert_eq!(fresh.get("acct/b").unwrap().as_deref(), Some("fixture β"));
}

#[test]
fn spend_windows_keep_accounts_and_models_separate_after_reopen() {
    use mr_core::{
        ids::Millis,
        store::{AccountSpendRecord, Store},
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let store = Store::open(&path).unwrap();
    for (account, when, model) in [
        ("primary", 100, "old"),
        ("primary", 200, "new"),
        ("other", 210, "new"),
    ] {
        store
            .record_account_spend(
                &AccountSpendRecord::new("local", account.into(), Millis(when))
                    .with_model(Some(model.into()))
                    .with_tokens(Some(7), Some(3)),
            )
            .unwrap();
    }
    drop(store);
    let restored = Store::open(&path).unwrap();
    let events = restored.account_spend_since("primary", 150).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].model.as_deref(), Some("new"));
    assert_eq!(events[0].at_ms, 200);
    assert_eq!(
        (events[0].input_tokens, events[0].output_tokens),
        (Some(7), Some(3))
    );
}

#[test]
fn oauth_refusals_distinguish_relogin_from_retry() {
    use mr_core::oauth::refresh::{classify_token_endpoint, FailureClass};
    for (status, code, expected) in [
        (400, Some("invalid_grant"), FailureClass::Permanent),
        (401, None, FailureClass::Permanent),
        (400, Some("authorization_pending"), FailureClass::Transient),
        (429, Some("slow_down"), FailureClass::Transient),
        (503, None, FailureClass::Transient),
    ] {
        assert_eq!(
            classify_token_endpoint(status, code),
            expected,
            "{status} {code:?}"
        );
    }
}

#[test]
fn gpu_sizing_aligns_the_pool_and_refuses_an_impossible_deployment() {
    use mr_core::gpu::sizing::{size_deployment, SizingRequest};
    let mut request: SizingRequest = serde_json::from_value(json!({
        "gpu_id": "L40S", "vram_bytes": 1024, "gpu_memory_utilization": 1.0,
        "max_model_len": 32, "max_num_seqs": 2, "kv_cache_dtype": "auto",
        "weights_bytes": 100, "overhead_bytes": 128, "kv_bytes_per_token": 8, "block_size": 16
    }))
    .unwrap();
    let result = size_deployment(&request);
    assert_eq!(result.kv_pool_tokens, Some(99));
    assert_eq!(result.kv_pool_tokens_aligned, Some(96));
    assert_eq!(result.simultaneous_sessions_at_max_len, Some(3));
    assert_eq!(result.max_num_seqs_effective, Some(2));

    request.weights_bytes = 1024;
    let impossible = size_deployment(&request);
    assert!(!impossible.is_usable());
    assert!(impossible.kv_budget_bytes < 0);
}

#[test]
fn oauth_vault_store_persists_the_rotated_grant_for_another_handle() {
    use mr_core::oauth::{
        refresh::{CredentialStore, VaultStore},
        TokenSet,
    };
    let dir = tempfile::tempdir().unwrap();
    let writer = VaultStore::new(Vault::open(dir.path()).unwrap());
    let reader = VaultStore::new(Vault::open(dir.path()).unwrap());
    assert!(reader.load("fixture").unwrap().is_none());

    let mut grant = TokenSet::new("initial access");
    grant.refresh_token = Some("initial refresh".into());
    writer.save("fixture", &grant).unwrap();
    grant.access_token = "rotated access".into();
    grant.refresh_token = Some("rotated refresh".into());
    writer.save("fixture", &grant).unwrap();

    let loaded = reader.load("fixture").unwrap().unwrap();
    assert_eq!(loaded.access_token, "rotated access");
    assert_eq!(loaded.refresh_token.as_deref(), Some("rotated refresh"));
}

#[test]
fn vault_recovers_when_rotation_replaces_the_key_before_the_ciphertext() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = Vault::open(dir.path()).unwrap();
    vault.put_and_flush("credential", "fixture value").unwrap();
    drop(vault);

    let key = dir.path().join("vault.key");
    let backup = dir.path().join("vault.key.bak");
    let old_key = fs::read(&key).unwrap();
    fs::copy(&key, &backup).unwrap();
    let mut new_key = old_key.clone();
    new_key[0] ^= 1;
    let pending = dir.path().join("key.pending");
    mr_core::config::write_private(&pending, &new_key).unwrap();
    fs::rename(pending, &key).unwrap();

    let recovered = Vault::open(dir.path()).unwrap();
    assert_eq!(
        recovered.get("credential").unwrap().as_deref(),
        Some("fixture value")
    );
    assert!(fs::read(&key).unwrap() == old_key);
    assert!(!backup.exists());
}

#[test]
fn a_malformed_vault_key_is_preserved_for_repair() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = Vault::open(dir.path()).unwrap();
    vault.put_and_flush("credential", "fixture value").unwrap();
    drop(vault);

    let key = dir.path().join("vault.key");
    let encrypted = dir.path().join("vault.enc");
    let before = fs::read(&encrypted).unwrap();
    fs::write(&key, b"truncated").unwrap();
    assert!(Vault::open(dir.path()).is_err());
    assert!(fs::read(&key).unwrap() == b"truncated");
    assert_eq!(fs::read(encrypted).unwrap(), before);
}

#[test]
fn antigravity_quota_distinguishes_unmeasured_exhausted_and_unlimited_buckets() {
    use mr_core::quota::antigravity::parse;
    let reset = "2026-01-02T03:04:05Z";
    let catalog = |quota| json!({"models":{"gemini-3-pro":{"quotaInfo":quota}}});
    let live = |quota| json!({"buckets":[quota]});
    let empty = json!({});
    let unknown = live(json!({"modelId":"gemini-3-pro"}));
    assert!(parse(&empty, Some(&unknown), None).is_none());
    let unlimited = parse(&catalog(json!({"remainingFraction":1})), None, None).unwrap();
    assert!(unlimited.unlimited);
    assert!(!unlimited.is_exhausted());

    let spent_catalog = catalog(json!({"resetTime":reset}));
    let spent_live =
        live(json!({"modelId":"gemini-3-pro","remainingFraction":0,"resetTime":reset}));
    for quota in [
        parse(&spent_catalog, None, None),
        parse(&empty, Some(&spent_live), None),
    ] {
        let spent = quota.unwrap();
        assert_eq!(spent.reported_percentage(), Some(0.0));
        assert!(spent.is_exhausted());
        assert_eq!(
            spent.reset_at,
            parse(&spent_catalog, None, None).unwrap().reset_at
        );
        assert!(spent.reset_at.is_some());
    }

    let stale = catalog(json!({"remainingFraction":0.75,"resetTime":reset}));
    let measured = parse(&stale, Some(&spent_live), None).unwrap();
    assert!(measured.is_exhausted());
    assert_eq!(measured.source.as_deref(), Some("retrieveUserQuota"));
}

#[test]
fn llama_notebook_emits_the_supported_single_turn_flag_and_validates_gguf_paths() {
    use mr_core::notebook::{LlamaNotebook, NotebookRequest, NotebookWorkload};

    let request = NotebookRequest {
        gpu: Some("T4".into()),
        workload: NotebookWorkload::LlamaCpp(LlamaNotebook {
            model: "ggml-org/Qwen3.5-4B-GGUF".into(),
            revision: Some("main".into()),
            model_file: Some("Qwen3.5-4B-Q4_K_M.gguf".into()),
            weight_quant: Some("Q4_K_M".into()),
            cache_quant: Some("f16".into()),
            context: Some(4096),
            max_tokens: Some(256),
        }),
    };
    let notebook = request.build().unwrap();
    let cells = notebook["cells"].as_array().unwrap();
    let generate = cells.iter().find(|cell| cell["id"] == "generate").unwrap()["source"]
        .as_str()
        .unwrap();
    assert!(generate.contains("\"--single-turn\""));
    assert!(!generate.contains("\"--conversation\""));
    assert!(generate.contains("\"--flash-attn\", \"on\""));
    assert!(generate.contains("\"--n-predict\", str(MAX_TOKENS)"));
    let settings = cells.iter().find(|cell| cell["id"] == "settings").unwrap()["source"]
        .as_str()
        .unwrap();
    assert!(settings.contains("MODEL_REPO = \"ggml-org/Qwen3.5-4B-GGUF\""));
    assert!(settings.contains("CONTEXT = 4096"));

    for invalid in [
        "",
        "model.txt",
        "../model.gguf",
        "a//b.gguf",
        "a/./b.gguf",
        "a\\b.gguf",
    ] {
        assert!(!mr_core::notebook::valid_gguf_file(invalid), "{invalid}");
    }
    assert!(mr_core::notebook::valid_gguf_file("Qwen3.5-4B-Q4_K_M.gguf"));
    assert!(mr_core::notebook::valid_gguf_file("weights/model.gguf"));
}
