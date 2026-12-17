use manarouter_relay::{
    model_scan::scan_request_head,
    select::{hedge_decide, HedgeDecision, Participant},
};

#[test]
fn hedging_respects_priority_and_the_exact_expiry_boundary() {
    use HedgeDecision::{NoWinner, Resolved, Waiting};
    let pending = Participant::PENDING;
    let failed = Participant::FAILED;
    let within = Participant::arrived(7);
    let boundary = Participant::arrived(10);
    let late = Participant::arrived(11);
    for (participants, elapsed, expected) in [
        (vec![pending, within], 9, Waiting),
        (vec![pending, within], 10, Resolved(1)),
        (vec![boundary, within], 10, Resolved(0)),
        (vec![failed, within], 7, Resolved(1)),
        (vec![late, within], 11, Resolved(1)),
        (vec![pending, late], 11, Resolved(1)),
        (vec![failed, failed], 10, NoWinner),
        (vec![failed, pending], 10, Waiting),
    ] {
        assert_eq!(
            hedge_decide(&participants, 10, elapsed),
            expected,
            "{participants:?} at {elapsed}ms"
        );
    }
}

#[test]
fn routing_scans_only_top_level_model_and_stream_fields() {
    for (body, expected_model, stream) in [
        (r#"{"model":"u/m","stream":true}"#, Some("u/m"), true),
        (
            r#"{"metadata":{"model":"wrong","stream":true},"model":"u\/m"}"#,
            Some("u/m"),
            false,
        ),
        (
            r#"{"messages":[{"model":"wrong","stream":true}]}"#,
            None,
            false,
        ),
        (r#"{"model":42,"stream":"true"}"#, None, false),
    ] {
        let head = scan_request_head(body.as_bytes());
        assert_eq!(
            head.model_str_decoded(body.as_bytes()).as_deref(),
            expected_model,
            "{body}"
        );
        assert_eq!(head.wants_stream(), stream, "{body}");
    }
}

#[test]
fn gpu_admission_releases_a_dropped_reservation_and_keeps_lanes_independent() {
    use manarouter_relay::kv_budget::{AdmissionPool, KvBudgetDenial, KvBudgetLimits};
    use std::sync::Arc;

    let budget = Arc::new(AdmissionPool::new());
    let limits = KvBudgetLimits {
        pool_tokens: Some(12),
        max_context: Some(10),
        max_concurrent: Some(2),
    };
    let reserve = |lane: &str, request: &str, tokens| {
        budget.reserve(lane.into(), request.into(), tokens, limits, None)
    };
    assert_eq!(
        reserve("gpu1", "long", 11).err(),
        Some(KvBudgetDenial::ContextExceeded)
    );
    let first = reserve("gpu1", "first", 7).unwrap();
    assert_eq!(
        reserve("gpu1", "next", 6).err(),
        Some(KvBudgetDenial::PoolFull)
    );
    let other = reserve("gpu2", "other", 10).unwrap();
    drop(first);
    let next = reserve("gpu1", "next", 6).unwrap();
    let last = reserve("gpu1", "last", 6).unwrap();
    assert_eq!(
        reserve("gpu1", "too-many", 0).err(),
        Some(KvBudgetDenial::ConcurrencyFull)
    );
    drop((other, next, last));
    assert_eq!(budget.count("gpu1") + budget.count("gpu2"), 0);
}

#[test]
fn a_client_request_budget_counts_both_pending_and_settled_requests() {
    use manarouter_relay::quota::{Admission, QuotaManager};
    use mr_core::{ids::Millis, model::KeyLimits, store::Store};
    use std::sync::Arc;

    let store = Arc::new(Store::open_in_memory().unwrap());
    let quota = Arc::new(QuotaManager::new(store.clone()));
    let admit = |key, id| quota.admit(key, &KeyLimits::default(), 1, id, 4, Millis(100));
    let Admission::Allowed(ticket) = admit("caller", "one") else {
        panic!("the initial request has one available slot");
    };
    assert!(matches!(admit("caller", "two"), Admission::Denied(_)));
    assert!(matches!(admit("other", "separate"), Admission::Allowed(_)));
    assert_eq!(
        store
            .key_window_usage("caller", Millis(0))
            .unwrap()
            .requests,
        0
    );
    drop(ticket);
    assert_eq!(
        store
            .key_window_usage("caller", Millis(0))
            .unwrap()
            .requests,
        1
    );
    assert!(matches!(admit("caller", "three"), Admission::Denied(_)));
}
