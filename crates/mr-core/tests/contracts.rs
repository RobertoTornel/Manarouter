use std::{fs, path::Path};

use mr_core::{
    catalog::catalog,
    config::Config,
    dialect::{Capability, Dialect},
    file_signature::FileSignature,
    model::ModelEntry,
    pricing::apply_reference_price,
    secret::Vault,
    snapshot::{Resolution, RoutingSnapshot, SnapshotHandle},
};
use serde_json::{json, Value};

fn config_catalog() -> Value {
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
    let loaded = config(config_catalog());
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
        let mut document = config_catalog();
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

fn panel_source() -> Option<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../panel/view-providers.js");
    fs::read_to_string(path).ok()
}

fn balanced_after<'a>(source: &'a str, opener: &str) -> &'a str {
    let start = source
        .find(opener)
        .unwrap_or_else(|| panic!("{opener} not found in panel/view-providers.js"));
    let bytes = source.as_bytes();
    let open = *opener.as_bytes().last().unwrap();
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        _ => panic!("unsupported opener {opener}"),
    };
    let mut depth = 0_usize;
    let mut index = start + opener.len() - 1;
    let mut quote = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == active {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == open {
            depth += 1;
        } else if byte == close {
            depth -= 1;
            if depth == 0 {
                return &source[start..=index];
            }
        }
        index += 1;
    }
    panic!("unterminated {opener}");
}

fn without_line_comments(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn panel_dialects_match_the_serde_dialect_enum() {
    let Some(source) = panel_source() else {
        return;
    };
    let literal = balanced_after(&source, "const DIALECTS = [");
    let list = literal
        .split_once('[')
        .and_then(|(_, rest)| rest.rsplit_once(']'))
        .map(|(body, _)| body)
        .unwrap();
    let offered: Vec<&str> = list
        .split(',')
        .map(|entry| entry.trim().trim_matches('\''))
        .filter(|entry| !entry.is_empty())
        .collect();

    for spelling in &offered {
        let parsed: Dialect =
            serde_json::from_str(&format!("\"{spelling}\"")).unwrap_or_else(|error| {
                panic!(
                    "the panel offers `{spelling}`, which the config cannot deserialise: {error}"
                )
            });
        assert!(Dialect::ALL.contains(&parsed), "{spelling} -> {parsed:?}");
    }
    let mut unique = offered.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        offered.len(),
        "DIALECTS has a duplicate: {literal}"
    );
    let offered_by_panel: Vec<Dialect> = Dialect::ALL
        .into_iter()
        .filter(|dialect| !dialect.is_retired())
        .collect();
    for dialect in &offered_by_panel {
        let spelling = serde_json::to_value(dialect).unwrap();
        let spelling = spelling.as_str().unwrap();
        assert!(
            offered.contains(&spelling),
            "{dialect:?} ({spelling}) is missing from the panel's DIALECTS"
        );
    }
    for retired in Dialect::RETIRED {
        let spelling = serde_json::to_value(retired).unwrap();
        let spelling = spelling.as_str().unwrap();
        assert!(
            !offered.contains(&spelling),
            "retired dialect {retired:?} ({spelling}) must not be offered by the panel"
        );
    }
    assert_eq!(offered.len(), offered_by_panel.len());
}

