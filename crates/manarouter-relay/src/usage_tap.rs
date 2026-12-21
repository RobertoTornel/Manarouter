//! A streaming usage tap: read token counts and the generation window out of an upstream response
//! body **as it streams past**, without buffering it and without changing a byte the client sees.
//!
//! ## Why this exists next to `mr_core::usage`
//!
//! [`mr_core::usage`] already knows how to read usage from a **buffered** body
//! ([`TokenUsage::from_body`]) and it owns the one table of provider spellings, so this module does
//! not re-invent any of that: every count it records comes from
//! [`TokenUsage::from_response_value`], which is the same parser the buffered path uses. What the
//! buffered path cannot do is answer a question about *time*: an upstream stream reports usage in
//! pieces (Anthropic splits input across `message_start` and output across `message_delta`; Gemini
//! re-sends a cumulative `usageMetadata` on every frame), and the moment a token was written is not
//! in the body at all — it is in when each frame arrived.
//!
//! So the split is: `mr_core::usage` turns frames into counts, and this module folds those counts
//! together across a stream and measures the interval between the first and the last frame that
//! actually carried output.
//!
//! ## The rule that matters: unknown is not zero
//!
//! Two fields are easy to get wrong and both are decided here, once:
//!
//! * [`GenerationUsage::usage`] keeps every count as an `Option`, exactly as [`TokenUsage`] does. A
//!   stream that ended before its usage frame arrived records *nothing*, not "0 in, 0 out" — the
//!   latter would report a real request as free.
//! * [`GenerationUsage::generation_ms`] is `None` when no output token was ever observed, **not**
//!   zero. `None` means "we cannot honestly compute tokens per second"; `Some(0)` would mean "the
//!   model wrote its whole answer instantaneously", which a router has no way to know. Because the
//!   two are different facts, [`mr_core::usage::tokens_per_second`] can decline a rate for a `None`
//!   window and for a zero-length one without either case pretending to be the other.
//!
//! ## What counts as an output frame
//!
//! The tap is deliberately **dialect-agnostic**: it sees the upstream's frames, and the upstream's
//! dialect is not always the one the client asked for (a Copilot or Command Code upstream may answer
//! in a shape it never advertised). [`carries_output`] therefore recognises the output-bearing part
//! of every stream this router speaks:
//!
//! | Upstream | An output frame |
//! |---|---|
//! | OpenAI Chat | `choices[].delta.content` / `reasoning_content` / `tool_calls[].function.arguments` |
//! | OpenAI Responses | `response.output_text.delta`, `response.reasoning_*.delta`, `response.function_call_arguments.delta` |
//! | Anthropic | `content_block_delta` with a non-empty `text` / `thinking` / `partial_json` |
//! | Google / Antigravity | `candidates[].content.parts[].text`, or a `functionCall` part |
//! | Command Code | `text-delta`, `tool-delta` / `tool-input-delta`, or an atomic `tool-call` |
//!
//! A frame that only carries `usage`, a role, a `message_start`, or a `[DONE]` sentinel is **not**
//! an output frame: counting one would start a generation window before the model wrote anything.
//! The `response.completed` event is likewise not counted even though it echoes the whole answer, so
//! the window ends at the last streamed token rather than at the bookkeeping event after it.
//!
//! ## How the relay is meant to use it
//!
//! The tap is pure — no I/O, no lock, no allocation per frame beyond what `serde_json` needs — so it
//! can be driven from whichever body path is in play:
//!
//! * the **translating** path already walks the upstream stream line by line; it calls
//!   [`UsageTap::observe_data`] with each frame's payload;
//! * the **pass-through** path forwards raw bytes and never parses them, so it calls
//!   [`UsageTap::observe_chunk`], which frames the same bytes for observation only. Forwarding is
//!   untouched: the client still receives the original bytes.
//!
//! The resulting [`GenerationUsage`] is what a usage row is written from, off the request path (the
//! fire-and-forget accounting in `docs/16-latency-engineering.md` §3.9). This module stops at the
//! measurement; it never writes to the store.

use std::time::Instant;

