//! SSE-aware output scanning for streaming chat completions.
//!
//! By default, Miser buffers an output-scanned stream until the upstream
//! finishes, so a secret split across two SSE delta chunks is seen as one logical
//! field. Matching is done on the reassembled text, then sanitized chunks are
//! rebuilt: the full sanitized text is placed in the first chunk carrying that
//! field and later fragments for the field are emptied. Clients concatenating
//! deltas therefore observe exactly the sanitized text, and a blocked stream
//! returns no body bytes at all. Explicitly opted-in literal policies can
//! instead use [`BoundedSse`] to release independently decided prefixes.

use std::{borrow::Cow, collections::BTreeMap, fmt::Write as _, sync::Arc};

use miser_types::{DlpDestination, DlpDirection};
use serde_json::Value;

use super::{DlpEngine, DlpError, NlpField, NlpFindings, NlpPlan, Outcome};

#[path = "bounded.rs"]
mod bounded;
pub use bounded::BoundedSse;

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
    scan_output_body_for(engine, policy, DlpDestination::External, content_type, body)
}

pub fn scan_output_body_for(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    content_type: &str,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    scan_output_body_with_nlp(engine, policy, destination, content_type, body, None)
}

/// Prepared output retains the original wire body and parses/reassembles only once.
pub struct PreparedOutput<'a> {
    engine: &'a DlpEngine,
    policy: &'a str,
    destination: DlpDestination,
    body: &'a [u8],
    parsed: ParsedOutput,
}

enum ParsedOutput {
    Disabled,
    Json(Value),
    Sse(Vec<Frame>, BTreeMap<GroupKey, Group>),
}

pub fn prepare_output_body<'a>(
    engine: &'a DlpEngine,
    policy: &'a str,
    destination: DlpDestination,
    content_type: &str,
    body: &'a [u8],
) -> Result<PreparedOutput<'a>, DlpError> {
    let parsed = if !engine.is_enabled() {
        ParsedOutput::Disabled
    } else if is_sse_content_type(content_type) {
        let (frames, groups) = prepare_sse(engine, policy, destination, body)?;
        ParsedOutput::Sse(frames, groups)
    } else {
        let value: Value = serde_json::from_slice(body).map_err(|_| DlpError::MalformedStream)?;
        if enforce_output(engine, policy, destination) && !value.is_object() {
            return Err(DlpError::MalformedStream);
        }
        ParsedOutput::Json(value)
    };
    Ok(PreparedOutput {
        engine,
        policy,
        destination,
        body,
        parsed,
    })
}

impl PreparedOutput<'_> {
    pub fn nlp_fields(&mut self) -> Vec<NlpField> {
        match &mut self.parsed {
            ParsedOutput::Disabled => Vec::new(),
            ParsedOutput::Json(value) => {
                self.engine
                    .response_nlp_fields(self.policy, self.destination, value)
            }
            ParsedOutput::Sse(_, groups) => self.engine.collect_nlp_fields(
                self.policy,
                DlpDirection::Output,
                self.destination,
                |visit| {
                    for group in groups.values() {
                        visit(&group.text);
                    }
                },
            ),
        }
    }

    pub fn scan(self, annotations: Option<&NlpFindings>) -> Result<StreamScan, DlpError> {
        let Self {
            engine,
            policy,
            destination,
            body,
            parsed,
        } = self;
        match parsed {
            ParsedOutput::Disabled => Ok(StreamScan {
                body: body.to_vec(),
                outcome: Outcome::default(),
                blocked: false,
            }),
            ParsedOutput::Json(mut value) => {
                let outcome = engine.inspect_response_with_nlp(
                    policy,
                    destination,
                    &mut value,
                    None,
                    annotations,
                )?;
                finish_json(body, value, outcome)
            }
            ParsedOutput::Sse(frames, groups) => {
                let annotations = engine.validate_nlp(
                    policy,
                    DlpDirection::Output,
                    destination,
                    annotations,
                    |visit| {
                        for group in groups.values() {
                            visit(&group.text);
                        }
                    },
                )?;
                scan_prepared_sse(
                    engine,
                    policy,
                    destination,
                    body,
                    frames,
                    groups,
                    annotations,
                )
            }
        }
    }
}

