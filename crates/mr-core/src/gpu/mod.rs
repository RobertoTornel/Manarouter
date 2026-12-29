pub mod arch;
pub mod catalog;
pub mod engine;
pub mod requantize;
pub mod sizing;

pub use arch::ArchFacts;
pub use catalog::{
    gpu_by_id, kv_cache_dtype_by_id, modal_scaledown_window, quant_method_by_id, resolve_quant_for,
    GpuSpec, QuantMethod, QuantSupport, QuantVerdict, CATALOG_CHECKED_AT,
};
pub use engine::{
    default_engine, engine_by_id, engines, serve_command, spec_for, split_command, Engine,
    EngineSpec, ModelFile, ServeSpec, ServeSurface,
};
pub use requantize::{
    GpuHoursRow, QuantSource, QuantTarget, RequantizePath, RequantizePlan,
};
pub use sizing::{
    size_deployment, CalibrationPoint, SizingConfidence, SizingRequest, SizingResult,
    DEFAULT_BLOCK_SIZE, DEFAULT_GPU_MEMORY_UTILIZATION, DEFAULT_OVERHEAD_BYTES,
};
