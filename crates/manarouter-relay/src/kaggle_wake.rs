//! Starting a Kaggle serve when a client request finds it down.
//!
//! A Kaggle serve is a notebook kernel that publishes a quick tunnel. When the kernel ends the
//! tunnel dies with it, and re-dialling a dead tunnel wakes nothing: the request is held for the
//! whole cold-start budget and then answered with the down signal. This is the piece that starts
//! the kernel instead, so a request can actually wake its own machine.
//!
//! It is deliberately separate from [`crate::modal_wake`]. That one deploys a staged bundle through
//! the Modal CLI, which has no Kaggle equivalent; this one asks the conductor to submit a serve,
//! which is the same call the panel's "serve this model" button makes. Both answer
//! [`crate::modal_wake::WakeOutcome`] so the dial path treats them identically.
//!
//! Two properties matter and are both tested here:
//!
//! 1. A burst of client requests submits **one** kernel. The conductor answers a wake for a
//!    provider that already has a live run with that run, so the work is idempotent at the
//!    source rather than by a timer here. The timer only stops this process from *asking* twice
//!    a second.
//! 2. A wake that cannot work says so once and leaves behaviour exactly as it was. No conductor,
//!    no serve record, a non-Kaggle platform: each is [`WakeOutcome::NoBundle`], the ordinary
//!    park-and-failover, not a new path.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::modal_wake::{WakeOutcome, MIN_DEPLOY_INTERVAL};

/// How long one wake request may take. A wake submits a notebook and starts a session, which the
/// conductor answers once the submit has been accepted - it does not wait for the kernel to boot.
const WAKE_TIMEOUT: Duration = Duration::from_secs(90);

/// Per-provider bookkeeping, so a burst of requests is one wake.
#[derive(Debug, Default)]
struct ProviderState {
    /// When the last wake was *asked* for. A second request inside
    /// [`MIN_DEPLOY_INTERVAL`] joins that one rather than submitting again.
    last_wake: Mutex<Option<Instant>>,
}

/// The process's Kaggle waker.
#[derive(Debug)]
pub struct KaggleWaker {
    control_port: u16,
    providers: Mutex<HashMap<String, Arc<ProviderState>>>,
}

impl Default for KaggleWaker {
    fn default() -> Self {
        Self::new()
    }
}

impl KaggleWaker {
    /// A waker with no state. Cheap; one per process is the intent.
    pub fn new() -> Self {
        Self::on_port(mr_core::DEFAULT_CONTROL_PORT)
    }

    pub(crate) fn on_port(control_port: u16) -> Self {
        Self {
            control_port,
            providers: Mutex::default(),
        }
    }

    fn provider_state(&self, provider_id: &str) -> Arc<ProviderState> {
        let mut providers = self.providers.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            providers
                .entry(provider_id.to_owned())
                .or_insert_with(|| Arc::new(ProviderState::default())),
        )
    }

    /// Ask the conductor to start this provider's kernel.
    ///
    /// `platform` is the provider's rental platform. Anything but `kaggle` is
    /// [`WakeOutcome::NoBundle`]: this waker starts Kaggle kernels and nothing else, and saying so
    /// keeps a Modal provider on its own path.
    pub async fn wake(&self, provider_id: &str, platform: Option<&str>) -> WakeOutcome {
        if platform != Some("kaggle") {
            return WakeOutcome::NoBundle;
        }
        let state = self.provider_state(provider_id);
        {
            let mut last = state.last_wake.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = *last {
                if at.elapsed() < MIN_DEPLOY_INTERVAL {
                    // Already asked for this provider a moment ago. The kernel it started may
                    // still be booting, so hold the request rather than submitting a second one.
                    return WakeOutcome::RecentDeploy;
                }
            }
            // Marked before the call, not after: a slow conductor must not let a second request
            // through the same window and submit a second kernel.
            *last = Some(Instant::now());
        }

        let body = serde_json::json!({ "provider_id": provider_id }).to_string();
        match wake_request(self.control_port, body).await {
            Ok(()) => WakeOutcome::Waking,
            Err(reason) => {
                tracing::info!(
                    provider = provider_id,
                    %reason,
                    "not waking: the conductor did not accept the serve"
                );
                // The interval is released so a genuinely transient failure is retried, rather
                // than spending the window on a wake that never started anything.
                let mut last = state.last_wake.lock().unwrap_or_else(|e| e.into_inner());
                *last = None;
                WakeOutcome::NoBundle
            }
        }
    }
}

/// One POST to the conductor's wake endpoint.
async fn wake_request(port: u16, body: String) -> Result<(), String> {
    use http_body_util::BodyExt;
    let client = crate::jobs::rental_client()?;
    let request = hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri(format!(
            "http://127.0.0.1:{port}/api/gpu/lanes/kaggle/serve/wake"
        ))
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(http_body_util::Full::new(hyper::body::Bytes::from(body)))
        .map_err(|e| format!("the wake request could not be built: {e}"))?;
    let response = tokio::time::timeout(WAKE_TIMEOUT, client.request(request))
        .await
        .map_err(|_| {
            format!(
                "the conductor did not answer within {}s",
                WAKE_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("the conductor could not be reached: {e}"))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let collected = response
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("the conductor's answer could not be read: {e}"))?
        .to_bytes();
    let text = String::from_utf8_lossy(&collected);
    Err(format!(
        "the conductor answered {status}: {}",
        text.chars().take(300).collect::<String>()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_non_kaggle_platform_is_never_woken() {
        let waker = KaggleWaker::new();
        assert_eq!(
            waker.wake("some-modal-app", Some("modal")).await,
            WakeOutcome::NoBundle,
            "a Modal provider has its own waker and must not be started through this one"
        );
        assert_eq!(
            waker.wake("unlabelled", None).await,
            WakeOutcome::NoBundle,
            "a provider with no platform recorded cannot be woken by guesswork"
        );
    }

    #[tokio::test]
    async fn a_second_request_inside_the_interval_joins_the_first() {
        let waker = KaggleWaker::new();
        let state = waker.provider_state("kaggle-model");
        *state.last_wake.lock().unwrap() = Some(Instant::now());
        assert_eq!(
            waker.wake("kaggle-model", Some("kaggle")).await,
            WakeOutcome::RecentDeploy,
            "a burst of requests must ask for one kernel, not one each"
        );
        assert_eq!(
            waker.wake("another-model", Some("kaggle")).await,
            WakeOutcome::NoBundle,
            "a different provider is not covered by another's mark"
        );
    }
}
