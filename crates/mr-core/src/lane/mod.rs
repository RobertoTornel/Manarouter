//! What each GPU host can honestly be *for*, as data rather than as prose.
//!
//! ## Why this exists
//!
//! The rental work (issue #4) made Modal a real lane: a provider whose lifecycle Manarouter writes
//! and a relay that can reach it. Kaggle joined it as the batch lane: kernel push, poll, fetch
//! files, no inbound socket. Saturn Cloud, molab and Cerebrium were removed as lanes; the enum
//! below is the whole set this router supports.
//!
//! Kaggle's Terms §3 forbid one person operating more than one account, so "pool two accounts and
//! rotate" is outside what one operator may do. The submit-and-poll API itself works fine.
//!
//! ## Why that finding is a warning and not a refusal
//!
//! The first version of this module encoded it as [`AccountPolicy::Prohibited`] and had
//! [`plan_lane`] refuse a second account outright. That was the wrong shape for this product.
//! Manarouter is deployed for several people and each person brings their own account: one account
//! per person, pooled by the router. Kaggle's clause forbids one *operator* holding several, which
//! pooled single-owner accounts do not do, and a router that refused to hold the accounts its users
//! actually have could not serve them at all.
//!
//! Refusing is also not this module's call to make. So the finding is carried as a [`Warning`] that
//! quotes the clause and cites its URL, and the person running the deployment decides. What remains
//! a [`Refusal`] is only what is *physically* impossible — a lane with no inbound endpoint cannot
//! answer a request that arrives now, whatever the terms say — because that is a fact about the
//! platform rather than a judgement about the operator.
//!
//! ## What this module is not
//!
//! It is not a network client and not a deployment mechanism. It holds the facts that decide whether
//! a lane may be used for a given traffic shape, and it answers that question with no I/O. The
//! per-platform detail — Modal's generated app — lives in the sibling modules and in the conductor's
//! `gpu_api`.
//!
//! | Question | Answer |
//! |---|---|
//! | Can traffic reach this lane synchronously? | [`LaneFacts::shape`], [`LaneFacts::inbound`] |
//! | How is a job started — API, CLI, or a human? | [`LaneFacts::submission`] |
//! | May the operator run two accounts? | [`LaneFacts::accounts`] — advisory, see [`Warning`] |
//! | What stops working and when? | [`LaneFacts::max_session_secs`], [`LaneFacts::quota`] |
//! | Is this combination allowed at all? | [`plan_lane`] |
//!
//! ## The rule
//!
//! Every field that could be a guess is either `Option` or carries a `source`. "No free tier" and
//! "we did not find a free tier" are different answers, and only one of them may be printed as fact.

use std::fmt;

use serde::{Deserialize, Serialize};

pub mod colab;
pub mod kaggle;
pub mod modal;
pub mod serve;

/// A GPU host Manarouter knows how to talk about.
///
/// The discriminants are stable: they are what a snapshot or a config file would carry if a lane id
/// ever needs to be persisted, and renumbering them would silently reinterpret an old record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaneKind {
    /// Modal: proxy-token auth, a generated `modal_app.py`, `modal deploy` by hand.
    Modal = 0,
    /// Kaggle Notebooks: kernel push, poll, fetch files. No inbound socket.
    ///
    /// The discriminant is 2 because 1 belonged to Cerebrium, which was removed; the numbers are
    /// stable identifiers and are never renumbered.
    Kaggle = 2,
    /// Consumer Google Colab: one OAuth grant for the lane, runtimes created and deleted only by
    /// explicit operator action.
    ///
    /// The discriminant is 3 because 1 belonged to Cerebrium and 2 to Kaggle; the numbers are
    /// stable identifiers and are never renumbered.
    Colab = 3,
}

impl LaneKind {
    /// Every lane, in discriminant order. Used by the catalogue route and by the tests that assert
    /// no lane is missing a descriptor.
    pub const ALL: [LaneKind; 3] = [LaneKind::Modal, LaneKind::Kaggle, LaneKind::Colab];

