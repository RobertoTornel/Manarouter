use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body as AxumBody;
use axum::routing::any;
use axum::Router;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use tower::ServiceExt;

use manarouter_relay::select::Health;
use manarouter_relay::server::{router, AppState};
use manarouter_relay::state::RelayState;
use manarouter_relay::sticky::StickySuccess;
use manarouter_relay::upstream::Upstream;
use mr_core::dialect::{Dialect, InputModality};
use mr_core::model::{Account, ModelEntry, ModelSource, Provider};
use mr_core::secret::Vault;
use mr_core::snapshot::RoutingSnapshot;
use mr_core::store::Store;

use crate::error::{Error, Result};

const PROVIDER_ID: &str = "bench";
const MODEL_ID: &str = "bench-model";
const CLIENT_MODEL: &str = "bench/bench-model";
const SECRET_ID: &str = "bench-credential";
const SECRET_VALUE: &str = "bench-fixture-token";
const FAKE_MARKER: &[u8] = b"chatcmpl-bench";

const FAKE_COMPLETION: &str = r#"{"id":"chatcmpl-bench","object":"chat.completion","created":0,"model":"bench-model","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

type BaselineClient = Client<HttpConnector, Full<Bytes>>;

pub struct Harness {
    router: Router,
    client: BaselineClient,
    upstream_url: String,
    request_body: String,
    pool_idle_secs: u64,
    pool_max_idle_per_host: usize,
    _dirs: Vec<tempfile::TempDir>,
}

impl Harness {
    pub async fn start() -> Result<Self> {
        let upstream_addr = start_fake_upstream().await?;
        let upstream_base = format!("http://{upstream_addr}");
        let upstream_url = format!("{upstream_base}/v1/chat/completions");

        let config = build_config(&upstream_base);

        let snapshot = RoutingSnapshot::compile(&config)
            .map_err(|e| Error::new(format!("the routing snapshot did not compile: {e}")))?;

        let upstream = Upstream::from_latency(&config.latency)
            .map_err(|e| Error::new(format!("the upstream client did not build: {e}")))?;
        let (pool_idle, pool_max_idle_per_host) = upstream.pool_settings();
        let relay = Arc::new(RelayState::new(&config, snapshot, upstream));

        let vault_dir = tempfile::tempdir()
            .map_err(|e| Error::new(format!("no temporary directory for the vault: {e}")))?;
        let mut vault = Vault::open(vault_dir.path())
            .map_err(|e| Error::new(format!("the vault did not open: {e}")))?;
        vault
            .put(SECRET_ID, SECRET_VALUE)
            .map_err(|e| Error::new(format!("the vault did not accept the credential: {e}")))?;

        let oauth_store = Arc::new(
            Store::open_in_memory()
                .map_err(|e| Error::new(format!("the metadata store did not open: {e}")))?,
        );

        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(Health::new()),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::new(HashMap::new()),
            quota: Arc::new(manarouter_relay::quota::QuotaManager::new(Arc::clone(
                &oauth_store,
            ))),
            store: Arc::clone(&oauth_store),
            activity: Arc::new(manarouter_relay::activity::ActivityLog::new()),
            sticky_success: Arc::new(StickySuccess::default()),
            account_inflight: Arc::new(manarouter_relay::state::AccountInflight::default()),
            kv_usage: Arc::new(manarouter_relay::kv_budget::AdmissionPool::new()),
            batch: manarouter_relay::batch::BatchLane::inert(),
            jobs: Arc::new(manarouter_relay::jobs::JobLane::inert()),
            auto_start_rentals: false,
            waker: Arc::new(manarouter_relay::modal_wake::ModalWaker::new(
                vault_dir.path(),
            )),
            kaggle_waker: Arc::new(manarouter_relay::kaggle_wake::KaggleWaker::new()),
            rental_cooldown: config.rental_cooldown.clone(),
            control_token: Arc::from(""),
        };

