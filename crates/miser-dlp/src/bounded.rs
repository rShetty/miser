use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use miser_types::{DlpDestination, DlpDirection, DlpMode};
use serde_json::Value;

use super::{
    DlpEngine, DlpError, GroupKey, Outcome, Segment, StreamScan, data_line, frame_value,
    merge_outcome, visit_segments, wire_lines,
};
use crate::is_zero_width;

/// Incrementally scans SSE for a selected policy proven compatible with prefix
/// release. Frames are held in wire order until all their fragments are decided.
/// Drop this scanner and terminate the response on any error; already emitted
/// bytes cannot be retracted, but no undecided frame is returned by that call.
pub struct BoundedSse {
    inspection: Inspection,
    literals: Vec<Literal>,
    groups: BTreeMap<GroupKey, PendingGroup>,
    frames: VecDeque<PendingFrame>,
    first_frame: usize,
    event: Vec<u8>,
    line_start: usize,
    pending_cr: bool,
    received: usize,
    scanned: usize,
    max_body_bytes: usize,
    enforce: bool,
}

struct Inspection {
    engine: Arc<DlpEngine>,
    policy: String,
    destination: DlpDestination,
}

impl BoundedSse {
    /// Returns `None` when this authenticated policy and destination require
    /// the whole-response scanner. The caller must also verify the SSE MIME type.
    pub fn new(
        engine: Arc<DlpEngine>,
        policy: &str,
        destination: DlpDestination,
        max_body_bytes: usize,
    ) -> Option<Self> {
        let (mode, literals) = engine.bounded_literals(policy, destination)?;
        let literals = literals
            .into_iter()
            .map(|(_, literal, _)| Literal::new(literal.as_bytes()))
            .collect();
        Some(Self {
            inspection: Inspection {
                engine,
                policy: policy.to_owned(),
                destination,
            },
            literals,
            groups: BTreeMap::new(),
            frames: VecDeque::new(),
            first_frame: 0,
            event: Vec::new(),
            line_start: 0,
            pending_cr: false,
            received: 0,
            scanned: 0,
            max_body_bytes,
            enforce: mode == DlpMode::Enforce,
        })
    }

