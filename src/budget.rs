use std::io::{self, Write};

use serde::Serialize;

/// Hard 128 KiB response payload budget enforced across tool outputs.
pub const MAX_RESPONSE_BYTES: usize = 131_072;

/// Maximum byte length of a single hit line snippet in `search_result`.
pub const MAX_HIT_TEXT_BYTES: usize = 600;

/// Truncates `s` to at most `max_bytes` bytes on a valid UTF-8 character boundary.
/// Returns `(slice, truncated)`.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// Truncates `s` to at most `max_bytes` UTF-8 bytes by preserving a leading head
/// and a trailing tail separated by an omission marker.
/// Returns `(preview, truncated)`.
pub fn truncate_head_tail_utf8(s: &str, max_bytes: usize, head_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_owned(), false);
    }
    // Worst-case marker length for 64-bit byte/line counts is 74 bytes.
    const MARKER_RESERVE: usize = 80;
    if max_bytes < MARKER_RESERVE + 32 {
        return (truncate_utf8_bytes(s, max_bytes).0.to_owned(), true);
    }
    let head_cap = head_bytes.min(max_bytes.saturating_sub(MARKER_RESERVE) / 2);
    let head_raw = truncate_utf8_bytes(s, head_cap).0;
    let head = match head_raw.rfind('\n') {
        Some(pos) if pos >= head_cap / 2 => &head_raw[..pos],
        _ => head_raw,
    };
    let tail_cap = max_bytes.saturating_sub(head.len() + MARKER_RESERVE);
    let mut tail_start = s.len().saturating_sub(tail_cap).max(head.len());
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail_raw = &s[tail_start..];
    let tail = match tail_raw.find('\n') {
        Some(pos) if pos <= tail_raw.len() / 2 && pos + 1 < tail_raw.len() => &tail_raw[pos + 1..],
        _ => tail_raw,
    };
    let tail_actual_start = s.len() - tail.len();
    let omitted = &s[head.len()..tail_actual_start];
    let omitted_bytes = omitted.len();
    let omitted_lines = omitted.bytes().filter(|&b| b == b'\n').count();
    let marker = if omitted_lines > 0 {
        format!("\n... [omitted {omitted_bytes} bytes, {omitted_lines} lines] ...\n")
    } else {
        format!("\n... [omitted {omitted_bytes} bytes] ...\n")
    };
    let mut out = String::with_capacity(head.len() + marker.len() + tail.len());
    out.push_str(head);
    out.push_str(&marker);
    out.push_str(tail);
    (out, true)
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Computes the exact compact JSON serialized byte length of `value` without allocating a `String`.
pub fn json_byte_len<T: Serialize>(value: &T) -> usize {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).expect("JSON serialization is infallible");
    counter.0
}

/// Serializes `value` into a compact JSON string.
pub fn to_json_string<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("JSON serialization is infallible")
}
