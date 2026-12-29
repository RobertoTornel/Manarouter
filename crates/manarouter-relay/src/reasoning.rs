use serde_json::Value;

const KNOWN_RANKS: &[(&str, i32)] = &[
    ("none", 0),
    ("minimal", 1),
    ("low", 2),
    ("medium", 3),
    ("high", 4),
    ("xhigh", 5),
    ("max", 6),
];

pub fn effort_rank(effort: &str) -> Option<i32> {
    let lower = effort.trim().to_ascii_lowercase();
    for &(name, rank) in KNOWN_RANKS {
        if lower == name {
            return Some(rank);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileAction {
    Remap(String),
    DropField,
}

pub fn inspect_refusal(
    error_body: &str,
    requested_effort: Option<&str>,
) -> Option<ReconcileAction> {
    let lower = error_body.to_ascii_lowercase();

    let mentions_reasoning = lower.contains("reasoning_effort")
        || lower.contains("reasoning effort")
        || lower.contains("reasoning-effort")
        || lower.contains("thinking_budget")
        || lower.contains("unsupported_reasoning_effort");

    if !mentions_reasoning {
        return None;
    }

    let candidates = extract_candidate_values(&lower);
    if !candidates.is_empty() {
        if let Some(req) = requested_effort {
            if let Some(closest) = find_closest_effort(req, &candidates) {
                return Some(ReconcileAction::Remap(closest));
            }
        }
        return Some(ReconcileAction::DropField);
    }

    Some(ReconcileAction::DropField)
}

fn extract_candidate_values(text: &str) -> Vec<String> {
    let marker_patterns = [
        "must be",
        "supported values are",
        "supported values:",
        "supported are",
        "valid values are",
        "valid values:",
        "one of:",
        "one of",
        "allowed values are",
        "allowed values:",
        "choose from:",
        "choose from",
    ];

    let mut search_slice = text;
    for marker in marker_patterns {
        if let Some(idx) = search_slice.find(marker) {
            search_slice = &search_slice[idx + marker.len()..];
            break;
        }
    }

    let mut results = Vec::new();
    let cleaned = search_slice.replace(
        ['[', ']', '(', ')', '{', '}', '\'', '"', '`', '.', ':', ';'],
        " ",
    );

    for raw in cleaned.split([',', ' ', '\n', '\t']) {
        let token = raw.trim();
        if token.is_empty() || token == "or" || token == "and" {
            continue;
        }
        if effort_rank(token).is_some()
            && !results
                .iter()
                .any(|r: &String| r.eq_ignore_ascii_case(token))
        {
            results.push(token.to_string());
        }
    }

    results
}

pub fn find_closest_effort(requested: &str, candidates: &[String]) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }

    let req_rank = effort_rank(requested).unwrap_or(3);

    let mut best_match: Option<&String> = None;
    let mut min_distance = i32::MAX;
    let mut best_rank = i32::MIN;

    for cand in candidates {
        let rank = match effort_rank(cand) {
            Some(r) => r,
            None => continue,
        };

        let distance = (req_rank - rank).abs();
        if distance < min_distance {
            min_distance = distance;
            best_match = Some(cand);
            best_rank = rank;
        } else if distance == min_distance {
            if rank > best_rank {
                min_distance = distance;
                best_match = Some(cand);
                best_rank = rank;
            }
        }
    }

    best_match.cloned()
}

pub fn apply_reconcile_to_body(body_bytes: &[u8], action: &ReconcileAction) -> Option<Vec<u8>> {
    let mut val: Value = serde_json::from_slice(body_bytes).ok()?;
    let obj = val.as_object_mut()?;

    match action {
        ReconcileAction::Remap(new_val) => {
            obj.insert(
                "reasoning_effort".to_string(),
                Value::String(new_val.clone()),
            );
        }
        ReconcileAction::DropField => {
            let removed = obj.remove("reasoning_effort");
            if removed.is_none() {
                obj.remove("thinking");
            }
        }
    }

    serde_json::to_vec(&val).ok()
}

pub fn extract_requested_effort(body_bytes: &[u8]) -> Option<String> {
    let val: Value = serde_json::from_slice(body_bytes).ok()?;
    val.get("reasoning_effort")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
}
