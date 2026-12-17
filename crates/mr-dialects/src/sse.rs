//! `text/event-stream` framing.
//!
//! Every dialect that streams uses SSE framing, but they disagree about what goes in the `data:`
//! payload. This module handles only the frame boundaries, so that parsing a stream is a single
//! implementation rather than one per dialect.
//!
//! ## Why a hand-rolled framer
//!
//! The relay sits between two SSE endpoints. In the matching-dialect case it does not interpret
//! frames at all: it finds blank-line boundaries with `memchr` and forwards the slices. It only
//! calls [`Frame`] parsing when the dialects differ and the payload actually has to be rewritten.
//!
//! The parser is deliberately incremental and tolerant. Real providers emit comments
//! (`: keep-alive`), multi-line `data:` fields, `event:` names, `id:` fields, a bare `[DONE]`
//! sentinel, and occasionally a truncated final frame when a connection dies. None of those may
//! panic, and none may cause a frame to be silently dropped before the client sees the stream.

use bytes::{Buf, Bytes, BytesMut};
use memchr::memchr;

/// One parsed SSE frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    /// The `event:` field, if present.
    pub event: Option<String>,
    /// The concatenated `data:` fields, joined with `\n` as the SSE specification requires.
    pub data: String,
    /// The `id:` field, if present.
    pub id: Option<String>,
    /// The `retry:` field, if present, in milliseconds.
    pub retry: Option<u64>,
    /// Comment lines, preserved so a pass-through path does not swallow keep-alives.
    pub comments: Vec<String>,
}

impl Frame {
    /// Whether this frame is a pure comment / keep-alive with no data.
    ///
    /// Keep-alives must be forwarded in the matching-dialect case, and dropped in the translating
    /// case, because inserting one into a rebuilt stream is harmless but pointless.
    #[inline]
    pub fn is_keepalive(&self) -> bool {
        self.data.is_empty() && self.event.is_none()
    }

    /// Whether this frame carries the OpenAI end-of-stream sentinel.
    #[inline]
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }

    /// Serialise back to wire form, always terminated by a blank line.
    pub fn to_wire(&self) -> String {
        let mut out = String::with_capacity(self.data.len() + 32);
        for c in &self.comments {
            out.push_str(": ");
            out.push_str(c);
            out.push('\n');
        }
        if let Some(e) = &self.event {
            out.push_str("event: ");
            out.push_str(e);
            out.push('\n');
        }
        if let Some(i) = &self.id {
            out.push_str("id: ");
            out.push_str(i);
            out.push('\n');
        }
        if let Some(r) = self.retry {
            out.push_str("retry: ");
            out.push_str(&r.to_string());
            out.push('\n');
        }
        for line in self.data.split('\n') {
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
        out
    }
}

/// Serialise a bare data payload as an SSE frame.
///
/// The single most common operation in the translating path, so it avoids the [`Frame`] allocation.
pub fn data_frame(data: &str) -> String {
    let mut out = String::with_capacity(data.len() + 16);
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// Serialise a named event.
pub fn named_frame(event: &str, data: &str) -> String {
    let mut out = String::with_capacity(data.len() + event.len() + 24);
    out.push_str("event: ");
    out.push_str(event);
    out.push('\n');
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// Parse one complete frame body (the text between blank-line boundaries).
///
/// Unknown fields are ignored, as the SSE specification requires, so a provider adding a new field
/// cannot break the parser.
pub fn parse_frame(raw: &str) -> Frame {
    let mut f = Frame::default();
    let mut data: Vec<&str> = Vec::new();
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix(':') {
            f.comments
                .push(comment.strip_prefix(' ').unwrap_or(comment).to_string());
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            // A field with no colon is legal and means an empty value.
            None => (line, ""),
        };
        match field {
            "data" => data.push(value),
            "event" => f.event = Some(value.to_string()),
            "id" => f.id = Some(value.to_string()),
            "retry" => f.retry = value.parse().ok(),
            _ => {}
        }
    }
    f.data = data.join("\n");
    f
}

/// An incremental framer over a byte stream.
///
/// Fed whatever the upstream produced, it yields the frames that are now complete and retains any
/// partial tail for next time. This is what lets the relay forward a stream without buffering the
/// whole response.
#[derive(Debug, Default)]
pub struct Framer {
    buf: BytesMut,
}

/// The result of feeding bytes to a [`Framer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// A complete frame, already parsed.
    pub frame: Frame,
    /// The byte range of the original input that produced it, so a pass-through path can forward
    /// the exact original bytes without re-serialising.
    pub raw_offset: usize,
    /// The length of the original bytes for this frame.
    pub raw_len: usize,
}

