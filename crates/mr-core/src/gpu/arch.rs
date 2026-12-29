use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KvTopology {
    #[default]
    Dense,
    SlidingWindow,
    Hybrid,
    HybridLinear,
    Mla,
}

impl KvTopology {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dense => "dense",
            Self::SlidingWindow => "sliding-window",
            Self::Hybrid => "hybrid",
            Self::HybridLinear => "hybrid-linear",
            Self::Mla => "mla",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchFacts {
    pub architectures: Vec<String>,
    pub model_type: Option<String>,
    pub num_hidden_layers: Option<u64>,
    pub num_attention_heads: Option<u64>,
    pub num_key_value_heads: Option<u64>,
    pub num_key_value_heads_derived: bool,
    pub head_dim: Option<u64>,
    pub head_dim_derived: bool,
    pub hidden_size: Option<u64>,
    pub intermediate_size: Option<u64>,
    pub max_position_embeddings: Option<u64>,
    pub sliding_window: Option<u64>,
    pub rope_scaling: Option<Value>,
    pub layer_types: Vec<String>,
    pub full_attention_interval: Option<u64>,
    pub num_full_attention_layers: Option<u64>,
    pub num_linear_attention_layers: Option<u64>,
    pub linear_num_key_heads: Option<u64>,
    pub linear_key_head_dim: Option<u64>,
    pub linear_num_value_heads: Option<u64>,
    pub linear_value_head_dim: Option<u64>,
    pub linear_conv_kernel_dim: Option<u64>,
    pub mamba_ssm_dtype: Option<String>,
    pub kv_topology: KvTopology,
    pub torch_dtype: Option<String>,
    pub quant_method: Option<String>,
    pub quant_bits: Option<u64>,
    pub kv_lora_rank: Option<u64>,
    pub q_lora_rank: Option<u64>,
    pub v_head_dim: Option<u64>,
    pub nested_text_config: bool,
    pub has_vision_config: bool,
}

impl ArchFacts {
    pub fn from_config_value(value: &Value) -> Self {
        let source = value
            .get("text_config")
            .filter(|nested| nested.is_object())
            .or_else(|| value.get("llm_config").filter(|nested| nested.is_object()))
            .unwrap_or(value);
        let nested_text_config = !std::ptr::eq(source, value);

        let mut facts = ArchFacts {
            nested_text_config,
            has_vision_config: value.get("vision_config").is_some(),
            ..ArchFacts::default()
        };

        facts.architectures = string_list(value, "architectures");
        if facts.architectures.is_empty() {
            facts.architectures = string_list(source, "architectures");
        }
        facts.model_type =
            string_field(value, "model_type").or_else(|| string_field(source, "model_type"));
        facts.num_hidden_layers = u64_field(source, &["num_hidden_layers"]);
        facts.num_attention_heads = u64_field(source, &["num_attention_heads"]);
        facts.hidden_size = u64_field(source, &["hidden_size", "n_embd", "d_model"]);
        facts.intermediate_size = u64_field(source, &["intermediate_size", "n_inner"]);
        facts.max_position_embeddings = u64_field(
            source,
            &["max_position_embeddings", "n_positions", "max_seq_len"],
        );
        facts.sliding_window = u64_field(source, &["sliding_window"]);
        facts.rope_scaling = source.get("rope_scaling").filter(|v| !v.is_null()).cloned();
        facts.torch_dtype = string_field(value, "torch_dtype")
            .or_else(|| string_field(source, "torch_dtype"))
            .or_else(|| string_field(value, "dtype"))
            .or_else(|| string_field(source, "dtype"));
        facts.kv_lora_rank = u64_field(source, &["kv_lora_rank"]);
        facts.q_lora_rank = u64_field(source, &["q_lora_rank"]);
        facts.v_head_dim = u64_field(source, &["v_head_dim"]);

        facts.layer_types = string_list(source, "layer_types");
        facts.full_attention_interval = u64_field(source, &["full_attention_interval"]);
        facts.linear_num_key_heads = u64_field(source, &["linear_num_key_heads"]);
        facts.linear_key_head_dim = u64_field(source, &["linear_key_head_dim"]);
        facts.linear_num_value_heads = u64_field(source, &["linear_num_value_heads"]);
        facts.linear_value_head_dim = u64_field(source, &["linear_value_head_dim"]);
        facts.linear_conv_kernel_dim = u64_field(source, &["linear_conv_kernel_dim"]);
        facts.mamba_ssm_dtype = string_field(source, "mamba_ssm_dtype");

        let declares_linear_attention = facts.linear_num_value_heads.is_some()
            || facts.linear_num_key_heads.is_some()
            || facts
                .layer_types
                .iter()
                .any(|kind| is_linear_attention_layer(kind));

        if !facts.layer_types.is_empty() {
            facts.num_full_attention_layers =
                Some(count_layers(&facts.layer_types, is_full_attention_layer));
            facts.num_linear_attention_layers =
                Some(count_layers(&facts.layer_types, is_linear_attention_layer));
        } else if let (Some(layers), Some(interval)) =
            (facts.num_hidden_layers, facts.full_attention_interval)
        {
            if interval > 0 && interval <= layers {
                let full = layers / interval;
                facts.num_full_attention_layers = Some(full);
                facts.num_linear_attention_layers = Some(layers - full);
            }
        }

        match u64_field(source, &["num_key_value_heads"]) {
            Some(heads) => facts.num_key_value_heads = Some(heads),
            None => {
                facts.num_key_value_heads = facts.num_attention_heads;
                facts.num_key_value_heads_derived = facts.num_attention_heads.is_some();
            }
        }

        match u64_field(source, &["head_dim"]) {
            Some(dim) => facts.head_dim = Some(dim),
            None => {
                facts.head_dim = match (facts.hidden_size, facts.num_attention_heads) {
                    (Some(hidden), Some(heads)) if heads > 0 && hidden % heads == 0 => {
                        facts.head_dim_derived = true;
                        Some(hidden / heads)
                    }
                    _ => None,
                };
            }
        }

        facts.kv_topology = infer_topology(source, &facts, declares_linear_attention);
        let quantization = value
            .get("quantization_config")
            .filter(|block| block.is_object())
            .or_else(|| source.get("quantization_config"));
        facts.quant_method = quantization
            .and_then(|config| string_field(config, "quant_method"))
            .or_else(|| string_field(value, "quant_method"))
            .or_else(|| string_field(source, "quant_method"));
        facts.quant_bits = quantization.and_then(|config| u64_field(config, &["bits"]));

        facts
    }

