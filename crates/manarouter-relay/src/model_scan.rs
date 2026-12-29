use memchr::memchr2;
use std::borrow::Cow;

pub const MODEL_KEY: &str = "model";

pub const STREAM_KEY: &str = "stream";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: usize,
    pub end: usize,
}

impl Range {
    #[inline]
    pub fn slice<'a>(&self, body: &'a [u8]) -> &'a [u8] {
        body.get(self.start..self.end).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestHead {
    pub model: Option<Range>,
    pub model_decoded: Option<String>,
    pub stream: Option<bool>,
    pub n: Option<u64>,
}

impl RequestHead {
    #[inline]
    pub fn model_str<'a>(&self, body: &'a [u8]) -> Option<&'a str> {
        self.model
            .and_then(|r| std::str::from_utf8(r.slice(body)).ok())
    }

    #[inline]
    pub fn model_str_decoded<'b>(&self, body: &'b [u8]) -> Option<Cow<'b, str>> {
        if let Some(s) = self.model_str(body) {
            return Some(Cow::Borrowed(s));
        }
        self.model_decoded
            .as_deref()
            .map(|s| Cow::Owned(s.to_owned()))
    }

    #[inline]
    pub fn wants_stream(&self) -> bool {
        self.stream.unwrap_or(false)
    }
}

pub fn scan_request_head(body: &[u8]) -> RequestHead {
    let mut out = RequestHead::default();
    let mut scanner = Scanner::new(body);

    if !scanner.enter_top_level_object() {
        return out;
    }

    while let Some(key) = scanner.next_key() {
        let key = &body[key.start..key.end];
        match key {
            b"model" => {
                if out.model.is_none() && out.model_decoded.is_none() {
                    match scanner.read_string_value() {
                        StringValue::Range(range) => out.model = Some(range),
                        StringValue::Decoded(s) => out.model_decoded = Some(s),
                        StringValue::Other => {}
                    }
                } else {
                    scanner.skip_value();
                }
            }
            b"stream" => {
                if out.stream.is_none() {
                    out.stream = scanner.skip_value_and_get_bool();
                } else {
                    scanner.skip_value();
                }
            }
            b"n" => {
                if out.n.is_none() {
                    out.n = scanner.skip_value_and_get_u64();
                } else {
                    scanner.skip_value();
                }
            }
            _ => scanner.skip_value(),
        }
    }

    out
}

pub fn multipart_boundary(content_type: &str) -> Option<&str> {
    let (media_type, parameters) = content_type.split_once(';')?;
    if !media_type
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return None;
    }
    for parameter in parameters.split(';') {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        return (!value.is_empty() && value.len() <= 200).then_some(value);
    }
    None
}

pub fn scan_multipart_model(body: &[u8], boundary: &str) -> Option<Range> {
    use memchr::memmem;

    let mut delimiter = Vec::with_capacity(boundary.len() + 2);
    delimiter.extend_from_slice(b"--");
    delimiter.extend_from_slice(boundary.as_bytes());
    let mut content_marker_crlf = Vec::with_capacity(delimiter.len() + 2);
    content_marker_crlf.extend_from_slice(b"\r\n");
    content_marker_crlf.extend_from_slice(&delimiter);
    let mut content_marker_lf = Vec::with_capacity(delimiter.len() + 1);
    content_marker_lf.push(b'\n');
    content_marker_lf.extend_from_slice(&delimiter);

    let mut pos = 0;
    while let Some(found) = memmem::find(&body[pos..], &delimiter) {
        let start = pos + found;
        if start > 0 && body[start - 1] != b'\n' {
            pos = start + delimiter.len();
            continue;
        }
        let mut cursor = start + delimiter.len();
        if body.get(cursor..cursor + 2) == Some(b"--") {
            return None;
        }
        while matches!(body.get(cursor), Some(b' ' | b'\t')) {
            cursor += 1;
        }
        if body.get(cursor..cursor + 2) == Some(b"\r\n") {
            cursor += 2;
        } else if body.get(cursor) == Some(&b'\n') {
            cursor += 1;
        } else {
            pos = cursor;
            continue;
        }

        let crlf_end = memmem::find(&body[cursor..], b"\r\n\r\n").map(|i| cursor + i);
        let lf_end = memmem::find(&body[cursor..], b"\n\n").map(|i| cursor + i);
        let (headers_end, marker_len) = match (crlf_end, lf_end) {
            (Some(a), Some(b)) if a <= b => (a, 4),
            (Some(_), Some(b)) => (b, 2),
            (Some(a), None) => (a, 4),
            (None, Some(b)) => (b, 2),
            (None, None) => return None,
        };
        let headers = &body[cursor..headers_end];
        let content_start = headers_end + marker_len;
        let crlf_end =
            memmem::find(&body[content_start..], &content_marker_crlf).map(|i| content_start + i);
        let lf_end =
            memmem::find(&body[content_start..], &content_marker_lf).map(|i| content_start + i);
        let content_end = match (crlf_end, lf_end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => return None,
        };
        let content_end = content_end?;

        if headers_carry_model_field(headers) {
            let mut value_start = content_start;
            let mut value_end = content_end;
            while value_start < value_end && body[value_start].is_ascii_whitespace() {
                value_start += 1;
            }
            while value_end > value_start && body[value_end - 1].is_ascii_whitespace() {
                value_end -= 1;
            }
            return (value_start < value_end).then_some(Range {
                start: value_start,
                end: value_end,
            });
        }
        pos = content_end;
    }
    None
}

