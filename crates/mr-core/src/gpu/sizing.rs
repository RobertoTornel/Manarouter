use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::arch::{ArchFacts, KvTopology};
use super::catalog::{self, VramSource};
use crate::rental::FactSource;

pub const DEFAULT_GPU_MEMORY_UTILIZATION: f64 = 0.92;

pub const DEFAULT_BLOCK_SIZE: u64 = 64;

pub const DEFAULT_OVERHEAD_BYTES: u64 = 8_589_934_592;

pub const CALIBRATION_WEIGHTS_BYTES: u64 = 27_781_427_952;

pub const GIB: u64 = 1_073_741_824;

pub const OVERHEAD_SPREAD_BYTES: u64 = 644_245_094;

pub const REPORTED_CONTEXTS: [u64; 3] = [2_048, 8_192, 32_768];

pub const ALIGNMENT_WARNING_SHARE_PCT: u64 = 1;

pub const HONEST_ACCURACY_PCT: f64 = 2.0;

pub const GDN_STATE_BYTES_REFERENCE_MODEL: u64 = 78_446_592;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SizingConfidence {
    Analytic,
    Calibrated,
    Unavailable,
}

impl SizingConfidence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Analytic => "analytic",
            Self::Calibrated => "calibrated",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasuredReference {
    pub kv_pool_tokens: u64,
    pub card: String,
    pub source: String,
    #[serde(default)]
    pub measured_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationPoint {
    pub repo: String,
    pub card: String,
    pub kv_cache_dtype: String,
    pub max_model_len: u64,
    pub kv_pool_tokens: u64,
    pub weights_bytes: u64,
    #[serde(default)]
    pub cold_start_secs: Option<(f64, f64)>,
    #[serde(default)]
    pub cold_start_note: Option<String>,
    pub source: FactSource,
    pub source_url: String,
    #[serde(default)]
    pub measured_at: Option<String>,
}

pub fn calibration_points() -> &'static [CalibrationPoint] {
    static POINTS: OnceLock<Vec<CalibrationPoint>> = OnceLock::new();
    POINTS.get_or_init(|| {
        vec![
            CalibrationPoint {
                repo: "orcarouter/Qwen3.8-27B-Uncensored-FP8".to_string(),
                card: "RTX-PRO-6000".to_string(),
                kv_cache_dtype: "fp8".to_string(),
                max_model_len: 262_144,
                kv_pool_tokens: 1_777_758,
                weights_bytes: CALIBRATION_WEIGHTS_BYTES,
                cold_start_secs: Some((160.0, 181.0)),
                cold_start_note: None,
                source: FactSource::Observed,
                source_url: "https://github.com/RobertoTornel/Manarouter/blob/7a6621ba71bedffcd101d1e0d97fafbeb7d03890/docs/research/issue-4-spec.md".to_string(),
                measured_at: None,
            },
            CalibrationPoint {
                repo: "orcarouter/Qwen3.8-27B-Uncensored-FP8".to_string(),
                card: "L40S".to_string(),
                kv_cache_dtype: "fp8".to_string(),
                max_model_len: 8192,
                kv_pool_tokens: 281_729,
                weights_bytes: CALIBRATION_WEIGHTS_BYTES,
                cold_start_secs: None,
                cold_start_note: Some(
                    "one figure (~110 s) is recorded, so no range is claimed here".to_string(),
                ),
                source: FactSource::Observed,
                source_url: "https://github.com/RobertoTornel/Manarouter/blob/7a6621ba71bedffcd101d1e0d97fafbeb7d03890/docs/research/issue-4-spec.md".to_string(),
                measured_at: None,
            },
        ]
    })
}

