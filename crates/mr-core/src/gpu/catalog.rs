use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

use crate::rental::{FactSource, FreePlan};

pub const CATALOG_CHECKED_AT: &str = "2026-11-12";

pub const MODAL_PRICING_URL: &str = "https://modal.com/pricing";

pub const MODAL_GPU_DOCS_URL: &str = "https://modal.com/docs/guide/gpu.md";

pub const CUDA_GPUS_URL: &str = "https://developer.nvidia.com/cuda/gpus";

pub const VLLM_QUANT_MATRIX_URL: &str = "https://docs.vllm.ai/en/stable/features/quantization/";

pub const VLLM_KV_CACHE_URL: &str =
    "https://docs.vllm.ai/en/stable/features/quantization/quantized_kvcache/";

pub const ISSUE_4_URL: &str = "https://github.com/RobertoTornel/Manarouter/blob/7a6621ba71bedffcd101d1e0d97fafbeb7d03890/docs/research/issue-4-spec.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ComputeCapability {
    pub major: u8,
    pub minor: u8,
}

impl ComputeCapability {
    pub const fn new(major: u8, minor: u8) -> Self {
        Self { major, minor }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        let (major, minor) = match trimmed.split_once('.') {
            Some((major, minor)) => (major, minor),
            None => (trimmed, "0"),
        };
        let major = major.trim().parse::<u8>().ok()?;
        let minor = minor.trim().parse::<u8>().ok()?;
        Some(Self { major, minor })
    }

    pub fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() || value < 0.0 || value >= 256.0 {
            return None;
        }
        let major = value.trunc();
        let minor = ((value - major) * 10.0).round();
        if !(0.0..=9.0).contains(&minor) {
            return None;
        }
        Some(Self {
            major: major as u8,
            minor: minor as u8,
        })
    }

    pub fn as_string(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }
}

impl std::fmt::Display for ComputeCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.as_string())
    }
}

impl Serialize for ComputeCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_string())
    }
}

impl<'de> Deserialize<'de> for ComputeCapability {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CapabilityVisitor;