#[test]
fn panel_dialect_capabilities_match_the_backend_validation_matrix() {
    let Some(source) = panel_source() else {
        return;
    };
    let source = without_line_comments(&source);
    let literal = balanced_after(&source, "const DIALECT_CAPABILITIES = {");
    let body = literal
        .strip_prefix("const DIALECT_CAPABILITIES = {")
        .unwrap()
        .strip_suffix('}')
        .unwrap();
    let mut rows: Vec<(Dialect, Vec<Capability>)> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_end_matches(',');
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once(':')
            .unwrap_or_else(|| panic!("malformed DIALECT_CAPABILITIES row: {line}"));
        let spelling = key.trim().trim_matches('\'');
        let dialect: Dialect =
            serde_json::from_str(&format!("\"{spelling}\"")).unwrap_or_else(|error| {
                panic!("DIALECT_CAPABILITIES key `{spelling}` is not a config dialect: {error}")
            });
        let value = value.trim().trim_start_matches('[').trim_end_matches(']');
        let served: Vec<Capability> = value
            .split(',')
            .map(|entry| entry.trim().trim_matches('\''))
            .filter(|entry| !entry.is_empty())
            .map(|id| {
                serde_json::from_str::<Capability>(&format!("\"{id}\"")).unwrap_or_else(|error| {
                    panic!("capability `{id}` for {spelling} is not deserialisable: {error}")
                })
            })
            .collect();
        let mut unique = served.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            served.len(),
            "{spelling} lists a capability twice"
        );
        rows.push((dialect, served));
    }

    let current_dialects: Vec<Dialect> = Dialect::ALL
        .into_iter()
        .filter(|dialect| !dialect.is_retired())
        .collect();
    assert_eq!(
        rows.len(),
        current_dialects.len(),
        "every current dialect needs exactly one DIALECT_CAPABILITIES row"
    );
    for dialect in current_dialects {
        let (_, served) = rows
            .iter()
            .find(|(row, _)| *row == dialect)
            .unwrap_or_else(|| panic!("{dialect:?} has no DIALECT_CAPABILITIES row"));
        for capability in Capability::ALL {
            let mut provider =
                mr_core::model::Provider::new("audit", dialect, "https://example.invalid/v1");
            provider.capabilities = vec![capability];
            let rejected = !provider.dialect_capability_mismatches().is_empty();
            let ticked = served.contains(&capability);
            assert_eq!(
                rejected,
                !ticked,
                "{dialect:?} + {capability:?}: the panel {} it while the backend {}",
                if ticked { "ticks" } else { "omits" },
                if rejected { "rejects it" } else { "accepts it" },
            );
        }
    }
}

#[test]
fn shipped_catalog_parses_validates_and_freecode_offers_chat() {
    use mr_core::{
        catalog::load_error,
        dialect::AuthKind,
        ids::{AccountId, OAuthCredentialId},
        model::Account,
    };

    assert_eq!(load_error(), None, "the shipped catalog must parse");
    let shipped = catalog();
    assert!(!shipped.is_empty());
    for template in shipped.all() {
        let problems = template.validate();
        assert!(
            problems.is_empty(),
            "{} failed self-check: {problems:?}",
            template.id
        );

        let mut provider = template.to_provider();
        let mut account = Account::new("test");
        account.id = AccountId::from_raw("test-account");
        if template.auth.is_oauth() {
            account.oauth_ref = Some(OAuthCredentialId::from_raw("test-oauth"));
        } else {
            account.secret_ref = Some("test-secret".to_string());
        }
        provider.accounts.push(account);
        let problems = provider.validate();
        assert!(
            problems.is_empty(),
            "{} produced an invalid provider: {problems:?}",
            template.id
        );
    }

    let freecode = shipped.get("freecode").expect("Freecode must be shipped");
    assert_eq!(freecode.dialect, Dialect::Freecode);
    assert_eq!(
        freecode.auth,
        AuthKind::OAuth {
            platform: "freecode".to_string()
        }
    );
    assert_eq!(freecode.oauth_platform.as_deref(), Some("freecode"));
    assert!(freecode.capabilities.contains(&Capability::Chat));
    for capability in [
        Capability::Chat,
        Capability::Messages,
        Capability::Models,
        Capability::ToolCalling,
        Capability::Reasoning,
        Capability::Vision,
    ] {
        assert!(
            freecode.capabilities.contains(&capability),
            "{capability:?}"
        );
    }
    let mut provider = freecode.to_provider();
    provider.capabilities = vec![Capability::Chat];
    assert!(provider.dialect_capability_mismatches().is_empty());
    for capability in [
        Capability::Embeddings,
        Capability::AudioTranscription,
        Capability::AudioSpeech,
        Capability::ImagesGenerations,
        Capability::AudioTranslation,
        Capability::ImagesEdits,
        Capability::ImagesVariations,
        Capability::Moderations,
        Capability::Video,
        Capability::Realtime,
        Capability::VectorStores,
        Capability::Containers,
        Capability::FineTuning,
        Capability::Evals,
        Capability::Search,
        Capability::Ocr,
    ] {
        provider.capabilities = vec![capability];
        assert!(
            !provider.dialect_capability_mismatches().is_empty(),
            "Freecode must refuse {capability:?}"
        );
    }
}