pub fn calibration_for(
    repo: &str,
    card: &str,
    kv_cache_dtype: &str,
) -> Option<&'static CalibrationPoint> {
    let repo = repo.trim();
    let card = card.trim().to_ascii_lowercase();
    let dtype = kv_cache_dtype.trim().to_ascii_lowercase();
    calibration_points().iter().find(|point| {
        point.repo.eq_ignore_ascii_case(repo)
            && point.card.to_ascii_lowercase() == card
            && point.kv_cache_dtype.to_ascii_lowercase() == dtype
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SizingRequest {
    pub gpu_id: String,
    #[serde(default)]
    pub vram_bytes: Option<u64>,
    pub weights_bytes: u64,
    pub kv_cache_dtype: String,
    pub max_model_len: u64,
    #[serde(default)]
    pub max_num_seqs: Option<u64>,
    #[serde(default = "default_utilization")]
    pub gpu_memory_utilization: f64,
    #[serde(default = "default_overhead")]
    pub overhead_bytes: u64,
    #[serde(default = "default_block_size")]
    pub block_size: u64,
    #[serde(default)]
    pub kv_bytes_per_token: Option<u64>,
    #[serde(default)]
    pub architecture: Option<ArchFacts>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub measured: Option<MeasuredReference>,
    #[serde(default)]
    pub contexts: Vec<u64>,
}

fn default_utilization() -> f64 {
    DEFAULT_GPU_MEMORY_UTILIZATION
}

fn default_overhead() -> u64 {
    DEFAULT_OVERHEAD_BYTES
}

fn default_block_size() -> u64 {
    DEFAULT_BLOCK_SIZE
}

impl SizingRequest {
    pub fn new(
        gpu_id: impl Into<String>,
        weights_bytes: u64,
        kv_cache_dtype: impl Into<String>,
        max_model_len: u64,
    ) -> Self {
        Self {
            gpu_id: gpu_id.into(),
            vram_bytes: None,
            weights_bytes,
            kv_cache_dtype: kv_cache_dtype.into(),
            max_model_len,
            max_num_seqs: None,
            gpu_memory_utilization: DEFAULT_GPU_MEMORY_UTILIZATION,
            overhead_bytes: DEFAULT_OVERHEAD_BYTES,
            block_size: DEFAULT_BLOCK_SIZE,
            kv_bytes_per_token: None,
            architecture: None,
            repo: None,
            measured: None,
            contexts: Vec::new(),
        }
    }

    pub fn with_architecture(mut self, repo: impl Into<String>, architecture: ArchFacts) -> Self {
        self.repo = Some(repo.into());
        self.architecture = Some(architecture);
        self
    }

    pub fn with_measurement(mut self, measured: MeasuredReference) -> Self {
        self.measured = Some(measured);
        self
    }

    pub fn with_vram_bytes(mut self, vram_bytes: u64) -> Self {
        self.vram_bytes = Some(vram_bytes);
        self
    }

    pub fn with_contexts(mut self, contexts: impl IntoIterator<Item = u64>) -> Self {
        self.contexts = contexts.into_iter().collect();
        self
    }
}

impl Default for SizingRequest {
    fn default() -> Self {
        Self::new("", 0, "auto", 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsAtContext {
    pub context_len: u64,
    pub blocks_per_session: u64,
    pub bytes_per_session: u64,
    pub sessions: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SizingResult {
    pub gpu: String,
    pub vram_bytes: Option<u64>,
    pub vram_source: Option<VramSource>,
    pub usable_vram_bytes: Option<u64>,
    pub weights_bytes: u64,
    pub kv_cache_dtype: String,
    pub kv_bytes_per_element: Option<u32>,
    pub max_model_len: u64,
    pub gpu_memory_utilization: f64,
    pub overhead_bytes: u64,
    pub kv_budget_bytes: i64,
    pub kv_bytes_per_token: Option<u64>,
    pub kv_bytes_per_token_basis: Option<String>,
    pub kv_pool_tokens: Option<u64>,
    pub kv_blocks: Option<u64>,
    pub kv_pool_tokens_aligned: Option<u64>,
    pub kv_bytes_per_session_at_max_len: Option<u64>,
    pub simultaneous_sessions_at_max_len: Option<u64>,
    pub simultaneous_sessions_at: Vec<SessionsAtContext>,
    pub max_num_seqs_effective: Option<u64>,
    pub measured_reference: Option<MeasuredReference>,
    pub delta_vs_measurement_pct: Option<f64>,
    pub implied_overhead_bytes: Option<i64>,
    pub confidence: SizingConfidence,
    pub arch_source: Option<String>,
    pub rejection: Option<String>,
    pub assumptions: Vec<String>,
    pub warnings: Vec<String>,
}

impl SizingResult {
    pub fn is_usable(&self) -> bool {
        self.kv_pool_tokens.is_some()
    }
}

pub fn size_deployment(request: &SizingRequest) -> SizingResult {
    let mut warnings: Vec<String> = Vec::new();
    let mut assumptions: Vec<String> = Vec::new();
    let mut rejection: Option<String> = None;

    let card = catalog::gpu_by_id(&request.gpu_id);
    if card.is_none() {
        warnings.push(format!(
            "`{}` is not a card in the catalog, so no VRAM figure is available and no pool can be \
             computed. Sizing against an unknown card is refused rather than assumed",
            request.gpu_id
        ));
    }

    let usable_vram_bytes = card.and_then(|card| card.usable_vram_bytes);
    let vram_bytes = request
        .vram_bytes
        .or_else(|| card.and_then(|card| card.vram_for_sizing()));
    let vram_source = card.and_then(|card| card.vram_source);

    assumptions.push(format!(
        "gpu_memory_utilization = {} of the card's VRAM is shared between the weights and the KV \
         cache; that is vLLM's own default and not a measurement of this card",
        request.gpu_memory_utilization
    ));
    if request.overhead_bytes == DEFAULT_OVERHEAD_BYTES {
        assumptions.push(format!(
            "overhead_bytes = {DEFAULT_OVERHEAD_BYTES} (8 GiB) is a calibrated constant, not a \
             measurement: the operator's two runs imply 7.27 GiB on the RTX PRO 6000 and 7.85 GiB \
             on the L40S, so the two fits agree to ±0.6 GiB. The shipped round 8 GiB sits above both \
             of them — 0.15 GiB above the higher fit, 0.73 GiB above the lower — so it charges \
             overhead rather than overstating the cache. It covers the CUDA context, the vLLM \
             runtime, activation peaks during prefill, and on a hybrid linear-attention model the \
             fixed recurrent state as well"
        ));
    } else {
        assumptions.push(format!(
            "overhead_bytes = {} was supplied by the caller and replaces the shipped 8 GiB default",
            request.overhead_bytes
        ));
    }
    assumptions.push(format!(
        "block_size = {} tokens, so a session is allocated in whole blocks and the pool's own size \
         is a whole number of blocks",
        request.block_size
    ));

    if card.is_none() {
        rejection = Some(format!("unknown card `{}`", request.gpu_id));
    } else if vram_bytes.is_none() {
        rejection = Some(format!(
            "the catalog holds no VRAM figure for `{}`, so the budget cannot be computed",
            request.gpu_id
        ));
    } else if !(request.gpu_memory_utilization > 0.0 && request.gpu_memory_utilization <= 1.0) {
        rejection = Some(format!(
            "gpu_memory_utilization = {} is outside (0, 1]; clamping it would hide the mistake",
            request.gpu_memory_utilization
        ));
    } else if request.block_size == 0 {
        rejection = Some("block_size = 0 cannot describe an allocation unit".to_string());
    } else if request.max_model_len == 0 {
        rejection = Some(
            "max_model_len = 0 means no session could ever hold a token; state the context the \
             deployment will be served at"
                .to_string(),
        );
    }

    if rejection.is_none() && request.weights_bytes == 0 {
        warnings.push(
            "weights_bytes = 0 makes every remaining byte look like cache; a real checkpoint \
             occupies gigabytes, so check the figure before trusting the pool"
                .to_string(),
        );
    }

    if let (Some(nominal), Some(usable)) = (vram_bytes, usable_vram_bytes) {
        if nominal == usable {
            warnings.push(format!(
                "the card was sized against the operator-measured usable {:.1} GiB, not the nominal \
                 figure; the difference is what the driver and the display take",
                usable as f64 / GIB as f64
            ));
        }
    }

    let mut kv_bytes_per_element: Option<u32> = None;
    let mut kv_bytes_per_token: Option<u64> = None;
    let mut basis: Option<String> = None;
    let mut arch_source: Option<String> = None;
    let mut confidence = SizingConfidence::Unavailable;

    if rejection.is_none() {
        if let Some(override_bytes) = request.kv_bytes_per_token {
            if override_bytes == 0 {
                rejection = Some(
                    "kv_bytes_per_token = 0 is not a cache; supply the figure the engine reported \
                     or leave it out and let the architecture decide"
                        .to_string(),
                );
            } else {
                kv_bytes_per_token = Some(override_bytes);
                basis = Some(format!(
                    "{override_bytes} bytes/token was supplied by the caller rather than derived \
                     from the checkpoint's architecture"
                ));
                arch_source = Some("request".to_string());
                confidence = SizingConfidence::Calibrated;
                assumptions.push(
                    "the per-token figure is the caller's, so this result is only as good as the \
                     run it came from"
                        .to_string(),
                );
            }
        } else if let Some(architecture) = request.architecture.as_ref() {
            match resolve_kv_width(architecture, &request.kv_cache_dtype, &mut warnings) {
                Ok(width) => {
                    kv_bytes_per_element = Some(width);
                    let geometry = architecture.kv_geometry(width, &request.kv_cache_dtype);
                    if let Some(warning) = geometry.warning.clone() {
                        warnings.push(warning);
                    }
                    match geometry.kv_bytes_per_token {
                        Some(bytes) => {
                            kv_bytes_per_token = Some(bytes);
                            basis = Some(geometry.basis.clone());
                            arch_source = Some(
                                request
                                    .repo
                                    .clone()
                                    .unwrap_or_else(|| "request".to_string()),
                            );
                            confidence = SizingConfidence::Analytic;
                            if geometry.topology == KvTopology::HybridLinear {
                                assumptions.push(hybrid_state_assumption());
                            }
                        }
                        None => {
                            rejection = geometry.problem.clone().or_else(|| {
                                Some(
                                    "the architecture did not yield a per-token figure".to_string(),
                                )
                            });
                        }
                    }
                }
                Err(reason) => rejection = Some(reason),
            }
        } else {
            rejection = Some(
                "no architecture and no kv_bytes_per_token: there is nothing to derive a \
                 per-token figure from, and inventing a default would produce a confident wrong \
                 answer"
                    .to_string(),
            );
        }
    }

    let scaled = if rejection.is_some() {
        None
    } else {
        vram_bytes
            .map(|vram| (vram as f64) * request.gpu_memory_utilization)
            .filter(|value| value.is_finite() && *value >= 0.0 && *value <= i64::MAX as f64)
            .map(|value| value.floor() as i64)
    };
    let kv_budget_bytes = match scaled {
        Some(scaled) => {
            let budget = i128::from(scaled)
                .saturating_sub(i128::from(request.weights_bytes))
                .saturating_sub(i128::from(request.overhead_bytes));
            i64::try_from(budget).unwrap_or(i64::MIN)
        }
        None => 0,
    };

    if rejection.is_none() && kv_budget_bytes < 0 {
        rejection =
            Some(format!(
            "the weights ({} bytes) and the overhead ({} bytes) exceed the usable {} bytes, so no \
             KV cache fits at all",
            request.weights_bytes, request.overhead_bytes, scaled.unwrap_or_default()
        ));
    }

    let mut kv_pool_tokens = None;
    let mut kv_blocks = None;
    let mut kv_pool_tokens_aligned = None;
    let mut bytes_per_session_at_max_len = None;
    let mut sessions_at_max_len = None;
    let mut max_num_seqs_effective = None;
    let mut sessions_at: Vec<SessionsAtContext> = Vec::new();
    let mut implied_overhead_bytes = None;
    let mut delta_vs_measurement_pct = None;

    if let (Some(bytes_per_token), Some(measurement)) =
        (kv_bytes_per_token, request.measured.as_ref())
    {
        if let Some(scaled) = scaled {
            let measured_cache =
                i128::from(measurement.kv_pool_tokens).saturating_mul(i128::from(bytes_per_token));
            let implied = i64::try_from(
                i128::from(scaled)
                    .saturating_sub(i128::from(request.weights_bytes))
                    .saturating_sub(measured_cache),
            )
            .unwrap_or(i64::MIN);
            implied_overhead_bytes = Some(implied);
            if implied < 0 {
                rejection = Some(format!(
                    "the measurement implies a negative overhead ({implied} bytes): no fixed cost \
                     can make {} bytes/token and {} measured tokens agree, so the per-token figure \
                     does not describe this model on this card and is refused rather than clamped",
                    bytes_per_token, measurement.kv_pool_tokens
                ));
            }
        }
    }

    if rejection.is_none() {
        if let Some(bytes_per_token) = kv_bytes_per_token {
            let budget = kv_budget_bytes.max(0) as u64;
            let tokens = budget / bytes_per_token;
            kv_pool_tokens = Some(tokens);
            let blocks = tokens / request.block_size;
            kv_blocks = Some(blocks);
            kv_pool_tokens_aligned = Some(blocks * request.block_size);
            let per_session = bytes_per_token.saturating_mul(request.max_model_len);
            bytes_per_session_at_max_len = Some(per_session);

            let sessions_here = sessions_for(blocks, request.max_model_len, request.block_size);
            sessions_at_max_len = Some(sessions_here);
            max_num_seqs_effective = Some(match request.max_num_seqs {
                Some(requested) => {
                    if requested > sessions_here {
                        warnings.push(format!(
                            "--max-num-seqs {requested} cannot be met: at a {}-token context the \
                             cache holds {sessions_here} sessions, so the effective value is \
                             {sessions_here}. Lower --max-model-len or expect preemption",
                            request.max_model_len
                        ));
                    }
                    requested.min(sessions_here)
                }
                None => sessions_here,
            });

            let mut contexts: Vec<u64> = REPORTED_CONTEXTS
                .iter()
                .copied()
                .chain(request.contexts.iter().copied())
                .chain(std::iter::once(request.max_model_len))
                .collect();
            contexts.sort_unstable();
            contexts.dedup();
            sessions_at = contexts
                .into_iter()
                .map(|context_len| {
                    let blocks_per_session = blocks_for(context_len, request.block_size);
                    SessionsAtContext {
                        context_len,
                        blocks_per_session,
                        bytes_per_session: bytes_per_token.saturating_mul(context_len),
                        sessions: Some(blocks / blocks_per_session.max(1)),
                    }
                })
                .collect();

            if let Some(measurement) = request.measured.as_ref() {
                if measurement.kv_pool_tokens > 0 {
                    let delta = (tokens as f64 - measurement.kv_pool_tokens as f64)
                        / measurement.kv_pool_tokens as f64
                        * 100.0;
                    delta_vs_measurement_pct = Some((delta * 100.0).round() / 100.0);
                }
                warnings.push(format!(
                    "this prediction is compared against a measurement ({}, {} tokens, {}) — the \
                     comparison is a consistency check, not independent validation: the 8 GiB \
                     overhead constant was calibrated on that same pair of runs, so agreement there \
                     is partly the fit agreeing with itself",
                    measurement.card, measurement.kv_pool_tokens, measurement.source
                ));
                if request.overhead_bytes != DEFAULT_OVERHEAD_BYTES {
                    warnings.push(
                        "the overhead was overridden, so the comparison against the shipped \
                         calibration no longer means what it did"
                            .to_string(),
                    );
                }
            }

            if let Some(aligned) = kv_pool_tokens_aligned {
                let remainder = tokens.saturating_sub(aligned);
                let material = (remainder as u128) * 100
                    >= (tokens as u128) * ALIGNMENT_WARNING_SHARE_PCT as u128;
                if aligned != tokens && material {
                    warnings.push(format!(
                        "the pool is {tokens} tokens, but blocks of {} hold {aligned}: the \
                         remainder of {remainder} tokens ({:.1} % of the pool) is unusable and the \
                         aligned figure is the one to quote to the engine",
                        request.block_size,
                        (remainder as f64) * 100.0 / (tokens as f64)
                    ));
                }
            }

            if kv_pool_tokens == Some(0) {
                warnings.push(
                    "the budget is smaller than one token of cache, so the model fits but serves \
                     nothing: the context length or the card is wrong"
                        .to_string(),
                );
            }
        }
    }

    if rejection.is_some() {
        confidence = SizingConfidence::Unavailable;
        kv_pool_tokens = None;
        kv_blocks = None;
        kv_pool_tokens_aligned = None;
        bytes_per_session_at_max_len = None;
        sessions_at_max_len = None;
        max_num_seqs_effective = None;
        sessions_at.clear();
        if let Some(reason) = rejection.as_ref() {
            warnings.push(reason.clone());
        }
    }

    if confidence == SizingConfidence::Analytic {
        assumptions.push(format!(
            "the per-token figure comes from the checkpoint's published architecture and one \
             calibrated overhead; against the operator's measurements the model predicts 1 753 957 \
             tokens where 1 777 758 were measured on the RTX PRO 6000 (−1.34 %) and 276 775 where \
             281 729 were measured on the L40S (−1.76 %), so the honest claim is ±{HONEST_ACCURACY_PCT:.0} %"
        ));
    }

    SizingResult {
        gpu: request.gpu_id.clone(),
        vram_bytes,
        vram_source,
        usable_vram_bytes,
        weights_bytes: request.weights_bytes,
        kv_cache_dtype: request.kv_cache_dtype.clone(),
        kv_bytes_per_element,
        max_model_len: request.max_model_len,
        gpu_memory_utilization: request.gpu_memory_utilization,
        overhead_bytes: request.overhead_bytes,
        kv_budget_bytes,
        kv_bytes_per_token,
        kv_bytes_per_token_basis: basis,
        kv_pool_tokens,
        kv_blocks,
        kv_pool_tokens_aligned,
        kv_bytes_per_session_at_max_len: bytes_per_session_at_max_len,
        simultaneous_sessions_at_max_len: sessions_at_max_len,
        simultaneous_sessions_at: sessions_at,
        max_num_seqs_effective,
        measured_reference: request.measured.clone(),
        delta_vs_measurement_pct,
        implied_overhead_bytes,
        confidence,
        arch_source,
        rejection,
        assumptions,
        warnings,
    }
}

fn hybrid_state_assumption() -> String {
    format!(
        "this is a hybrid linear-attention model: only the full-attention layers grow a per-token \
         cache. The remaining layers keep a fixed recurrent state (~{:.0} MB for the reference \
         model at 48 layers), which is charged against the same KV budget but does not scale with \
         the context, so it is absorbed by the fixed overhead rather than modelled as a term of its \
         own. `--kv-cache-dtype` selects the full-attention cache's width only: the recurrent \
         state's dtype has its own switch (`mamba_cache_dtype` / `mamba_ssm_cache_dtype`) whose \
         value this crate cannot read and does not assume",
        GDN_STATE_BYTES_REFERENCE_MODEL as f64 / 1_000_000.0
    )
}

fn resolve_kv_width(
    architecture: &ArchFacts,
    kv_cache_dtype: &str,
    _warnings: &mut Vec<String>,
) -> Result<u32, String> {
    let Some(kind) = catalog::kv_cache_dtype_by_id(kv_cache_dtype) else {
        return Err(format!(
            "`{kv_cache_dtype}` is not a cache dtype this crate knows; the catalog lists {}",
            catalog::KV_CACHE_DTYPES
                .iter()
                .map(|dtype| dtype.id)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };

    if kind.follows_model_dtype {
        return match architecture.torch_dtype_bytes() {
            Some(bytes) => Ok(bytes),
            None => Err(format!(
                "`{}` means \"whatever the checkpoint uses\", and config.json states no torch_dtype \
                 this crate maps, so the cache width is unknown",
                kind.id
            )),
        };
    }

    match kind.bytes_per_element {
        Some(bytes) => Ok(bytes),
        None => Err(format!(
            "the catalog holds no element width for `{}`, and it does not follow the model dtype \
             either, so there is nothing to compute from",
            kind.id
        )),
    }
}

fn blocks_for(context_len: u64, block_size: u64) -> u64 {
    if block_size == 0 {
        return 0;
    }
    context_len.div_ceil(block_size)
}

fn sessions_for(blocks: u64, context_len: u64, block_size: u64) -> u64 {
    let needed = blocks_for(context_len, block_size);
    if needed == 0 {
        return 0;
    }
    blocks / needed
}
