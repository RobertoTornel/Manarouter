//! Bounded, process-local successful-step preference for opted-in priority combos.
//!
//! The cache stores a stable provider/model identity rather than a positional step index so a
//! snapshot reload or step reorder cannot silently redirect a preference.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mr_core::ids::ComboId;
use mr_core::snapshot::StepPlan;

const MAX_ENTRIES: usize = 256;

/// How long a failover may keep winning before the configured order is tried again.
///
/// The sliding window alone is not enough: a combo that failed over once would keep serving the
/// fallback for as long as traffic kept the window alive, so a provider that recovered a minute
/// later would never be used again. A pin is therefore bounded by *total* age, independent of the
/// window, so it cannot become permanent.
///
/// The bound is deliberately generous relative to a cooldown cycle: sticky is what stops the
/// ping-pong of two flaky providers trading the pin back and forth, so it must outlast a few
/// cooldown windows. Thirty minutes is long enough that a recovered primary is retried promptly
/// (a cooling step is demoted on its own anyway) while a burst stays on the step that answered.
const MAX_PIN_AGE: Duration = Duration::from_secs(1800);

#[derive(Clone, Debug)]
struct Pin {
    provider_id: String,
    model: String,
    level: u8,
    /// Identifies the combo's step list at pin time, so an edited combo cannot inherit a stale
    /// preference. Derived from `steps` by [`StickySuccess::steps_key`].
    steps_key: u64,
    expires_at: Instant,
    touched_at: Instant,
    pinned_at: Instant,
}

/// A cheap, stable identity for a combo's current step list.
///
/// Collisions are acceptable: a collision means a pin keeps being consulted for a combo saved
/// differently, and the configured order is simply what decides — it cannot misroute.
fn steps_key(steps: &[StepPlan]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for step in steps {
        step.provider_id.as_str().hash(&mut hasher);
        step.model.hash(&mut hasher);
        step.level.hash(&mut hasher);
    }
    hasher.finish()
}

/// The map key for a conversation's pin.
///
/// Keyed on the conversation, not on the combo alone. A combo-wide pin let one
/// conversation's failover redirect every other conversation sharing that combo: the
/// first chat to fall through to a fallback pinned the fallback for the whole combo, so a
/// second chat that started later was served by the fallback before its own primary was
/// ever dialled, which is the opposite of what `affinity` promises. Without a session
/// marker there is no conversation to key on, so the combo keeps the old combo-wide
/// behaviour rather than inventing an identity.
fn pin_key(combo_id: &ComboId, conversation: Option<&str>) -> String {
    match conversation {
        Some(id) if !id.is_empty() => format!("{}{}{id}", combo_id.as_str(), CONVERSATION_SEP),
        _ => combo_id.as_str().to_owned(),
    }
}

/// Separates the combo id from the conversation id in a pin key.
///
/// A unit separator cannot appear in either half: both are ids, and no real id contains
/// one.
const CONVERSATION_SEP: char = '\u{1f}';

/// Process-local sticky-success memory. It never performs provider requests or keepalives.
#[derive(Default)]
pub struct StickySuccess {
    pins: Mutex<HashMap<String, Pin>>,
}

impl StickySuccess {
    /// Find a still-valid pin in the current step list.
    ///
    /// The sliding inactivity window is extended on each successful request via `record_success`.
    /// `eligible` must reflect current account, cooldown, model, provider, and auth availability.
    ///
    /// A pin is a *failover* memory, not a promotion. It is honoured for at most MAX_PIN_AGE from
    /// the moment the failover happened, so the configured order is retried regularly and a
    /// provider that recovers is used again. Without that cap a single bad minute would pin a
    /// combo to its last step for as long as traffic kept the sliding window alive, which is the
    /// opposite of what the operator asked for when they put a provider first.
    pub fn preferred_index(
        &self,
        combo_id: &ComboId,
        conversation: Option<&str>,
        steps: &[StepPlan],
        eligible: impl Fn(&StepPlan) -> bool,
        now: Instant,
    ) -> Option<usize> {
        let identity = {
            let mut pins = self
                .pins
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let pin = pins.get(&pin_key(combo_id, conversation))?;
            if pin.expires_at <= now || now.duration_since(pin.pinned_at) >= MAX_PIN_AGE {
                pins.remove(&pin_key(combo_id, conversation));
                return None;
            }
            if pin.steps_key != steps_key(steps) {
                // The combo was edited since the pin was made: the preference describes a step
                // list that no longer exists, so it is dropped for one request and rebuilt from
                // the new order.
                pins.remove(&pin_key(combo_id, conversation));
                return None;
            }
            (
                pin.provider_id.clone(),
                pin.model.clone(),
                pin.level,
                pin.expires_at,
            )
        };
        // Provider/account eligibility work is intentionally outside the cache lock.
        let index = steps.iter().position(|step| {
            step.provider_id.as_str() == identity.0
                && step.model == identity.1
                && step.level == identity.2
                && eligible(step)
        });
        let mut pins = self
            .pins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(pin) = pins.get_mut(&pin_key(combo_id, conversation)) {
            if pin.provider_id != identity.0
                || pin.model != identity.1
                || pin.level != identity.2
                || pin.expires_at != identity.3
            {
                return None;
            }
            if let Some(index) = index {
                return Some(index);
            }
            pins.remove(&pin_key(combo_id, conversation));
        }
        None
    }

    /// Record a successful response and set the expiry to `now + window`.
    ///
    /// `steps` is the combo's current step list; it is captured in the pin so an edited combo
    /// (any reorder, model swap or strategy change) invalidates the preference.
    pub fn record_success(
        &self,
        combo_id: &ComboId,
        conversation: Option<&str>,
        steps: &[StepPlan],
        step: &StepPlan,
        window: Duration,
        now: Instant,
    ) {
        if window.is_zero() {
            self.clear(combo_id, conversation);
            return;
        }
        let mut pins = self
            .pins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = pin_key(combo_id, conversation);
        if !pins.contains_key(&key) && pins.len() >= MAX_ENTRIES {
            // Full-map cleanup is paid only on successful insert at capacity, never on request hits.
            pins.retain(|_, pin| pin.expires_at > now);
            if pins.len() >= MAX_ENTRIES {
                if let Some(oldest) = pins
                    .iter()
                    .min_by_key(|(_, pin)| pin.touched_at)
                    .map(|(key, _)| key.clone())
                {
                    pins.remove(&oldest);
                }
            }
        }
        // A repeat success on the step already pinned extends the sliding window but must not
        // restart the age cap, or the cap would never be reached under steady traffic.
        let pinned_at = pins
            .get(&key)
            .filter(|pin| {
                pin.provider_id == step.provider_id.as_str()
                    && pin.model == step.model
                    && pin.level == step.level
            })
            .map(|pin| pin.pinned_at)
            .unwrap_or(now);
        pins.insert(
            key,
            Pin {
                provider_id: step.provider_id.as_str().to_owned(),
                model: step.model.clone(),
                level: step.level,
                steps_key: steps_key(steps),
                expires_at: now + window,
                touched_at: now,
                pinned_at,
            },
        );
    }

    /// Forget a pin after its step fails.
    pub fn clear(&self, combo_id: &ComboId, conversation: Option<&str>) {
        self.pins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&pin_key(combo_id, conversation));
    }
}