#[test]
fn retired_providers_are_not_shipped_and_enabled_ones_are_rejected() {
    let shipped = catalog();
    for id in ["antigravity", "freebuff"] {
        assert!(
            shipped.get(id).is_none(),
            "{id} must not be offered by the shipped catalog"
        );
        assert!(
            mr_core::oauth::platform(id).is_none(),
            "{id} must not be an available OAuth platform"
        );
        assert!(mr_core::oauth::is_retired(id));
    }

    for (dialect, platform) in [("antigravity", "antigravity"), ("freebuff", "freebuff")] {
        let mut document = config_catalog();
        document["providers"][0]["dialect"] = json!(dialect);
        document["providers"][0]["auth"] = json!({"type": "oauth", "platform": platform});
        document["providers"][0]["enabled"] = json!(true);
        let enabled = config(document.clone());
        let problems = enabled.validate();
        assert!(
            problems.iter().any(|p| p.contains("retired")),
            "{dialect} should be rejected while enabled: {problems:?}"
        );

        document["providers"][0]["enabled"] = json!(false);
        let disabled = config(document);
        assert!(
            disabled.validate().iter().all(|p| !p.contains("retired")),
            "{dialect} must remain loadable while disabled"
        );
    }
}

#[test]
fn freecode_quota_uses_verified_fields_only() {
    use mr_core::quota::freecode::{parse_funded_models, parse_quota, parse_usage};

    let usage = json!({
        "usage": {
            "today": {"usedRatio": 0.0173485, "resetsAt": "2026-12-21T19:39:01.368Z"},
            "activity": {"windowDays": 1, "days": [{"day": "2026-12-21", "active": true, "tokens": 22292736}]},
            "totals": {"messages": 183, "tokens": 22292736},
            "memberSince": "2026-12-20T19:35:23.578Z"
        }
    });
    let funded = json!({
        "models": [
            {"id": "free", "label": "DeepSeek 4.1 Flash 12-14"},
            {"id": "gemini-neon", "label": "Gemini Helium"}
        ],
        "defaultModel": "free",
        "promotion": {
            "model": "gemini-neon",
            "label": "Gemini Helium",
            "usedRatio": 0.3189362,
            "available": true,
            "resetsAt": "2026-12-27T14:57:31.706Z"
        }
    });

    let quota = parse_quota(&usage, Some(&funded)).unwrap();
    assert!((quota.used - 1.73485).abs() < 1e-9);
    assert!((quota.remaining_percentage - 98.26515).abs() < 1e-9);
    assert!(quota.reset_at.is_some());
    assert_eq!(quota.source.as_deref(), Some("freecode"));
    assert_eq!(quota.display_name.as_deref(), Some("Daily allowance"));
    assert_eq!(quota.details.len(), 2);
    assert_eq!(quota.details[0].name, "daily");
    assert!((quota.details[0].used - 1.73485).abs() < 1e-9);
    assert_eq!(quota.details[1].name, "gemini-neon");
    assert!((quota.details[1].used - 31.89362).abs() < 1e-9);

    let daily = parse_usage(&json!({
        "usage": {"today": {"usedRatio": 0.4, "resetsAt": "2030-01-02T03:04:05Z"}}
    }))
    .unwrap();
    assert_eq!(daily.used, 40.0);
    assert_eq!(daily.remaining_percentage, 60.0);

    let pools = parse_funded_models(&funded);
    assert!(pools.promotion.is_some());
    assert!(pools.astra_promotion.is_none());

    let with_astra = json!({
        "promotion": {
            "model": "gemini-neon",
            "label": "Gemini Helium",
            "usedRatio": 0.3189362,
            "available": true
        },
        "astraPromotion": {
            "model": "gpt-astra",
            "label": "GPT-6.3 Astra",
            "usedRatio": 0.25,
            "available": false
        }
    });
    let quota = parse_quota(&usage, Some(&with_astra)).unwrap();
    assert_eq!(quota.details.len(), 3);
    assert_eq!(quota.details[2].name, "gpt-astra");
    assert_eq!(quota.details[2].used, 25.0);

    for missing in [
        json!({}),
        json!({"usage": {}}),
        json!({"usage": {"today": {}}}),
        json!({"usage": {"today": {"usedRatio": null}}}),
        json!({"usage": {"today": {"usedRatio": 1.2}}}),
        json!({"usage": {"today": {"usedRatio": "0.5"}}}),
    ] {
        assert!(parse_usage(&missing).is_err(), "{missing}");
    }

    for malformed in [
        json!({"promotion": {"model": "gemini-neon", "usedRatio": 1.2}}),
        json!({"promotion": {"model": "gemini-neon", "usedRatio": "0.5"}}),
        json!({"promotion": {"model": "gemini-neon", "usedRatio": 0.5, "available": "yes"}}),
        json!({"promotion": {"usedRatio": 0.5, "available": true}}),
        json!({"promotion": null, "astraPromotion": null}),
    ] {
        let pools = parse_funded_models(&malformed);
        assert!(pools.promotion.is_none(), "{malformed}");
        assert!(pools.astra_promotion.is_none(), "{malformed}");
        let quota = parse_quota(&usage, Some(&malformed)).unwrap();
        assert_eq!(quota.details.len(), 1, "{malformed}");
    }
}

