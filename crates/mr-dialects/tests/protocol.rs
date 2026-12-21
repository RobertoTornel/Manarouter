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

fn sse_payload(frame: &str) -> Value {
    serde_json::from_str(&mr_dialects::sse::parse_frame(frame).data).unwrap()
}

#[test]
fn anthropic_error_followed_by_stop_terminates_only_once() {
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Anthropic, "fixture");
    let mut state = mr_dialects::StreamState::default();
    let error = mr_dialects::translate_sse_data_for(
        &context,
        r#"{"type":"error","error":{"message":"failed"}}"#,
        Some(&mut state),
    )
    .unwrap();
    assert_eq!(
        error
            .iter()
            .filter(|frame| frame.trim() == "data: [DONE]")
            .count(),
        1
    );
    let stop = mr_dialects::translate_sse_data_for(
        &context,
        r#"{"type":"message_stop"}"#,
        Some(&mut state),
    )
    .unwrap();
    assert!(stop.is_empty());
}

#[test]
fn command_code_keeps_interleaved_tool_calls_local_and_deduplicates_replays() {
    use mr_dialects::commandcode::{translate, Translator};
    let context = TranslateCtx::new(
        RouteKind::ChatCompletions,
        Dialect::CommandCodeGo,
        "fixture",
    );
    let mut first = Translator::new();
    let mut second = Translator::new();
    let open = |stream: &mut Translator, name| {
        let data = json!({"type":"tool-use","toolCallId":"call_fixture","toolName":name});
        let frames = translate(stream, &context, &data.to_string()).unwrap();
        assert_eq!(frames.len(), 1);
        let payload = sse_payload(&frames[0]);
        let call = &payload["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(call["id"], "call_fixture");
        assert_eq!(call["index"], 0);
        assert_eq!(call["function"]["name"], name);
    };
    open(&mut first, "first");
    open(&mut second, "second");

    let done = r#"{"type":"finish","finishReason":"tool_calls"}"#;
    for (stream, fragment) in [(&mut first, "A"), (&mut second, "B")] {
        let data = json!({"type":"tool-delta","toolCallId":"call_fixture","delta":fragment});
        let frames = translate(stream, &context, &data.to_string()).unwrap();
        assert_eq!(frames.len(), 1);
        let payload = sse_payload(&frames[0]);
        let delta = &payload["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(delta["index"], 0);
        assert_eq!(delta["function"]["arguments"], fragment);
        let frames = translate(stream, &context, done).unwrap();
        assert_eq!(
            sse_payload(&frames[0])["choices"][0]["finish_reason"],
            "tool_calls"
        );
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame.trim() == "data: [DONE]")
                .count(),
            1
        );
    }

    let mut stream = Translator::new();
    let atomic = r#"{"type":"tool-call","toolCallId":"call_again","toolName":"write","input":{"text":"hello"}}"#;
    assert_eq!(translate(&mut stream, &context, atomic).unwrap().len(), 1);
    assert!(translate(&mut stream, &context, atomic).unwrap().is_empty());
}

#[test]
fn codex_truncation_emits_an_error_and_completions_terminate_once() {
    use mr_dialects::responses::Translator;
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Codex, "fixture");
    for completed in [false, true] {
        let mut stream = Translator::new();
        let delta = stream
            .translate(
                &context,
                r#"{"type":"response.output_text.delta","delta":"first"}"#,
            )
            .unwrap();
        assert_eq!(
            sse_payload(&delta[0])["choices"][0]["delta"]["content"],
            "first"
        );
        if completed {
            let terminal = stream.translate(
                &context,
                r#"{"type":"response.completed","response":{"id":"fixture","status":"completed","model":"fixture"}}"#,
            ).unwrap();
            assert_eq!(terminal.last().unwrap().trim(), "data: [DONE]");
        } else {
            let tail = stream.finish(&context);
            assert_eq!(tail.len(), 2);
            assert_eq!(sse_payload(&tail[0])["error"]["code"], "stream_truncated");
            assert_eq!(tail[1].trim(), "data: [DONE]");
        }
        assert!(stream.is_finished());
        assert!(stream.finish(&context).is_empty());
    }
}

