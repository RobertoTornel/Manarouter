use axum::{body::Body, response::Response};
use bytes::Bytes;
use http_body_util::BodyExt;
use manarouter_relay::recovery::{wrap, RecoveryConfig, Replacement};
use mr_core::dialect::{Dialect, MidstreamPolicy, WinnerFailMode};

fn broken_stream(chunks: &[&'static str], content_type: &str, policy: MidstreamPolicy) -> Response {
    let chunks: Vec<_> = chunks
        .iter()
        .map(|&s| Ok(Bytes::from_static(s.as_bytes())))
        .chain([Err(std::io::Error::other("upstream disconnected"))])
        .collect();
    let winner = Response::builder()
        .header("content-type", content_type)
        .body(Body::from_stream(futures_util::stream::iter(chunks)))
        .unwrap();
    let replacement = Replacement {
        id: "secondary/chat".into(),
        body: Body::from("data: {\"delta\":\"replacement\"}\n\ndata: [DONE]\n\n"),
    };
    wrap(
        winner,
        vec![replacement],
        RecoveryConfig {
            policy,
            mode: WinnerFailMode::PickHighestPassed,
            client_dialect: Dialect::OpenAi,
            winner_id: "primary/chat".into(),
            announceable: true,
            rerun_factory: None,
            rerun_max_rounds: 1,
            failed_sources: Default::default(),
        },
    )
}

async fn read_frames(mut body: Body) -> (String, bool) {
    let mut output = Vec::new();
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    output.extend_from_slice(data);
                }
            }
            Err(_) => return (String::from_utf8(output).unwrap(), true),
        }
    }
    (String::from_utf8(output).unwrap(), false)
}

#[tokio::test]
async fn failed_stream_discards_the_incomplete_event_before_announcing_a_restart() {
    let first = "data: {\"delta\":\"first\"}\n\n";
    let response = broken_stream(
        &[first, "data: {\"delta\":\"unfinished"],
        "text/event-stream",
        MidstreamPolicy::Restart,
    );
    let (output, failed) = read_frames(response.into_body()).await;
    assert!(!failed, "{output}");
    assert!(output.starts_with(first));
    assert!(!output.contains("unfinished"));
    let boundary = output.find("event: manarouter.retry").unwrap();
    let replacement = output.find("replacement").unwrap();
    assert!(
        boundary >= first.len() && boundary < replacement,
        "{output}"
    );
    assert_eq!(output.matches("data: [DONE]").count(), 1);
}

#[tokio::test]
async fn tool_delta_split_across_chunks_prevents_replaying_the_turn() {
    for policy in [MidstreamPolicy::Restart, MidstreamPolicy::Terminate] {
        let response = broken_stream(
            &[
                "data: {\"choices\":[{\"delta\":{\"too",
                "l_ca",
                "lls\":[{\"index\":0,\"id\":\"call_fixture\"}]}}]}\n\n",
            ],
            "text/event-stream",
            policy,
        );
        let (output, failed) = read_frames(response.into_body()).await;
        assert!(output.contains("tool_calls"));
        assert!(!output.contains("manarouter.retry") && !output.contains("replacement"));
        assert!(failed || output.contains("error"), "{output}");
    }
}

#[tokio::test]
async fn a_partially_sent_json_document_is_never_spliced() {
    let response = broken_stream(
        &["{\"answer\":"],
        "application/json",
        MidstreamPolicy::Restart,
    );
    let (output, failed) = read_frames(response.into_body()).await;
    assert_eq!(output, "{\"answer\":");
    assert!(failed);
}