use mr_core::usage::{tokens_per_second, TokenUsage};
use mr_dialects::sse::{Frame, Framer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A receiver for the final measurement from an observed response body.
pub trait UsageSink {
    fn publish(&self, bytes: u64, usage: GenerationUsage);
}

impl<T: UsageSink> UsageSink for Option<T> {
    fn publish(&self, bytes: u64, usage: GenerationUsage) {
        if let Some(sink) = self {
            sink.publish(bytes, usage);
        }
    }
}

impl<A: UsageSink, B: UsageSink> UsageSink for (A, B) {
    fn publish(&self, bytes: u64, usage: GenerationUsage) {
        self.0.publish(bytes, usage);
        self.1.publish(bytes, usage);
    }
}

/// Observe each frame once and give every subscriber the same measurement at EOF or drop.
pub struct ObservedBody<B, S: UsageSink> {
    inner: B,
    sink: S,
    tap: Option<UsageTap>,
    bytes: u64,
}

impl<B, S: UsageSink> ObservedBody<B, S> {
    pub fn new(inner: B, sink: S) -> Self {
        Self {
            inner,
            sink,
            tap: Some(UsageTap::new()),
            bytes: 0,
        }
    }

    fn finish(&mut self) {
        if let Some(tap) = self.tap.take() {
            self.sink.publish(self.bytes, tap.finish());
        }
    }
}

impl<B, S: UsageSink> Drop for ObservedBody<B, S> {
    fn drop(&mut self) {
        self.finish();
    }
}

impl<B, S> http_body::Body for ObservedBody<B, S>
where
    B: http_body::Body<Data = bytes::Bytes> + Unpin,
    S: UsageSink + Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_frame(cx);
        match &poll {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                if let (Some(tap), Some(data)) = (&mut this.tap, frame.data_ref()) {
                    this.bytes += data.len() as u64;
                    tap.observe_chunk(data);
                }
            }
            std::task::Poll::Ready(None) => this.finish(),
            _ => {}
        }
        poll
    }
}

/// What one streamed response turned out to have used, and how long it took to write.
///
/// Both fields preserve the "unknown is not zero" distinction described in the module docs, which
/// is why `generation_ms` is an `Option` rather than a `u64` that happens to be `0`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationUsage {
    /// The counts the upstream reported, folded across every frame that carried any. Empty when the
    /// stream never reported usage — never a row of zeroes.
    pub usage: TokenUsage,
    /// The spend the upstream reported, in US cents. `None` means no frame
    /// carried a cost, never a stored zero: an unknown spend must stay unknown
    /// so a money window under-reports rather than fabricating free usage.
    pub cost_cents: Option<u64>,
    /// First-to-last OUTPUT token window, in milliseconds. `None` when the stream produced no output
    /// tokens we could see (so tokens per second is honestly unknown), **not** zero.
    ///
    /// A stream whose whole answer arrived in a single frame yields `Some(0)`: output *was*
    /// observed, so the window is known to be no longer than the gap between two frames — and
    /// [`mr_core::usage::tokens_per_second`] still declines to turn that into a rate, because a
    /// zero-length window cannot support one.
    pub generation_ms: Option<u64>,
}

impl GenerationUsage {
    /// Output tokens per second over the generation window, or `None` when it cannot be known.
    ///
    /// Delegates to [`mr_core::usage::tokens_per_second`] rather than dividing here, so the
    /// "unreported", "zero tokens" and "zero duration" refusals are the same ones the rest of the
    /// codebase applies.
    pub fn tokens_per_second(&self) -> Option<f64> {
        tokens_per_second(self.usage.output_tokens, self.generation_ms)
    }

    /// Whether there is anything worth recording.
    ///
    /// A stream that reported no counts and produced no observable output is an empty measurement;
    /// writing it would inflate the request count of a table whose other columns say nothing.
    pub fn is_empty(&self) -> bool {
        self.usage.is_empty() && self.cost_cents.is_none() && self.generation_ms.is_none()
    }
}

/// Accumulates usage and the generation window from a stream's frames.
///
/// One tap observes one stream. Feed it every frame in arrival order — via [`Self::observe_frame`]
/// when the caller has already framed the stream, or [`Self::observe_chunk`] when it has not — and
/// call [`Self::finish`] once the upstream body ends.
#[derive(Debug, Default)]
pub struct UsageTap {
    /// The most complete usage report seen so far, folded field by field.
    usage: TokenUsage,
    /// The latest non-null spend report seen, in US cents. Streaming upstreams
    /// place spend in the final frame; if several frames carry one, the last
    /// report wins rather than us adding the same request twice.
    cost_cents: Option<u64>,
    /// When the first output-bearing frame arrived. `None` until one does.
    first_output_at: Option<Instant>,
    /// When the most recent output-bearing frame arrived.
    last_output_at: Option<Instant>,
    /// How many frames carried output, for diagnostics and tests.
    output_frames: u64,
    /// A framer for the raw-bytes entry point. Unused on the pre-framed path.
    framer: Framer,
    /// Whether an explicit end-of-stream signal was seen. Advisory.
    saw_done: bool,
    /// Whether raw-byte observation was abandoned because the unframed tail outgrew
    /// [`MAX_PENDING_BYTES`].
    gave_up: bool,
}