pub fn output_nlp_fields(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    content_type: &str,
    body: &[u8],
) -> Result<Vec<NlpField>, DlpError> {
    if engine.nlp_plan(policy, DlpDirection::Output, destination) == NlpPlan::Disabled {
        return Ok(Vec::new());
    }
    Ok(prepare_output_body(engine, policy, destination, content_type, body)?.nlp_fields())
}

pub fn scan_output_body_with_nlp(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    content_type: &str,
    body: &[u8],
    annotations: Option<&NlpFindings>,
) -> Result<StreamScan, DlpError> {
    prepare_output_body(engine, policy, destination, content_type, body)?.scan(annotations)
}

/// Scan a non-streaming JSON response body passed through the streaming
/// branch (providers occasionally answer a stream request with a plain JSON
/// completion). Fails closed when the body is not valid JSON.
pub fn scan_json_body(
    engine: &DlpEngine,
    policy: &str,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    scan_json_body_for(engine, policy, DlpDestination::External, body)
}

pub fn scan_json_body_for(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    scan_output_body_for(engine, policy, destination, "application/json", body)
}

fn finish_json(body: &[u8], value: Value, outcome: Outcome) -> Result<StreamScan, DlpError> {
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

// Indexed fields have the same schema in their logical key and wire location,
// but sparse/reordered deltas can put a logical index at any array position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Root<I> {
    ChoiceText,
    DeltaField(&'static str),
    Part(&'static str, I, Option<&'static str>),
    Annotation(Option<I>),
    AudioTranscript,
    FunctionArguments,
    ToolArguments(I),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Field(&'static str),
    Index(usize),
    Key(Arc<str>),
}

// Only structured values need a tail. The logical key and segment share it;
// payload keys are used to keep values distinct and address their slots, but
// are never written into findings. Sibling leaves share common key strings.
type Tail = Option<Arc<[Step]>>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GroupKey {
    choice: u64,
    root: Root<u64>,
    tail: Tail,
}

impl GroupKey {
    fn field(&self) -> String {
        let choice = self.choice;
        let mut path = match self.root {
            Root::ChoiceText => format!("choices[{choice}].text"),
            Root::DeltaField(field) => format!("choices[{choice}].delta.{field}"),
            Root::Part(field, index, leaf) => {
                let mut path = format!("choices[{choice}].delta.{field}[{index}]");
                if let Some(leaf) = leaf {
                    write!(path, ".{leaf}").unwrap();
                }
                path
            }
            Root::Annotation(None) => format!("choices[{choice}].delta.annotations"),
            Root::Annotation(Some(index)) => {
                format!("choices[{choice}].delta.annotations[{index}]")
            }
            Root::AudioTranscript => format!("choices[{choice}].delta.audio.transcript"),
            Root::FunctionArguments => format!("choices[{choice}].delta.function_call.arguments"),
            Root::ToolArguments(index) => {
                format!("choices[{choice}].delta.tool_calls[{index}].function.arguments")
            }
        };
        for step in self.tail.iter().flat_map(|steps| steps.iter()) {
            match step {
                Step::Field(field) => write!(path, ".{field}").unwrap(),
                Step::Index(pos) => write!(path, "[{pos}]").unwrap(),
                Step::Key(_) => path.push_str(".*"),
            }
        }
        path
    }
}

#[derive(Debug, Clone)]
struct SegmentLoc {
    root: Root<usize>,
    tail: Tail,
}

impl SegmentLoc {
    fn text_mut<'a>(&self, value: &'a mut Value, choice: usize) -> &'a mut String {
        let choice = &mut value["choices"][choice];
        let mut slot = match self.root {
            Root::ChoiceText => &mut choice["text"],
            Root::DeltaField(field) => &mut choice["delta"][field],
            Root::Part(field, pos, leaf) => {
                let part = &mut choice["delta"][field][pos];
                match leaf {
                    Some(leaf) => &mut part[leaf],
                    None => part,
                }
            }
            Root::Annotation(None) => &mut choice["delta"]["annotations"],
            Root::Annotation(Some(pos)) => &mut choice["delta"]["annotations"][pos],
            Root::AudioTranscript => &mut choice["delta"]["audio"]["transcript"],
            Root::FunctionArguments => &mut choice["delta"]["function_call"]["arguments"],
            Root::ToolArguments(pos) => {
                &mut choice["delta"]["tool_calls"][pos]["function"]["arguments"]
            }
        };
        for step in self.tail.iter().flat_map(|steps| steps.iter()) {
            slot = match step {
                Step::Field(field) => &mut slot[*field],
                Step::Index(pos) => &mut slot[*pos],
                Step::Key(key) => &mut slot[key.as_ref()],
            };
        }
        let Value::String(text) = slot else {
            unreachable!("segments are recorded only for existing string fields");
        };
        text
    }
}