    pub fn from_config_json(bytes: &[u8]) -> Result<Self> {
        let value: Value = serde_json::from_slice(bytes)?;
        Ok(Self::from_config_value(&value))
    }

    pub fn from_config_str(text: &str) -> Result<Self> {
        Ok(Self::from_config_value(&serde_json::from_str::<Value>(
            text,
        )?))
    }

    pub fn is_dense_kv(&self) -> bool {
        self.kv_topology != KvTopology::Mla
    }

    pub fn torch_dtype_bytes(&self) -> Option<u32> {
        self.torch_dtype
            .as_deref()
            .and_then(bytes_per_element_for_dtype)
    }

    pub fn kv_geometry(&self, kv_bytes_per_element: u32, dtype_label: &str) -> KvGeometry {
        let topology = self.kv_topology;

        if topology == KvTopology::Mla {
            return KvGeometry {
                kv_bytes_per_token: None,
                topology,
                basis: format!(
                    "MLA model: kv_lora_rank is {}",
                    self.kv_lora_rank
                        .map(|rank| rank.to_string())
                        .unwrap_or_else(|| "set".to_string())
                ),
                problem: Some(
                    "this checkpoint uses multi-head latent attention: its cache is a compressed \
                     latent vector (kv_lora_rank), not num_key_value_heads × head_dim, so the dense \
                     KV formula does not apply and no per-token figure is produced"
                        .to_string(),
                ),
                warning: None,
            };
        }

        let (layers, heads, dim) = match (
            self.num_hidden_layers,
            self.num_key_value_heads,
            self.head_dim,
        ) {
            (Some(layers), Some(heads), Some(dim)) => (layers, heads, dim),
            _ => {
                let missing = [
                    ("num_hidden_layers", self.num_hidden_layers),
                    ("num_key_value_heads", self.num_key_value_heads),
                    ("head_dim", self.head_dim),
                ]
                .iter()
                .filter(|(_, value)| value.is_none())
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ");
                return KvGeometry {
                    kv_bytes_per_token: None,
                    topology,
                    basis: format!("dense formula impossible: config.json does not state {missing}"),
                    problem: Some(format!(
                        "the dense KV formula cannot be applied: config.json does not state {missing}"
                    )),
                    warning: None,
                };
            }
        };

        let (layers, layer_term) = if topology == KvTopology::HybridLinear {
            let Some(full) = self.num_full_attention_layers else {
                return KvGeometry {
                    kv_bytes_per_token: None,
                    topology,
                    basis: format!(
                        "dense formula impossible: this is a hybrid linear-attention model but \
                         config.json states neither layer_types nor a usable \
                         full_attention_interval, so the number of full-attention layers among the \
                         {layers} total is unknown"
                    ),
                    problem: Some(
                        "this checkpoint mixes linear-attention and full-attention layers, and only \
                         the full-attention layers carry a per-token KV cache. config.json does not \
                         say how many there are (no layer_types, no full_attention_interval), so \
                         using num_hidden_layers would overstate the cache by the ratio of total to \
                         full-attention layers. No figure is produced rather than a wrong one"
                            .to_string(),
                    ),
                    warning: None,
                };
            };
            (
                full,
                format!("full_attention_layers={full} of {layers} (hybrid linear attention)"),
            )
        } else {
            (layers, format!("{layers} layers"))
        };

        if layers == 0 || heads == 0 || dim == 0 {
            return KvGeometry {
                kv_bytes_per_token: None,
                topology,
                basis: format!("dense formula impossible: {layers} layers × {heads} heads × {dim}"),
                problem: Some(
                    "config.json states a zero layer count, KV-head count or head_dim, which \
                     cannot describe a cache"
                        .to_string(),
                ),
                warning: None,
            };
        }

        let product = layers
            .checked_mul(heads)
            .and_then(|n| n.checked_mul(dim))
            .and_then(|n| n.checked_mul(u64::from(kv_bytes_per_element)))
            .and_then(|n| n.checked_mul(2));

        let Some(bytes_per_token) = product else {
            return KvGeometry {
                kv_bytes_per_token: None,
                topology,
                basis: "dense formula overflowed u64".to_string(),
                problem: Some(
                    "the dense KV formula overflowed; the config states implausible dimensions"
                        .to_string(),
                ),
                warning: None,
            };
        };

        let mut basis = if topology == KvTopology::HybridLinear {
            format!(
                "{layer_term} x num_kv_heads={heads} x head_dim={dim} x dtype_bytes={kv_bytes_per_element}; \
                 x2 for K and V = {bytes_per_token} bytes/token"
            )
        } else {
            format!(
                "{layer_term} × {heads} kv heads × {dim} head_dim × {kv_bytes_per_element} byte(s) \
                 ({dtype_label}) × 2 (K and V) = {bytes_per_token} bytes/token"
            )
        };
        if self.head_dim_derived {
            basis.push_str(&format!(
                "; head_dim was derived as hidden_size {} / num_attention_heads {} because \
                 config.json does not state head_dim",
                self.hidden_size
                    .map(|size| size.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                self.num_attention_heads
                    .map(|heads| heads.to_string())
                    .unwrap_or_else(|| "?".to_string()),
            ));
        }
        if self.num_key_value_heads_derived {
            basis.push_str(
                "; num_key_value_heads was derived as num_attention_heads because config.json \
                 does not state it, i.e. plain multi-head attention is assumed",
            );
        }
        if self.nested_text_config {
            basis.push_str("; taken from the nested text_config of a multimodal checkpoint");
        }

        let warning = match topology {
            KvTopology::Dense | KvTopology::Mla => None,
            KvTopology::SlidingWindow => Some(format!(
                "this model declares a sliding window of {} tokens: the per-token figure is one \
                 layer's full cache, and the retained history is capped by the window, so treat \
                 the resulting pool as a ceiling rather than an exact count",
                self.sliding_window
                    .map(|window| window.to_string())
                    .unwrap_or_else(|| "unspecified".to_string())
            )),
            KvTopology::Hybrid => Some(
                "this model mixes sliding-window and full-attention layers, so one uniform \
                 per-token figure is an approximation: vLLM allocates these layers differently and \
                 the real pool will differ"
                    .to_string(),
            ),
            KvTopology::HybridLinear => Some(format!(
                "only the {} full-attention layers hold a per-token KV cache: the {} \
                 linear-attention layers keep a fixed-size recurrent state that does not grow with \
                 the context, and it is charged against the KV budget separately. \
                 `--kv-cache-dtype` selects the width of the full-attention cache alone — on these \
                 models the recurrent state has its own dtype switch (`mamba_cache_dtype` / \
                 `mamba_ssm_cache_dtype`, defaulting to auto), whose value this crate cannot read",
                self.num_full_attention_layers
                    .map(|count| count.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                self.num_linear_attention_layers
                    .map(|count| count.to_string())
                    .unwrap_or_else(|| "?".to_string()),
            )),
        };

        KvGeometry {
            kv_bytes_per_token: Some(bytes_per_token),
            topology,
            basis,
            problem: None,
            warning,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KvGeometry {
    pub kv_bytes_per_token: Option<u64>,
    pub topology: KvTopology,
    pub basis: String,
    pub problem: Option<String>,
    pub warning: Option<String>,
}

pub fn bytes_per_element_for_dtype(name: &str) -> Option<u32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "float32" | "fp32" | "float" => Some(4),
        "bfloat16" | "bf16" => Some(2),
        "float16" | "fp16" | "half" => Some(2),
        "float8_e4m3fn" | "float8_e4m3fnuz" | "float8_e5m2" | "float8_e5m2fnuz" | "fp8" => Some(1),
        _ => None,
    }
}

pub fn weights_bytes_from_param_count(params: u64, bytes_per_param: f64) -> Option<u64> {
    if !bytes_per_param.is_finite() || bytes_per_param <= 0.0 {
        return None;
    }
    let bytes = (params as f64) * bytes_per_param;
    if !bytes.is_finite() || bytes < 0.0 || bytes >= (u64::MAX as f64) {
        return None;
    }
    Some(bytes.round() as u64)
}

pub fn params_from_hf_api(value: &Value) -> Option<u64> {
    let total = value.get("safetensors")?.get("total")?;
    match total {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GatedState {
    Open,
    Auto,
    Manual,
}

pub fn gated_state_from_hf_api(value: &Value) -> Option<GatedState> {
    match value.get("gated")? {
        Value::Bool(false) => Some(GatedState::Open),
        Value::Bool(true) => Some(GatedState::Manual),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "false" | "open" | "none" => Some(GatedState::Open),
            "auto" => Some(GatedState::Auto),
            "manual" => Some(GatedState::Manual),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseModelHint {
    pub repo_id: String,
    pub relation: Option<String>,
}

impl BaseModelHint {
    pub fn shares_architecture(&self) -> bool {
        matches!(
            self.relation.as_deref().map(str::trim).map(str::to_ascii_lowercase),
            Some(ref relation) if relation == "quantized" || relation == "quantised"
        )
    }
}

pub fn base_model_hint_from_hf_api(value: &Value) -> Option<BaseModelHint> {
    let card = value.get("cardData");
    let repo_id = card
        .and_then(|card| card.get("base_model"))
        .and_then(base_model_repo_id)
        .or_else(|| value.get("base_model").and_then(base_model_repo_id))?;
    let relation = card
        .and_then(|card| string_field(card, "base_model_relation"))
        .or_else(|| string_field(value, "base_model_relation"));
    Some(BaseModelHint { repo_id, relation })
}

fn base_model_repo_id(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Array(items) => items.iter().find_map(base_model_repo_id),
        _ => None,
    }
}

fn string_field(source: &Value, key: &str) -> Option<String> {
    source.get(key)?.as_str().map(|text| text.to_string())
}

fn string_list(source: &Value, key: &str) -> Vec<String> {
    source
        .get(key)
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|text| text.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn u64_field(source: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        let Some(value) = source.get(*key) else {
            continue;
        };
        let parsed = match value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.trim().parse::<u64>().ok(),
            _ => None,
        };
        if let Some(number) = parsed {
            return Some(number);
        }
    }
    None
}

fn is_full_attention_layer(kind: &str) -> bool {
    let kind = kind.trim().to_ascii_lowercase();
    kind == "full_attention" || kind == "full" || kind.contains("global")
}

fn is_linear_attention_layer(kind: &str) -> bool {
    let kind = kind.trim().to_ascii_lowercase();
    kind.contains("linear_attention")
        || kind.contains("linear")
        || kind.contains("mamba")
        || kind.contains("gdn")
        || kind.contains("ssm")
}

fn count_layers(layer_types: &[String], predicate: fn(&str) -> bool) -> u64 {
    layer_types
        .iter()
        .filter(|kind| predicate(kind))
        .count()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn infer_topology(
    source: &Value,
    facts: &ArchFacts,
    declares_linear_attention: bool,
) -> KvTopology {
    if facts.kv_lora_rank.is_some() {
        return KvTopology::Mla;
    }

    if declares_linear_attention && facts.num_linear_attention_layers != Some(0) {
        return KvTopology::HybridLinear;
    }

    let layer_types = string_list(source, "layer_types");
    let sliding_layers = layer_types
        .iter()
        .filter(|kind| kind.contains("sliding"))
        .count();
    let full_layers = layer_types
        .iter()
        .filter(|kind| kind.contains("full") || kind.contains("global"))
        .count();
    if sliding_layers > 0 && full_layers > 0 {
        return KvTopology::Hybrid;
    }

    match (facts.sliding_window, facts.max_position_embeddings) {
        (Some(window), Some(context)) if window > 0 && window < context => {
            KvTopology::SlidingWindow
        }
        (Some(window), None) if window > 0 => KvTopology::SlidingWindow,
        _ => KvTopology::Dense,
    }
}

pub fn arch_facts_from_config_bytes(bytes: &[u8]) -> Result<ArchFacts> {
    ArchFacts::from_config_json(bytes).map_err(|error| match error {
        Error::Json(source) => Error::Json(source),
        other => other,
    })
}