    /// The wire id. Matches `#[serde(rename_all = "kebab-case")]`, and is what a URL or a config file
    /// carries. Kept as an explicit function because it is also used in error messages and in the
    /// panel, where serde is not in the picture.
    pub fn as_str(self) -> &'static str {
        match self {
            LaneKind::Modal => "modal",
            LaneKind::Kaggle => "kaggle",
            LaneKind::Colab => "colab",
        }
    }

    /// Parse a wire id. Case-sensitive: an id is a key, not a sentence.
    pub fn parse(value: &str) -> Option<LaneKind> {
        LaneKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
    }

    /// From a persisted discriminant. Returns `None` rather than panicking on an unknown number, so
    /// a newer writer's record is rejected instead of being read as some other lane.
    pub fn from_u8(value: u8) -> Option<LaneKind> {
        LaneKind::ALL.into_iter().find(|kind| *kind as u8 == value)
    }

    /// The descriptor. Total by construction: every variant has one.
    pub fn facts(self) -> &'static LaneFacts {
        match self {
            LaneKind::Modal => &modal::FACTS,
            LaneKind::Kaggle => &kaggle::FACTS,
            LaneKind::Colab => &colab::FACTS,
        }
    }
}

impl fmt::Display for LaneKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How traffic can reach a lane. This is the field that decides whether a lane can be a provider at
/// all: collapsing `Batch` into `Serving` would promise Kaggle a request path that does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaneShape {
    /// An inbound HTTP endpoint answers a request while it is open.
    Serving,
    /// Work is submitted, runs to completion unattended, and is collected as files.
    Batch,
}

impl LaneShape {
    pub fn as_str(self) -> &'static str {
        match self {
            LaneShape::Serving => "serving",
            LaneShape::Batch => "batch",
        }
    }

    /// Whether a synchronous chat completion could ever be answered here.
    pub fn answers_requests(self) -> bool {
        matches!(self, LaneShape::Serving)
    }
}

/// Where a running session can be reached from. Separate from [`LaneShape`] because a serving lane
/// could still be owner-only in principle: it serves requests, but not to the relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Inbound {
    /// A public HTTPS endpoint with path passthrough: the relay can call it directly.
    PublicEndpoint,
    /// No inbound socket at all. Results come back as files.
    None,
}

impl Inbound {
    pub fn as_str(self) -> &'static str {
        match self {
            Inbound::PublicEndpoint => "public-endpoint",
            Inbound::None => "none",
        }
    }
}

/// How a run is started. Every kind here can be driven by a process: a lane a person has to open by
/// hand is not a lane this router can offer, so the vocabulary does not pretend otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Submission {
    /// A CLI that a process can drive unattended with a token in the environment.
    Cli,
    /// A notebook/kernel push that runs server-side.
    KernelPush,
}

impl Submission {
    pub fn as_str(self) -> &'static str {
        match self {
            Submission::Cli => "cli",
            Submission::KernelPush => "kernel-push",
        }
    }
}

/// The credential a lane's control plane wants, so a setup flow asks for the right thing and a
/// wrong kind produces a named mismatch rather than a 401 that looks like a bad key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Credential {
    /// Two-part proxy token, sent as platform-specific headers.
    ProxyTokenPair,
    /// A personal API token, bearer.
    ApiToken,
    /// A Google OAuth grant document: an access token plus the client and refresh fields that
    /// renew it. The consumer Colab lane's one credential.
    OAuthGrant,
}

impl Credential {
    pub fn as_str(self) -> &'static str {
        match self {
            Credential::ProxyTokenPair => "proxy-token-pair",
            Credential::ApiToken => "api-token",
            Credential::OAuthGrant => "oauth-grant",
        }
    }
}

/// Whether the platform permits more than one account for one operator.
///
/// This field carries the two stop signs found in research, and it is deliberately **advisory**:
/// [`plan_lane`] turns `Prohibited` into a [`Warning`], never into a refusal. The operator's ruling
/// is that this router is deployed for several people and each person brings their own account, so
/// pooling accounts is the intended shape rather than a bypass — and a router that refused to hold
/// the accounts its users actually have would be unable to serve them at all.
///
/// The clause is still quoted verbatim and still travels with the verdict, because the operator is
/// entitled to know what the platform wrote before deciding. What changed is who decides: the
/// person running the deployment, not this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "verdict")]
pub enum AccountPolicy {
    /// Several accounts are permitted, or at least not addressed by the terms.
    Allowed,
    /// More than one account is forbidden, in the platform's own words.
    Prohibited {
        /// The clause, quoted rather than paraphrased, because a paraphrase is arguable.
        clause: &'static str,
        /// Where the clause was read.
        source: &'static str,
    },
}