    /// Adds arbitrary transport bytes and returns only complete, decided SSE
    /// frames. A transport chunk may end within a UTF-8 code point or CRLF.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>, DlpError> {
        self.received = self.received.saturating_add(bytes.len());
        if self.received > self.max_body_bytes {
            return Err(DlpError::TooLarge);
        }
        let mut released = Vec::new();
        for &byte in bytes {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    self.event.push(byte);
                    self.end_line(2, &mut released)?;
                    continue;
                }
                self.end_line(1, &mut released)?;
            }
            self.event.push(byte);
            match byte {
                b'\r' => self.pending_cr = true,
                b'\n' => self.end_line(1, &mut released)?,
                _ => {}
            }
        }
        Ok(released)
    }

    /// Completes undecided fields at a successful upstream EOF. The outcome
    /// covers the entire stream; the body contains only the remaining frames.
    pub fn finish(mut self) -> Result<StreamScan, DlpError> {
        let mut body = Vec::new();
        if self.pending_cr {
            self.end_line(1, &mut body)?;
        }
        // An unterminated event was never dispatched. Do not forward it or
        // synthesize a delimiter, but reject invalid UTF-8 even in this tail.
        std::str::from_utf8(&self.event).map_err(|_| DlpError::MalformedStream)?;
        let mut outcome = Outcome::default();
        for (_, mut group) in std::mem::take(&mut self.groups) {
            group.release(
                group.text.len(),
                &self.inspection,
                &mut self.frames,
                self.first_frame,
            )?;
            merge_outcome(&mut outcome, group.outcome);
        }
        self.drain_ready(&mut body)?;
        Ok(StreamScan {
            body,
            outcome,
            blocked: false,
        })
    }

    fn end_line(&mut self, ending_len: usize, released: &mut Vec<u8>) -> Result<(), DlpError> {
        let line = &self.event[self.line_start..self.event.len() - ending_len];
        let first = self.first_frame == 0 && self.frames.is_empty();
        let blank = line.is_empty() || (first && self.line_start == 0 && line == b"\xef\xbb\xbf");
        if blank {
            self.queue_event(first)?;
            self.drain_ready(released)?;
            self.line_start = 0;
        } else {
            self.line_start = self.event.len();
        }
        Ok(())
    }

    fn queue_event(&mut self, first: bool) -> Result<(), DlpError> {
        let wire = String::from_utf8(std::mem::take(&mut self.event))
            .map_err(|_| DlpError::MalformedStream)?;
        let text = if first {
            wire.strip_prefix('\u{feff}').unwrap_or(&wire)
        } else {
            &wire
        };
        let value = frame_value(wire_lines(text).map(|(line, _)| line), self.enforce)?;
        let mut pending = 0;
        let mut ready = Vec::new();
        if let Some(value) = &value {
            let max_scan_bytes = self.inspection.engine.max_scan_bytes();
            let frame = self.first_frame + self.frames.len();
            visit_segments(value, |key, choice, loc, text| {
                self.scanned = self.scanned.saturating_add(text.len());
                if self.scanned > max_scan_bytes {
                    return Err(DlpError::TooLarge);
                }
                pending += 1;
                let group = self
                    .groups
                    .entry(key.clone())
                    .or_insert_with(|| PendingGroup::new(&key, self.literals.len()));
                let was_ready = group.safe_end != 0;
                group.append(Segment { frame, choice, loc }, text, &self.literals);
                if !was_ready && group.safe_end != 0 {
                    ready.push(key);
                }
                Ok(())
            })?;
        }
        self.frames.push_back(PendingFrame {
            wire,
            value,
            pending,
            modified: false,
        });
        for key in ready {
            let group = self
                .groups
                .get_mut(&key)
                .expect("ready groups were just inserted");
            group.release(
                group.safe_end,
                &self.inspection,
                &mut self.frames,
                self.first_frame,
            )?;
        }
        Ok(())
    }

    fn drain_ready(&mut self, out: &mut Vec<u8>) -> Result<(), DlpError> {
        while self.frames.front().is_some_and(|frame| frame.pending == 0) {
            let frame = self.frames.pop_front().expect("front was ready");
            frame.render(self.first_frame == 0, out)?;
            self.first_frame += 1;
        }
        Ok(())
    }
}

struct PendingFrame {
    wire: String,
    value: Option<Value>,
    pending: usize,
    modified: bool,
}

impl PendingFrame {
    fn render(self, first: bool, out: &mut Vec<u8>) -> Result<(), DlpError> {
        if !self.modified {
            out.extend_from_slice(self.wire.as_bytes());
            return Ok(());
        }
        let text = if first {
            if let Some(text) = self.wire.strip_prefix('\u{feff}') {
                out.extend_from_slice(b"\xef\xbb\xbf");
                text
            } else {
                &self.wire
            }
        } else {
            &self.wire
        };
        let value = self.value.expect("only data frames can be modified");
        let mut wrote_data = false;
        for (line, ending) in wire_lines(text) {
            if data_line(line).is_some() {
                if wrote_data {
                    // Preserve the line boundary, especially when removing a
                    // data line would join a bare CR and the blank line's LF.
                    out.push(b':');
                } else {
                    wrote_data = true;
                    out.extend_from_slice(b"data: ");
                    serde_json::to_writer(&mut *out, &value)
                        .map_err(|_| DlpError::MalformedStream)?;
                }
            } else {
                out.extend_from_slice(line.as_bytes());
            }
            out.extend_from_slice(ending.as_bytes());
        }
        Ok(())
    }
}

/// A KMP prefix table recognizes incomplete prefixes, including prefixes of an
/// overlapping future match immediately after a completed one.
struct Literal {
    bytes: Vec<u8>,
    failure: Vec<usize>,
}

impl Literal {
    fn new(bytes: &[u8]) -> Self {
        let mut failure = vec![0; bytes.len()];
        for i in 1..bytes.len() {
            failure[i] = Self::advance(bytes, &failure, failure[i - 1], bytes[i]);
        }
        Self {
            bytes: bytes.to_vec(),
            failure,
        }
    }

    fn advance(bytes: &[u8], failure: &[usize], mut matched: usize, byte: u8) -> usize {
        while matched != 0 && bytes[matched] != byte {
            matched = failure[matched - 1];
        }
        matched + (bytes[matched] == byte) as usize
    }

