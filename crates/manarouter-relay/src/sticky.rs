use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mr_core::ids::ComboId;
use mr_core::snapshot::StepPlan;

const MAX_ENTRIES: usize = 256;

const MAX_PIN_AGE: Duration = Duration::from_secs(1800);

#[derive(Clone, Debug)]
struct Pin {
    provider_id: String,
    model: String,
    level: u8,
    steps_key: u64,
    expires_at: Instant,
    touched_at: Instant,
    pinned_at: Instant,
}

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

fn pin_key(combo_id: &ComboId, conversation: Option<&str>) -> String {
    match conversation {
        Some(id) if !id.is_empty() => format!("{}{}{id}", combo_id.as_str(), CONVERSATION_SEP),
        _ => combo_id.as_str().to_owned(),
    }
}

const CONVERSATION_SEP: char = '\u{1f}';

#[derive(Default)]
pub struct StickySuccess {
    pins: Mutex<HashMap<String, Pin>>,
    accounts: Mutex<HashMap<(String, String, String, String), (String, Instant)>>,
}

impl StickySuccess {
    pub fn account(
        &self,
        client: &str,
        conversation: &str,
        provider: &str,
        model: &str,
        now: Instant,
    ) -> Option<String> {
        let mut accounts = self.accounts.lock().unwrap_or_else(|p| p.into_inner());
        let key = (
            client.to_owned(),
            conversation.to_owned(),
            provider.to_owned(),
            model.to_owned(),
        );
        match accounts.get(&key) {
            Some((account, expires)) if *expires > now => Some(account.clone()),
            _ => {
                accounts.remove(&key);
                None
            }
        }
    }

    pub fn record_account(
        &self,
        client: &str,
        conversation: &str,
        provider: &str,
        model: &str,
        account: &str,
        now: Instant,
    ) {
        let mut accounts = self.accounts.lock().unwrap_or_else(|p| p.into_inner());
        let key = (
            client.to_owned(),
            conversation.to_owned(),
            provider.to_owned(),
            model.to_owned(),
        );
        if !accounts.contains_key(&key) && accounts.len() >= MAX_ENTRIES {
            accounts.retain(|_, (_, expiry)| *expiry > now);
            if accounts.len() >= MAX_ENTRIES {
                if let Some(oldest) = accounts
                    .iter()
                    .min_by_key(|(_, (_, expiry))| *expiry)
                    .map(|(key, _)| key.clone())
                {
                    accounts.remove(&oldest);
                }
            }
        }
        accounts.insert(key, (account.to_owned(), now + MAX_PIN_AGE));
    }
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

    pub fn clear(&self, combo_id: &ComboId, conversation: Option<&str>) {
        self.pins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&pin_key(combo_id, conversation));
    }
}

#[cfg(test)]
mod account_tests {
    use super::*;

    #[test]
    fn account_pins_are_scoped_replaceable_and_expire() {
        let pins = StickySuccess::default();
        let now = Instant::now();
        pins.record_account("client", "thread-a", "provider", "model", "first", now);
        assert_eq!(
            pins.account("client", "thread-a", "provider", "model", now)
                .as_deref(),
            Some("first")
        );
        assert_eq!(pins.account("client", "thread-b", "provider", "model", now), None);
        assert_eq!(pins.account("other-client", "thread-a", "provider", "model", now), None);
        assert_eq!(pins.account("client", "thread-a", "provider", "other", now), None);
        pins.record_account("client", "thread-a", "provider", "model", "second", now);
        assert_eq!(
            pins.account("client", "thread-a", "provider", "model", now)
                .as_deref(),
            Some("second")
        );
        assert_eq!(
            pins.account("client", "thread-a", "provider", "model", now + MAX_PIN_AGE),
            None
        );
    }
}