impl AccountPolicy {
    /// Whether the platform's terms forbid one person holding several accounts.
    ///
    /// This decides what the panel *says*, not what the router *does*: no code path refuses a
    /// second account on the strength of it. See the type's own documentation for why.
    pub fn is_prohibited(self) -> bool {
        matches!(self, AccountPolicy::Prohibited { .. })
    }

    /// The clause and its source, when the platform wrote one.
    pub fn clause(self) -> Option<(&'static str, &'static str)> {
        match self {
            AccountPolicy::Allowed => None,
            AccountPolicy::Prohibited { clause, source } => Some((clause, source)),
        }
    }
}

/// A quota that stops work at a known boundary. The limit is a string because platforms state rules,
/// not numbers: "30 hours or sometimes higher depending on demand" is the fact, and parsing it into
/// `30.0` would invent precision the platform did not offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QuotaRule {
    /// What is rationed: `gpu-hours`, `sessions`, `apps`.
    pub what: &'static str,
    /// The rule in the platform's own terms.
    pub limit: &'static str,
    /// Whether the counter resets, and how often.
    pub reset: Option<&'static str>,
    pub source: &'static str,
}

/// A restriction on what the lane's compute may be used for. Distinct from [`AccountPolicy`]: one
/// bounds how many identities, the other bounds whose traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Restriction {
    pub text: &'static str,
    pub source: &'static str,
}

/// Everything this crate knows about one platform, with provenance.
///
/// Serialised as-is by the conductor's `GET /api/lanes`, so the panel renders the same facts the
/// refusal logic uses instead of a second copy that can drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LaneFacts {
    pub kind: LaneKind,
    /// The wire id, repeated here so a serialised descriptor is self-describing.
    pub id: &'static str,
    /// What a person calls it.
    pub display: &'static str,
    pub shape: LaneShape,
    pub inbound: Inbound,
    pub submission: Submission,
    /// Every credential the lane needs, in the order a setup flow should ask for them.
    pub credentials: &'static [Credential],
    pub accounts: AccountPolicy,
    /// Wall-clock ceiling on one session, where the platform states one.
    pub max_session_secs: Option<u64>,
    /// Idle shutdown, where the platform states one. This is the number that decides whether a
    /// keep-warm strategy is possible at all.
    pub idle_shutdown_secs: Option<u64>,
    pub quota: &'static [QuotaRule],
    pub use_scope: Option<Restriction>,
    /// One sentence a person needs before choosing this lane.
    pub headline: &'static str,
    /// Every page the facts above were read from. Never empty: an uncited descriptor is a rumour.
    pub sources: &'static [&'static str],
}

impl LaneFacts {
    /// Whether a synchronous request could be answered here by a router with no human in the loop.
    pub fn serves_traffic(&self) -> bool {
        self.shape.answers_requests() && matches!(self.inbound, Inbound::PublicEndpoint)
    }
}

/// The traffic a caller intends to send. Asked of the caller because the same lane can be acceptable
/// for batch work and unacceptable for a chat request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Traffic {
    /// Request in, tokens out, while the caller waits. What the relay's `/v1/chat/completions` does.
    Synchronous,
    /// Submit, wait minutes, collect files. What the batch lane does.
    Batch,
}

impl Traffic {
    pub fn as_str(self) -> &'static str {
        match self {
            Traffic::Synchronous => "synchronous",
            Traffic::Batch => "batch",
        }
    }
}

/// Why a lane may not be used as asked. Coded so a client can branch on it, and quoted so a person
/// can check it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    /// Stable machine code: `no_account`, `lane_is_batch_only`, `lane_is_owner_only`.
    pub code: &'static str,
    /// One sentence, naming the lane.
    pub message: String,
    /// The platform's own words, where a clause is the reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clause: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
}