    fn update(&self, matched: &mut usize, ascii: u8) {
        *matched = Self::advance(&self.bytes, &self.failure, *matched, ascii);
        if *matched == self.bytes.len() {
            *matched = self.failure[*matched - 1];
        }
    }
}

struct PendingSegment {
    segment: Segment,
    committed: usize,
    remaining: usize,
}

struct PendingGroup {
    field: String,
    text: String,
    segments: VecDeque<PendingSegment>,
    prefixes: Vec<usize>,
    safe_end: usize,
    offset: usize,
    outcome: Outcome,
}

impl PendingGroup {
    fn new(key: &GroupKey, literal_count: usize) -> Self {
        Self {
            field: key.field(),
            text: String::new(),
            segments: VecDeque::new(),
            prefixes: vec![0; literal_count],
            safe_end: 0,
            offset: 0,
            outcome: Outcome::default(),
        }
    }

    fn append(&mut self, segment: Segment, text: &str, literals: &[Literal]) {
        for (offset, ch) in text.char_indices() {
            if !is_zero_width(ch) {
                // A non-ASCII code point cannot be in an eligible literal.
                let byte = if ch.is_ascii() { ch as u8 } else { 0 };
                for (literal, prefix) in literals.iter().zip(&mut self.prefixes) {
                    literal.update(prefix, byte);
                }
            }
            // A cut is independent only when no literal can cross it in the
            // zero-width-stripped view (and hence not in the raw view either),
            // and it cannot split a greedy BASE64 token in the raw view. The
            // latter may be arbitrarily long; retain it up to the stream limit.
            if !base64_token_byte(ch) && self.prefixes.iter().all(|&len| len == 0) {
                self.safe_end = self.text.len() + offset + ch.len_utf8();
            }
        }
        self.text.push_str(text);
        self.segments.push_back(PendingSegment {
            segment,
            committed: 0,
            remaining: text.len(),
        });
    }

    fn release(
        &mut self,
        len: usize,
        inspection: &Inspection,
        frames: &mut VecDeque<PendingFrame>,
        first_frame: usize,
    ) -> Result<(), DlpError> {
        if len == 0 {
            return Ok(());
        }
        let mut decided = std::mem::take(&mut self.text);
        if len != decided.len() {
            self.text = decided.split_off(len);
        }
        self.safe_end = 0;
        let part = inspection.engine.inspect_text_for(
            &inspection.policy,
            DlpDirection::Output,
            inspection.destination,
            &self.field,
            &mut decided,
        )?;
        if part.is_blocked() {
            return Err(DlpError::MalformedStream);
        }
        // Change only segments with a decided prefix. Put a sanitized window
        // in its first segment and empty only the consumed prefixes of the
        // others; leave undecided suffixes and unrelated fields in place.
        let mut replacement = part.changed.then_some(decided.as_str());
        let mut remaining = len;
        while remaining != 0 {
            let pending = self
                .segments
                .front_mut()
                .expect("decided bytes belong to pending segments");
            let consumed = remaining.min(pending.remaining);
            let frame = &mut frames[pending.segment.frame - first_frame];
            if let Some(text) = replacement.as_mut() {
                let value = frame
                    .value
                    .as_mut()
                    .expect("segments belong to data frames");
                let slot = pending.segment.loc.text_mut(value, pending.segment.choice);
                slot.replace_range(pending.committed..pending.committed + consumed, text);
                pending.committed += text.len();
                *text = "";
                frame.modified = true;
            } else {
                pending.committed += consumed;
            }
            pending.remaining -= consumed;
            remaining -= consumed;
            if pending.remaining == 0 {
                frame.pending -= 1;
                self.segments.pop_front();
            }
        }
        self.record(part);
        self.offset += len;
        Ok(())
    }

    fn record(&mut self, part: Outcome) {
        if part.action.rank() > self.outcome.action.rank() {
            self.outcome.action = part.action;
        }
        self.outcome.changed |= part.changed;
        for mut finding in part.findings {
            for span in &mut finding.spans {
                span.start += self.offset;
            }
            match self
                .outcome
                .findings
                .binary_search_by(|existing| existing.rule.cmp(&finding.rule))
            {
                Ok(i) => {
                    let existing = &mut self.outcome.findings[i];
                    existing.count += finding.count;
                    existing.spans.extend(finding.spans);
                }
                Err(i) => self.outcome.findings.insert(i, finding),
            }
        }
    }
}

