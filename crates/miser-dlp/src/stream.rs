//! SSE-aware output scanning for streaming chat completions.
//!
//! Miser buffers an output-scanned stream until the upstream finishes, so a
//! secret split across two SSE delta chunks is still seen as one logical
//! field. Matching is done on the reassembled text, then sanitized chunks are
//! rebuilt: the full sanitized text is placed in the first chunk carrying that
//! field and later fragments for the field are emptied. Clients concatenating
//! deltas therefore observe exactly the sanitized text, and a blocked stream
//! returns no body bytes at all.

use std::collections::BTreeMap;

use miser_types::{DlpDirection, DlpMode};
use serde_json::Value;

use super::{DlpEngine, DlpError, Outcome};

/// Result of scanning an upstream response body with an output-capable DLP
/// policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamScan {
    /// Sanitized body. Empty when `blocked` is true; callers must not relay it.
    pub body: Vec<u8>,
    pub outcome: Outcome,
    pub blocked: bool,
}

pub fn is_sse_content_type(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// Scan an output body, choosing the SSE path for `text/event-stream` and the
/// JSON path for ordinary completion bodies.
pub fn scan_output_body(
    engine: &DlpEngine,
    policy: &str,
    content_type: &str,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    if !engine.is_enabled() {
        return Ok(StreamScan {
            body: body.to_vec(),
            outcome: Outcome::default(),
            blocked: false,
        });
    }
    if is_sse_content_type(content_type) {
        scan_sse_body(engine, policy, body)
    } else {
        scan_json_body(engine, policy, body)
    }
}

/// Scan a non-streaming JSON response body passed through the streaming
/// branch (providers occasionally answer a stream request with a plain JSON
/// completion). Fails closed when the body is not valid JSON.
pub fn scan_json_body(
    engine: &DlpEngine,
    policy: &str,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    if !engine.is_enabled() {
        return Ok(StreamScan {
            body: body.to_vec(),
            outcome: Outcome::default(),
            blocked: false,
        });
    }
    let mut value: Value = serde_json::from_slice(body).map_err(|_| DlpError::MalformedStream)?;
    if engine.mode() == DlpMode::Enforce && engine.has_output_rules(policy) && !value.is_object() {
        return Err(DlpError::MalformedStream);
    }
    let outcome = engine.inspect_response(policy, &mut value)?;
    if outcome.is_blocked() {
        return Ok(StreamScan {
            body: Vec::new(),
            outcome,
            blocked: true,
        });
    }
    let body = if outcome.changed {
        serde_json::to_vec(&value).map_err(|_| DlpError::MalformedStream)?
    } else {
        body.to_vec()
    };
    let blocked = false;
    Ok(StreamScan {
        body,
        outcome,
        blocked,
    })
}

#[derive(Debug, Clone, Default)]
struct Frame {
    lines: Vec<String>,
    value: Option<Value>,
    modified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum GroupKey {
    DeltaField { choice: u64, field: String },
    ToolArguments { choice: u64, tool_index: u64 },
}

#[derive(Debug, Clone)]
enum SegmentLoc {
    DeltaField(String),
    ToolArguments { tool_pos: usize },
}

#[derive(Debug, Clone)]
struct Segment {
    frame: usize,
    choice: usize,
    loc: SegmentLoc,
}

struct Group {
    field: String,
    text: String,
    segments: Vec<Segment>,
}

fn parse_frames(text: &str, enforce: bool) -> Result<Vec<Frame>, DlpError> {
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut frames = Vec::new();
    let mut lines = Vec::new();
    while let Some(end) = rest.find(['\r', '\n']) {
        let (line, ending) = rest.split_at(end);
        rest = if let Some(next) = ending.strip_prefix("\r\n") {
            next
        } else {
            &ending[1..]
        };
        if line.is_empty() {
            if !lines.is_empty() {
                frames.push(build_frame(std::mem::take(&mut lines), enforce)?);
            }
        } else {
            lines.push(line.to_string());
        }
    }
    // SSE requires a blank line to dispatch pending data. Replaying a
    // truncated tail with a new terminator would change what a client sees.
    Ok(frames)
}

fn build_frame(lines: Vec<String>, enforce: bool) -> Result<Frame, DlpError> {
    let mut data_lines = Vec::new();
    for line in &lines {
        if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            data_lines.push(value.to_string());
        } else if line == "data" {
            data_lines.push(String::new());
        }
    }
    if data_lines.is_empty() {
        return Ok(Frame {
            lines,
            value: None,
            modified: false,
        });
    }
    let payload = data_lines.join("\n");
    if payload.trim().is_empty() || payload.trim() == "[DONE]" {
        return Ok(Frame {
            lines,
            value: None,
            modified: false,
        });
    }
    let value: Value = serde_json::from_str(&payload).map_err(|_| DlpError::MalformedStream)?;
    if enforce && !value.is_object() {
        return Err(DlpError::MalformedStream);
    }
    Ok(Frame {
        lines,
        value: Some(value),
        modified: false,
    })
}

/// Scan an SSE body. Reassembles each choice's content, reasoning, and tool
/// argument fragments before applying policy rules, then rebuilds the SSE
/// frames with the sanitized text.
pub fn scan_sse_body(
    engine: &DlpEngine,
    policy: &str,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    if !engine.is_enabled() {
        return Ok(StreamScan {
            body: body.to_vec(),
            outcome: Outcome::default(),
            blocked: false,
        });
    }
    let text = std::str::from_utf8(body).map_err(|_| DlpError::MalformedStream)?;
    let enforce = engine.mode() == DlpMode::Enforce && engine.has_output_rules(policy);
    let mut frames = parse_frames(text, enforce)?;
    let max_bytes = engine.max_scan_bytes();
    let mut scanned = 0usize;
    let mut groups: BTreeMap<GroupKey, Group> = BTreeMap::new();

    for (frame_index, frame) in frames.iter().enumerate() {
        let Some(value) = &frame.value else {
            continue;
        };
        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            continue;
        };
        for (choice_pos, choice) in choices.iter().enumerate() {
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            let choice_index = match choice.get("index") {
                Some(index) => index.as_u64().ok_or(DlpError::MalformedStream)?,
                None => choice_pos as u64,
            };
            for field in ["content", "reasoning", "reasoning_content", "refusal"] {
                if let Some(Value::String(chunk)) = delta.get(field) {
                    if chunk.is_empty() {
                        continue;
                    }
                    scanned = scanned.saturating_add(chunk.len());
                    if scanned > max_bytes {
                        return Err(DlpError::TooLarge);
                    }
                    let key = GroupKey::DeltaField {
                        choice: choice_index,
                        field: field.to_string(),
                    };
                    let group = groups.entry(key).or_insert_with(|| Group {
                        field: format!("choices[{choice_index}].delta.{field}"),
                        text: String::new(),
                        segments: Vec::new(),
                    });
                    group.text.push_str(chunk);
                    group.segments.push(Segment {
                        frame: frame_index,
                        choice: choice_pos,
                        loc: SegmentLoc::DeltaField(field.to_string()),
                    });
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (tool_pos, call) in calls.iter().enumerate() {
                    let Some(arguments) =
                        call.pointer("/function/arguments").and_then(Value::as_str)
                    else {
                        continue;
                    };
                    if arguments.is_empty() {
                        continue;
                    }
                    scanned = scanned.saturating_add(arguments.len());
                    if scanned > max_bytes {
                        return Err(DlpError::TooLarge);
                    }
                    let tool_index = match call.get("index") {
                        Some(index) => index.as_u64().ok_or(DlpError::MalformedStream)?,
                        None => tool_pos as u64,
                    };
                    let key = GroupKey::ToolArguments {
                        choice: choice_index,
                        tool_index,
                    };
                    let group = groups.entry(key).or_insert_with(|| Group {
                        field: format!(
                            "choices[{choice_index}].delta.tool_calls[{tool_index}].function.arguments"
                        ),
                        text: String::new(),
                        segments: Vec::new(),
                    });
                    group.text.push_str(arguments);
                    group.segments.push(Segment {
                        frame: frame_index,
                        choice: choice_pos,
                        loc: SegmentLoc::ToolArguments { tool_pos },
                    });
                }
            }
        }
    }

    let mut outcome = Outcome::default();
    for group in groups.values() {
        let field = group.field.clone();
        let mut text = group.text.clone();
        let part = engine.inspect_text(policy, DlpDirection::Output, &field, &mut text)?;
        merge_outcome(&mut outcome, part);
        if !text_changed(&group.text, &text) {
            continue;
        }
        for (segment_index, segment) in group.segments.iter().enumerate() {
            let replacement = if segment_index == 0 {
                text.clone()
            } else {
                String::new()
            };
            let frame = &mut frames[segment.frame];
            if let Some(value) = frame.value.as_mut() {
                match &segment.loc {
                    SegmentLoc::DeltaField(field) => {
                        if let Some(delta) = value
                            .get_mut("choices")
                            .and_then(Value::as_array_mut)
                            .and_then(|choices| choices.get_mut(segment.choice))
                            .and_then(|choice| choice.get_mut("delta"))
                            .and_then(Value::as_object_mut)
                        {
                            delta.insert(field.clone(), Value::String(replacement));
                        }
                    }
                    SegmentLoc::ToolArguments { tool_pos } => {
                        if let Some(call) = value
                            .get_mut("choices")
                            .and_then(Value::as_array_mut)
                            .and_then(|choices| choices.get_mut(segment.choice))
                            .and_then(|choice| choice.get_mut("delta"))
                            .and_then(|delta| delta.get_mut("tool_calls"))
                            .and_then(Value::as_array_mut)
                            .and_then(|calls| calls.get_mut(*tool_pos))
                        {
                            if let Some(arguments) = call.pointer_mut("/function/arguments") {
                                *arguments = Value::String(replacement);
                            }
                        }
                    }
                }
            }
            frames[segment.frame].modified = true;
        }
    }

    if outcome.is_blocked() {
        return Ok(StreamScan {
            body: Vec::new(),
            outcome,
            blocked: true,
        });
    }
    if !outcome.changed {
        return Ok(StreamScan {
            body: body.to_vec(),
            outcome,
            blocked: false,
        });
    }

    let mut rebuilt = String::new();
    for frame in &frames {
        if frame.modified {
            if let Some(value) = &frame.value {
                let data = serde_json::to_string(value).map_err(|_| DlpError::MalformedStream)?;
                let mut wrote_data = false;
                for line in &frame.lines {
                    if line.starts_with("data:") || line == "data" {
                        if !wrote_data {
                            rebuilt.push_str("data: ");
                            rebuilt.push_str(&data);
                            rebuilt.push('\n');
                            wrote_data = true;
                        }
                    } else {
                        rebuilt.push_str(line);
                        rebuilt.push('\n');
                    }
                }
                if !wrote_data {
                    rebuilt.push_str("data: ");
                    rebuilt.push_str(&data);
                    rebuilt.push('\n');
                }
            }
        } else {
            for line in &frame.lines {
                rebuilt.push_str(line);
                rebuilt.push('\n');
            }
        }
        rebuilt.push('\n');
    }
    Ok(StreamScan {
        body: rebuilt.into_bytes(),
        outcome,
        blocked: false,
    })
}

fn text_changed(before: &str, after: &str) -> bool {
    before != after
}

fn merge_outcome(total: &mut Outcome, part: Outcome) {
    if part.action.rank() > total.action.rank() {
        total.action = part.action;
    }
    if part.changed {
        total.changed = true;
    }
    total.findings.extend(part.findings);
}

#[cfg(test)]
mod tests {
    use super::*;
    use miser_types::{DlpAction, DlpConfig, DlpMode};
    use serde_json::json;

    fn engine(mode: DlpMode, rules: Value) -> DlpEngine {
        let config: DlpConfig = serde_json::from_value(json!({
            "mode": mode,
            "default_policy": "standard",
            "policies": {
                "standard": {
                    "direction": "both",
                    "on_match": "redact",
                    "rules": rules
                }
            }
        }))
        .expect("config parses");
        DlpEngine::compile(&config).expect("engine compiles")
    }

    fn chunk(content: &str) -> String {
        serde_json::to_string(&json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {"content": content},
                "finish_reason": null
            }]
        }))
        .unwrap()
    }

    fn sse(chunks: &[&str]) -> String {
        let mut body = String::new();
        for content in chunks {
            body.push_str("data: ");
            body.push_str(&chunk(content));
            body.push_str("\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    fn content_of(body: &str) -> String {
        let mut content = String::new();
        for line in body.lines() {
            let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            let value: Value = serde_json::from_str(payload).unwrap();
            if let Some(text) = value["choices"][0]["delta"]["content"].as_str() {
                content.push_str(text);
            }
        }
        content
    }

    #[test]
    fn redacts_secret_split_across_sse_chunks() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"email": {"action": "redact", "severity": "medium"}}),
        );
        let body = sse(&["contact alice@exa", "mple.com now"]);
        let scan = scan_sse_body(&engine, "standard", body.as_bytes()).unwrap();
        assert!(!scan.blocked);
        assert!(scan.outcome.changed);
        assert_eq!(scan.outcome.action, DlpAction::Redact);
        let out = String::from_utf8(scan.body).unwrap();
        assert!(!out.contains("alice@example.com"), "{out}");
        assert!(out.contains("[DONE]"), "{out}");
        assert_eq!(content_of(&out), "contact [REDACTED:email] now");
    }

    #[test]
    fn blocks_secret_split_across_sse_chunks_and_discards_body() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"ssn": {"action": "block", "severity": "critical"}}),
        );
        let body = sse(&["my ssn is 123-", "45-6789"]);
        let scan = scan_sse_body(&engine, "standard", body.as_bytes()).unwrap();
        assert!(scan.blocked);
        assert_eq!(scan.outcome.action, DlpAction::Block);
        assert!(scan.body.is_empty(), "blocked stream must not carry bytes");
    }

    #[test]
    fn monitor_mode_detects_without_altering_the_stream() {
        let engine = engine(
            DlpMode::Monitor,
            json!({"ssn": {"action": "block", "severity": "critical"}}),
        );
        let body = sse(&["my ssn is 123-", "45-6789"]);
        let scan = scan_sse_body(&engine, "standard", body.as_bytes()).unwrap();
        assert!(!scan.blocked);
        assert!(!scan.outcome.changed);
        assert_eq!(scan.outcome.action, DlpAction::Tag);
        assert_eq!(scan.body, body.as_bytes());
    }

    #[test]
    fn redacts_tool_call_arguments_split_across_chunks() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"email": {"action": "redact", "severity": "medium"}}),
        );
        let first = json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"email\":\"alice@exa"}}]}
            }]
        });
        let second = json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "mple.com\"}"}}]},
                "finish_reason": "tool_calls"
            }]
        });
        let body = format!("data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n");
        let scan = scan_sse_body(&engine, "standard", body.as_bytes()).unwrap();
        assert!(!scan.blocked);
        assert!(scan.outcome.changed);
        let out = String::from_utf8(scan.body).unwrap();
        assert!(!out.contains("alice@example.com"), "{out}");
        let mut args = String::new();
        for line in out.lines() {
            let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            let value: Value = serde_json::from_str(payload).unwrap();
            if let Some(text) =
                value["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
            {
                args.push_str(text);
            }
        }
        assert_eq!(args, "{\"email\":\"[REDACTED:email]\"}");
    }

    #[test]
    fn dispatches_mixed_line_endings_and_never_completes_a_truncated_event() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"fixture": {"pattern": "review-marker"}}),
        );
        let event = chunk("review-marker");
        let (first, second) = event.split_at(1);
        let tail = chunk("unterminated");
        let body = format!("\u{feff}: comment\r\ndata: {first}\rdata: {second}\n\rdata: {tail}\n");
        let scan = scan_sse_body(&engine, "standard", body.as_bytes()).unwrap();
        let rendered = String::from_utf8(scan.body).unwrap();
        assert_eq!(content_of(&rendered), "[REDACTED:fixture]");
        assert!(rendered.starts_with(": comment\n"));
        assert!(!rendered.contains("unterminated"));
    }

    #[test]
    fn interleaved_choices_keep_content_and_arguments_in_the_right_choice() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"fixture": {"pattern": "review-marker"}}),
        );
        let frames = [
            json!({"choices":[{"index":7,"delta":{"content":"review-","tool_calls":[{"index":1,"function":{"arguments":"review-"}}]}}]}),
            json!({"choices":[{"index":3,"delta":{"content":"other choice","tool_calls":[{"index":1,"function":{"arguments":"other arguments"}}]}}]}),
            json!({"choices":[{"index":3,"delta":{}},{"index":7,"delta":{"content":"marker","tool_calls":[{"index":1,"function":{"arguments":"marker"}}]}}]}),
        ];
        use std::fmt::Write as _;
        let mut body = String::new();
        for frame in &frames {
            writeln!(body, "data: {frame}\n").unwrap();
        }
        let scan = scan_sse_body(&engine, "standard", body.as_bytes()).unwrap();
        let mut choices = BTreeMap::<u64, (String, String)>::new();
        for line in std::str::from_utf8(&scan.body)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
        {
            let frame: Value = serde_json::from_str(line).unwrap();
            for choice in frame["choices"].as_array().unwrap() {
                let parts = choices
                    .entry(choice["index"].as_u64().unwrap())
                    .or_default();
                parts
                    .0
                    .push_str(choice["delta"]["content"].as_str().unwrap_or_default());
                parts.1.push_str(
                    choice
                        .pointer("/delta/tool_calls/0/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
        }
        assert_eq!(
            choices[&7],
            ("[REDACTED:fixture]".into(), "[REDACTED:fixture]".into())
        );
        assert_eq!(
            choices[&3],
            ("other choice".into(), "other arguments".into())
        );
    }

    #[test]
    fn output_enforcement_rejects_non_object_payloads_in_both_formats() {
        for (kind, body) in [
            ("application/json", b"[]".as_slice()),
            ("text/event-stream", b"data: []\n\n".as_slice()),
        ] {
            let config = json!({"fixture": {"pattern": "review-marker"}});
            let enforcing = engine(DlpMode::Enforce, config.clone());
            let monitoring = engine(DlpMode::Monitor, config);
            assert_eq!(
                scan_output_body(&enforcing, "standard", kind, body),
                Err(DlpError::MalformedStream)
            );
            assert_eq!(
                scan_output_body(&monitoring, "standard", kind, body)
                    .unwrap()
                    .body,
                body
            );
        }
    }

    #[test]
    fn malformed_data_frame_fails_closed() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"email": {"action": "redact", "severity": "medium"}}),
        );
        let err = scan_sse_body(&engine, "standard", b"data: not-json\n\n").unwrap_err();
        assert_eq!(err, DlpError::MalformedStream);
    }

    #[test]
    fn total_stream_scan_limit_is_fail_closed() {
        let mut config: DlpConfig = serde_json::from_value(json!({
            "mode": "enforce",
            "default_policy": "standard",
            "max_scan_bytes": 8,
            "policies": {
                "standard": {
                    "direction": "both",
                    "on_match": "redact",
                    "rules": {"email": {"action": "redact"}}
                }
            }
        }))
        .unwrap();
        config.max_scan_bytes = 8;
        let engine = DlpEngine::compile(&config).unwrap();
        let body = sse(&["this is longer than eight bytes"]);
        assert_eq!(
            scan_sse_body(&engine, "standard", body.as_bytes()).unwrap_err(),
            DlpError::TooLarge
        );
    }

    #[test]
    fn json_fallback_body_is_scanned_and_redacted() {
        let engine = engine(
            DlpMode::Enforce,
            json!({"email": {"action": "redact", "severity": "medium"}}),
        );
        let body = serde_json::to_vec(&json!({
            "choices": [{"message": {"role": "assistant", "content": "mail alice@example.com"}}]
        }))
        .unwrap();
        let scan = scan_output_body(&engine, "standard", "application/json", &body).unwrap();
        assert!(!scan.blocked);
        assert!(scan.outcome.changed);
        let value: Value = serde_json::from_slice(&scan.body).unwrap();
        assert_eq!(
            value["choices"][0]["message"]["content"],
            "mail [REDACTED:email]"
        );
    }
}