/// The most unframed bytes [`UsageTap::observe_chunk`] holds before it stops observing.
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

impl UsageTap {
    /// A tap that has observed nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one already-parsed SSE frame.
    ///
    /// Takes the frame by reference because the caller almost always still needs it: on the
    /// translating path the frame's bytes are forwarded to the client after they have been
    /// observed, and moving it would force a copy of every frame the relay did not need to touch.
    pub fn observe_frame(&mut self, frame: &Frame) {
        let at = Instant::now();
        self.observe_frame_at(frame, at);
    }

    /// Observe one frame at a caller-supplied instant.
    ///
    /// This is the entry point a test uses to pin the generation window without sleeping; the
    /// production path uses [`Self::observe_frame`].
    pub fn observe_frame_at(&mut self, frame: &Frame, at: Instant) {
        self.ingest_text(&frame.data, at);
    }

    /// Observe one frame payload that the caller has already extracted.
    ///
    /// The relay's translating path has the `data:` payload in hand and no [`Frame`]; this is its
    /// entry point. The payload may be an SSE payload, a bare newline-delimited JSON line (Command
    /// Code's live endpoint), or a whole JSON document.
    pub fn observe_data(&mut self, data: &str) {
        let at = Instant::now();
        self.observe_data_at(data, at);
    }

    /// Observe one extracted payload at a caller-supplied instant.
    pub fn observe_data_at(&mut self, data: &str, at: Instant) {
        self.ingest_text(data, at);
    }

    /// Observe raw bytes off the wire, framing them for observation only.
    ///
    /// This is the pass-through path's entry point: it is handed exactly the bytes that are also
    /// being forwarded to the client, so observing costs one parse and changes nothing on the wire.
    /// A chunk may split a frame anywhere, so the framer retains the partial tail for the next call
    /// and [`Self::finish`] drains whatever is left.
    pub fn observe_chunk(&mut self, bytes: &[u8]) {
        if self.gave_up {
            return;
        }
        self.framer.push(bytes);
        while let Some((frame, raw)) = self.framer.next_raw() {
            let at = Instant::now();
            if frame.data.is_empty() {
                // A frame with no `data:` field is either a comment / keep-alive, or a bare JSON
                // line: Command Code's live endpoint emits newline-delimited event objects rather
                // than SSE records, and the framer — which implements the SSE spec — sees only
                // unknown fields in them. Re-read the raw text so those events are not lost.
                self.ingest_text(&String::from_utf8_lossy(&raw), at);
            } else {
                self.ingest_text(&frame.data, at);
            }
        }
        // A body with no blank-line boundaries (a large non-streaming document, audio, an image)
        // would otherwise be copied whole into the framer, and re-scanned from its start on every
        // chunk. Usage rides in small frames or near a document's end, so past this bound the tap
        // stops observing rather than buffering a response it was only meant to watch.
        if self.framer.pending().len() > MAX_PENDING_BYTES {
            let _ = self.framer.take_tail();
            self.gave_up = true;
        }
    }

    /// The usage accumulated so far.
    pub fn usage(&self) -> TokenUsage {
        self.usage
    }

    /// The spend accumulated so far, in US cents.
    pub fn cost_cents(&self) -> Option<u64> {
        self.cost_cents
    }

    /// Whether any frame has carried output.
    pub fn saw_output(&self) -> bool {
        self.first_output_at.is_some()
    }

    /// Whether an explicit end-of-stream signal was observed.
    ///
    /// Advisory: the window never depends on it. It exists so a caller can tell a stream that ended
    /// deliberately (`[DONE]`, `message_stop`, a `finish` event) from one that merely stopped.
    pub fn saw_done(&self) -> bool {
        self.saw_done
    }

    /// How many frames carried output.
    pub fn output_frames(&self) -> u64 {
        self.output_frames
    }

    /// Finish the measurement, draining any partial trailing frame first.
    ///
    /// A connection that dies mid-frame leaves bytes the framer never completed. They are fed
    /// through the same ingestion as a complete frame, because a final fragment is often the usage
    /// report or the last token, and dropping it would silently truncate the measurement.
    pub fn finish(mut self) -> GenerationUsage {
        if !self.framer.pending().is_empty() {
            let pending = String::from_utf8_lossy(self.framer.pending()).into_owned();
            let at = Instant::now();
            self.ingest_text(&pending, at);
            let _ = self.framer.take_tail();
        }
        self.into_generation_usage()
    }