        impl<'de> serde::de::Visitor<'de> for CapabilityVisitor {
            type Value = ComputeCapability;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a compute capability such as \"8.9\", 8.9, or 9")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<ComputeCapability, E> {
                ComputeCapability::parse(value).ok_or_else(|| {
                    E::custom(format!(
                        "cannot read {value:?} as a compute capability; \
                         expected \"<major>.<minor>\", for example \"8.9\""
                    ))
                })
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<ComputeCapability, E> {
                ComputeCapability::from_f64(value).ok_or_else(|| {
                    E::custom(format!("cannot read {value} as a compute capability"))
                })
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<ComputeCapability, E> {
                if value > u64::from(u8::MAX) {
                    return Err(E::custom(format!(
                        "{value} is not a compute capability major number"
                    )));
                }
                Ok(ComputeCapability::new(value as u8, 0))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<ComputeCapability, E> {
                if value < 0 || value > i64::from(u8::MAX) {
                    return Err(E::custom(format!(
                        "{value} is not a compute capability major number"
                    )));
                }
                Ok(ComputeCapability::new(value as u8, 0))
            }
        }

        deserializer.deserialize_any(CapabilityVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VramSource {
    Docs,
    Datasheet,
    Observed,
    Unverified,
}

impl VramSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            VramSource::Docs => "docs",
            VramSource::Datasheet => "datasheet",
            VramSource::Observed => "observed",
            VramSource::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GpuSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub vram_gib: Option<f64>,
    pub vram_bytes: Option<u64>,
    pub vram_source: Option<VramSource>,
    pub usable_vram_gib: Option<f64>,
    pub usable_vram_bytes: Option<u64>,
    pub price_usd_per_second: f64,
    pub price_usd_per_hour: f64,
    pub free_plan: FreePlan,
    pub free_plan_source: FactSource,
    pub source: FactSource,
    pub checked_at: &'static str,
    pub source_url: &'static str,
    pub compute_capability: Option<ComputeCapability>,
    pub compute_capability_source: Option<FactSource>,
    pub max_gpus_per_container: u32,
    pub min_cuda: Option<&'static str>,
    pub pins_hardware: bool,
    pub pinned_spelling: Option<&'static str>,
    pub notes: &'static str,
}

impl GpuSpec {
    pub fn vram_for_sizing(&self) -> Option<u64> {
        self.usable_vram_bytes.or(self.vram_bytes)
    }

    pub fn supports_native_fp8_gemm(&self) -> bool {
        match self.compute_capability {
            Some(cc) => cc >= ComputeCapability::new(8, 9),
            None => false,
        }
    }
}

pub const NATIVE_FP8_GEMM_MIN: ComputeCapability = ComputeCapability::new(8, 9);

pub static GPUS: &[GpuSpec] = &[
    GpuSpec {
        id: "T4",
        label: "T4",
        vram_gib: Some(16.0),
        vram_bytes: Some(17_179_869_184),
        vram_source: Some(VramSource::Datasheet),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.000164,
        price_usd_per_hour: 0.5904,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(7, 5)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Turing, sm75. FP8 is memory-only here: `--kv-cache-dtype fp8` works, native FP8 GEMM \
                does not. The cheapest card in the catalog and the only one whose AWQ verdict the \
                sources disagree about (see `awq` in the quant matrix notes), so that verdict ships \
                unverified rather than resolved.",
    },
    GpuSpec {
        id: "L4",
        label: "L4",
        vram_gib: Some(24.0),
        vram_bytes: Some(25_769_803_776),
        vram_source: Some(VramSource::Datasheet),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.000222,
        price_usd_per_hour: 0.7992,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(8, 9)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Ada, sm89. The cheapest card here that can execute FP8 W8A8, because native FP8 GEMM \
                needs sm89 or better. For an FP8 checkpoint this card is the small option; for a \
                BF16 checkpoint it buys nothing over the A10.",
    },
    GpuSpec {
        id: "A10",
        label: "A10",
        vram_gib: Some(24.0),
        vram_bytes: Some(25_769_803_776),
        vram_source: Some(VramSource::Docs),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.000306,
        price_usd_per_hour: 1.1016,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(8, 6)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 4,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Ampere GA102, sm86. `A10` is the canonical `gpu=` value; `A10G` appears in Modal's \
                own blog and one pricing FAQ example and is not valid, so the bundle must never \
                emit it. Maximum four per container rather than the usual eight, and no native FP8 \
                GEMM: FP8 weights here need the Marlin weight-only path.",
    },
    GpuSpec {
        id: "L40S",
        label: "L40S",
        vram_gib: Some(48.0),
        vram_bytes: Some(51_539_607_552),
        vram_source: Some(VramSource::Docs),
        usable_vram_gib: Some(46.0),
        usable_vram_bytes: Some(49_392_123_904),
        price_usd_per_second: 0.000542,
        price_usd_per_hour: 1.9512,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(8, 9)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Ada, sm89, native FP8 GEMM. Modal documents 48 GB; the operator measured 46 GiB \
                usable with the same model that was measured on the RTX PRO 6000 (issue #4). Sizing \
                uses the measured figure. Cheaper per hour than the A100-40GB.",
    },
    GpuSpec {
        id: "A100-40GB",
        label: "A100 40GB",
        vram_gib: Some(40.0),
        vram_bytes: Some(42_949_672_960),
        vram_source: Some(VramSource::Datasheet),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.000583,
        price_usd_per_hour: 2.0988,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(8, 0)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Ampere A100, sm80. FP8 storage works (CUDA 11.8+) and native FP8 GEMM does not \
                (sm80 < sm89), so an FP8 checkpoint runs here only through the weight-only path. \
                Note the L40S is both cheaper and faster than this card for FP8 work.",
    },
    GpuSpec {
        id: "A100-80GB",
        label: "A100 80GB",
        vram_gib: Some(80.0),
        vram_bytes: Some(85_899_345_920),
        vram_source: Some(VramSource::Datasheet),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.000694,
        price_usd_per_hour: 2.4984,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(8, 0)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Ampere A100, sm80, same FP8 caveat as the 40 GB variant. The card to reach for when \
                a BF16 checkpoint needs more than 48 GiB and neither Hopper price is justified.",
    },
    GpuSpec {
        id: "RTX-PRO-6000",
        label: "RTX PRO 6000",
        vram_gib: Some(96.0),
        vram_bytes: Some(103_079_215_104),
        vram_source: Some(VramSource::Datasheet),
        usable_vram_gib: Some(95.0),
        usable_vram_bytes: Some(102_005_473_280),
        price_usd_per_second: 0.000842,
        price_usd_per_hour: 3.0312,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(12, 0)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Blackwell sm120. The `gpu=` value is hyphenated (`RTX-PRO-6000`) while the display \
                label keeps the space. Datasheet 96 GB against 95 GiB measured usable (issue #4), \
                which is the figure sizing uses. Native FP8 GEMM is expected on Blackwell but was \
                not confirmed from NVIDIA in the research pass, so its FP8 weight-quantisation \
                verdict is unverified even though its capability is sm120.",
    },
    GpuSpec {
        id: "H100",
        label: "H100",
        vram_gib: Some(80.0),
        vram_bytes: Some(85_899_345_920),
        vram_source: Some(VramSource::Docs),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.001097,
        price_usd_per_hour: 3.9492,
        free_plan: FreePlan::Unavailable,
        free_plan_source: FactSource::Observed,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(9, 0)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: false,
        pinned_spelling: Some("H100!"),
        notes: "Hopper sm90, 80 GiB, always SXM on Modal. **Requesting `H100` does not pin the \
                hardware**: Modal may quietly run the request on an H200 at no extra cost, which \
                changes usable VRAM from 80 GiB to 141 GB. Emit `H100!` to pin it, or record the \
                request as *requested* rather than as observed hardware. The `unavailable` \
                free-plan flag on this row is the operator's observation on a Starter workspace, \
                not a documented per-GPU restriction; it is recorded as such in \
                `free_plan_source`, while the price keeps the documented provenance every other \
                row has.",
    },
    GpuSpec {
        id: "H200",
        label: "H200",
        vram_gib: Some(141.0),
        vram_bytes: Some(151_397_597_184),
        vram_source: Some(VramSource::Docs),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.001261,
        price_usd_per_hour: 4.5396,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(9, 0)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Hopper sm90, 141 GB HBM3e at 4.8 TB/s per Modal's docs. This is also the card an \
                unpinned `H100` request may land on, so it is what actually decides the KV budget \
                of an H100 deployment that was not pinned.",
    },
    GpuSpec {
        id: "B200",
        label: "B200",
        vram_gib: Some(188.0),
        vram_bytes: Some(201_863_462_912),
        vram_source: Some(VramSource::Unverified),
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.001736,
        price_usd_per_hour: 6.2496,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: Some(ComputeCapability::new(10, 0)),
        compute_capability_source: Some(FactSource::Documented),
        max_gpus_per_container: 8,
        min_cuda: None,
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Blackwell sm100. VRAM 188 GB is the widely cited NVIDIA figure and was **not** \
                confirmed from a primary source in the research pass, so it is marked unverified \
                rather than presented as a datasheet fact — and sizing says so when it uses it. \
                `B200+` is the variant that may also run on B300.",
    },
    GpuSpec {
        id: "B300",
        label: "B300",
        vram_gib: None,
        vram_bytes: None,
        vram_source: None,
        usable_vram_gib: None,
        usable_vram_bytes: None,
        price_usd_per_second: 0.001972,
        price_usd_per_hour: 7.0992,
        free_plan: FreePlan::Unknown,
        free_plan_source: FactSource::Documented,
        source: FactSource::Documented,
        checked_at: CATALOG_CHECKED_AT,
        source_url: MODAL_PRICING_URL,
        compute_capability: None,
        compute_capability_source: None,
        max_gpus_per_container: 8,
        min_cuda: Some("13.1"),
        pins_hardware: true,
        pinned_spelling: None,
        notes: "Blackwell Ultra. Requires **CUDA 13.1+**; the pinned vllm/vllm-openai:v0.35.0 \
                image is built on CUDA 13.2.1 and supports this card. Modal publishes no per-card VRAM \
                figure and the research pass found none. The guide does bound it indirectly: eight \
                B300s reach the 2 304 GB per-container ceiling, which implies 288 GB each, but that \
                is container arithmetic from a list that also contains 180 GB B200s, not a nameplate \
                figure for this card — so `vram_gib` stays null rather than being fed to sizing, and \
                sizing reports `unavailable` instead of inventing a pool. Priced and requestable; \
                not sizeable.",
    },
];

pub fn gpu_by_id(id: &str) -> Option<&'static GpuSpec> {
    let wanted = id.trim();
    GPUS.iter().find(|gpu| gpu.id == wanted)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanLimit {
    pub id: &'static str,
    pub label: &'static str,
    pub usd_per_month: u32,
    pub included_credits_usd: u32,
    pub gpu_concurrency: Option<u32>,
    pub seats: Option<u32>,
    pub source: FactSource,
    pub source_url: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PlanCeiling {
    pub free: u32,
    pub paid: u32,
    pub source: FactSource,
    pub source_url: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlatformDeployment {
    pub programmatic: bool,
    pub explain: &'static str,
    pub cli: &'static str,
    pub sdk: &'static str,
    pub multi_gpu_syntax: &'static str,
    pub cli_options: &'static str,
    pub strategies: &'static [&'static str],
    pub has_detach_flag: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlatformSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub docs_url: &'static str,
    pub source_url: &'static str,
    pub checked_at: &'static str,
    pub plans: &'static [PlanRef],
    pub deployment: PlatformDeployment,
    pub max_concurrent_containers: PlanCeiling,
    pub plan_limits: &'static [PlanLimit],
    pub payment_method_required: bool,
    pub max_containers_starter: u32,
    pub scaledown_window: ScaledownWindow,
    pub gpus: &'static [GpuSpec],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PlanRef {
    pub id: &'static str,
    pub label: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScaledownWindow {
    pub min_seconds: u32,
    pub default_seconds: u32,
    pub max_seconds: u32,
}

pub const fn modal_scaledown_window() -> ScaledownWindow {
    ScaledownWindow {
        min_seconds: 2,
        default_seconds: 60,
        max_seconds: 1200,
    }
}

const MODAL: PlatformSpec = PlatformSpec {
    id: "modal",
    label: "Modal",
    docs_url: MODAL_GPU_DOCS_URL,
    source_url: MODAL_PRICING_URL,
    checked_at: CATALOG_CHECKED_AT,
    plans: &[
        PlanRef {
            id: "free",
            label: "Free credits",
        },
        PlanRef {
            id: "paid",
            label: "Paid",
        },
    ],
    deployment: PlatformDeployment {
        programmatic: false,
        explain:
            "Modal has no public REST endpoint that deploys or updates an app; deployment goes \
                  through the `modal` CLI or `modal.App.deploy()` from a Python process. The \
                  conductor therefore generates the app and the operator deploys it — it never \
                  claims to have deployed anything itself.",
        cli: "modal deploy modal_app.py",
        sdk: "modal.App / app.deploy()",
        multi_gpu_syntax: "gpu=\"H100:8\"",
        cli_options: "--name, -e/--env, --stream-logs, --tag, -m, --timestamps, \
                      --strategy [rolling|recreate]",
        strategies: &["rolling", "recreate"],
        has_detach_flag: false,
    },
    max_concurrent_containers: PlanCeiling {
        free: 10,
        paid: 50,
        source: FactSource::Documented,
        source_url: MODAL_PRICING_URL,
    },
    plan_limits: &[
        PlanLimit {
            id: "free",
            label: "Starter",
            usd_per_month: 0,
            included_credits_usd: 30,
            gpu_concurrency: Some(10),
            seats: Some(3),
            source: FactSource::Documented,
            source_url: MODAL_PRICING_URL,
        },
        PlanLimit {
            id: "paid",
            label: "Team",
            usd_per_month: 250,
            included_credits_usd: 100,
            gpu_concurrency: Some(50),
            seats: None,
            source: FactSource::Documented,
            source_url: MODAL_PRICING_URL,
        },
    ],
    payment_method_required: true,
    max_containers_starter: 100,
    scaledown_window: modal_scaledown_window(),
    gpus: GPUS,
};

const KAGGLE: PlatformSpec = PlatformSpec {
    id: "kaggle",
    label: "Kaggle",
    docs_url: crate::lane::kaggle::API_DOCS,
    source_url: crate::lane::kaggle::GPU_QUOTA_DOCS,
    checked_at: CATALOG_CHECKED_AT,
    plans: &[PlanRef {
        id: "free",
        label: "Free (weekly GPU-hours)",
    }],
    deployment: PlatformDeployment {
        programmatic: false,
        explain:
            "Kaggle has no REST deployment: a kernel is created-or-updated and run through the \
             kaggle CLI / MCP, and results are files, never a live endpoint. The conductor drives \
             the MCP tools; it never claims to host a serving endpoint.",
        cli: "kaggle kernels push",
        sdk: "kaggle-api kernel push",
        multi_gpu_syntax: "",
        cli_options: "",
        strategies: &[],
        has_detach_flag: false,
    },
    max_concurrent_containers: PlanCeiling {
        free: 0,
        paid: 0,
        source: FactSource::Unverified,
        source_url: crate::lane::kaggle::GPU_QUOTA_DOCS,
    },
    plan_limits: &[],
    payment_method_required: false,
    max_containers_starter: 0,
    scaledown_window: ScaledownWindow {
        min_seconds: 0,
        default_seconds: 0,
        max_seconds: 0,
    },
    gpus: &[],
};

const COLAB: PlatformSpec = PlatformSpec {
    id: "colab",
    label: "Colab",
    docs_url: crate::lane::colab::API_DOCS,
    source_url: crate::lane::colab::PRICING,
    checked_at: CATALOG_CHECKED_AT,
    plans: &[PlanRef {
        id: "free",
        label: "Free tier (compute units)",
    }],
    deployment: PlatformDeployment {
        programmatic: false,
        explain: "Consumer Colab has no deployment API and no public ingress for an API-created \
             runtime: runtimes are created and deleted only by explicit operator action, and jobs \
             run through the documented Jupyter REST surface on a runtime the operator connected. \
             The lane refuses serving by name rather than pretending an endpoint exists.",
        cli: "",
        sdk: "colaboratory.googleapis.com v1beta runtimes",
        multi_gpu_syntax: "",
        cli_options: "",
        strategies: &[],
        has_detach_flag: false,
    },
    max_concurrent_containers: PlanCeiling {
        free: 0,
        paid: 0,
        source: FactSource::Unverified,
        source_url: crate::lane::colab::API_DOCS,
    },
    plan_limits: &[],
    payment_method_required: false,
    max_containers_starter: 0,
    scaledown_window: ScaledownWindow {
        min_seconds: 0,
        default_seconds: 0,
        max_seconds: 0,
    },
    gpus: &[],
};

static PLATFORMS: [PlatformSpec; 3] = [MODAL, KAGGLE, COLAB];

pub fn platforms() -> &'static [PlatformSpec] {
    &PLATFORMS
}

pub fn platform_by_id(id: &str) -> Option<&'static PlatformSpec> {
    let wanted = id.trim();
    PLATFORMS.iter().find(|platform| platform.id == wanted)
}

pub fn modal() -> &'static PlatformSpec {
    &PLATFORMS[0]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuantSupport {
    Supported,
    Unsupported,
    Unverified,
}

impl QuantSupport {
    pub fn as_str(&self) -> &'static str {
        match self {
            QuantSupport::Supported => "supported",
            QuantSupport::Unsupported => "unsupported",
            QuantSupport::Unverified => "unverified",
        }
    }

    pub fn runnable(&self) -> bool {
        !matches!(self, QuantSupport::Unsupported)
    }
}

pub type QuantCell = (&'static str, QuantSupport);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuantMethod {
    pub id: &'static str,
    pub label: &'static str,
    pub bytes_per_param: Option<f64>,
    pub min_compute_capability: Option<ComputeCapability>,
    pub source: FactSource,
    pub source_url: &'static str,
    pub cells: Option<&'static [QuantCell]>,
    pub notes: &'static str,
}

impl QuantMethod {
    fn support_on(&self, gpu: &GpuSpec) -> QuantSupport {
        if let Some(cells) = self.cells {
            if let Some((_, support)) = cells.iter().find(|(id, _)| *id == gpu.id) {
                return *support;
            }
        } else {
            return QuantSupport::Unverified;
        }
        match (gpu.compute_capability, self.min_compute_capability) {
            (Some(card), Some(required)) => {
                if card >= required {
                    QuantSupport::Supported
                } else {
                    QuantSupport::Unsupported
                }
            }
            _ => QuantSupport::Unverified,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuantVerdict {
    pub method: &'static str,
    pub gpu: &'static str,
    pub support: QuantSupport,
    pub confidence: FactSource,
    pub reason: String,
}

impl QuantVerdict {
    pub fn runnable(&self) -> bool {
        self.support.runnable()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KvCacheDtype {
    pub id: &'static str,
    pub label: &'static str,
    pub bytes_per_element: Option<u32>,
    pub follows_model_dtype: bool,
    pub min_cuda: Option<&'static str>,
    pub source: FactSource,
    pub source_url: &'static str,
    pub notes: &'static str,
}

pub static KV_CACHE_DTYPES: &[KvCacheDtype] = &[
    KvCacheDtype {
        id: "auto",
        label: "Auto (checkpoint dtype)",
        bytes_per_element: None,
        follows_model_dtype: true,
        min_cuda: None,
        source: FactSource::Documented,
        source_url: VLLM_KV_CACHE_URL,
        notes: "vLLM's default: the cache uses the model's own dtype, so a BF16 checkpoint caches \
                in 2 bytes per element. Sizing reads the checkpoint's `torch_dtype` for this case \
                and falls back to 2 with an assumption line when the config does not state one.",
    },
    KvCacheDtype {
        id: "bfloat16",
        label: "BF16",
        bytes_per_element: Some(2),
        follows_model_dtype: false,
        min_cuda: None,
        source: FactSource::Documented,
        source_url: VLLM_KV_CACHE_URL,
        notes: "Two bytes per element, no precision loss against a BF16 checkpoint. The expensive \
                choice, and the one to compare an fp8 deployment against.",
    },
    KvCacheDtype {
        id: "float16",
        label: "FP16",
        bytes_per_element: Some(2),
        follows_model_dtype: false,
        min_cuda: None,
        source: FactSource::Documented,
        source_url: VLLM_KV_CACHE_URL,
        notes: "Two bytes per element. Legal on every card here; rarely worth choosing over BF16.",
    },
    KvCacheDtype {
        id: "fp8",
        label: "FP8",
        bytes_per_element: Some(1),
        follows_model_dtype: false,
        min_cuda: Some("11.8"),
        source: FactSource::Documented,
        source_url: VLLM_KV_CACHE_URL,
        notes:
            "One byte per element, halving the cache against BF16 — the single biggest lever on \
                how many tokens fit. Storage-only: it needs CUDA 11.8+ and **not** sm89, so it is \
                legal on the T4 and the A100 even though FP8 GEMM is not. This is the dtype the \
                operator measured both reference pools with.",
    },
    KvCacheDtype {
        id: "fp8_e4m3",
        label: "FP8 E4M3",
        bytes_per_element: Some(1),
        follows_model_dtype: false,
        min_cuda: Some("11.8"),
        source: FactSource::Documented,
        source_url: VLLM_KV_CACHE_URL,
        notes:
            "The explicit spelling of the 4-bit-exponent FP8 format: one byte per element, wider \
                range than E5M2 at the cost of mantissa precision. Same hardware rules as `fp8`.",
    },
    KvCacheDtype {
        id: "fp8_e5m2",
        label: "FP8 E5M2",
        bytes_per_element: Some(1),
        follows_model_dtype: false,
        min_cuda: Some("11.8"),
        source: FactSource::Documented,
        source_url: VLLM_KV_CACHE_URL,
        notes: "The 5-bit-exponent variant: one byte per element, more range and less precision \
                than E4M3. Same hardware rules as `fp8`.",
    },
];

pub fn kv_cache_dtype_by_id(id: &str) -> Option<&'static KvCacheDtype> {
    let wanted = id.trim();
    KV_CACHE_DTYPES.iter().find(|dtype| dtype.id == wanted)
}

pub const UNRESOLVED_QUANT_IDS: &[&str] = &[
    "modelopt",
    "modelopt_fp4",
    "modelopt_mxfp8",
    "modelopt_mixed",
    "torchao",
    "quark",
    "humming",
    "deepseek_v4_fp8",
    "online",
];

pub static QUANT_METHODS: &[QuantMethod] = &[
    QuantMethod {
        id: "none",
        label: "Unquantised (BF16/FP16 weights)",
        bytes_per_param: Some(2.0),
        min_compute_capability: Some(ComputeCapability::new(7, 0)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[]),
        notes: "The checkpoint's own dtype with no quantisation. Every card in the catalog is \
                documented as BF16-capable, including the T4, so the minimum here is Volta and \
                nothing in the table overrides the comparison.",
    },
    QuantMethod {
        id: "fp8",
        label: "FP8 W8A8 (native GEMM)",
        bytes_per_param: Some(1.0),
        min_compute_capability: Some(NATIVE_FP8_GEMM_MIN),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unsupported),
            ("A10", QuantSupport::Unsupported),
            ("A100-40GB", QuantSupport::Unsupported),
            ("A100-80GB", QuantSupport::Unsupported),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "Native FP8 GEMM needs compute capability 8.9 or better, which is why the T4, the \
                A10 and both A100 variants are documented impossibilities while the L4, L40S, H100, \
                H200 and B200 clear the floor. The RTX PRO 6000 is sm120 and therefore expected to \
                work, but NVIDIA support was not confirmed directly, so it is unverified rather \
                than assumed. The online FP8 shorthands (`fp8_per_tensor`, `fp8_per_block`, \
                `fp8_per_channel`) follow this row: same compute requirement.",
    },
    QuantMethod {
        id: "fp8_weight_only",
        label: "FP8 weights, higher-precision activations (Marlin)",
        bytes_per_param: Some(1.0),
        min_compute_capability: Some(ComputeCapability::new(7, 5)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unverified),
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "The path that lets Ampere cards serve an FP8 checkpoint: weights stay 8-bit and \
                the matmuls run through Marlin kernels. It is the reason `fp8` weights on an A100 \
                is not a dead end even though native FP8 GEMM is. T4 is left unverified because the \
                weight-only row and the Marlin row disagree about Turing.",
    },
    QuantMethod {
        id: "awq",
        label: "AWQ 4-bit",
        bytes_per_param: Some(0.5),
        min_compute_capability: Some(ComputeCapability::new(7, 5)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unverified),
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "**Sources disagree about the T4.** vLLM's hardware matrix row gives AWQ a minimum \
                of 7.5 and prints Turing as supported with a `?` for the T4; the same document's \
                combination table says AWQ is impossible on the T4 as pre-Turing hardware. This \
                catalog does not pick a winner: the T4 stays unverified so the operator is told to \
                check the vendor's own startup log. B200 and RTX PRO 6000 are `?` in the matrix \
                too, so they stay unverified rather than being upgraded by their capability.",
    },
    QuantMethod {
        id: "gptq",
        label: "GPTQ 4-bit",
        bytes_per_param: Some(0.5),
        min_compute_capability: Some(ComputeCapability::new(7, 0)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "The best-supported 4-bit path here: documented on every NVIDIA card including the \
                T4. The two Blackwell cards are `?` in the matrix, so they are unverified rather \
                than assumed.",
    },
    QuantMethod {
        id: "awq_marlin",
        label: "AWQ 4-bit via Marlin kernels",
        bytes_per_param: Some(0.5),
        min_compute_capability: Some(ComputeCapability::new(7, 5)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unsupported),
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "Faster than plain AWQ on the cards that have Marlin kernels, and documented as \
                impossible on the T4 (no Marlin on pre-Turing). Where AWQ itself is only \
                *unverified* on the T4, this alias is a documented no, which is exactly the kind of \
                distinction a boolean would lose.",
    },
    QuantMethod {
        id: "gptq_marlin",
        label: "GPTQ 4-bit via Marlin kernels",
        bytes_per_param: Some(0.5),
        min_compute_capability: Some(ComputeCapability::new(7, 5)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unsupported),
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "Same Marlin row as `awq_marlin`: documented impossible on the T4, `?` on the two \
                Blackwell cards.",
    },
    QuantMethod {
        id: "compressed-tensors",
        label: "compressed-tensors checkpoints",
        bytes_per_param: None,
        min_compute_capability: None,
        source: FactSource::Unverified,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: None,
        notes: "vLLM accepts this method, but the research pass established no per-card support \
                figures for it — and its byte width depends on the checkpoint's own recipe. Every \
                card therefore comes back unverified: not a refusal, a statement that nothing here \
                is known.",
    },
    QuantMethod {
        id: "int8_w8a8",
        label: "INT8 W8A8 (llm-compressor)",
        bytes_per_param: Some(1.0),
        min_compute_capability: Some(ComputeCapability::new(7, 5)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unverified),
            ("B200", QuantSupport::Unsupported),
            ("RTX-PRO-6000", QuantSupport::Unsupported),
        ]),
        notes: "Turing and up in vLLM's matrix, though the T4 cell is `?` and stays unverified. \
                Both Blackwell cards are a documented no, which is worth knowing before treating \
                INT8 as the safe middle ground.",
    },
    QuantMethod {
        id: "int8_w4a8",
        label: "INT8 W4A8",
        bytes_per_param: Some(0.5),
        min_compute_capability: None,
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("T4", QuantSupport::Unsupported),
            ("L4", QuantSupport::Unsupported),
            ("A10", QuantSupport::Unsupported),
            ("L40S", QuantSupport::Unsupported),
            ("A100-40GB", QuantSupport::Unsupported),
            ("A100-80GB", QuantSupport::Unsupported),
            ("RTX-PRO-6000", QuantSupport::Unsupported),
            ("H100", QuantSupport::Unsupported),
            ("H200", QuantSupport::Unsupported),
            ("B200", QuantSupport::Unsupported),
            ("B300", QuantSupport::Unsupported),
        ]),
        notes: "Every card is listed explicitly because the matrix marks this method `?` in the \
                GPU columns while its own footnote says x86-CPU-only. On Modal there is no x86 CPU \
                option, so for this catalog it is a documented no on all eleven cards — the one \
                row where an explicit cell list beats a capability comparison.",
    },
    QuantMethod {
        id: "bitsandbytes",
        label: "bitsandbytes (NF4/INT8)",
        bytes_per_param: Some(0.5),
        min_compute_capability: Some(ComputeCapability::new(7, 0)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "Documented as working on every NVIDIA card here, Volta and up. Two caveats the \
                operator should hear: the 0.5 bytes per parameter is the 4-bit payload and not the \
                whole file, since scales and zeros are stored beside it; and whether this is \
                accepted as an explicit `--quantization` value or only auto-detected from the \
                checkpoint's `quantization_config` was not established, so the bundle prefers \
                auto-detection.",
    },
    QuantMethod {
        id: "gguf",
        label: "GGUF (llama.cpp format)",
        bytes_per_param: None,
        min_compute_capability: Some(ComputeCapability::new(7, 0)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[("T4", QuantSupport::Unverified)]),
        notes: "Treated separately on purpose: GGUF is a llama.cpp file format served through \
                vLLM's GGUF path, not a native CUDA quantisation, so it does not behave like the \
                others and its byte width depends on the file's own quantisation level (`Q4_K_M` \
                and friends). The T4 cell is `?` in the matrix and stays unverified.",
    },
    QuantMethod {
        id: "nvfp4",
        label: "NVFP4 / MXFP4",
        bytes_per_param: Some(0.5),
        min_compute_capability: Some(ComputeCapability::new(10, 0)),
        source: FactSource::Documented,
        source_url: VLLM_QUANT_MATRIX_URL,
        cells: Some(&[
            ("B200", QuantSupport::Unverified),
            ("RTX-PRO-6000", QuantSupport::Unverified),
        ]),
        notes: "Blackwell only (sm100+), so everything older fails the capability comparison and \
                is reported as unsupported. Both capable cards are `?` in the matrix and stay \
                unverified. The online shorthands `nvfp4_per_token` and `mxfp4` follow this row.",
    },
];

pub fn quant_methods() -> &'static [QuantMethod] {
    QUANT_METHODS
}

pub fn quant_method_by_id(id: &str) -> Option<&'static QuantMethod> {
    let wanted = id.trim();
    QUANT_METHODS.iter().find(|method| method.id == wanted)
}

pub fn resolve_quant_for(gpu: &GpuSpec, quant_id: &str) -> Option<QuantVerdict> {
    let wanted = quant_id.trim();
    if let Some(method) = quant_method_by_id(wanted) {
        let support = method.support_on(gpu);
        return Some(QuantVerdict {
            method: method.id,
            gpu: gpu.id,
            support,
            confidence: if support == QuantSupport::Unverified {
                FactSource::Unverified
            } else {
                method.source
            },
            reason: quant_reason(method, gpu, support),
        });
    }
    if UNRESOLVED_QUANT_IDS.contains(&wanted) {
        return Some(QuantVerdict {
            method: "unknown-to-catalog",
            gpu: gpu.id,
            support: QuantSupport::Unverified,
            confidence: FactSource::Unverified,
            reason: format!(
                "vLLM accepts {wanted:?}, but this catalog has no verified per-card support \
                 figures for it; check the vendor's startup log before relying on it"
            ),
        });
    }
    None
}

fn quant_reason(method: &QuantMethod, gpu: &GpuSpec, support: QuantSupport) -> String {
    let card = match gpu.compute_capability {
        Some(cc) => format!("compute capability {}", cc.as_string()),
        None => "an unknown compute capability".to_string(),
    };
    match support {
        QuantSupport::Supported => match method.min_compute_capability {
            Some(required) => format!(
                "documented: {} needs compute capability {} or better and {} has {}",
                method.id,
                required.as_string(),
                gpu.label,
                card
            ),
            None => format!(
                "documented as available on {} in vLLM's hardware matrix",
                gpu.label
            ),
        },
        QuantSupport::Unsupported => match method.min_compute_capability {
            Some(required) => format!(
                "{} needs compute capability {} or better; {} has {}. {}",
                method.id,
                required.as_string(),
                gpu.label,
                card,
                method.notes
            ),
            None => format!(
                "documented as impossible on {}: {}",
                gpu.label, method.notes
            ),
        },
        QuantSupport::Unverified => {
            if method.cells.is_none() {
                format!(
                    "no verified per-card support figure exists for {} on {}",
                    method.id, gpu.label
                )
            } else if gpu.compute_capability.is_none() {
                format!(
                    "{} has no documented compute capability in this catalog, so its {} support \
                     cannot be resolved",
                    gpu.label, method.id
                )
            } else {
                format!(
                    "the sources do not settle {} on {}; check the vendor's startup log",
                    method.id, gpu.label
                )
            }
        }
    }
}

pub fn resolve_kv_dtype_for(gpu: &GpuSpec, dtype_id: &str) -> Option<QuantVerdict> {
    let dtype = kv_cache_dtype_by_id(dtype_id)?;
    let support = match gpu.compute_capability {
        Some(_) => QuantSupport::Supported,
        None => QuantSupport::Unverified,
    };
    let reason = match support {
        QuantSupport::Supported => match dtype.min_cuda {
            Some(cuda) => format!(
                "{} is a storage-only dtype: it needs CUDA {} or later and no particular compute \
                 capability, so {} can cache in it",
                dtype.id, cuda, gpu.label
            ),
            None => format!(
                "documented as available on {} (no special hardware needed)",
                gpu.label
            ),
        },
        _ => format!(
            "{} has no documented compute capability in this catalog, so this dtype is unverified \
             on it",
            gpu.label
        ),
    };
    Some(QuantVerdict {
        method: dtype.id,
        gpu: gpu.id,
        support,
        confidence: FactSource::Documented,
        reason,
    })
}
