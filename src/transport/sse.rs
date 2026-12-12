use crate::transport::TransportError;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::BufRead;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct UsageMetrics {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponse {
    pub response_id: Option<String>,
    pub output_items: Vec<Value>,
    pub usage: UsageMetrics,
    pub usage_reported: bool,
    pub response: Value,
    /// False when the stream ended or was marked `incomplete` before completion.
    pub complete: bool,
}

pub trait SseObserver {
    fn on_text_delta(&mut self, _delta: &str) {}
    fn on_reasoning_delta(&mut self, _delta: &str) {}
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSseObserver;
impl SseObserver for NoopSseObserver {}

pub fn parse_sse_stream<R: BufRead>(reader: R) -> Result<ParsedResponse, TransportError> {
    parse_sse_stream_with_observer(reader, &mut NoopSseObserver)
}

pub fn parse_sse_stream_with_observer<R: BufRead, O: SseObserver + ?Sized>(
    mut reader: R,
    observer: &mut O,
) -> Result<ParsedResponse, TransportError> {
    let mut current_event: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut done_items: BTreeMap<usize, Value> = BTreeMap::new();
    let mut streamed_text = String::new();
    let mut completed_response: Option<Value> = None;
    let mut incomplete = false;

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).map_err(TransportError::Io)?;
        if bytes == 0 {
            if !data_lines.is_empty() || current_event.is_some() {
                process_sse_event(current_event.take(), &mut data_lines, &mut done_items, &mut streamed_text, &mut completed_response, &mut incomplete, observer)?;
            }
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            if !data_lines.is_empty() || current_event.is_some() {
                process_sse_event(current_event.take(), &mut data_lines, &mut done_items, &mut streamed_text, &mut completed_response, &mut incomplete, observer)?;
            }
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(ev) = trimmed.strip_prefix("event:") {
            current_event = Some(ev.trim().to_owned());
        } else if let Some(data) = trimmed.strip_prefix("data:") {
            data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
        }
    }

    let complete = completed_response.is_some() && !incomplete;
    let response = match completed_response {
        Some(response) => response,
        None if !has_substantive_output(&done_items, &streamed_text) => {
            return Err(TransportError::Protocol("SSE stream ended before response.completed".to_owned()));
        }
        None => {
            let mut items: Vec<Value> = done_items.values().cloned().collect();
            if !streamed_text.trim().is_empty() {
                items.push(partial_text_item(&streamed_text));
            }
            json!({"status":"incomplete","output":items})
        }
    };
    let response_id = response.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
    let output_items = match response.get("output").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.clone(),
        _ => done_items.into_values().collect(),
    };
    let usage = parse_usage(response.get("usage"));
    let usage_reported = response.get("usage").is_some_and(Value::is_object);
    Ok(ParsedResponse { response_id, output_items, usage, usage_reported, response, complete })
}

fn partial_text_item(text: &str) -> Value {
    json!({"type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":text}]})
}

fn is_substantive_item(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("reasoning") => false,
        Some("function_call") => true,
        Some("message") => item
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                })
            }),
        _ => true,
    }
}

fn has_substantive_output(done_items: &BTreeMap<usize, Value>, streamed_text: &str) -> bool {
    !streamed_text.trim().is_empty() || done_items.values().any(is_substantive_item)
}