    /// The measurement, without consuming the tap.
    ///
    /// Equivalent to [`Self::finish`] but callable on a borrowed tap — and it does **not** drain a
    /// partial tail, because that would make a read mutate. Use `finish` at the end of a stream.
    pub fn generation_usage(&self) -> GenerationUsage {
        GenerationUsage {
            usage: self.usage,
            cost_cents: self.cost_cents,
            generation_ms: match (self.first_output_at, self.last_output_at) {
                (Some(first), Some(last)) => {
                    // `duration_since` saturates at zero rather than panicking on a clock that
                    // moved backwards; the clamp keeps the conversion into `u64` honest.
                    let millis =
                        last.duration_since(first).as_millis().min(u64::MAX as u128) as u64;
                    // A zero window means every output byte arrived in one read, so the tap
                    // measured arrival, not generation. Reporting `0` would let a rate be computed
                    // from it — an infinite one — so this is "not measurable", the same as never
                    // having seen the window at all.
                    (millis > 0).then_some(millis)
                }
                // No output was seen, so no window can be claimed. Zero would be a lie.
                _ => None,
            },
        }
    }

    fn into_generation_usage(self) -> GenerationUsage {
        GenerationUsage {
            usage: self.usage,
            cost_cents: self.cost_cents,
            generation_ms: match (self.first_output_at, self.last_output_at) {
                (Some(first), Some(last)) => {
                    let millis =
                        last.duration_since(first).as_millis().min(u64::MAX as u128) as u64;
                    (millis > 0).then_some(millis)
                }
                _ => None,
            },
        }
    }

    /// Record that output was seen at `at`, opening or extending the window.
    fn mark_output(&mut self, at: Instant) {
        if self.first_output_at.is_none() {
            self.first_output_at = Some(at);
        }
        self.last_output_at = Some(at);
        self.output_frames += 1;
    }