#[derive(Debug, Clone)]
struct Segment {
    frame: usize,
    choice: usize,
    loc: SegmentLoc,
}

#[derive(Default)]
struct Group {
    text: String,
    segments: Vec<Segment>,
}

fn enforce_output(engine: &DlpEngine, policy: &str, destination: DlpDestination) -> bool {
    engine.enforces_output_for(policy, destination)
}

fn wire_lines(mut rest: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        let end = rest.find(['\r', '\n'])?;
        let (line, ending) = rest.split_at(end);
        let (ending, next) = ending.split_at(if ending.starts_with("\r\n") { 2 } else { 1 });
        rest = next;
        Some((line, ending))
    })
}

fn parse_frames(text: &str, enforce: bool) -> Result<Vec<Frame>, DlpError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut frames = Vec::new();
    let mut lines = Vec::new();
    for (line, _) in wire_lines(text) {
        if line.is_empty() {
            if !lines.is_empty() {
                frames.push(Frame {
                    value: frame_value(lines.iter().map(String::as_str), enforce)?,
                    lines: std::mem::take(&mut lines),
                    modified: false,
                });
            }
        } else {
            lines.push(line.to_string());
        }
    }
    // SSE requires a blank line to dispatch pending data. Replaying a
    // truncated tail with a new terminator would change what a client sees.
    Ok(frames)
}

fn data_line(line: &str) -> Option<&str> {
    if line == "data" {
        Some("")
    } else {
        line.strip_prefix("data:")
            .map(|value| value.strip_prefix(' ').unwrap_or(value))
    }
}

fn frame_value<'a>(
    lines: impl Iterator<Item = &'a str>,
    enforce: bool,
) -> Result<Option<Value>, DlpError> {
    let mut lines = lines.filter_map(data_line);
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let payload = if let Some(second) = lines.next() {
        let mut multiline = first.to_string();
        for line in std::iter::once(second).chain(lines) {
            multiline.push('\n');
            multiline.push_str(line);
        }
        Cow::Owned(multiline)
    } else {
        Cow::Borrowed(first)
    };
    if payload.trim().is_empty() || payload.trim() == "[DONE]" {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&payload).map_err(|_| DlpError::MalformedStream)?;
    if enforce && !value.is_object() {
        return Err(DlpError::MalformedStream);
    }
    Ok(Some(value))
}

fn logical_index(value: &Value, pos: usize) -> Result<u64, DlpError> {
    match value.get("index") {
        Some(index) => index.as_u64().ok_or(DlpError::MalformedStream),
        None => Ok(pos as u64),
    }
}

