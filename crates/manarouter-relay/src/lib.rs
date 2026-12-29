use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL_ALLOCATOR: MiMalloc = MiMalloc;

pub mod account_spend;
pub mod activity;
pub mod batch;
pub mod count_tokens;
pub mod cursor_transport;
pub mod egress;
pub mod evals;
pub mod freebuff_transport;
pub mod jobs;
pub mod kaggle_wake;
pub mod kv_budget;
pub mod local_api;
pub mod modal_wake;
pub mod model_scan;
pub mod proxy;
pub mod quota;
pub mod realtime;
pub mod reasoning;
pub mod recovery;
pub mod responses;
pub mod select;
pub mod server;
pub mod startup;
pub mod state;
pub mod sticky;
pub mod uploads;
pub mod upstream;
pub mod usage_tap;
pub mod vector_stores;
pub mod workspace;