fn process_sse_event<O: SseObserver + ?Sized>(
    event_name: Option<String>,
    data_lines: &mut Vec<String>,
    done_items: &mut BTreeMap<usize, Value>,
    streamed_text: &mut String,
    completed_response: &mut Option<Value>,
    incomplete: &mut bool,
    observer: &mut O,
) -> Result<(), TransportError> {
    let raw_data = data_lines.join("\n");
    data_lines.clear();
    if raw_data.is_empty() || raw_data == "[DONE]" {
        return Ok(());
    }
    let payload: Value = serde_json::from_str(&raw_data).map_err(|err| {
        TransportError::Protocol(format!(
            "Invalid JSON in SSE event: {err} (event={:?}, {})",
            event_name.as_deref().unwrap_or(""),
            sse_error_context(&raw_data, &err),
        ))
    })?;
    let event_type = event_name.as_deref().or_else(|| payload.get("type").and_then(Value::as_str)).unwrap_or("");
    match event_type {
        "response.output_text.delta" => {
            if let Some(delta) = payload.get("delta").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                streamed_text.push_str(delta);
                observer.on_text_delta(delta);
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" | "response.reasoning.delta" => {
            if let Some(delta) = payload.get("delta").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                observer.on_reasoning_delta(delta);
            }
        }
        "response.output_item.done" => {
            if let Some(item) = payload.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("message") {
                    streamed_text.clear();
                }
                let idx = payload.get("output_index").and_then(Value::as_u64).map(|n| n as usize).unwrap_or_else(|| done_items.len());
                done_items.insert(idx, item.clone());
            }
        }
        "response.completed" => {
            *completed_response = Some(payload.get("response").cloned().unwrap_or(payload));
        }
        "response.incomplete" => {
            // The model hit its output budget; keep the partial items instead of
            // treating the turn as a total failure.
            *completed_response = Some(payload.get("response").cloned().unwrap_or(payload));
            *incomplete = true;
        }
        "response.failed" | "error" => {
            if !has_substantive_output(done_items, streamed_text) {
                return Err(TransportError::Upstream(raw_data));
            }
            let mut items: Vec<Value> = done_items.values().cloned().collect();
            if !streamed_text.trim().is_empty() {
                items.push(partial_text_item(streamed_text));
            }
            // Keep completed items and any in-flight streamed text even when
            // the upstream fails mid-stream after an earlier reasoning item.
            *completed_response = Some(json!({
                "status": "incomplete",
                "output": items,
                "error": payload,
            }));
            *incomplete = true;
        }
        _ => {}
    }
    Ok(())
}

/// Keep a malformed-frame failure diagnosable without dumping a whole stream:
/// report the event size and the ~120 bytes around serde's error position.
fn sse_error_context(raw: &str, err: &serde_json::Error) -> String {
    let line = err.line();
    let column = err.column();
    let line_start = raw
        .char_indices()
        .filter(|(_, ch)| *ch == '\n')
        .take(line.saturating_sub(1))
        .last()
        .map(|(index, _)| index + 1)
        .unwrap_or(0);
    let line_end = raw[line_start..]
        .find('\n')
        .map(|index| line_start + index)
        .unwrap_or(raw.len());
    let offset = (line_start + column.saturating_sub(1)).min(line_end).min(raw.len());
    let start = offset.saturating_sub(60);
    let end = (offset + 60).min(raw.len());
    let near = escaped_sse_snippet(&raw.as_bytes()[start..end]);
    format!("len={}, line={line}, col={column}, near=[{near}]", raw.len())
}