#[test]
fn cursor_decoder_rejects_partial_messages_and_accepts_the_same_split_when_completed() {
    use mr_dialects::cursor::{encode_frame, CursorError, FrameDecoder};
    let wire = encode_frame(b"fixture message");
    for end in 1..wire.len() {
        let mut truncated = FrameDecoder::new();
        assert!(truncated.push(&wire[..end]).unwrap().is_empty());
        assert!(
            matches!(truncated.finish(), Err(CursorError::Protobuf(_))),
            "cut at {end}"
        );

        let mut complete = FrameDecoder::new();
        assert!(complete.push(&wire[..end]).unwrap().is_empty());
        let frames = complete.push(&wire[end..]).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload, b"fixture message");
        complete.finish().unwrap();
    }
}

#[test]
fn gemini_keeps_thoughts_separate_and_maps_a_stop_with_function_calls_to_tool_calls() {
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Google, "fixture");
    let source = json!({"candidates": [{
        "content": {"parts":[
            {"thought":true,"text":"reasoning"},
            {"text":"answer"},
            {"functionCall":{"name":"lookup","args":{"key":"a"}}}
        ]},
        "finishReason":"STOP"
    }]});
    let answer = translate_response_body(&context, source.to_string().as_bytes()).unwrap();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    let choice = &answer["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    let message = &choice["message"];
    assert_eq!(message["content"], "answer");
    assert_eq!(message["reasoning_content"], "reasoning");
    let call = &message["tool_calls"][0];
    assert!(call["id"].as_str().unwrap().starts_with("call_"));
    assert_eq!(call["function"]["name"], "lookup");
    let arguments: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments, json!({"key":"a"}));
}

#[test]
fn gemini_tool_replay_carries_the_signature_from_the_original_turn() {
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Google, "fixture");
    let source = json!({"candidates":[{"content":{"parts":[{
        "functionCall":{"name":"lookup","args":{"key":"a"}},
        "thoughtSignature":"fixture-signature"
    }]},"finishReason":"STOP"}]});
    let answer = translate_response_body(&context, source.to_string().as_bytes()).unwrap();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    let call_id = answer["choices"][0]["message"]["tool_calls"][0]["id"]
        .as_str()
        .unwrap();
    for (id, expected_signature) in [
        (call_id, "fixture-signature"),
        (
            "call_from_another_process",
            "skip_thought_signature_validator",
        ),
    ] {
        let continued = json!({"model":"fixture","messages":[
            {"role":"user","content":"Look up a"},
            {"role":"assistant","content":null,"tool_calls":[
                {"id":id,"type":"function","function":{"name":"lookup","arguments":"{\"key\":\"a\"}"}}
            ]},
            {"role":"tool","tool_call_id":id,"content":"result"}
        ]});
        let converted = translate_request(&context, continued.to_string().as_bytes())
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&converted.body).unwrap();
        assert_eq!(
            body["contents"][1]["parts"][0]["thoughtSignature"],
            expected_signature
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "lookup"
        );
    }
}

#[test]
fn anthropic_to_openai_response_keeps_input_and_cache_tokens() {
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Anthropic, "upstream");
    let response = json!({
        "id": "msg_cache", "type": "message", "role": "assistant", "model": "upstream",
        "content": [{"type": "text", "text": "Hi"}], "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 12,
            "cache_read_input_tokens": 1000,
            "cache_creation_input_tokens": 40,
            "output_tokens": 7
        }
    });
    let answer = translate_response_body(&context, response.to_string().as_bytes()).unwrap();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    // Chat Completions' `prompt_tokens` is the inclusive total, with the cache split alongside.
    assert_eq!(answer["usage"]["prompt_tokens"], 1052);
    assert_eq!(answer["usage"]["completion_tokens"], 7);
    assert_eq!(answer["usage"]["total_tokens"], 1059);
    assert_eq!(
        answer["usage"]["prompt_tokens_details"]["cached_tokens"],
        1000
    );
    assert_eq!(
        answer["usage"]["prompt_tokens_details"]["cache_write_tokens"],
        40
    );
}

