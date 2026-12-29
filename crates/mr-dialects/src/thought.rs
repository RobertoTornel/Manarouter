use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const UNKNOWN_SIGNATURE: &str = "skip_thought_signature_validator";

const CAPACITY: usize = 4096;

struct Store {
    by_id: HashMap<String, String>,
    order: VecDeque<String>,
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
static COUNTER: AtomicU64 = AtomicU64::new(0);
static SALT: OnceLock<u64> = OnceLock::new();

fn store() -> &'static Mutex<Store> {
    STORE.get_or_init(|| {
        Mutex::new(Store {
            by_id: HashMap::new(),
            order: VecDeque::new(),
        })
    })
}

fn salt() -> u64 {
    *SALT.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    })
}

pub(crate) fn mint_call_id() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("call_{:x}{:04x}", salt(), n & 0xffff_ffff)
}

pub(crate) fn remember(id: &str, signature: &str) {
    if id.is_empty() || signature.is_empty() {
        return;
    }
    let Ok(mut store) = store().lock() else {
        return;
    };
    if store
        .by_id
        .insert(id.to_string(), signature.to_string())
        .is_none()
    {
        store.order.push_back(id.to_string());
    }
    while store.by_id.len() > CAPACITY {
        match store.order.pop_front() {
            Some(old) => {
                store.by_id.remove(&old);
            }
            None => break,
        }
    }
}

pub(crate) fn signature(id: &str) -> Option<String> {
    if id.is_empty() {
        return None;
    }
    let store = store().lock().ok()?;
    store.by_id.get(id).cloned()
}