#[test]
fn oauth_fingerprint_headers_are_valid_http_and_present_in_the_catalog() {
    use http::{HeaderName, HeaderValue};
    use mr_core::oauth::platforms;

    for platform in platforms() {
        let pairs = platform.fingerprint_headers();
        if !mr_core::oauth::LANE_PLATFORMS.contains(&platform.id()) {
            assert!(
                !pairs.is_empty(),
                "{}: no fingerprint headers",
                platform.id()
            );
        }
        if mr_core::oauth::LANE_PLATFORMS.contains(&platform.id()) {
            continue;
        }
        let template = catalog()
            .all()
            .iter()
            .find(|provider| provider.oauth_platform.as_deref() == Some(platform.id()))
            .unwrap_or_else(|| panic!("platform {} has no catalogue entry", platform.id()));
        for (name, value) in pairs {
            assert!(
                HeaderName::from_bytes(name.as_bytes()).is_ok(),
                "{}/invalid header name {name:?}",
                platform.id()
            );
            assert!(
                HeaderValue::from_str(value).is_ok(),
                "{}/invalid header value for {name:?}",
                platform.id()
            );
            assert!(
                template
                    .headers
                    .iter()
                    .any(|(key, expected)| key.eq_ignore_ascii_case(name) && expected == value),
                "{}: fingerprint header {name:?} = {value:?} does not match the catalogue",
                platform.id()
            );
        }
    }
}

#[test]
fn cache_usage_extraction_and_monotonic_stream_merge() {
    use mr_core::usage::TokenUsage;

    let sea_lion = json!({
        "prompt_tokens": 1200,
        "completion_tokens": 80,
        "prompt_cache_hit_tokens": 900,
        "prompt_tokens_details": { "cache_write_tokens": 120 }
    });
    let parsed = TokenUsage::from_usage_object(&sea_lion);
    assert_eq!(parsed.input_tokens, Some(1200));
    assert_eq!(parsed.output_tokens, Some(80));
    assert_eq!(parsed.cache_read_tokens, Some(900));
    assert_eq!(parsed.cache_write_tokens, Some(120));

    let anthropic_start = json!({
        "input_tokens": 50,
        "output_tokens": 0,
        "cache_read_input_tokens": 1400,
        "cache_creation_input_tokens": 200
    });
    let start_usage = TokenUsage::from_usage_object(&anthropic_start);
    assert_eq!(start_usage.input_tokens, Some(1650));
    assert_eq!(start_usage.cache_read_tokens, Some(1400));
    assert_eq!(start_usage.cache_write_tokens, Some(200));

    let anthropic_delta = json!({
        "input_tokens": 0,
        "output_tokens": 95,
        "cache_read_input_tokens": 0,
        "cache_creation_input_tokens": 0
    });
    let merged = start_usage.merged_with(TokenUsage::from_usage_object(&anthropic_delta));
    assert_eq!(merged.input_tokens, Some(1650));
    assert_eq!(merged.output_tokens, Some(95));
    assert_eq!(merged.cache_read_tokens, Some(1400));
    assert_eq!(merged.cache_write_tokens, Some(200));
}