fn base64_token_byte(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=')
}

#[cfg(test)]
mod tests {
    use miser_types::DlpConfig;
    use serde_json::json;

    use super::super::{
        parse_frames, scan_sse_body,
        tests::{dispatched_values, structured_frames},
    };
    use super::*;

    fn engine(policy: Value, max_scan_bytes: usize) -> Arc<DlpEngine> {
        let config: DlpConfig = serde_json::from_value(json!({
            "mode": "enforce",
            "default_policy": "review",
            "include_spans": true,
            "max_scan_bytes": max_scan_bytes,
            "policies": {"review": policy}
        }))
        .unwrap();
        Arc::new(DlpEngine::compile(&config).unwrap())
    }

    fn policy(rules: Value) -> Value {
        json!({"direction": "output", "bounded_stream": true, "on_match": "redact", "rules": rules})
    }

    fn fixture(max_scan_bytes: usize) -> Arc<DlpEngine> {
        engine(
            policy(json!({"fixture": {"pattern": "marker"}})),
            max_scan_bytes,
        )
    }

    fn scanner(engine: &Arc<DlpEngine>, body_limit: usize) -> BoundedSse {
        BoundedSse::new(
            Arc::clone(engine),
            "review",
            DlpDestination::External,
            body_limit,
        )
        .unwrap()
    }

    fn event(value: Value) -> String {
        format!("data: {value}\n\n")
    }

    fn chunk(text: &str) -> String {
        event(json!({"choices": [{"index": 0, "delta": {"content": text}}]}))
    }

    fn fields(wire: &[u8]) -> BTreeMap<GroupKey, String> {
        let mut fields = BTreeMap::<GroupKey, String>::new();
        for frame in parse_frames(std::str::from_utf8(wire).unwrap(), true).unwrap() {
            if let Some(value) = frame.value {
                visit_segments(&value, |key, _, _, text| {
                    fields.entry(key).or_default().push_str(text);
                    Ok(())
                })
                .unwrap();
            }
        }
        fields
    }

    #[test]
    fn releases_complete_frame_early_without_rewriting_its_wire_bytes() {
        let engine = fixture(4096);
        let mut scanner = scanner(&engine, 4096);
        let first = "\u{feff}: préface\r\nid: first\rdata: {\r\ndata: \"choices\":[{\"delta\":{\"content\":\"safe! \"}}]}\n\r\n";
        let mut released = Vec::new();
        for byte in first.as_bytes().iter().map(std::slice::from_ref) {
            released.extend(scanner.push(byte).unwrap());
        }
        assert_eq!(released, first.as_bytes());
        let split = chunk("mar");
        assert!(scanner.push(split.as_bytes()).unwrap().is_empty());
        let rest = chunk("ker! ");
        let final_data = scanner.push(rest.as_bytes()).unwrap();
        assert_eq!(
            fields(&final_data).into_values().next().unwrap(),
            "[REDACTED:fixture]! "
        );
        let finished = scanner.finish().unwrap();
        assert_eq!(finished.outcome.findings[0].spans[0].start, "safe! ".len());
        assert!(finished.body.is_empty());
    }

    #[test]
    fn reassembles_interleaved_fields_and_keeps_original_event_order() {
        let engine = fixture(4096);
        let mut scanner = scanner(&engine, 4096);
        let a = event(json!({"id":"first","choices":[
            {"index":7,"delta":{"content":"mar\u{2060}","tool_calls":[
                {"index":2,"function":{"arguments":"{\"name\":\"ma"}}]}},
            {"index":3,"delta":{"content":"other! "}}
        ]}));
        let b = event(json!({"id":"second","choices":[
            {"index":3,"delta":{"reasoning_content":"other thought! "}},
            {"index":7,"delta":{"content":"ker! ","tool_calls":[
                {"index":2,"function":{"arguments":"rker\"} "}}]}}
        ]}));
        let comment = ": pending\r\n\r\n";
        assert!(scanner.push(a.as_bytes()).unwrap().is_empty());
        assert!(scanner.push(comment.as_bytes()).unwrap().is_empty());
        let rendered = scanner.push(b.as_bytes()).unwrap();
        let body = String::from_utf8(rendered).unwrap();
        assert!(body.find("first").unwrap() < body.find(comment).unwrap());
        assert!(body.find(comment).unwrap() < body.find("second").unwrap());
        let buffered =
            scan_sse_body(&engine, "review", format!("{a}{comment}{b}").as_bytes()).unwrap();
        assert_eq!(fields(body.as_bytes()), fields(&buffered.body));
        assert_eq!(scanner.finish().unwrap().outcome, buffered.outcome);
    }

