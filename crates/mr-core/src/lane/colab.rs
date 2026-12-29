use super::{
    AccountPolicy, Credential, Inbound, LaneFacts, LaneKind, LaneShape, QuotaRule, Submission,
};

pub const API_DOCS: &str = "https://colab.research.google.com/";
pub const PRICING: &str = "https://colab.research.google.com/signup";
pub const RUNTIMES_DOCS: &str =
    "https://developers.google.com/colab/api/reference/rest/v1beta/runtimes";

pub static FACTS: LaneFacts = LaneFacts {
    kind: LaneKind::Colab,
    id: "colab",
    display: "Google Colab",
    shape: LaneShape::Batch,
    inbound: Inbound::None,
    submission: Submission::KernelPush,
    credentials: &[Credential::OAuthGrant],
    accounts: AccountPolicy::Allowed,
    max_session_secs: None,
    idle_shutdown_secs: None,
    quota: &[
        QuotaRule {
            what: "compute-units",
            limit:
                "Consumer runtimes bill Colab compute units, not Cloud; the API exposes no read of \
                    the remaining balance",
            reset: None,
            source: API_DOCS,
        },
        QuotaRule {
            what: "runtime-lifecycle",
            limit:
                "Runtimes are created and deleted only by explicit operator action; nothing here \
                    auto-creates one, because creation starts compute-unit billing",
            reset: None,
            source: RUNTIMES_DOCS,
        },
    ],
    use_scope: None,
    headline: "Batch only: the documented consumer API exposes no public ingress for an \
               API-created runtime, so serving is refused by name; runtimes bill compute units \
               and the CU balance is not readable.",
    sources: &[API_DOCS, PRICING, RUNTIMES_DOCS],
};
