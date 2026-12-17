use mr_core::dialect::{Dialect, RouteKind};
use mr_dialects::{sse::Framer, translate_request, translate_response_body, TranslateCtx};
use serde_json::{json, Value};

#[test]
fn same_dialect_keeps_the_body_eligible_for_passthrough() {
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::OpenAi, "local");
    let body = br#"{ "model" : "local", "messages" : [] }"#;
    assert!(translate_request(&context, body).unwrap().is_none());
}

#[test]
fn chat_to_messages_round_trip_uses_upstream_model_and_client_shape() {
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Anthropic, "upstream");
    let request = json!({"model":"alias", "max_tokens": 23, "messages":[
        {"role":"system","content":"Be brief"},
        {"role":"user","content":"Hello"}
    ]});
    let sent = translate_request(&context, request.to_string().as_bytes())
        .unwrap()
        .unwrap();
    let wire: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(wire["model"], "upstream");
    assert_eq!(wire["system"], "Be brief");
    assert_eq!(wire["messages"][0]["role"], "user");
    assert_eq!(wire["max_tokens"], 23);
    let response = json!({
        "id":"msg_fixture", "type":"message", "role":"assistant", "model":"upstream",
        "content":[{"type":"text","text":"Hi"}], "stop_reason":"end_turn",
        "usage":{"input_tokens":3,"output_tokens":2}
    });
    let answer = translate_response_body(&context, response.to_string().as_bytes()).unwrap();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "Hi");
    assert_eq!(answer["choices"][0]["finish_reason"], "stop");
    assert_eq!(answer["usage"]["total_tokens"], 5);
}

#[test]
fn sse_boundaries_preserve_exact_bytes_comments_and_the_last_tail() {
    for frame in [
        ": keepalive\r\n\r\n",
        "event: delta\ndata: départ\ndata: suite\n\n",
    ] {
        for split in 0..frame.len() {
            let bytes = frame.as_bytes();
            let mut reader = Framer::new();
            reader.push(&bytes[..split]);
            assert!(reader.next_raw().is_none());
            reader.push(&bytes[split..]);
            let (decoded, raw) = reader.next_raw().unwrap();
            assert_eq!(raw.as_ref(), bytes);
            if frame.starts_with(':') {
                assert!(decoded.is_keepalive());
            } else {
                assert_eq!(decoded.event.as_deref(), Some("delta"));
                assert_eq!(decoded.data, "départ\nsuite");
            }
            reader.push(b"data: [DONE]");
            assert!(reader.next_raw().is_none());
            assert!(reader.take_tail().unwrap().is_done());
            assert!(!reader.has_pending());
        }
    }
}

#[test]
fn subscription_responses_force_streaming_without_provider_storage() {
    let context = TranslateCtx::new(
        RouteKind::ChatCompletions,
        Dialect::Codex,
        "subscription-model",
    );
    let request = br#"{"model":"alias","stream":false,"store":true,"messages":[{"role":"user","content":"Hello"}]}"#;
    let converted = translate_request(&context, request).unwrap().unwrap();
    let sent: Value = serde_json::from_slice(&converted.body).unwrap();
    assert!(converted.force_stream);
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["store"], false);
    assert_eq!(sent["model"], "subscription-model");
}