fn escaped_sse_snippet(bytes: &[u8]) -> String {
    let mut out = String::new();
    for ch in String::from_utf8_lossy(bytes).chars() {
        match ch {
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{{{:x}}}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

fn parse_usage(usage_val: Option<&Value>) -> UsageMetrics {
    let Some(u) = usage_val else { return UsageMetrics::default() };
    let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached_input_tokens = u
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let reasoning_tokens = u.get("output_tokens_details").and_then(|d| d.get("reasoning_tokens")).and_then(Value::as_u64).unwrap_or(0);
    let total_tokens = u.get("total_tokens").and_then(Value::as_u64).unwrap_or(input_tokens + output_tokens);
    UsageMetrics { input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn parses_cached_input_tokens_from_usage_details() {
        let usage = parse_usage(Some(&json!({
            "input_tokens": 528,
            "input_tokens_details": {"cached_tokens": 512},
            "output_tokens": 59,
            "output_tokens_details": {"reasoning_tokens": 56},
            "total_tokens": 587
        })));
        assert_eq!(usage.input_tokens, 528);
        assert_eq!(usage.cached_input_tokens, 512);
        assert_eq!(usage.reasoning_tokens, 56);
        assert_eq!(usage.total_tokens, 587);
    }

    #[test]
    fn usage_without_details_reports_zero_cached_tokens() {
        let usage = parse_usage(Some(&json!({"input_tokens": 10, "output_tokens": 2})));
        assert_eq!(usage.cached_input_tokens, 0);
        assert_eq!(usage.total_tokens, 12);
    }

    #[test]
    fn eof_without_completed_preserves_done_items_as_a_partial_response() {
        let stream = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"{}\"}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"partial\"}]}}\n\n",
        );
        let parsed = parse_sse_stream(Cursor::new(stream)).unwrap();
        assert!(!parsed.complete, "a stream without response.completed is incomplete");
        assert_eq!(parsed.output_items.len(), 2);
        assert_eq!(parsed.output_items[0]["call_id"], "c1");
        assert_eq!(extract_partial_text(parsed.output_items[1].clone()), "partial");
    }

    #[test]
    fn response_incomplete_is_not_reported_as_completed() {
        let stream = concat!(
            "event: response.incomplete\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r1\",\"status\":\"incomplete\",\"output\":[]}}\n\n",
        );
        let parsed = parse_sse_stream(Cursor::new(stream)).unwrap();
        assert!(!parsed.complete);
    }

    #[test]
    fn failure_after_a_done_item_keeps_that_item_instead_of_discarding_the_turn() {
        let stream = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"{}\"}}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"HTTP 524\"}}}\n\n",
        );
        let parsed = parse_sse_stream(Cursor::new(stream)).unwrap();
        assert!(!parsed.complete);
        assert_eq!(parsed.output_items.len(), 1);
        assert_eq!(parsed.output_items[0]["call_id"], "c1");
    }

    #[test]
    fn eof_or_failure_after_text_deltas_preserves_streamed_text() {
        let eof_stream = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"world\"}\n\n",
        );
        let parsed = parse_sse_stream(Cursor::new(eof_stream)).unwrap();
        assert!(!parsed.complete);
        assert_eq!(parsed.output_items.len(), 1);
        assert_eq!(extract_partial_text(parsed.output_items[0].clone()), "Hello world");

        let failed_stream = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Draft report...\"}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"HTTP 524\"}}}\n\n",
        );
        let parsed_fail = parse_sse_stream(Cursor::new(failed_stream)).unwrap();
        assert!(!parsed_fail.complete);
        assert_eq!(parsed_fail.output_items.len(), 1);
        assert_eq!(extract_partial_text(parsed_fail.output_items[0].clone()), "Draft report...");

        // Reasoning item already completed in done_items + text deltas + 524/EOF must KEEP BOTH.
        let reasoning_then_cut = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"ready\"}]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Half-written \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"evaluation\"}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"HTTP 524\"}}}\n\n",
        );
        let parsed_rc = parse_sse_stream(Cursor::new(reasoning_then_cut)).unwrap();
        assert!(!parsed_rc.complete);
        assert_eq!(parsed_rc.output_items.len(), 2);
        assert_eq!(parsed_rc.output_items[0]["type"], "reasoning");
        assert_eq!(extract_partial_text(parsed_rc.output_items[1].clone()), "Half-written evaluation");

        // Completed message clears buffered deltas so it is never duplicated on later EOF.
        let done_msg_then_eof = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Done\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Done\"}]}}\n\n",
        );
        let parsed_done = parse_sse_stream(Cursor::new(done_msg_then_eof)).unwrap();
        assert!(!parsed_done.complete);
        assert_eq!(parsed_done.output_items.len(), 1);
        assert_eq!(extract_partial_text(parsed_done.output_items[0].clone()), "Done");
    }

    fn extract_partial_text(item: Value) -> String {
        item["content"][0]["text"].as_str().unwrap_or_default().to_owned()
    }

    #[test]
    fn reasoning_only_eof_or_failure_returns_retryable_error() {
        let reasoning_only_eof = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"thinking\"}]}}\n\n",
        );
        let err = parse_sse_stream(Cursor::new(reasoning_only_eof)).unwrap_err();
        assert!(err.is_transient(), "reasoning-only EOF must be retryable: {err}");

        let reasoning_only_524 = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"thinking\"}]}}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"HTTP 524\"}}}\n\n",
        );
        let err2 = parse_sse_stream(Cursor::new(reasoning_only_524)).unwrap_err();
        assert!(err2.is_transient(), "reasoning-only 524 failure must be retryable: {err2}");
    }

    #[test]
    fn malformed_frame_error_reports_nearby_bytes_and_escapes_controls() {
        let err = parse_sse_stream(Cursor::new("data: {\"a\":1}{\"b\":2}\n\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Invalid JSON in SSE event"), "{err}");
        assert!(err.contains("len="), "{err}");
        assert!(err.contains("col="), "{err}");
        assert!(err.contains("near=["), "{err}");
        assert!(err.contains(r#"{"a":1}{"b":2}"#), "{err}");

        let err = parse_sse_stream(Cursor::new("data: {\"a\":1}\r{\"b\":2}\n\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\\r"), "control bytes must be visible: {err}");
    }
}