fn visit_segments(
    value: &Value,
    mut visit: impl FnMut(GroupKey, usize, SegmentLoc, &str) -> Result<(), DlpError>,
) -> Result<(), DlpError> {
    let Some(choices) = value.get("choices").and_then(Value::as_array) else {
        return Ok(());
    };
    for (choice_pos, choice) in choices.iter().enumerate() {
        let legacy_text = choice.get("text").and_then(Value::as_str);
        let delta = choice.get("delta");
        if legacy_text.is_none() && delta.is_none() {
            continue;
        }
        let choice_index = logical_index(choice, choice_pos)?;
        let mut emit = |root, wire, steps: &[Step], text: &str| {
            if text.is_empty() {
                return Ok(());
            }
            let tail: Tail = (!steps.is_empty()).then(|| Arc::from(steps));
            visit(
                GroupKey {
                    choice: choice_index,
                    root,
                    tail: tail.clone(),
                },
                choice_pos,
                SegmentLoc { root: wire, tail },
                text,
            )
        };
        if let Some(text) = legacy_text {
            emit(Root::ChoiceText, Root::ChoiceText, &[], text)?;
        }
        let Some(delta) = delta else {
            continue;
        };
        for field in ["content", "reasoning", "reasoning_content", "refusal"] {
            if let Some(text) = delta.get(field).and_then(Value::as_str) {
                emit(Root::DeltaField(field), Root::DeltaField(field), &[], text)?;
            }
        }
        for field in ["content", "refusal", "reasoning_details"] {
            let Some(parts) = delta.get(field).and_then(Value::as_array) else {
                continue;
            };
            for (pos, part) in parts.iter().enumerate() {
                visit_part(part, field, |leaf, steps, text| {
                    let index = logical_index(part, pos)?;
                    emit(
                        Root::Part(field, index, leaf),
                        Root::Part(field, pos, leaf),
                        steps,
                        text,
                    )
                })?;
            }
        }
        if let Some(annotations) = delta.get("annotations") {
            if let Some(items) = annotations.as_array() {
                for (pos, item) in items.iter().enumerate() {
                    let index = logical_index(item, pos)?;
                    visit_string_leaves(
                        item,
                        WalkSchema::Annotation,
                        &mut Vec::new(),
                        &mut |steps, text| {
                            emit(
                                Root::Annotation(Some(index)),
                                Root::Annotation(Some(pos)),
                                steps,
                                text,
                            )
                        },
                    )?;
                }
            } else {
                visit_string_leaves(
                    annotations,
                    WalkSchema::Annotation,
                    &mut Vec::new(),
                    &mut |steps, text| {
                        emit(Root::Annotation(None), Root::Annotation(None), steps, text)
                    },
                )?;
            }
        }
        if let Some(text) = delta.pointer("/audio/transcript").and_then(Value::as_str) {
            emit(Root::AudioTranscript, Root::AudioTranscript, &[], text)?;
        }
        if let Some(arguments) = delta.pointer("/function_call/arguments") {
            visit_string_leaves(
                arguments,
                WalkSchema::Arguments,
                &mut Vec::new(),
                &mut |steps, text| {
                    emit(
                        Root::FunctionArguments,
                        Root::FunctionArguments,
                        steps,
                        text,
                    )
                },
            )?;
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, call) in calls.iter().enumerate() {
                if let Some(arguments) = call.pointer("/function/arguments") {
                    visit_string_leaves(
                        arguments,
                        WalkSchema::Arguments,
                        &mut Vec::new(),
                        &mut |steps, text| {
                            let index = logical_index(call, pos)?;
                            emit(
                                Root::ToolArguments(index),
                                Root::ToolArguments(pos),
                                steps,
                                text,
                            )
                        },
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn visit_part(
    part: &Value,
    field: &str,
    mut visit: impl FnMut(Option<&'static str>, &[Step], &str) -> Result<(), DlpError>,
) -> Result<(), DlpError> {
    let kind = part.get("type").and_then(Value::as_str);
    let (leaves, extensions): (&[&'static str], bool) = match (field, kind) {
        (_, Some(kind)) if opaque_part_kind(kind) => return Ok(()),
        ("reasoning_details", _) => (&["text", "summary"], false),
        (_, Some("audio" | "output_audio")) => (&["transcript"], false),
        (_, Some("text" | "input_text" | "output_text")) => (&["text"], false),
        (_, Some("refusal")) => (&["refusal"], false),
        // A continuation may omit the type discriminator. The same known
        // leaf still needs the same field identity in that frame.
        _ => (&["text", "refusal", "transcript"], true),
    };
    let mut steps = Vec::new();
    if let Some(text) = part.as_str() {
        return visit(None, &[], text);
    }
    for &leaf in leaves {
        if let Some(value) = part.get(leaf) {
            visit_string_leaves(
                value,
                WalkSchema::PartExtension,
                &mut steps,
                &mut |steps, text| visit(Some(leaf), steps, text),
            )?;
        }
    }
    if extensions {
        if let Some(map) = part.as_object() {
            for (key, value) in map {
                if leaves.contains(&key.as_str()) || ignore_part_key(key) {
                    continue;
                }
                steps.push(Step::Key(Arc::from(key.as_str())));
                visit_string_leaves(
                    value,
                    WalkSchema::PartExtension,
                    &mut steps,
                    &mut |steps, text| visit(None, steps, text),
                )?;
                steps.pop();
            }
        } else {
            visit_string_leaves(
                part,
                WalkSchema::PartExtension,
                &mut steps,
                &mut |steps, text| visit(None, steps, text),
            )?;
        }
    }
    Ok(())
}

fn opaque_part_kind(kind: &str) -> bool {
    matches!(
        kind,
        "image"
            | "image_url"
            | "input_image"
            | "output_image"
            | "input_audio"
            | "audio_url"
            | "file"
            | "input_file"
            | "output_file"
            | "video"
            | "video_url"
            | "reasoning.encrypted"
    )
}

fn ignore_part_key(key: &str) -> bool {
    opaque_part_kind(key)
        || matches!(
            key,
            "type" | "index" | "audio" | "output_audio" | "data" | "file_data"
        )
}

#[derive(Clone, Copy)]
enum WalkSchema {
    Arguments,
    PartExtension,
    Annotation,
    Citation,
}

fn visit_string_leaves(
    value: &Value,
    schema: WalkSchema,
    steps: &mut Vec<Step>,
    visit: &mut impl FnMut(&[Step], &str) -> Result<(), DlpError>,
) -> Result<(), DlpError> {
    match value {
        Value::String(text) if !text.is_empty() => visit(steps, text)?,
        Value::Array(items) => {
            for (pos, item) in items.iter().enumerate() {
                steps.push(Step::Index(pos));
                visit_string_leaves(item, schema, steps, visit)?;
                steps.pop();
            }
        }
        Value::Object(map) => {
            use WalkSchema::{Annotation, Arguments, Citation, PartExtension};
            if matches!(schema, PartExtension)
                && value
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(opaque_part_kind)
            {
                return Ok(());
            }
            for (key, item) in map {
                let (step, child_schema) = match (schema, key.as_str()) {
                    (PartExtension, key) if ignore_part_key(key) => continue,
                    (PartExtension, key) => (Step::Key(Arc::from(key)), PartExtension),
                    (Annotation | Citation, "type" | "index") => continue,
                    (Annotation, "url_citation") => (Step::Field("url_citation"), Citation),
                    (Annotation, "file_citation") => (Step::Field("file_citation"), Citation),
                    (Annotation, "file_path") => (Step::Field("file_path"), Citation),
                    (Annotation | Citation, "text") => (Step::Field("text"), Arguments),
                    (Annotation | Citation, "title") => (Step::Field("title"), Arguments),
                    (Annotation | Citation, "url") => (Step::Field("url"), Arguments),
                    (Annotation | Citation, "quote") => (Step::Field("quote"), Arguments),
                    (_, key) => (Step::Key(Arc::from(key)), Arguments),
                };
                steps.push(step);
                visit_string_leaves(item, child_schema, steps, visit)?;
                steps.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

/// Scan an SSE body. Reassembles each choice's text and argument fragments
/// before applying policy rules, then rebuilds frames with the sanitized text.
pub fn scan_sse_body(
    engine: &DlpEngine,
    policy: &str,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    scan_sse_body_for(engine, policy, DlpDestination::External, body)
}

pub fn scan_sse_body_for(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    body: &[u8],
) -> Result<StreamScan, DlpError> {
    scan_output_body_for(engine, policy, destination, "text/event-stream", body)
}

fn prepare_sse(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    body: &[u8],
) -> Result<(Vec<Frame>, BTreeMap<GroupKey, Group>), DlpError> {
    let text = std::str::from_utf8(body).map_err(|_| DlpError::MalformedStream)?;
    let enforce = enforce_output(engine, policy, destination);
    let frames = parse_frames(text, enforce)?;
    let max_bytes = engine.max_scan_bytes();
    let mut scanned = 0usize;
    let mut groups: BTreeMap<GroupKey, Group> = BTreeMap::new();

    for (frame_index, frame) in frames.iter().enumerate() {
        let Some(value) = &frame.value else {
            continue;
        };
        visit_segments(value, |key, choice, loc, chunk| {
            scanned = scanned.saturating_add(chunk.len());
            if scanned > max_bytes {
                return Err(DlpError::TooLarge);
            }
            let group = groups.entry(key).or_default();
            group.text.push_str(chunk);
            group.segments.push(Segment {
                frame: frame_index,
                choice,
                loc,
            });
            Ok(())
        })?;
    }

    Ok((frames, groups))
}

fn scan_prepared_sse(
    engine: &DlpEngine,
    policy: &str,
    destination: DlpDestination,
    body: &[u8],
    mut frames: Vec<Frame>,
    groups: BTreeMap<GroupKey, Group>,
    annotations: Option<&[Vec<super::NlpSpan>]>,
) -> Result<StreamScan, DlpError> {
    let mut outcome = Outcome::default();
    for (index, (key, mut group)) in groups.into_iter().enumerate() {
        let part = engine.inspect_fields(
            policy,
            DlpDirection::Output,
            destination,
            None,
            annotations.map(|batch| std::slice::from_ref(&batch[index])),
            |visit| visit(&key.field(), &mut group.text),
        )?;
        let changed = part.changed;
        merge_outcome(&mut outcome, part);
        if !changed {
            continue;
        }
        for segment in group.segments {
            let frame = &mut frames[segment.frame];
            let value = frame
                .value
                .as_mut()
                .expect("segments belong to data frames");
            *segment.loc.text_mut(value, segment.choice) = std::mem::take(&mut group.text);
            frame.modified = true;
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
                    if data_line(line).is_some() {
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

fn merge_outcome(total: &mut Outcome, part: Outcome) {
    if part.action.rank() > total.action.rank() {
        total.action = part.action;
    }
    if part.changed {
        total.changed = true;
    }
    total.findings.extend(part.findings);
    for shadow in part.shadow {
        if let Some(existing) = total
            .shadow
            .iter_mut()
            .find(|entry| entry.policy == shadow.policy)
        {
            existing.findings.extend(shadow.findings);
        } else {
            total.shadow.push(shadow);
        }
    }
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

    pub(super) fn structured_frames(first: &str, last: &str) -> [Value; 2] {
        [
            json!({"choices":[{"index":7,"delta":{
                "content":[{"index":4,"type":"text","text":first}, first,
                    {"index":8,"type":"image_url","image_url":{"url":"data:image/png;base64,marker"}},
                    {"index":11,"type":"document","document-private-key":{"caption":first}},
                    {"index":12,"type":"audio","data":"marker","transcript":first}],
                "refusal":[{"index":9,"type":"refusal","refusal":first}],
                "reasoning_details":[{"index":5,"type":"reasoning.text","text":first,"signature":"marker"},
                    {"index":6,"type":"reasoning.summary","summary":first},
                    {"index":8,"type":"reasoning.encrypted","data":"marker"}],
                "annotations":[{"index":3,"type":"url_citation","url_citation":{"url":first},
                    "annotation-private-key":[first],"separate-a":"mar"},first],
                "audio":{"transcript":first,"data":"marker"},
                "function_call":{"name":"marker","arguments":first},
                "tool_calls":[{"index":4,"function":{"arguments":{"tool-private-key":[first],"separate-a":"mar"}}}]
            }},{"index":5,"text":first}]}),
            json!({"choices":[{"index":5,"text":last},{"index":7,"delta":{
                "content":[{"index":8,"type":"image_url","image_url":{"url":"data:image/png;base64,marker"}},
                    last,{"index":4,"text":last},{"index":12,"data":"marker","transcript":last},
                    {"index":11,"document-private-key":{"caption":last}}],
                "refusal":[{"index":9,"refusal":last}],
                "reasoning_details":[{"index":6,"summary":last},{"index":5,"text":last}],
                "annotations":[{"index":3,"url_citation":{"url":last},
                    "annotation-private-key":[last],"separate-b":"ker"},last],
                "audio":{"transcript":last,"data":"marker"},
                "function_call":{"arguments":last},
                "tool_calls":[{"index":7,"function":{"arguments":{"tool-private-key":["safe"]}}},
                    {"index":4,"function":{"arguments":{"tool-private-key":[last],"separate-b":"ker"}}}]
            }}]}),
        ]
    }

    pub(super) fn dispatched_values(wire: &[u8]) -> Vec<Value> {
        parse_frames(std::str::from_utf8(wire).unwrap(), true)
            .unwrap()
            .into_iter()
            .filter_map(|frame| frame.value)
            .collect()
    }

    #[test]
    fn buffered_structured_deltas_redact_block_and_monitor_split_fields() {
        let [a, b] = structured_frames("mar", "ker! ");
        let body = format!("\u{feff}: comment\r\ndata: {a}\r\n\r\ndata: {b}\n\ndata: [DONE]\n\n");
        let config = |action| json!({"fixture": {"pattern": "marker", "action": action}});
        let redact = engine(DlpMode::Enforce, config("redact"));
        let scan = scan_sse_body(&redact, "standard", body.as_bytes()).unwrap();
        assert_eq!(scan.outcome.action, DlpAction::Redact);
        assert_eq!(
            dispatched_values(&scan.body),
            structured_frames("[REDACTED:fixture]! ", "")
        );
        let fields: std::collections::BTreeSet<_> = scan
            .outcome
            .findings
            .iter()
            .map(|finding| finding.field.as_str())
            .collect();
        assert_eq!(
            fields,
            std::collections::BTreeSet::from([
                "choices[5].text",
                "choices[7].delta.content[4].text",
                "choices[7].delta.content[1]",
                "choices[7].delta.content[11].*.*",
                "choices[7].delta.content[12].transcript",
                "choices[7].delta.refusal[9].refusal",
                "choices[7].delta.reasoning_details[5].text",
                "choices[7].delta.reasoning_details[6].summary",
                "choices[7].delta.annotations[3].url_citation.url",
                "choices[7].delta.annotations[3].*[0]",
                "choices[7].delta.annotations[1]",
                "choices[7].delta.audio.transcript",
                "choices[7].delta.function_call.arguments",
                "choices[7].delta.tool_calls[4].function.arguments.*[0]",
            ])
        );

        let block = engine(DlpMode::Enforce, config("block"));
        let scan = scan_sse_body(&block, "standard", body.as_bytes()).unwrap();
        assert!(scan.blocked);
        assert_eq!(scan.outcome.action, DlpAction::Block);
        assert!(scan.body.is_empty());

        let monitor = engine(DlpMode::Monitor, config("block"));
        let scan = scan_sse_body(&monitor, "standard", body.as_bytes()).unwrap();
        assert!(!scan.blocked);
        assert_eq!(scan.outcome.action, DlpAction::Tag);
        assert_eq!(scan.body, body.as_bytes());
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
