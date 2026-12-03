//! Colab: the consumer Google Colab lane — compute units, not Cloud billing.
//!
//! Colab is a lane over the **consumer** API (`colaboratory.googleapis.com`, `v1beta`
//! runtimes / `v1` operations — not Colab Enterprise). It rents nothing and creates no runtime
//! on its own: every runtime is an explicit operator action, because consumer runtimes bill
//! **Colab compute units** (CUs), and this router exposes no read of the CU balance — the
//! conductor's status route reports `compute_units_remaining: "unknown"` rather than inventing a
//! number. This descriptor exists so the panel's account form can say what `colab` bills in
//! instead of showing Modal's plan table, and so the lane catalogue carries the lane at all.
//!
//! Every field that could be a guess is either `Option` or carries a source. "No public CU
//! endpoint" and "we did not find one" are different answers, and only one may be printed as
//! fact.

use super::{
    AccountPolicy, Credential, Inbound, LaneFacts, LaneKind, LaneShape, QuotaRule, Submission,
};

/// Where the consumer API surface and its scopes were read.
pub const API_DOCS: &str = "https://colab.research.google.com/";
/// Where the compute-unit model and the plan table were read.
pub const PRICING: &str = "https://colab.research.google.com/signup";
/// Where the runtime lifecycle (create/delete, `connectionInfo`) was read.
pub const RUNTIMES_DOCS: &str =
    "https://developers.google.com/colab/api/reference/rest/v1beta/runtimes";

/// The Colab lane's descriptor.
///
/// The shape is `Batch`/`Inbound::None` for the same reason Kaggle's is: the documented
/// consumer API exposes no public ingress for an API-created runtime, so the lane refuses
/// serving by name (`no_documented_ingress`) instead of pretending a routable endpoint exists.
/// Jobs run on a runtime the operator created, through the documented Jupyter REST surface.
pub static FACTS: LaneFacts = LaneFacts {
    kind: LaneKind::Colab,
    id: "colab",
    display: "Google Colab",
    shape: LaneShape::Batch,
    inbound: Inbound::None,
    // A job is submitted against a connected runtime; nothing is pushed to a notebook server.
    submission: Submission::KernelPush,
    // One OAuth grant for the whole lane: the `colaboratory` scope (write) or its
    // `colaboratory.readonly` sibling (read).
    credentials: &[Credential::OAuthGrant],
    accounts: AccountPolicy::Allowed,
    // Consumer runtimes have no documented wall-clock ceiling; the 12 h figure some notebook
    // sessions quote is not a Colab contract, so it stays absent rather than guessed.
    max_session_secs: None,
    // No documented idle-shutdown contract for API-created runtimes.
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
