use bytes::{Bytes, BytesMut};
use memchr::memchr;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
    pub comments: Vec<String>,
}

impl Frame {
    #[inline]
    pub fn is_keepalive(&self) -> bool {
        self.data.is_empty() && self.event.is_none()
    }

    #[inline]
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

fn push_data_lines(out: &mut String, data: &str) {
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
}

pub fn data_frame(data: &str) -> String {
    let mut out = String::with_capacity(data.len() + 16);
    push_data_lines(&mut out, data);
    out
}

pub fn named_frame(event: &str, data: &str) -> String {
    let mut out = String::with_capacity(data.len() + event.len() + 24);
    out.push_str("event: ");
    out.push_str(event);
    out.push('\n');
    push_data_lines(&mut out, data);
    out
}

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

#[derive(Debug, Default)]
pub struct Framer {
    buf: BytesMut,
}

impl Framer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(8 * 1024),
        }
    }

    pub fn pending(&self) -> &[u8] {
        &self.buf
    }

    pub fn has_pending(&self) -> bool {
        !self.buf.is_empty()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_raw(&mut self) -> Option<(Frame, Bytes)> {
        let (boundary, sep_len) = find_boundary(&self.buf)?;
        let raw = self.buf.split_to(boundary + sep_len).freeze();
        let frame = parse_frame(&String::from_utf8_lossy(&raw[..boundary]));
        Some((frame, raw))
    }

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

fn find_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(rel) = memchr(b'\n', &buf[search..]) {
        let i = search + rel;
        if buf.get(i + 1) == Some(&b'\n') {
            return Some((i, 2));
        }
        if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
            return Some((i, 3));
        }
        search = i + 1;
    }
    None
}
