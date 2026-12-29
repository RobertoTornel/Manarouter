use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body as AxumBody;
use axum::response::Response;
use bytes::Bytes;
use futures_util::Future;
use http_body::Frame;
use mr_core::dialect::{Dialect, MidstreamPolicy, WinnerFailMode};

pub struct Replacement {
    pub id: String,
    pub body: AxumBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    Silent,
    Restart,
    Refuse,
}

pub fn decide(
    written: u64,
    tool_call: bool,
    has_replacement: bool,
    policy: MidstreamPolicy,
    announceable: bool,
) -> RecoveryAction {
    if tool_call {
        return RecoveryAction::Refuse;
    }
    if !has_replacement {
        return RecoveryAction::Refuse;
    }
    if written == 0 {
        return RecoveryAction::Silent;
    }
    match policy {
        MidstreamPolicy::Terminate => RecoveryAction::Refuse,
        MidstreamPolicy::Restart => {
            if announceable {
                RecoveryAction::Restart
            } else {
                RecoveryAction::Refuse
            }
        }
    }
}

pub type RerunFactory = Box<
    dyn FnMut() -> Pin<Box<dyn Future<Output = Result<Vec<Replacement>, axum::Error>> + Send>>
        + Send,
>;

type RerunFuture = Pin<Box<dyn Future<Output = Result<Vec<Replacement>, axum::Error>> + Send>>;

enum FailOutcome {
    Switched,
    NeedRerun,
    Refused(axum::Error),
}

pub fn retry_boundary(client_dialect: Dialect, from: &str, to: &str) -> Vec<Bytes> {
    let data = serde_json::json!({
        "reason": "upstream_failed",
        "from": from,
        "to": to,
    })
    .to_string();
    vec![
        Bytes::from(mr_dialects::sse::named_frame(
            mr_dialects::RETRY_EVENT,
            &data,
        )),
        Bytes::from(terminating_frame(client_dialect)),
    ]
}