impl Framer {
    /// A new framer.
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(8 * 1024),
        }
    }

    /// A framer with a pre-reserved buffer, to avoid a reallocation on the first read.
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: BytesMut::with_capacity(cap),
        }
    }

    /// Bytes currently held that do not yet form a complete frame.
    pub fn pending(&self) -> &[u8] {
        &self.buf
    }

    /// Whether the buffer holds a partial frame.
    pub fn has_pending(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Append bytes from the upstream.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Take the next complete frame, if one is buffered.
    ///
    /// A frame ends at `\n\n` or `\r\n\r\n`. The returned [`Chunk`] records where in the *current*
    /// buffer contents the frame came from, which is what allows a caller that does not need to
    /// interpret the payload to forward the original bytes.
    pub fn next_frame(&mut self) -> Option<Chunk> {
        let (boundary, sep_len) = find_boundary(&self.buf)?;
        let raw = self.buf.split_to(boundary + sep_len);
        // The frame is already consumed from the buffer, so returning `None` (which means
        // "no complete frame yet") would silently drop a finished frame. Decode lossily instead.
        let frame = parse_frame(&String::from_utf8_lossy(&raw[..boundary]));
        Some(Chunk {
            frame,
            raw_offset: 0,
            raw_len: raw.len(),
        })
    }

    /// Take the next complete frame together with its exact original bytes.
    ///
    /// Preferred on the pass-through path: the caller forwards `raw` and never re-serialises, so
    /// byte-for-byte fidelity is guaranteed for any frame the relay did not need to understand.
    pub fn next_raw(&mut self) -> Option<(Frame, Bytes)> {
        let (boundary, sep_len) = find_boundary(&self.buf)?;
        let raw = self.buf.split_to(boundary + sep_len).freeze();
        // See `next_frame`: a consumed frame must never be dropped for bad bytes. The caller
        // still forwards `raw` verbatim, so pass-through fidelity is unchanged.
        let frame = parse_frame(&String::from_utf8_lossy(&raw[..boundary]));
        Some((frame, raw))
    }

    /// Drain any trailing bytes that never terminated with a blank line.
    ///
    /// Called when an upstream closes. A well-formed stream always ends with a blank line, but a
    /// connection that dies mid-frame leaves a partial tail — and discarding it would silently
    /// truncate the client's last token.
    pub fn take_tail(&mut self) -> Option<Frame> {
        if self.buf.is_empty() {
            return None;
        }
        let raw = self.buf.split().freeze();
        let f = parse_frame(&String::from_utf8_lossy(&raw));
        if f.data.is_empty() && f.event.is_none() && f.comments.is_empty() {
            None
        } else {
            Some(f)
        }
    }
}

/// Find the end of the first complete SSE frame.
///
/// Returns the offset of the blank line and the length of the separator, accepting both `\n\n` and
/// `\r\n\r\n` because providers are inconsistent about it and a stream that uses the latter would
/// otherwise never terminate a frame.
fn find_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(rel) = memchr(b'\n', &buf[search..]) {
        let i = search + rel;
        // `\n\n`
        if buf.get(i + 1) == Some(&b'\n') {
            return Some((i, 2));
        }
        // `\r\n\r\n`: the `\n` at i is followed by `\r\n`.
        if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
            return Some((i, 3));
        }
        search = i + 1;
    }
    None
}

/// Whether a body looks like an SSE stream rather than a JSON document.
///
/// Used when an upstream ignores the client's `stream: false` and answers with a stream anyway: the
/// relay must notice and synthesize a document instead of handing the client raw SSE.
pub fn looks_like_sse(content_type: Option<&str>, head: &[u8]) -> bool {
    if let Some(ct) = content_type {
        // Media types are case-insensitive (RFC 9110 §8.3.1).
        if ct.to_ascii_lowercase().contains("text/event-stream") {
            return true;
        }
    }
    let probe = &head[..head.len().min(64)];
    probe.starts_with(b"data:") || probe.starts_with(b"event:") || probe.starts_with(b":")
}

/// Extract the `usage` object from a set of SSE data payloads, if any frame carried one.
///
/// Providers disagree about where usage appears — a dedicated final frame for some, embedded in the
/// last content frame for others — so the caller collects candidates and this picks the richest.
pub fn pick_usage(candidates: &[serde_json::Value]) -> Option<serde_json::Value> {
    candidates
        .iter()
        .filter(|v| v.get("usage").map(|u| !u.is_null()).unwrap_or(false))
        .max_by_key(|v| {
            let u = &v["usage"];
            u.get("total_tokens")
                .and_then(|t| t.as_u64())
                .or_else(|| {
                    // Anthropic reports input and output separately with no total.
                    match (
                        u.get("input_tokens").and_then(|t| t.as_u64()),
                        u.get("output_tokens").and_then(|t| t.as_u64()),
                    ) {
                        (Some(a), Some(b)) => Some(a.saturating_add(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    }
                })
                .unwrap_or(0)
        })
        .and_then(|v| v.get("usage").cloned())
}

/// Consume a length-prefixed or newline-delimited body into frames. Test helper.
pub fn parse_all(input: &str) -> Vec<Frame> {
    let mut f = Framer::new();
    f.push(input.as_bytes());
    let mut out = Vec::new();
    while let Some(c) = f.next_frame() {
        out.push(c.frame);
    }
    if let Some(t) = f.take_tail() {
        out.push(t);
    }
    out
}

/// Drop consumed bytes from a raw buffer, used by the pass-through path.
#[inline]
pub fn advance(buf: &mut Bytes, n: usize) {
    buf.advance(n);
}