fn headers_carry_model_field(headers: &[u8]) -> bool {
    for line in headers.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        let (name, value) = line.split_at(colon);
        if !name
            .trim_ascii()
            .eq_ignore_ascii_case(b"content-disposition")
        {
            continue;
        }
        let Ok(value) = std::str::from_utf8(&value[1..]) else {
            return false;
        };
        for parameter in value.split(';').skip(1) {
            let Some((name, value)) = parameter.split_once('=') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("name") {
                continue;
            }
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            return value == MODEL_KEY;
        }
        return false;
    }
    false
}

#[derive(Debug, Clone)]
struct Scanner<'a> {
    body: &'a [u8],
    pos: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanError {
    Eof,
    Unexpected,
}

enum StringValue {
    Range(Range),
    Decoded(String),
    Other,
}

impl<'a> Scanner<'a> {
    #[inline]
    fn new(body: &'a [u8]) -> Self {
        Self { body, pos: 0 }
    }

    const MAX_DEPTH: usize = 64;

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.body.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn enter_top_level_object(&mut self) -> bool {
        self.skip_ws();
        if self.peek() != Some(b'{') {
            return false;
        }
        self.pos += 1;
        true
    }

    fn next_key(&mut self) -> Option<Range> {
        self.skip_ws();
        match self.peek() {
            Some(b'}') => {
                self.pos += 1;
                None
            }
            Some(b',') => {
                self.pos += 1;
                self.skip_ws();
                self.read_key_range()
            }
            _ => self.read_key_range(),
        }
    }

    fn read_key_range(&mut self) -> Option<Range> {
        let (range, _had_escapes) = self.read_raw_string().ok()?;
        self.skip_ws();
        if self.peek() == Some(b':') {
            self.pos += 1;
            Some(range)
        } else {
            None
        }
    }

    fn read_raw_string(&mut self) -> Result<(Range, bool), ScanError> {
        self.skip_ws();
        if self.peek() != Some(b'"') {
            return Err(if self.pos >= self.body.len() {
                ScanError::Eof
            } else {
                ScanError::Unexpected
            });
        }
        self.pos += 1;
        let start = self.pos;
        let mut had_escapes = false;
        loop {
            let rest = &self.body[self.pos..];
            if rest.is_empty() {
                return Err(ScanError::Eof);
            }
            match memchr2(b'"', b'\\', rest) {
                Some(offset) => {
                    let at = self.pos + offset;
                    if self.body[at] == b'"' {
                        let range = Range { start, end: at };
                        self.pos = at + 1;
                        return Ok((range, had_escapes));
                    }
                    had_escapes = true;
                    self.pos = at + 2;
                    if self.pos > self.body.len() {
                        return Err(ScanError::Eof);
                    }
                }
                None => return Err(ScanError::Eof),
            }
        }
    }

    fn read_string_value(&mut self) -> StringValue {
        self.skip_ws();
        if self.peek() != Some(b'"') {
            self.skip_value();
            return StringValue::Other;
        }
        let (range, had_escapes) = match self.read_raw_string() {
            Ok(v) => v,
            Err(_) => return StringValue::Other,
        };
        if !had_escapes {
            return StringValue::Range(range);
        }
        match self.decode_value(range) {
            Some(s) => StringValue::Decoded(s),
            None => StringValue::Other,
        }
    }

    fn decode_value(&self, range: Range) -> Option<String> {
        let raw = &self.body[range.start..range.end];
        let mut buf = Vec::with_capacity(raw.len());
        decode_escapes(raw, &mut buf).ok()?;
        String::from_utf8(buf).ok()
    }

