use std::fmt;

use serde::{Deserialize, Serialize};

pub mod colab;
pub mod kaggle;
pub mod modal;
pub mod serve;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaneKind {
    Modal = 0,
    Kaggle = 2,
    Colab = 3,
}

impl LaneKind {
    pub const ALL: [LaneKind; 3] = [LaneKind::Modal, LaneKind::Kaggle, LaneKind::Colab];

    pub fn as_str(self) -> &'static str {
        match self {
            LaneKind::Modal => "modal",
            LaneKind::Kaggle => "kaggle",
            LaneKind::Colab => "colab",
        }
    }

    pub fn parse(value: &str) -> Option<LaneKind> {
        LaneKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
    }

    pub fn from_u8(value: u8) -> Option<LaneKind> {
        LaneKind::ALL.into_iter().find(|kind| *kind as u8 == value)
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaneShape {
    Serving,
    Batch,
}

impl LaneShape {
    pub fn as_str(self) -> &'static str {
        match self {
            LaneShape::Serving => "serving",
            LaneShape::Batch => "batch",
        }
    }

    pub fn answers_requests(self) -> bool {
        matches!(self, LaneShape::Serving)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Inbound {
    PublicEndpoint,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Submission {
    Cli,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Credential {
    ProxyTokenPair,
    ApiToken,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "verdict")]
pub enum AccountPolicy {
    Allowed,
    Prohibited {
        clause: &'static str,
        source: &'static str,
    },
}

impl AccountPolicy {
    pub fn is_prohibited(self) -> bool {
        matches!(self, AccountPolicy::Prohibited { .. })
    }

    pub fn clause(self) -> Option<(&'static str, &'static str)> {
        match self {
            AccountPolicy::Allowed => None,
            AccountPolicy::Prohibited { clause, source } => Some((clause, source)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QuotaRule {
    pub what: &'static str,
    pub limit: &'static str,
    pub reset: Option<&'static str>,
    pub source: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Restriction {
    pub text: &'static str,
    pub source: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LaneFacts {
    pub kind: LaneKind,
    pub id: &'static str,
    pub display: &'static str,
    pub shape: LaneShape,
    pub inbound: Inbound,
    pub submission: Submission,
    pub credentials: &'static [Credential],
    pub accounts: AccountPolicy,
    pub max_session_secs: Option<u64>,
    pub idle_shutdown_secs: Option<u64>,
    pub quota: &'static [QuotaRule],
    pub use_scope: Option<Restriction>,
    pub headline: &'static str,
    pub sources: &'static [&'static str],
}

impl LaneFacts {
    pub fn serves_traffic(&self) -> bool {
        self.shape.answers_requests() && matches!(self.inbound, Inbound::PublicEndpoint)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Traffic {
    Synchronous,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clause: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Warning {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clause: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LanePlan {
    pub lane: LaneKind,
    pub id: &'static str,
    pub traffic: Traffic,
    pub accounts: usize,
    pub usable: bool,
    pub refusals: Vec<Refusal>,
    pub warnings: Vec<Warning>,
}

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