fn terminating_frame(client_dialect: Dialect) -> String {
    match client_dialect {
        Dialect::Anthropic => {
            mr_dialects::sse::named_frame("message_stop", r#"{"type":"message_stop"}"#)
        }
        _ => mr_dialects::sse::data_frame(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#),
    }
}

fn last_event_end(bytes: &[u8]) -> Option<usize> {
    let crlf = bytes
        .windows(4)
        .rposition(|window| window == b"\r\n\r\n")
        .map(|at| at + 4);
    let lf = bytes
        .windows(2)
        .rposition(|window| window == b"\n\n")
        .map(|at| at + 2);
    match (crlf, lf) {
        (Some(crlf), Some(lf)) => Some(crlf.max(lf)),
        (crlf, lf) => crlf.or(lf),
    }
}

pub struct ToolCallGuard {
    tail: [u8; ToolCallGuard::TAIL],
    len: usize,
}

impl ToolCallGuard {
    const TAIL: usize = 16;

    const NEEDLES: [&'static [u8]; 2] = [b"tool_calls", b"tool_use"];

    pub fn new() -> Self {
        Self {
            tail: [0u8; Self::TAIL],
            len: 0,
        }
    }

    pub fn observe(&mut self, chunk: &[u8]) -> bool {
        let mut found = false;
        for needle in Self::NEEDLES {
            if contains(chunk, needle) || straddles(&self.tail[..self.len], chunk, needle) {
                found = true;
            }
        }

        if chunk.len() >= Self::TAIL {
            self.tail
                .copy_from_slice(&chunk[chunk.len() - Self::TAIL..]);
            self.len = Self::TAIL;
        } else {
            let carry = (Self::TAIL - chunk.len()).min(self.len);
            self.tail.copy_within(self.len - carry..self.len, 0);
            self.tail[carry..carry + chunk.len()].copy_from_slice(chunk);
            self.len = carry + chunk.len();
        }
        found
    }
}

impl Default for ToolCallGuard {
    fn default() -> Self {
        Self::new()
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn straddles(tail: &[u8], chunk: &[u8], needle: &[u8]) -> bool {
    let max = needle.len().saturating_sub(1).min(tail.len());
    for k in 1..=max {
        if tail[tail.len() - k..] != needle[..k] {
            continue;
        }
        let rest = &needle[k..];
        if chunk.len() >= rest.len() && &chunk[..rest.len()] == rest {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Winner,
    Replacement(usize),
}

pub struct RecoveryConfig {
    pub policy: MidstreamPolicy,
    pub mode: WinnerFailMode,
    pub client_dialect: Dialect,
    pub winner_id: String,
    pub announceable: bool,
    pub rerun_factory: Option<RerunFactory>,
    pub rerun_max_rounds: u8,
    pub failed_sources: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

pub struct RecoveryBody {
    winner: AxumBody,
    replacements: Vec<Replacement>,
    next: usize,
    policy: MidstreamPolicy,
    mode: WinnerFailMode,
    client_dialect: Dialect,
    current_id: String,
    winner_id: String,
    announceable: bool,
    carry: Vec<u8>,
    boundary_safe: bool,
    written: u64,
    tool_call: bool,
    guard: ToolCallGuard,
    pending: VecDeque<Bytes>,
    tail: Vec<u8>,
    finished: bool,
    ended: bool,
    source: Source,
    rerun_factory: Option<RerunFactory>,
    rerun_future: Option<RerunFuture>,
    rerun_rounds: u32,
    rerun_max_rounds: u8,
    failed_sources: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl RecoveryBody {
    pub fn new(winner: AxumBody, replacements: Vec<Replacement>, config: RecoveryConfig) -> Self {
        let RecoveryConfig {
            policy,
            mode,
            client_dialect,
            winner_id,
            announceable,
            rerun_factory,
            rerun_max_rounds,
            failed_sources,
        } = config;
        Self {
            current_id: winner_id.clone(),
            winner,
            replacements,
            next: 0,
            policy,
            mode,
            client_dialect,
            written: 0,
            tool_call: false,
            guard: ToolCallGuard::new(),
            pending: VecDeque::new(),
            tail: Vec::new(),
            finished: false,
            announceable,
            carry: Vec::with_capacity(4),
            boundary_safe: true,
            ended: false,
            source: Source::Winner,
            winner_id,
            rerun_factory,
            rerun_future: None,
            rerun_rounds: 0,
            rerun_max_rounds,
            failed_sources,
        }
    }

    const TAIL_LIMIT: usize = 8 * 1024 * 1024;

    fn has_replacement(&self) -> bool {
        self.next < self.replacements.len()
    }

    fn observe_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.written += data.len() as u64;
        if self.guard.observe(data) {
            self.tool_call = true;
        }
        self.carry.extend_from_slice(data);
        if self.carry.len() > 4 {
            let excess = self.carry.len() - 4;
            self.carry.drain(..excess);
        }
        self.boundary_safe = self.carry.ends_with(b"\n\n") || self.carry.ends_with(b"\r\n\r\n");
    }

    fn events_are_blank_line_delimited(&self) -> bool {
        self.announceable && self.client_dialect != Dialect::CommandCodeGo
    }

    fn take_complete_events(&mut self, data: &[u8]) -> Bytes {
        if !self.events_are_blank_line_delimited() {
            return Bytes::copy_from_slice(data);
        }
        self.tail.extend_from_slice(data);
        let Some(end) = last_event_end(&self.tail) else {
            if self.tail.len() > Self::TAIL_LIMIT {
                tracing::warn!(
                    held = self.tail.len(),
                    "forwarding an event that has not been terminated"
                );
                return Bytes::from(std::mem::take(&mut self.tail));
            }
            return Bytes::new();
        };
        let ready: Vec<u8> = self.tail.drain(..end).collect();
        Bytes::from(ready)
    }

    fn forwardable(&mut self, frame: Frame<Bytes>) -> Option<Frame<Bytes>> {
        let Some(data) = frame.data_ref() else {
            return Some(frame);
        };
        if !self.events_are_blank_line_delimited() {
            self.observe_bytes(data);
            return Some(frame);
        }
        let ready = self.take_complete_events(data);
        if ready.is_empty() {
            return None;
        }
        self.observe_bytes(&ready);
        Some(Frame::data(ready))
    }

    fn discard_tail(&mut self, from: &str) {
        if self.tail.is_empty() {
            return;
        }
        tracing::warn!(
            from,
            dropped = self.tail.len(),
            "dropping the partly written event of the stream that failed"
        );
        self.tail.clear();
    }

    fn finish_tail(&mut self) -> Option<Bytes> {
        if self.tail.is_empty() {
            return None;
        }
        let held = std::mem::take(&mut self.tail);
        if held.ends_with(b"\n") {
            return Some(Bytes::from(held));
        }
        tracing::warn!(
            dropped = held.len(),
            "an event stream ended in the middle of an event; the fragment was dropped"
        );
        None
    }

    fn fail(&mut self, err: axum::Error, from: &str) -> FailOutcome {
        self.discard_tail(from);
        {
            let mut dead = self
                .failed_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            dead.insert(from.to_string());
        }
        let action = decide(
            self.written,
            self.tool_call,
            self.has_replacement(),
            self.policy,
            self.announceable && self.boundary_safe,
        );
        match action {
            RecoveryAction::Refuse => {
                let can_rerun = !self.tool_call
                    && !self.has_replacement()
                    && !(self.written > 0 && self.policy == MidstreamPolicy::Terminate)
                    && (self.written == 0 || (self.announceable && self.boundary_safe))
                    && self.rerun_rounds < self.rerun_max_rounds as u32
                    && matches!(
                        self.mode,
                        WinnerFailMode::RerunExcluding { .. }
                            | WinnerFailMode::StableFallback { .. }
                    );
                if can_rerun {
                    return FailOutcome::NeedRerun;
                }
                let reason = if self.tool_call {
                    "a tool-call delta was already emitted, and splicing two models' tool calls \
                     would assemble a call that may be valid and wrong"
                } else if !self.has_replacement() {
                    "no participant passed the race that could answer in the winner's place"
                } else {
                    match self.policy {
                        MidstreamPolicy::Terminate => {
                            "the combo's mid-stream policy is terminate, and bytes were already \
                             on the wire"
                        }
                        MidstreamPolicy::Restart => {
                            if self.announceable {
                                "the client's stream stopped in the middle of an event, so a \
                                 switch cannot be announced without breaking its parse"
                            } else {
                                "the client's body is not an event stream, so a switch cannot be \
                                 announced and two documents cannot be spliced"
                            }
                        }
                    }
                };
                tracing::warn!(
                    from,
                    written = self.written,
                    tool_call = self.tool_call,
                    "the winning model's stream failed and the request could not be recovered"
                );
                FailOutcome::Refused(axum::Error::new(std::io::Error::other(format!(
                    "the upstream stream failed and the request could not be recovered: {reason}: \
                     {err}"
                ))))
            }
            RecoveryAction::Silent => {
                let index = self.next;
                self.next += 1;
                self.source = Source::Replacement(index);
                self.current_id = self.replacements[index].id.clone();
                tracing::warn!(
                    from,
                    to = %self.current_id,
                    "the upstream stream failed before anything reached the client; continuing \
                     with the participant that passed"
                );
                FailOutcome::Switched
            }
            RecoveryAction::Restart => {
                let index = self.next;
                self.next += 1;
                let to = self.replacements[index].id.clone();
                self.pending
                    .extend(retry_boundary(self.client_dialect, from, &to));
                self.source = Source::Replacement(index);
                self.current_id = to;
                tracing::warn!(
                    from,
                    to = %self.current_id,
                    "the upstream stream failed mid-stream; continuing with the participant \
                     that passed"
                );
                FailOutcome::Switched
            }
        }
    }
}

fn fallback_gave_up() -> axum::Error {
    axum::Error::new(std::io::Error::other(
        "every upstream that passed the race has now failed, and no fallback round remains",
    ))
}

impl RecoveryBody {
    fn start_rerun(&mut self) -> Option<axum::Error> {
        let rounds = self.rerun_rounds;
        if rounds >= u32::from(self.rerun_max_rounds) {
            tracing::warn!(
                rounds,
                limit = self.rerun_max_rounds,
                "the fallback retry budget is spent; ending the response with an error"
            );
            return Some(fallback_gave_up());
        }
        let Some(factory) = self.rerun_factory.as_mut() else {
            return Some(fallback_gave_up());
        };
        self.rerun_rounds = rounds + 1;
        let future = factory();
        self.rerun_future = Some(future);
        None
    }
}

impl http_body::Body for RecoveryBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let me = self.get_mut();
        loop {
            if me.ended {
                return Poll::Ready(None);
            }
            if me.finished {
                me.ended = true;
                return Poll::Ready(None);
            }

            if let Some(fut) = me.rerun_future.as_mut() {
                match Pin::new(fut).poll(cx) {
                    Poll::Ready(Ok(replacements)) => {
                        me.rerun_future = None;
                        if replacements.is_empty() {
                            me.ended = true;
                            return Poll::Ready(Some(Err(axum::Error::new(
                                std::io::Error::other(
                                    "the winning model's stream failed and no replacement \
                                 could be dispatched",
                                ),
                            ))));
                        }
                        let from = me.current_id.clone();
                        let to = replacements[0].id.clone();
                        me.replacements = replacements;
                        me.next = 1;
                        me.source = Source::Replacement(0);
                        me.current_id = to.clone();
                        if me.written > 0 && me.announceable && me.boundary_safe {
                            me.pending
                                .extend(retry_boundary(me.client_dialect, &from, &to));
                        }
                        continue;
                    }
                    Poll::Ready(Err(e)) => {
                        me.ended = true;
                        return Poll::Ready(Some(Err(e)));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            if let Some(frame) = me.pending.pop_front() {
                me.written += frame.len() as u64;
                return Poll::Ready(Some(Ok(Frame::data(frame))));
            }

            match me.source {
                Source::Winner => match Pin::new(&mut me.winner).poll_frame(cx) {
                    Poll::Ready(Some(Ok(frame))) => match me.forwardable(frame) {
                        Some(frame) => return Poll::Ready(Some(Ok(frame))),
                        None => continue,
                    },
                    Poll::Ready(Some(Err(err))) => {
                        let from = me.winner_id.clone();
                        match me.fail(err, &from) {
                            FailOutcome::Switched => continue,
                            FailOutcome::NeedRerun => match me.start_rerun() {
                                None => continue,
                                Some(err) => {
                                    me.ended = true;
                                    return Poll::Ready(Some(Err(err)));
                                }
                            },
                            FailOutcome::Refused(err) => {
                                me.ended = true;
                                return Poll::Ready(Some(Err(err)));
                            }
                        }
                    }
                    Poll::Ready(None) => {
                        me.finished = true;
                        if let Some(frame) = me.finish_tail() {
                            me.observe_bytes(&frame);
                            return Poll::Ready(Some(Ok(Frame::data(frame))));
                        }
                        continue;
                    }
                    Poll::Pending => return Poll::Pending,
                },
                Source::Replacement(index) => {
                    match Pin::new(&mut me.replacements[index].body).poll_frame(cx) {
                        Poll::Ready(Some(Ok(frame))) => match me.forwardable(frame) {
                            Some(frame) => return Poll::Ready(Some(Ok(frame))),
                            None => continue,
                        },
                        Poll::Ready(Some(Err(err))) => {
                            let from = me.current_id.clone();
                            match me.fail(err, &from) {
                                FailOutcome::Switched => continue,
                                FailOutcome::NeedRerun => match me.start_rerun() {
                                    None => continue,
                                    Some(err) => {
                                        me.ended = true;
                                        return Poll::Ready(Some(Err(err)));
                                    }
                                },
                                FailOutcome::Refused(err) => {
                                    me.ended = true;
                                    return Poll::Ready(Some(Err(err)));
                                }
                            }
                        }
                        Poll::Ready(None) => {
                            me.finished = true;
                            if let Some(frame) = me.finish_tail() {
                                me.observe_bytes(&frame);
                                return Poll::Ready(Some(Ok(Frame::data(frame))));
                            }
                            continue;
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.ended
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match self.source {
            Source::Winner if self.replacements.is_empty() => self.winner.size_hint(),
            _ => http_body::SizeHint::default(),
        }
    }
}

pub fn wrap(
    response: Response,
    replacements: Vec<Replacement>,
    config: RecoveryConfig,
) -> Response {
    let (parts, body) = response.into_parts();

    let announceable = match parts
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    {
        Some(value) => {
            let value = value.to_ascii_lowercase();
            value.contains("text/event-stream") || value.starts_with("text/plain")
        }
        None => config.announceable,
    };

    let config = RecoveryConfig {
        announceable,
        ..config
    };
    let body = RecoveryBody::new(body, replacements, config);
    Response::from_parts(parts, AxumBody::new(body))
}