#[test]
fn key_limits_rate_fields_roundtrip_and_affect_routing_digest() {
    use mr_core::config::Config;
    use mr_core::model::{ClientKey, KeyLimits};

    let empty = KeyLimits::default();
    assert!(empty.is_empty());
    assert!(!empty.has_rate_limits());

    let limits = KeyLimits {
        rps: 2,
        rpm: 20,
        rpd: 500,
        rpw: 2000,
        per_ip: true,
        ..KeyLimits::default()
    };
    assert!(!limits.is_empty());
    assert!(limits.has_rate_limits());

    let wire = serde_json::to_value(limits).unwrap();
    assert_eq!(wire["rps"], 2);
    assert_eq!(wire["rpm"], 20);
    assert_eq!(wire["rpd"], 500);
    assert_eq!(wire["rpw"], 2000);
    assert_eq!(wire["per_ip"], true);
    let back: KeyLimits = serde_json::from_value(wire).unwrap();
    assert_eq!(back, limits);

    let mut cfg_a = Config::default();
    let key = ClientKey {
        id: mr_core::ids::ClientKeyId::from_raw("key-community"),
        label: "community".into(),
        owner: None,
        key_hash: "a".repeat(64),
        prefix: Some("mr-test".into()),
        enabled: true,
        allow_models: vec![],
        allow_routes: vec![],
        allow_combos: vec!["deepseek-free".into()],
        limit_requests: 0,
        limits,
        note: None,
    };
    cfg_a.client_keys.push(key);
    let digest_a = cfg_a.routing_digest();

    let mut cfg_b = cfg_a.clone();
    cfg_b.client_keys[0].limits.rpm = 30;
    assert_ne!(digest_a, cfg_b.routing_digest());

    let mut cfg_c = cfg_a.clone();
    cfg_c.client_keys[0].limits.per_ip = false;
    assert_ne!(digest_a, cfg_c.routing_digest());
}

#[test]
fn removing_a_provider_cleans_combos_hedges_aliases_defaults_and_keys() {
    use mr_core::dialect::{Dialect, WinnerFailMode};
    use mr_core::model::{Account, Alias, ClientKey, Combo, ComboStep, ModelEntry, Provider};

    let mut cfg = Config::default();
    let mut freecode = Provider::new("freecode", Dialect::OpenAi, "https://a.example/v1");
    freecode
        .models
        .push(serde_json::from_value::<ModelEntry>(json!({"id": "fc-1"})).unwrap());
    freecode.accounts.push(Account::new("a1"));
    let mut backup = Provider::new("backup", Dialect::OpenAi, "https://b.example/v1");
    backup
        .models
        .push(serde_json::from_value::<ModelEntry>(json!({"id": "bk-1"})).unwrap());
    backup.accounts.push(Account::new("a2"));
    let mut third = Provider::new("third", Dialect::OpenAi, "https://c.example/v1");
    third
        .models
        .push(serde_json::from_value::<ModelEntry>(json!({"id": "th-1"})).unwrap());
    third.accounts.push(Account::new("a3"));
    cfg.providers.extend([freecode, backup, third]);

    let mut mixed = Combo::new("mixed", ComboStep::new("freecode", "fc-1"));
    mixed.steps.push(ComboStep::new("backup", "bk-1"));
    mixed.steps.push(ComboStep::new("third", "th-1"));
    mixed.hedge.enabled = true;
    mixed.hedge.participants = vec![0, 1, 2];
    mixed.hedge.on_winner_fail = WinnerFailMode::StableFallback { step: 2 };

    let only_fc = Combo::new("only-fc", ComboStep::new("freecode", "fc-1"));
    let parent_of_only_fc = Combo::new("parent-fc", ComboStep::from_combo("only-fc"));
    cfg.combos.extend([mixed, only_fc, parent_of_only_fc]);

    cfg.aliases.extend([
        Alias {
            from: "a-fc".into(),
            to: "freecode/fc-1".into(),
            generated: false,
        },
        Alias {
            from: "a-only".into(),
            to: "only-fc".into(),
            generated: false,
        },
        Alias {
            from: "a-bk".into(),
            to: "backup/bk-1".into(),
            generated: false,
        },
    ]);
    cfg.routing.defaults.image = Some("freecode/fc-1".into());
    cfg.routing.defaults.audio = Some("only-fc".into());
    cfg.routing.defaults.pdf = Some("backup/bk-1".into());
    cfg.client_keys.push(ClientKey {
        id: mr_core::ids::ClientKeyId::from_raw("k1"),
        label: "k1".into(),
        owner: None,
        key_hash: "a".repeat(64),
        prefix: None,
        enabled: true,
        allow_models: vec!["freecode/fc-1".into(), "backup/bk-1".into()],
        allow_routes: vec![],
        allow_combos: vec!["only-fc".into(), "mixed".into()],
        limit_requests: 0,
        limits: Default::default(),
        note: None,
    });

    let report = cfg.remove_provider("freecode").unwrap();
    assert_eq!(report.dropped_steps, 3);
    assert_eq!(report.dropped_combos, vec!["only-fc", "parent-fc"]);
    assert_eq!(report.dropped_aliases, 2);
    assert_eq!(report.cleared_defaults, 2);

    assert_eq!(cfg.combos.len(), 1);
    assert_eq!(cfg.combos[0].name, "mixed");
    assert_eq!(cfg.combos[0].steps.len(), 2);
    assert_eq!(cfg.combos[0].steps[0].provider.as_str(), "backup");
    assert_eq!(cfg.combos[0].steps[1].provider.as_str(), "third");
    assert_eq!(cfg.combos[0].hedge.participants, vec![0, 1]);
    assert_eq!(
        cfg.combos[0].hedge.on_winner_fail,
        WinnerFailMode::StableFallback { step: 1 }
    );
    assert!(cfg.combos[0].hedge.enabled);

    assert_eq!(cfg.aliases.len(), 1);
    assert_eq!(cfg.aliases[0].from, "a-bk");
    assert_eq!(cfg.routing.defaults.image, None);
    assert_eq!(cfg.routing.defaults.audio, None);
    assert_eq!(cfg.routing.defaults.pdf.as_deref(), Some("backup/bk-1"));
    assert_eq!(cfg.client_keys[0].allow_models, vec!["backup/bk-1"]);
    assert_eq!(cfg.client_keys[0].allow_combos, vec!["mixed"]);
    assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
}

