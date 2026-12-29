use super::{
    AccountPolicy, Credential, Inbound, LaneFacts, LaneKind, LaneShape, QuotaRule, Submission,
};

pub const GPU_DOCS: &str = "https://modal.com/docs/guide/gpu.md";
pub const PRICING: &str = "https://modal.com/pricing";
pub const SCALING_DOCS: &str = "https://modal.com/docs/guide/cold-start";
pub const PROXY_AUTH_DOCS: &str = "https://modal.com/docs/guide/webhook-urls";

pub static FACTS: LaneFacts = LaneFacts {
    kind: LaneKind::Modal,
    id: "modal",
    display: "Modal",
    shape: LaneShape::Serving,
    inbound: Inbound::PublicEndpoint,
    submission: Submission::Cli,
    credentials: &[Credential::ProxyTokenPair],
    accounts: AccountPolicy::Allowed,
    max_session_secs: None,
    idle_shutdown_secs: Some(60),
    quota: &[
        QuotaRule {
            what: "gpu-concurrency",
            limit: "10 GPUs on Starter, 50 on Team",
            reset: None,
            source: PRICING,
        },
        QuotaRule {
            what: "containers",
            limit: "100 containers on Starter, 5000 on Team",
            reset: None,
            source: PRICING,
        },
    ],
    use_scope: None,
    headline: "Serverless GPUs behind proxy tokens; a cold start per container and a 60 s idle shutdown by default.",
    sources: &[GPU_DOCS, PRICING, SCALING_DOCS, PROXY_AUTH_DOCS],
};