    /// Ingest one piece of frame text, whatever shape it arrived in.
    ///
    /// Handles, in order: the OpenAI `[DONE]` sentinel, a whole JSON document, and then a
    /// line-oriented fallback that tolerates SSE field prefixes and bare NDJSON lines. A line that
    /// is not JSON is ignored rather than treated as an error — telemetry must never be able to
    /// fail a request, and one unusable frame must not stop the rest of a stream being measured.
    fn ingest_text(&mut self, text: &str, at: Instant) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.saw_done = true;
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            self.ingest_value(&value, at);
            return;
        }

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            // A frame the caller handed us with its SSE fields still attached. Strip the ones we
            // can carry; `event:` and `id:` describe the frame rather than its payload, and the
            // payload's own `type` field is what the dialect check reads.
            let payload = line
                .strip_prefix("data:")
                .or_else(|| line.strip_prefix("event:"))
                .or_else(|| line.strip_prefix("id:"))
                .or_else(|| line.strip_prefix("retry:"))
                .unwrap_or(line)
                .trim();
            if payload.is_empty() {
                continue;
            }
            if payload == "[DONE]" {
                self.saw_done = true;
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(payload) {
                self.ingest_value(&value, at);
            }
        }
    }

    /// Fold one parsed JSON value — an object, or Google's batched array of them — into the tap.
    fn ingest_value(&mut self, value: &Value, at: Instant) {
        let reported = usage_from_frame(value);
        if !reported.is_empty() {
            self.usage = self.usage.merged_with(reported);
        }
        if let Some(cost) = cost_from_frame(value) {
            self.cost_cents = Some(cost);
        }
        if frame_reports_done(value) {
            self.saw_done = true;
        }
        if carries_output(value) {
            self.mark_output(at);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Reading one frame
// -------------------------------------------------------------------------------------------------

/// Read usage out of any shape a stream frame puts it in.
///
/// [`TokenUsage::from_response_value`] covers the top-level spellings and the Google `{response: …}`
/// envelope. Anthropic is the reason for the extra look: its `message_start` nests usage inside
/// `message`, so the input count never appears at the top level of a stream frame. Without this the
/// input half of every Anthropic stream would be unrecorded while the output half was not.
fn usage_from_frame(value: &Value) -> TokenUsage {
    match value {
        // Google may batch several responses into one JSON array frame; each element is one report.
        Value::Array(items) => items.iter().fold(TokenUsage::default(), |acc, item| {
            acc.merged_with(usage_from_frame(item))
        }),
        _ => {
            let direct = TokenUsage::from_response_value(value);
            if !direct.is_empty() {
                return direct;
            }
            for key in ["response", "message", "data"] {
                if let Some(inner) = value.get(key) {
                    let nested = TokenUsage::from_response_value(inner);
                    if !nested.is_empty() {
                        return nested;
                    }
                }
            }
            TokenUsage::default()
        }
    }
}

/// Read the upstream-reported spend out of any shape a frame puts it in.
///
/// This is deliberately generic: upstreams spell a generation cost as
/// `total_cost`, `gateway_cost`, `cost`, `cost_usd`, and sometimes as a bare
/// numeric `usage` field whose value is dollars rather than a token object.
/// Common wrappers (`response`, `message`, `data`, `usage`, and provider
/// metadata) are searched without naming any vendor. The value is treated as
/// dollars and converted to US cents; a string or floating value is accepted,
/// while `null` and non-numeric values stay unknown.
fn cost_from_frame(value: &Value) -> Option<u64> {
    let inner = value.get("response").unwrap_or(value);
    if let Some(cost) = cost_from_value(inner) {
        return Some(cost);
    }
    for key in [
        "message",
        "data",
        "usage",
        "usageMetadata",
        "usage_metadata",
        "totalUsage",
    ] {
        if let Some(nested) = inner.get(key) {
            if let Some(cost) = cost_from_value(nested) {
                return Some(cost);
            }
        }
    }
    for key in ["providerMetadata", "provider_metadata", "metadata"] {
        if let Some(metadata) = inner.get(key) {
            if let Some(gateway) = metadata.get("gateway") {
                if let Some(cost) = cost_from_value(gateway) {
                    return Some(cost);
                }
            }
            if let Some(cost) = cost_from_value(metadata) {
                return Some(cost);
            }
        }
    }
    None
}

fn cost_from_value(value: &Value) -> Option<u64> {
    if value.is_number() || value.is_string() {
        if let Some(cents) = as_dollar_amount(value) {
            return Some(cents);
        }
    } else if let Some(usage) = value.get("usage") {
        if usage.is_number() || usage.is_string() {
            if let Some(cents) = as_dollar_amount(usage) {
                return Some(cents);
            }
        }
    }
    const COST_KEYS: &[&str] = &[
        "cost",
        "total_cost",
        "totalCost",
        "gateway_cost",
        "gatewayCost",
        "cost_usd",
        "costUsd",
        "usd_cost",
        "amount",
        "total_amount",
    ];
    for key in COST_KEYS {
        if let Some(found) = value.get(*key) {
            if let Some(cents) = as_dollar_amount(found) {
                return Some(cents);
            }
        }
    }
    None
}

/// A JSON number/string representing a dollar amount, converted to cents.
fn as_dollar_amount(value: &Value) -> Option<u64> {
    let dollars = value.as_f64().or_else(|| {
        value
            .as_str()
            .map(|text| text.trim().trim_start_matches('$').replace(',', ""))
            .and_then(|text| text.parse::<f64>().ok())
    })?;
    if !dollars.is_finite() || dollars < 0.0 {
        return None;
    }
    let cents = (dollars * 100.0).round();
    if cents >= u64::MAX as f64 {
        return None;
    }
    Some(cents as u64)
}

/// Whether a frame carries an explicit end-of-stream signal.
fn frame_reports_done(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(frame_reports_done),
        Value::Object(map) => {
            if map.get("done").and_then(Value::as_bool) == Some(true) {
                return true;
            }
            if let Some(kind) = map.get("type").and_then(Value::as_str) {
                if matches!(
                    kind,
                    "message_stop"
                        | "response.completed"
                        | "response.incomplete"
                        | "response.failed"
                        | "finish"
                        | "error"
                ) {
                    return true;
                }
            }
            // Anthropic ends a turn with a `stop_reason` on `message_delta`.
            if map
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .is_some_and(|r| !r.is_null())
            {
                return true;
            }
            // An OpenAI-style final chunk carries a `finish_reason` instead.
            if map
                .get("choices")
                .and_then(Value::as_array)
                .is_some_and(|choices| {
                    choices
                        .iter()
                        .any(|c| c.get("finish_reason").is_some_and(|r| !r.is_null()))
                })
            {
                return true;
            }
            for key in ["response", "message"] {
                if let Some(inner) = map.get(key) {
                    if inner.is_object() && frame_reports_done(inner) {
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

/// Whether a frame carries output the model actually wrote.
///
/// Deliberately structural rather than dialect-switched: the caller knows the upstream's *declared*
/// dialect, but a provider is free to answer in a shape it did not advertise, and this is a check
/// over fields that are present rather than over a name. See the table in the module documentation
/// for the shapes it recognises.
fn carries_output(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(carries_output),
        Value::Object(map) => {
            if object_carries_output(value) {
                return true;
            }
            // Look through the envelopes a frame may wrap its payload in: Google's Cloud Code
            // `{response: …}` and a few proxies' `{data: …}`. `message` is included so an Anthropic
            // frame written in the non-stream envelope would still be read.
            for key in ["response", "message", "data"] {
                if let Some(inner) = map.get(key) {
                    if (inner.is_object() || inner.is_array()) && carries_output(inner) {
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

/// The checks against one object, before envelope unwrapping.
fn object_carries_output(value: &Value) -> bool {
    // OpenAI Chat Completions, and every pivot-shaped chunk a translator emits internally.
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if delta_carries_output(delta) {
                    return true;
                }
            }
            // A non-streaming `message` has the same output-bearing fields as a `delta`.
            if let Some(message) = choice.get("message") {
                if delta_carries_output(message) {
                    return true;
                }
            }
        }
    }

    // Anthropic `content_block_delta`.
    if anthropic_delta_carries_output(value) {
        return true;
    }

    // OpenAI Responses deltas, and Command Code's `type`-tagged events.
    if typed_delta_carries_output(value) {
        return true;
    }

    // A Responses function call announced whole.
    if value
        .get("item")
        .and_then(|i| i.get("type"))
        .and_then(Value::as_str)
        == Some("function_call")
    {
        return true;
    }

    // Gemini / Antigravity.
    if google_carries_output(value) {
        return true;
    }

    false
}

/// Whether an OpenAI-style `delta` (or `message`) object carries text or tool output.
fn delta_carries_output(delta: &Value) -> bool {
    if non_empty_str(delta, "content")
        || non_empty_str(delta, "reasoning_content")
        || non_empty_str(delta, "reasoning")
    {
        return true;
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(function) = call.get("function") {
                if non_empty_str(function, "arguments") || non_empty_str(function, "name") {
                    return true;
                }
            }
            if non_empty_str(call, "arguments") {
                return true;
            }
        }
    }
    if let Some(function) = delta.get("function_call") {
        if non_empty_str(function, "arguments") || non_empty_str(function, "name") {
            return true;
        }
    }
    false
}

/// Whether an Anthropic `content_block_delta` carries output bytes.
fn anthropic_delta_carries_output(value: &Value) -> bool {
    let Some(delta) = value.get("delta") else {
        return false;
    };
    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
        "text_delta" => non_empty_str(delta, "text"),
        "thinking_delta" => non_empty_str(delta, "thinking"),
        "input_json_delta" => non_empty_str(delta, "partial_json"),
        // A `signature_delta` is bookkeeping for a thinking block, not a token the model wrote.
        _ => false,
    }
}

/// Whether a `type`-tagged delta event carries output.
///
/// This is the broad arm, and it is gated on the type name containing `delta` so a frame whose only
/// content is a nested object (Anthropic's `message_delta`, which carries a `stop_reason`) cannot be
/// mistaken for output. Command Code spells the payload `text` where the Responses API spells it
/// `delta`, so both are accepted.
fn typed_delta_carries_output(value: &Value) -> bool {
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        return false;
    };
    if kind == "tool-call" {
        // Command Code's atomic call: one event carries the whole function call.
        return value.get("input").is_some() || non_empty_str(value, "toolName");
    }
    if !kind.contains("delta") {
        return false;
    }
    non_empty_str(value, "delta") || non_empty_str(value, "text")
}

/// Whether a Gemini-shaped frame carries output text or a function call.
fn google_carries_output(value: &Value) -> bool {
    let Some(candidates) = value.get("candidates").and_then(Value::as_array) else {
        return false;
    };
    for candidate in candidates {
        let parts = candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array);
        let Some(parts) = parts else {
            continue;
        };
        for part in parts {
            if non_empty_str(part, "text") {
                return true;
            }
            if part.get("functionCall").is_some() {
                return true;
            }
        }
    }
    false
}

/// Whether a key holds a non-empty string.
fn non_empty_str(value: &Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}