#[test]
fn renaming_a_provider_updates_all_config_references_and_rejects_collisions() {
    use mr_core::dialect::Dialect;
    use mr_core::model::{Account, Alias, ClientKey, Combo, ComboStep, ModelEntry, Provider};

    let mut cfg = Config::default();
    let mut old_p = Provider::new("alpha", Dialect::OpenAi, "https://a.example/v1");
    old_p
        .models
        .push(serde_json::from_value::<ModelEntry>(json!({"id": "m1"})).unwrap());
    let mut acc = Account::new("acct-1");
    acc.secret_ref = Some("provider/alpha/account/acct-1".into());
    old_p.accounts.push(acc);
    let mut other_p = Provider::new("beta", Dialect::OpenAi, "https://b.example/v1");
    other_p.accounts.push(Account::new("acct-2"));
    cfg.providers.extend([old_p, other_p]);

    cfg.combos
        .push(Combo::new("main", ComboStep::new("alpha", "m1")));
    cfg.aliases.push(Alias {
        from: "short".into(),
        to: "alpha/m1".into(),
        generated: false,
    });
    cfg.routing.defaults.image = Some("alpha/m1".into());
    cfg.client_keys.push(ClientKey {
        id: mr_core::ids::ClientKeyId::from_raw("k1"),
        label: "k1".into(),
        owner: None,
        key_hash: "a".repeat(64),
        prefix: None,
        enabled: true,
        allow_models: vec!["alpha/m1".into(), "alpha/*".into(), "beta/*".into()],
        allow_routes: vec![],
        allow_combos: vec![],
        limit_requests: 0,
        limits: Default::default(),
        note: None,
    });

    assert!(cfg.rename_provider("alpha", "beta").is_err());
    assert!(cfg.rename_provider("alpha", "bad/id").is_err());
    assert!(cfg.rename_provider("alpha", "").is_err());

    let report = cfg.rename_provider("alpha", "gamma").unwrap();
    assert_eq!(report.updated_steps, 1);
    assert_eq!(report.updated_aliases, 1);
    assert_eq!(report.updated_defaults, 1);
    assert_eq!(report.updated_keys, 1);
    assert_eq!(
        report.vault_renames,
        vec![(
            "provider/alpha/account/acct-1".to_owned(),
            "provider/gamma/account/acct-1".to_owned()
        )]
    );
    assert_eq!(cfg.providers[0].id.as_str(), "gamma");
    assert_eq!(
        cfg.providers[0].accounts[0].secret_ref.as_deref(),
        Some("provider/gamma/account/acct-1")
    );
    assert_eq!(cfg.combos[0].steps[0].provider.as_str(), "gamma");
    assert_eq!(cfg.aliases[0].to, "gamma/m1");
    assert_eq!(cfg.routing.defaults.image.as_deref(), Some("gamma/m1"));
    assert_eq!(
        cfg.client_keys[0].allow_models,
        vec!["gamma/m1", "gamma/*", "beta/*"]
    );
    assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
}
