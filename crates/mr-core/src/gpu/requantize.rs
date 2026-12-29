use serde::{Deserialize, Serialize};

use super::arch::GatedState;
use crate::rental::FactSource;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeStep {
    pub command: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuantSource {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub bytes_per_param: Option<f64>,
    pub gated: GatedState,
    #[serde(default)]
    pub license: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuantTarget {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub bytes_per_param: Option<f64>,
    pub produced_quant_method: String,
    pub produced_format: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequantizePath {
    Dense,
    ModelFree,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailedOn {
    pub card: String,
    pub gate: String,
    pub requires_bytes: u64,
    pub available_bytes: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpuHoursRow {
    pub k_gpus: u32,
    pub speedup: f64,
    pub wall_clock_hours: f64,
    pub gpu_hours: f64,
    pub cost_usd: f64,
    pub speedup_source: FactSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequantizePlan {
    pub target: QuantTarget,
    pub source: QuantSource,
    pub path: RequantizePath,
    pub unavailable_reason: String,
    pub card: Option<String>,
    pub requires_vram_bytes: u64,
    pub requires_extra_vram_bytes: u64,
    pub requires_host_ram_bytes: u64,
    pub requires_disk_bytes: u64,
    pub estimated_minutes: u64,
    pub estimated_minutes_range: [u64; 2],
    pub estimated_cost_usd: [f64; 2],
    pub tool: String,
    pub tool_version: String,
    pub steps: Vec<RecipeStep>,
    pub serve_command: String,
    pub runs_remotely: bool,
    pub vram_gate_evaluated: bool,
    pub feasible_on_gpu: Option<bool>,
    pub card_vram_bytes: Option<u64>,
    pub failed_on: Option<FailedOn>,
    pub alternative_cards: Vec<String>,
    pub gpu_hours_at_k: Vec<GpuHoursRow>,
    pub k_gpu: u32,
    pub k_ram: f64,
    pub publishable: bool,
    pub notes: Vec<String>,
}