    #[test]
    fn bounded_structured_deltas_redact_and_preserve_monitor_bytes() {
        let [first, last] = structured_frames("mar", "ker! ").map(event);
        let body = format!("{first}{last}");
        let engine = fixture(4096);
        let mut stream = scanner(&engine, 4096);
        assert!(stream.push(first.as_bytes()).unwrap().is_empty());
        let mut wire = stream.push(last.as_bytes()).unwrap();
        let scan = stream.finish().unwrap();
        wire.extend(scan.body);
        assert_eq!(
            dispatched_values(&wire),
            structured_frames("[REDACTED:fixture]! ", "")
        );
        assert_eq!(
            scan.outcome,
            scan_sse_body(&engine, "review", body.as_bytes())
                .unwrap()
                .outcome
        );

        let config = serde_json::from_value(json!({
            "mode": "monitor",
            "default_policy": "review",
            "policies": {"review": policy(json!({"fixture": {"pattern": "marker"}}))}
        }))
        .unwrap();
        let engine = Arc::new(DlpEngine::compile(&config).unwrap());
        let mut stream = scanner(&engine, 4096);
        assert!(stream.push(first.as_bytes()).unwrap().is_empty());
        let mut wire = stream.push(last.as_bytes()).unwrap();
        let scan = stream.finish().unwrap();
        wire.extend(scan.body);
        assert_eq!(scan.outcome.action, miser_types::DlpAction::Tag);
        assert_eq!(wire, body.as_bytes());
    }

    #[test]
    fn bounded_rejects_invalid_structured_index_before_releasing_the_event() {
        let engine = fixture(4096);
        let mut stream = scanner(&engine, 4096);
        let event = event(json!({"choices":[{"delta":{"content":[
            {"index":"not-numeric","text":"marker! "}
        ]}}]}));
        assert_eq!(
            stream.push(event.as_bytes()),
            Err(DlpError::MalformedStream)
        );
    }

    #[test]
    fn protects_unterminated_base64_token_and_overlapping_literal_prefixes() {
        let engine = engine(
            policy(json!({
                "fixture": {"pattern": "marker"},
                "left": {"pattern": "a_"},
                "right": {"pattern": "_b"}
            })),
            4096,
        );
        let mut scanner = scanner(&engine, 4096);
        let first = chunk("a_");
        let second = chunk("b! c29tZSBtYXJr");
        let third = chunk("ZXIgdGV4dA==");
        let end = chunk("! ");
        assert!(scanner.push(first.as_bytes()).unwrap().is_empty());
        let mut wire = scanner.push(second.as_bytes()).unwrap();
        assert_eq!(
            fields(&wire).into_values().next().unwrap(),
            "[REDACTED:left]! "
        );
        assert!(scanner.push(third.as_bytes()).unwrap().is_empty());
        wire.extend(scanner.push(end.as_bytes()).unwrap());
        let buffered = scan_sse_body(
            &engine,
            "review",
            format!("{first}{second}{third}{end}").as_bytes(),
        )
        .unwrap();
        assert_eq!(fields(&wire), fields(&buffered.body));
        assert_eq!(
            fields(&wire).into_values().next().unwrap(),
            "[REDACTED:left]! [REDACTED:fixture]! "
        );
        assert_eq!(scanner.finish().unwrap().outcome, buffered.outcome);
    }

    #[test]
    fn merges_per_rule_counts_and_stream_relative_spans() {
        let engine = fixture(4096);
        let mut scanner = scanner(&engine, 4096);
        let a = chunk("marker! clean! ");
        let b = chunk("préfixe marker! ");
        let first = scanner.push(a.as_bytes()).unwrap();
        let second = scanner.push(b.as_bytes()).unwrap();
        let expected = scan_sse_body(&engine, "review", format!("{a}{b}").as_bytes()).unwrap();
        assert_eq!(fields(&[first, second].concat()), fields(&expected.body));
        assert_eq!(scanner.finish().unwrap().outcome, expected.outcome);
    }