        let router = router(state);

        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(config.latency.pool_idle_secs))
            .pool_max_idle_per_host(config.latency.pool_max_idle_per_host)
            .build(connector);

        let request_body = serde_json::json!({
            "model": CLIENT_MODEL,
            "messages": [{ "role": "user", "content": "ping" }],
        })
        .to_string();

        Ok(Self {
            router,
            client,
            upstream_url,
            request_body,
            pool_idle_secs: pool_idle.as_secs(),
            pool_max_idle_per_host,
            _dirs: vec![vault_dir],
        })
    }

    pub fn upstream_url(&self) -> &str {
        &self.upstream_url
    }

    pub fn pool_settings(&self) -> (u64, usize) {
        (self.pool_idle_secs, self.pool_max_idle_per_host)
    }

    pub async fn measure_baseline(&self) -> Result<f64> {
        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri(&self.upstream_url)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(self.request_body.clone())))
            .map_err(|e| Error::new(format!("the baseline request did not build: {e}")))?;

        let started = Instant::now();
        let response = self
            .client
            .request(request)
            .await
            .map_err(|e| Error::new(format!("the baseline request failed: {e}")))?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| Error::new(format!("the baseline response failed: {e}")))?;
        let elapsed = started.elapsed();

        if !status.is_success() {
            return Err(Error::new(format!(
                "the fake upstream answered {status} to the baseline request: {}",
                String::from_utf8_lossy(&body.to_bytes())
            )));
        }
        if !body
            .to_bytes()
            .windows(FAKE_MARKER.len())
            .any(|w| w == FAKE_MARKER)
        {
            return Err(Error::new(
                "the fake upstream did not answer with its canned completion",
            ));
        }
        Ok(micros(elapsed))
    }

    pub async fn measure_relay(&self) -> Result<f64> {
        let request = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/chat/completions")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(AxumBody::from(self.request_body.clone()))
            .map_err(|e| Error::new(format!("the relay request did not build: {e}")))?;

        let started = Instant::now();
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .map_err(|e| Error::new(format!("the relay request failed: {e}")))?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| Error::new(format!("the relay response failed: {e}")))?;
        let elapsed = started.elapsed();

        if !status.is_success() {
            return Err(Error::new(format!(
                "the relay answered {status}: {}",
                String::from_utf8_lossy(&body.to_bytes())
            )));
        }
        if !body
            .to_bytes()
            .windows(FAKE_MARKER.len())
            .any(|w| w == FAKE_MARKER)
        {
            return Err(Error::new(
                "the relay did not return the fake upstream's completion",
            ));
        }
        Ok(micros(elapsed))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Measurement {
    pub baseline_us: Vec<f64>,
    pub relay_us: Vec<f64>,
    pub added_us: Vec<f64>,
}

pub async fn measure(harness: &Harness, warmups: usize, samples: usize) -> Result<Measurement> {
    let mut rng = Rng::seeded();

    for _ in 0..warmups {
        if rng.next_bool() {
            harness.measure_baseline().await?;
            harness.measure_relay().await?;
        } else {
            harness.measure_relay().await?;
            harness.measure_baseline().await?;
        }
    }

    let mut measurement = Measurement::default();
    for _ in 0..samples {
        let (baseline, relay) = if rng.next_bool() {
            let baseline = harness.measure_baseline().await?;
            let relay = harness.measure_relay().await?;
            (baseline, relay)
        } else {
            let relay = harness.measure_relay().await?;
            let baseline = harness.measure_baseline().await?;
            (baseline, relay)
        };
        measurement.baseline_us.push(baseline);
        measurement.relay_us.push(relay);
        measurement.added_us.push(relay - baseline);
    }

    Ok(measurement)
}

fn build_config(upstream_base: &str) -> mr_core::config::Config {
    let mut config = mr_core::config::Config {
        no_key_required: true,
        ..Default::default()
    };

    let mut provider = Provider::new(PROVIDER_ID, Dialect::OpenAi, upstream_base);
    let mut account = Account::new("bench-account");
    account.secret_ref = Some(SECRET_ID.to_owned());
    provider.accounts = vec![account];
    provider.models = vec![ModelEntry {
        id: MODEL_ID.to_owned(),
        source: ModelSource::Manual,
        label: None,
        context_length: None,
        max_output_tokens: None,
        capabilities: Vec::new(),
        input_modalities: vec![InputModality::Text],
        reasoning_levels: Vec::new(),
        default_reasoning_level: None,
        reasoning_wire: None,
        input_price_per_mtok: None,
        output_price_per_mtok: None,
        pricing: None,
        pricing_model: None,
        request_overrides: Default::default(),
        synced_at: None,
        hidden: false,
    }];
    config.providers = vec![provider];
    config
}

async fn start_fake_upstream() -> Result<SocketAddr> {
    let app = Router::new().fallback(any(|| async {
        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            FAKE_COMPLETION,
        )
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| Error::new(format!("the fake upstream did not bind: {e}")))?;
    let addr = listener
        .local_addr()
        .map_err(|e| Error::new(format!("the fake upstream has no address: {e}")))?;

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(addr)
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000_000.0
}

struct Rng(u64);

impl Rng {
    fn seeded() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x2545_F491_4F6C_DD1D);
        Self(nanos ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

#[cfg(test)]
mod contract {
    use super::{measure, Harness};

    #[tokio::test]
    async fn measures_one_verified_pair_after_warmup() {
        let rig = Harness::start().await.unwrap();
        let result = measure(&rig, 1, 1).await.unwrap();
        assert_eq!(result.baseline_us.len(), 1);
        assert_eq!(result.relay_us.len(), 1);
        assert_eq!(
            result.added_us,
            [result.relay_us[0] - result.baseline_us[0]]
        );
    }
}
