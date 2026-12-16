//! Reference model prices. Lookup preserves the complete model name, including variants.

use std::{collections::HashMap, sync::LazyLock};

use serde_json::Value;

use crate::model::{ModelEntry, PricingPlan, PricingSource};

static CATALOG: LazyLock<HashMap<String, PricingPlan>> = LazyLock::new(|| {
    let source: Value = serde_json::from_str(include_str!("../../../catalog/pricing.json"))
        .expect("bundled model pricing must be valid JSON");
    source["models"]
        .as_object()
        .expect("bundled model pricing must have a models map")
        .iter()
        .filter_map(|(id, row)| {
            let plan = PricingPlan {
                input_per_mtok: row["input"].as_f64(),
                output_per_mtok: row["output"].as_f64(),
                cache_read_per_mtok: row["cache_read"].as_f64(),
                cache_write_per_mtok: row["cache_write"].as_f64(),
                source: PricingSource::Bundled,
            };
            plan.has_any_rate().then(|| (id.clone(), plan))
        })
        .collect()
});

fn lookup(id: &str) -> Option<&'static PricingPlan> {
    CATALOG.get(id).or_else(|| {
        let (namespace, model) = id.split_once('/')?;
        // These are spellings of the same vendor in model-list APIs.
        let canonical = match namespace {
            "z-ai" | "z.ai" => "zai",
            _ => return None,
        };
        CATALOG.get(&format!("{canonical}/{model}"))
    })
}

pub fn reference_price(provider: &str, model: &ModelEntry) -> Option<&'static PricingPlan> {
    if let Some(reference) = model
        .pricing_model
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return lookup(reference);
    }
    let id = model.id.as_str();
    lookup(&format!("{provider}/{id}"))
        .or_else(|| lookup(id))
        .or_else(|| {
            // Bare GLM identifiers use the publisher's reference rate when there is no
            // provider-specific rate. Leave unfamiliar or ambiguous identifiers unpriced.
            id.starts_with("glm-")
                .then(|| lookup(&format!("zai/{id}")))
                .flatten()
        })
}

/// Apply a price without overwriting a higher-priority source or legacy manual rates.
pub fn apply(model: &mut ModelEntry, price: &PricingPlan) -> bool {
    if let Some(current) = &model.pricing {
        if current == price
            || current.source == PricingSource::Manual
            || current.source > price.source
        {
            return false;
        }
    } else if model.input_price_per_mtok.is_some() || model.output_price_per_mtok.is_some() {
        return false;
    }
    model.input_price_per_mtok = price.input_per_mtok;
    model.output_price_per_mtok = price.output_per_mtok;
    model.pricing = Some(price.clone());
    true
}

pub fn apply_reference_price(provider: &str, model: &mut ModelEntry) -> bool {
    reference_price(provider, model).is_some_and(|price| apply(model, price))
}

/// Parse OpenRouter-style USD-per-token rates advertised in a provider's model list.
pub fn provider_price(pricing: &Value) -> Option<PricingPlan> {
    let rate = |name| {
        let value = &pricing[name];
        let number = value.as_f64().or_else(|| value.as_str()?.parse().ok())? * 1_000_000.0;
        (number.is_finite() && number >= 0.0).then_some(number)
    };
    let price = PricingPlan {
        input_per_mtok: rate("prompt"),
        output_per_mtok: rate("completion"),
        cache_read_per_mtok: rate("input_cache_read"),
        cache_write_per_mtok: rate("input_cache_write"),
        source: PricingSource::Synced,
    };
    price.has_any_rate().then_some(price)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reference_pricing_preserves_variants_and_normalizes_vendor_spellings() {
        let model = |id| serde_json::from_value::<ModelEntry>(json!({"id": id})).unwrap();
        let flash = reference_price("custom", &model("glm-5.3-flash")).unwrap();
        assert_eq!(
            Some(flash),
            reference_price("custom", &model("z-ai/glm-5.3-flash"))
        );
        assert_eq!(
            Some(flash),
            reference_price("custom", &model("zai/glm-5.3-flash"))
        );
        assert_ne!(Some(flash), reference_price("custom", &model("glm-5.3")));
        assert!(reference_price("custom", &model("glm-5.3-fictional")).is_none());
    }

    #[test]
    fn provider_rates_overtake_reference_prices_and_preserve_manual_rates() {
        let mut model: ModelEntry =
            serde_json::from_value(json!({"id": "renamed", "pricing_model": "zai/glm-5.3-flash"}))
                .unwrap();
        assert!(apply_reference_price("custom", &mut model));
        let price = provider_price(
            &json!({"prompt": "0.000002", "completion": 0.000005, "input_cache_write": -1}),
        )
        .unwrap();
        assert_eq!(price.input_per_mtok, Some(2.0));
        assert_eq!(price.output_per_mtok, Some(5.0));
        assert_eq!(price.cache_write_per_mtok, None);
        assert!(apply(&mut model, &price));
        assert!(!apply_reference_price("custom", &mut model));
        model.pricing.as_mut().unwrap().source = PricingSource::Manual;
        assert!(!apply(&mut model, &price));
    }
}