#[test]
fn anthropic_to_openai_stream_carries_input_and_cache_usage_on_the_finish_chunk() {
    use mr_dialects::StreamState;
    let context = TranslateCtx::new(RouteKind::ChatCompletions, Dialect::Anthropic, "upstream");
    let mut state = StreamState::default();
    let frames = [
        json!({"type":"message_start","message":{
            "id":"msg_cache","type":"message","role":"assistant","model":"upstream",
            "content":[],
            "usage":{"input_tokens":12,"cache_read_input_tokens":1000,
                     "cache_creation_input_tokens":0,"output_tokens":0}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
               "usage":{"output_tokens":7}}),
    ];
    let mut chunks = Vec::new();
    for frame in &frames {
        for wire in
            mr_dialects::translate_sse_data_for(&context, &frame.to_string(), Some(&mut state))
                .unwrap()
        {
            if let Some(data) = wire.trim().strip_prefix("data:") {
                if data.trim() != "[DONE]" {
                    chunks.push(serde_json::from_str::<Value>(data.trim()).unwrap());
                }
            }
        }
    }
    let usage = chunks
        .iter()
        .find_map(|c| c.get("usage").filter(|u| !u.is_null()))
        .expect("terminal chunk carries usage");
    assert_eq!(usage["prompt_tokens"], 1012);
    assert_eq!(usage["completion_tokens"], 7);
    assert_eq!(usage["total_tokens"], 1019);
    assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 1000);
    // Only the finish chunk may carry usage; an earlier chunk must not repeat a partial object.
    assert_eq!(
        chunks
            .iter()
            .filter(|c| c.get("usage").is_some_and(|u| !u.is_null()))
            .count(),
        1
    );
}

#[test]
fn openai_interleaved_tools_are_serialized_and_trailing_usage_is_preserved() {
    for reused_index in [false, true] {
        let context = TranslateCtx::new(RouteKind::Messages, Dialect::OpenAi, "fixture");
        let mut state = mr_dialects::openai::AnthropicStreamState::new("fixture");
        let second = if reused_index { 0 } else { 1 };
        let calls = [
            json!({"index":0,"id":"a","function":{"name":"first","arguments":"{\"a\":"}}),
            json!({"index":second,"id":"b","function":{"name":"second","arguments":"{\"b\":"}}),
            json!({"index":0,"id":"a","function":{"arguments":"1}"}}),
            json!({"index":second,"id":"b","function":{"arguments":"2}"}}),
        ];
        let mut events = Vec::new();
        for call in calls {
            let frame = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
            events.extend(
                mr_dialects::openai::sse_to_anthropic_for(
                    &context,
                    &frame.to_string(),
                    Some(&mut state),
                )
                .unwrap(),
            );
        }
        for frame in [
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"completion_tokens":3}}),
        ] {
            events.extend(
                mr_dialects::openai::sse_to_anthropic_for(
                    &context,
                    &frame.to_string(),
                    Some(&mut state),
                )
                .unwrap(),
            );
        }
        events.extend(
            mr_dialects::openai::sse_to_anthropic_for(&context, "[DONE]", Some(&mut state))
                .unwrap(),
        );
        let values: Vec<Value> = events.iter().map(|e| sse_payload(e)).collect();
        let mut active = None;
        let mut tools = Vec::new();
        for event in &values {
            match event["type"].as_str().unwrap() {
                "content_block_start" => {
                    assert!(active.is_none());
                    active = event["index"].as_u64();
                    if event["content_block"]["type"] == "tool_use" {
                        tools.push((
                            event["content_block"]["id"].as_str().unwrap().to_string(),
                            String::new(),
                        ));
                    }
                }
                "content_block_delta" => {
                    assert_eq!(event["index"].as_u64(), active);
                    if let Some(s) = event["delta"]["partial_json"].as_str() {
                        tools.last_mut().unwrap().1.push_str(s);
                    }
                }
                "content_block_stop" => {
                    assert_eq!(event["index"].as_u64(), active);
                    active = None;
                }
                _ => {}
            }
        }
        assert_eq!(
            tools,
            vec![
                ("a".into(), "{\"a\":1}".into()),
                ("b".into(), "{\"b\":2}".into())
            ]
        );
        let terminal = values
            .iter()
            .find(|e| e["type"] == "message_delta")
            .unwrap();
        assert_eq!(terminal["usage"]["output_tokens"], 3);
        assert_eq!(terminal["delta"]["stop_reason"], "tool_use");
    }
}

#[test]
fn openai_tool_buffer_limit_and_upstream_errors_end_without_success() {
    let context = TranslateCtx::new(RouteKind::Messages, Dialect::OpenAi, "fixture");
    for frame in [
        json!({"error":{"message":"upstream failed"}}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"arguments":"x".repeat(1024 * 1024)}}]}}]}),
    ] {
        let mut state = mr_dialects::openai::AnthropicStreamState::new("fixture");
        let events = mr_dialects::openai::sse_to_anthropic_for(
            &context,
            &frame.to_string(),
            Some(&mut state),
        )
        .unwrap();
        assert!(events.iter().any(|e| sse_payload(e)["type"] == "error"));
        assert!(
            mr_dialects::openai::sse_to_anthropic_for(&context, "[DONE]", Some(&mut state))
                .unwrap()
                .is_empty()
        );
    }
}