    #[test]
    fn mixed_endings_preserve_the_dispatch_boundary_in_a_rewritten_multiline_event() {
        let engine = fixture(4096);
        let mut scanner = scanner(&engine, 4096);
        let first =
            "\u{feff}data: {\rdata: \"choices\":[{\"delta\":{\"content\":\"marker!\"}}]}\n\n";
        let next = "id: next\ndata: [DONE]\n\n";
        let mut wire = scanner.push(first.as_bytes()).unwrap();
        wire.extend(scanner.push(next.as_bytes()).unwrap());
        let body = String::from_utf8(wire).unwrap();
        assert!(body.starts_with('\u{feff}'));
        assert!(body.ends_with(next));
        assert_eq!(
            fields(body.as_bytes()).into_values().next().unwrap(),
            "[REDACTED:fixture]!"
        );
    }

    #[test]
    fn errors_do_not_release_pending_bytes_and_limits_are_cumulative() {
        let engine = fixture(8);
        let first = chunk("ok! ");
        let pending = chunk("mar");
        let mut by_scan = scanner(&engine, 4096);
        assert_eq!(by_scan.push(first.as_bytes()).unwrap(), first.as_bytes());
        assert!(by_scan.push(pending.as_bytes()).unwrap().is_empty());
        assert_eq!(
            by_scan.push(chunk("ker").as_bytes()),
            Err(DlpError::TooLarge)
        );

        let mut by_wire = scanner(&engine, first.len() + pending.len());
        assert_eq!(by_wire.push(first.as_bytes()).unwrap(), first.as_bytes());
        assert!(by_wire.push(pending.as_bytes()).unwrap().is_empty());
        assert_eq!(by_wire.push(b": extra"), Err(DlpError::TooLarge));

        for bad in [
            b"data: not-json\n\n".as_slice(),
            b"data: \xff\n\n",
            b"data: []\n\n",
        ] {
            let mut malformed = scanner(&engine, 4096);
            assert!(malformed.push(pending.as_bytes()).unwrap().is_empty());
            assert_eq!(malformed.push(bad), Err(DlpError::MalformedStream));
        }
        let mut malformed = scanner(&engine, 4096);
        assert!(malformed.push(b"data: \xe2").unwrap().is_empty());
        assert_eq!(malformed.finish(), Err(DlpError::MalformedStream));
    }

    #[test]
    fn finishes_valid_pending_fields_but_never_dispatches_a_truncated_event() {
        let engine = fixture(4096);
        let mut scanner = scanner(&engine, 4096);
        let pending = chunk("marker");
        assert!(scanner.push(pending.as_bytes()).unwrap().is_empty());
        assert!(scanner.push(b"data: {\"choices\": [\n").unwrap().is_empty());
        let finished = scanner.finish().unwrap();
        assert_eq!(
            fields(&finished.body).into_values().next().unwrap(),
            "[REDACTED:fixture]"
        );
        assert!(!finished.body.ends_with(b"[\n"));
    }

    #[test]
    fn declines_blocking_unbounded_and_unselected_policies() {
        for rules in [
            json!({"fixture": {"pattern": "marker", "action": "block"}}),
            json!({"fixture": {"pattern": "mar.*ker"}}),
            json!({"fixture": {"pattern": "^marker$"}}),
            json!({"fixture": {"pattern": "marker", "validate": "entropy"}}),
            json!({"email": {"action": "redact"}}),
        ] {
            let engine = engine(policy(rules), 4096);
            assert!(BoundedSse::new(engine, "review", DlpDestination::External, 4096).is_none());
        }
        let mut config = policy(json!({"fixture": {"pattern": "marker"}}));
        config["bounded_stream"] = json!(false);
        assert!(
            BoundedSse::new(
                engine(config, 4096),
                "review",
                DlpDestination::External,
                4096
            )
            .is_none()
        );
        assert!(
            BoundedSse::new(
                fixture(4096),
                "wrong-policy",
                DlpDestination::External,
                4096
            )
            .is_none()
        );
    }
}