/// Something the operator should know before running this lane, which is not a reason to refuse it.
///
/// The same shape as [`Refusal`] on purpose: a warning quotes the platform's clause and its source
/// exactly as a refusal would, so a panel renders both through one code path and neither loses the
/// citation. The difference is only what the caller does with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Warning {
    /// Stable machine code: `multiple_accounts_forbidden`, `third_party_traffic_restricted`.
    pub code: &'static str,
    /// One sentence, naming the lane.
    pub message: String,
    /// The platform's own words, where a clause is the reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clause: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
}

/// The answer to "may I use this lane this way?".
///
/// A list of refusals rather than a `Result`: reporting every problem at once is what lets a panel
/// show the whole objection instead of one line at a time, and an empty list is the success case.
///
/// [`LanePlan::warnings`] carries the platform's terms, which inform the operator without
/// overriding them. `usable` deliberately ignores warnings: a lane the terms discourage is still a
/// lane this router must be able to run, because the person deploying it makes that call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LanePlan {
    pub lane: LaneKind,
    pub id: &'static str,
    pub traffic: Traffic,
    /// How many accounts were asked for, echoed so a stored plan is readable on its own.
    pub accounts: usize,
    pub usable: bool,
    pub refusals: Vec<Refusal>,
    /// Advisory findings. Never affect `usable`.
    pub warnings: Vec<Warning>,
}

/// Decide whether a lane may carry the intended traffic with the intended number of accounts.
///
/// It *refuses* only what is physically impossible, because a capability is not a policy:
///
/// * synchronous traffic on a lane with no public inbound endpoint.
///
/// It *warns*, quoting the clause, where the platform's terms discourage the arrangement — several
/// accounts, or serving other people. These are findings the operator is entitled to see and not
/// this module's decision to make: the router is deployed for several people and each brings their
/// own account, so a hard refusal here would make the product unable to run at all, and a warning
/// that still cites the platform's own words is the honest form for "the terms say otherwise".
///
/// It does not check quotas against live usage: that needs a clock and a counter, and this module
/// has neither. A quota-exhausted lane fails at submission, which is the honest place for it.
pub fn plan_lane(
    lane: LaneKind,
    traffic: Traffic,
    accounts: usize,
    for_third_parties: bool,
) -> LanePlan {
    let facts = lane.facts();
    let mut refusals = Vec::new();

    if accounts == 0 {
        refusals.push(Refusal {
            code: "no_account",
            message: format!(
                "{} needs at least one account before it can run anything",
                facts.display
            ),
            clause: None,
            source: None,
        });
    }

    if traffic == Traffic::Synchronous && !facts.serves_traffic() {
        refusals.push(match facts.shape {
            LaneShape::Batch => Refusal {
                code: "lane_is_batch_only",
                message: format!(
                    "{} runs submitted jobs and returns files; it has no endpoint a chat request \
                     can be answered from",
                    facts.display
                ),
                clause: None,
                source: Some(facts.sources[0]),
            },
            LaneShape::Serving => Refusal {
                code: "lane_is_owner_only",
                message: format!(
                    "{} is reachable only from your own machine or a tunnel you open by hand",
                    facts.display
                ),
                clause: None,
                source: Some(facts.sources[0]),
            },
        });
    }

    let mut warnings = Vec::new();

    if accounts > 1 {
        if let Some((clause, source)) = facts.accounts.clause() {
            warnings.push(Warning {
                code: "multiple_accounts_forbidden",
                message: format!(
                    "{} allows one account per person; {} accounts is more than the platform's terms \
                     permit one operator, so pool accounts only where each belongs to a different \
                     person",
                    facts.display, accounts
                ),
                clause: Some(clause),
                source: Some(source),
            });
        }
    }

    if for_third_parties {
        if let Some(restriction) = facts.use_scope {
            warnings.push(Warning {
                code: "third_party_traffic_restricted",
                message: format!(
                    "{} limits its compute to your own work, so serving other people's requests \
                     through it is outside the licence",
                    facts.display
                ),
                clause: Some(restriction.text),
                source: Some(restriction.source),
            });
        }
    }

    LanePlan {
        lane,
        id: facts.id,
        traffic,
        accounts,
        usable: refusals.is_empty(),
        refusals,
        warnings,
    }
}