    fn skip_value_and_get_bool(&mut self) -> Option<bool> {
        self.skip_ws();
        let (literal_len, value) = if self.body[self.pos..].starts_with(b"true") {
            (4, true)
        } else if self.body[self.pos..].starts_with(b"false") {
            (5, false)
        } else {
            self.skip_value();
            return None;
        };
        self.pos += literal_len;
        match self.peek() {
            None | Some(b',' | b'}' | b']') => Some(value),
            Some(b) if b.is_ascii_whitespace() => Some(value),
            Some(_) => {
                while let Some(b) = self.peek() {
                    if matches!(b, b',' | b'}' | b']') || b.is_ascii_whitespace() {
                        break;
                    }
                    self.pos += 1;
                }
                None
            }
        }
    }

    fn skip_value_and_get_u64(&mut self) -> Option<u64> {
        self.skip_ws();
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            self.skip_value();
            return None;
        }
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            self.skip_value();
            return None;
        }
        std::str::from_utf8(&self.body[start..self.pos])
            .ok()
            .and_then(|s| s.parse().ok())
    }

    fn skip_value(&mut self) {
        let mut depth = 0usize;
        self.skip_ws();
        loop {
            self.skip_ws();
            let Some(b) = self.peek() else { return };
            match b {
                b'{' | b'[' => {
                    depth += 1;
                    if depth > Self::MAX_DEPTH {
                        return;
                    }
                    self.pos += 1;
                    continue;
                }
                b'}' | b']' => {
                    self.pos += 1;
                    if depth == 0 {
                        self.pos -= 1;
                        return;
                    }
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                    continue;
                }
                b'"' => {
                    if self.read_raw_string().is_err() {
                        return;
                    }
                    if depth == 0 {
                        return;
                    }
                    self.skip_separator_and_continue(&mut depth);
                    if depth == 0 {
                        return;
                    }
                    continue;
                }
                b',' | b':' | b' ' | b'\t' | b'\n' | b'\r' => {
                    self.pos += 1;
                    continue;
                }
                _ => {
                    if self.skip_literal().is_err() {
                        return;
                    }
                    if depth == 0 {
                        return;
                    }
                    continue;
                }
            }
        }
    }

    fn skip_separator_and_continue(&mut self, depth: &mut usize) {
        loop {
            self.skip_ws();
            match self.peek() {
                None => return,
                Some(b'}') | Some(b']') => {
                    self.pos += 1;
                    if *depth == 0 {
                        self.pos -= 1;
                        return;
                    }
                    *depth -= 1;
                    if *depth == 0 {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    fn skip_literal(&mut self) -> Result<(), ScanError> {
        let rest = &self.body[self.pos..];
        for lit in [&b"true"[..], b"false", b"null"] {
            if rest.starts_with(lit) {
                self.pos += lit.len();
                return Ok(());
            }
        }
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            Err(ScanError::Unexpected)
        } else {
            Ok(())
        }
    }
}

fn decode_escapes(raw: &[u8], out: &mut Vec<u8>) -> Result<(), ScanError> {
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&esc) = raw.get(i) else {
            return Err(ScanError::Eof);
        };
        i += 1;
        match esc {
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0C),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'u' => {
                let hi = read_hex4(raw, i)?;
                i += 4;
                let cp: u32 = if (0xD800..0xDC00).contains(&hi) {
                    if raw.get(i) != Some(&b'\\') || raw.get(i + 1) != Some(&b'u') {
                        return Err(ScanError::Unexpected);
                    }
                    let lo = read_hex4(raw, i + 2)?;
                    i += 6;
                    if !(0xDC00..0xE000).contains(&lo) {
                        return Err(ScanError::Unexpected);
                    }
                    0x10000 + ((hi as u32 - 0xD800) << 10) + (lo as u32 - 0xDC00)
                } else {
                    hi as u32
                };
                let ch = char::from_u32(cp).ok_or(ScanError::Unexpected)?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            _ => return Err(ScanError::Unexpected),
        }
    }
    Ok(())
}

fn read_hex4(raw: &[u8], at: usize) -> Result<u16, ScanError> {
    let s = raw.get(at..at + 4).ok_or(ScanError::Eof)?;
    let mut v: u16 = 0;
    for &c in s {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => return Err(ScanError::Unexpected),
        };
        v = (v << 4) | d as u16;
    }
    Ok(v)
}
