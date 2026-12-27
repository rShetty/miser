use serde_json::Value;

type Visitor<'a> = dyn FnMut(&str, &mut String) + 'a;

pub(super) fn visit_request_fields(body: &mut Value, visit: &mut Visitor<'_>) {
    visit_array(body, "messages", |message, path| {
        visit_message(message, path, visit);
        visit_fields(message, path, &["name"], visit);
        visit_pointer(
            message,
            "/function_call/name",
            path,
            "function_call.name",
            visit,
        );
    });
    visit_array(body, "tools", |tool, path| {
        visit_tool(tool, path, visit);
        if let Some(function) = tool.get_mut("function") {
            visit_tool(function, &format!("{path}.function"), visit);
        }
        if let Some(custom) = tool.get_mut("custom") {
            visit_fields(
                custom,
                &format!("{path}.custom"),
                &["name", "description", "format"],
                visit,
            );
        }
    });
    visit_array(body, "functions", |function, path| {
        visit_tool(function, path, visit)
    });
    visit_fields(
        body,
        "",
        &["tool_choice", "function_call", "stop", "metadata", "user"],
        visit,
    );
    if let Some(schema) = body.pointer_mut("/response_format/json_schema") {
        visit_fields(
            schema,
            "response_format.json_schema",
            &["name", "description", "schema"],
            visit,
        );
    }
    if let Some(prediction) = body.get_mut("prediction") {
        visit_content(prediction, "prediction", visit);
    }
}

pub(super) fn visit_response_fields(body: &mut Value, visit: &mut Visitor<'_>) {
    visit_array(body, "choices", |choice, path| {
        if let Some(message) = choice.get_mut("message") {
            visit_message(message, &format!("{path}.message"), visit);
        }
        visit_fields(choice, path, &["text"], visit);
    });
}

fn visit_tool(tool: &mut Value, path: &str, visit: &mut Visitor<'_>) {
    visit_fields(tool, path, &["name", "description", "parameters"], visit);
}

fn visit_message(message: &mut Value, path: &str, visit: &mut Visitor<'_>) {
    visit_content(message, path, visit);
    visit_fields(
        message,
        path,
        &["reasoning", "reasoning_content", "refusal", "annotations"],
        visit,
    );
    if let Some(details) = message
        .get_mut("reasoning_details")
        .and_then(Value::as_array_mut)
    {
        for (index, detail) in details.iter_mut().enumerate() {
            visit_fields(
                detail,
                &format!("{path}.reasoning_details[{index}]"),
                &["text", "summary"],
                visit,
            );
        }
    }
    visit_pointer(
        message,
        "/audio/transcript",
        path,
        "audio.transcript",
        visit,
    );
    visit_pointer(
        message,
        "/function_call/arguments",
        path,
        "function_call.arguments",
        visit,
    );
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            if let Some(arguments) = call.pointer_mut("/function/arguments") {
                walk_strings(
                    arguments,
                    &format!("{path}.tool_calls[{index}].function.arguments"),
                    visit,
                );
            }
        }
    }
}

fn visit_content(message: &mut Value, path: &str, visit: &mut Visitor<'_>) {
    match message.get_mut("content") {
        Some(Value::String(text)) => visit(&format!("{path}.content"), text),
        Some(Value::Array(parts)) => {
            let path = format!("{path}.content");
            for (index, part) in parts.iter_mut().enumerate() {
                let path = format!("{path}[{index}]");
                match part.get("type").and_then(Value::as_str) {
                    // Attachments are not text fields. PDF inspection has its
                    // own opt-in parser and byte budgets.
                    Some(
                        "image_url" | "input_image" | "image" | "input_audio" | "file"
                        | "input_file",
                    ) => {}
                    Some("audio") => visit_fields(part, &path, &["transcript"], visit),
                    Some("text" | "input_text" | "output_text") => {
                        visit_fields(part, &path, &["text"], visit)
                    }
                    Some("refusal") => visit_fields(part, &path, &["refusal"], visit),
                    _ => match part {
                        Value::Object(fields) => {
                            let field_path = format!("{path}.*");
                            for (name, value) in fields.iter_mut() {
                                if name != "type" {
                                    walk_strings(value, &field_path, visit);
                                }
                            }
                        }
                        other => walk_strings(other, &path, visit),
                    },
                }
            }
        }
        _ => {}
    }
}

fn visit_array(body: &mut Value, name: &str, mut visit: impl FnMut(&mut Value, &str)) {
    if let Some(items) = body.get_mut(name).and_then(Value::as_array_mut) {
        for (index, item) in items.iter_mut().enumerate() {
            visit(item, &format!("{name}[{index}]"));
        }
    }
}

fn visit_fields(value: &mut Value, path: &str, fields: &[&str], visit: &mut Visitor<'_>) {
    let separator = if path.is_empty() { "" } else { "." };
    for field in fields {
        if let Some(item) = value.get_mut(*field) {
            walk_strings(item, &format!("{path}{separator}{field}"), visit);
        }
    }
}

fn visit_pointer(
    value: &mut Value,
    pointer: &str,
    parent: &str,
    field: &str,
    visit: &mut Visitor<'_>,
) {
    if let Some(item) = value.pointer_mut(pointer) {
        walk_strings(item, &format!("{parent}.{field}"), visit);
    }
}

fn walk_strings(value: &mut Value, path: &str, visit: &mut Visitor<'_>) {
    match value {
        Value::String(text) => visit(path, text),
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                walk_strings(item, &format!("{path}[{index}]"), visit);
            }
        }
        Value::Object(map) => {
            // Arbitrary property names must never enter finding paths.
            let child_path = format!("{path}.*");
            for item in map.values_mut() {
                walk_strings(item, &child_path, visit);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use crate::{DlpDestination, DlpEngine};
    use serde_json::json;

    const MARKER: &str = "synthetic-sensitive-reference";

    fn engine(action: &str, mode: &str) -> DlpEngine {
        DlpEngine::compile(&serde_json::from_value(json!({
            "mode": mode, "default_policy": "test", "policies": {"test": {
                "direction":"both", "rules": {"fixture":{"pattern":MARKER,"action":action},"person_name":{"action":action}},
                "nlp_entities":["person_name"]
            }}
        })).unwrap()).unwrap()
    }

    #[test]
    fn structured_input_fields_share_regex_and_nlp_coverage() {
        let fixture = json!({
            "messages": [{"role":"assistant","name":MARKER,"reasoning_content":MARKER,"reasoning":MARKER,
                "audio":{"transcript":MARKER,"data":"opaque-data"},"function_call":{"name":MARKER},
                "content":[{"type":"refusal","refusal":MARKER},{"type":"input_text","text":MARKER},
                    {"type":"document","private-client-key":{"caption":MARKER}}]
            }],
            "tools":[{"type":"function","description":MARKER,"parameters":{"default":MARKER},
                "function":{"description":MARKER}},{"type":"custom","custom":{"format":{"definition":MARKER}}}],
            "functions":[{"name":MARKER,"description":MARKER}],"function_call":{"name":MARKER},
            "prediction":{"content":[{"type":"text","text":MARKER}]},
            "response_format":{"type":"json_schema","json_schema":{"schema":{"description":MARKER}}},
            "tool_choice":{"function":{"name":MARKER}},"stop":[MARKER],"metadata":{"client-field":MARKER},"user":MARKER
        });
        let paths = [
            "messages[0].content[0].refusal",
            "messages[0].content[1].text",
            "messages[0].content[2].*.*",
            "messages[0].reasoning",
            "messages[0].reasoning_content",
            "messages[0].audio.transcript",
            "messages[0].name",
            "messages[0].function_call.name",
            "tools[0].description",
            "tools[0].parameters.*",
            "tools[0].function.description",
            "tools[1].custom.format.*",
            "functions[0].name",
            "functions[0].description",
            "function_call.*",
            "prediction.content[0].text",
            "response_format.json_schema.schema.*",
            "tool_choice.*.*",
            "stop[0]",
            "metadata.*",
            "user",
        ];
        for action in ["block", "redact"] {
            let engine = engine(action, "enforce");
            let mut body = fixture.clone();
            let fields = engine.request_nlp_fields("test", DlpDestination::External, &mut body);
            assert_eq!(
                fields
                    .iter()
                    .filter(|field| field.text == MARKER && !field.entities.is_empty())
                    .count(),
                paths.len()
            );
            let annotations = vec![Vec::new(); fields.len()];
            let outcome = engine
                .inspect_request_with_nlp(
                    "test",
                    DlpDestination::External,
                    &mut body,
                    None,
                    Some(&annotations),
                )
                .unwrap();
            assert_eq!(outcome.findings.len(), paths.len());
            for path in paths {
                assert!(
                    outcome.findings.iter().any(|finding| finding.field == path),
                    "missing {path}"
                );
            }
            if action == "redact" {
                assert!(!body.to_string().contains(MARKER));
                assert_eq!(
                    body.pointer("/messages/0/audio/data").unwrap(),
                    "opaque-data"
                );
            } else {
                assert!(outcome.is_blocked());
            }
        }
    }

    #[test]
    fn structured_output_tags_without_modification_and_enforces_on_the_same_fields() {
        let fixture = json!({"choices":[{"message":{
            "content":[{"type":"output_text","text":MARKER},{"type":"refusal","refusal":MARKER}],
            "reasoning_details":[{"text":MARKER,"summary":MARKER}],
            "annotations":[{"url_citation":{"url":MARKER,"title":MARKER}}],
            "audio":{"transcript":MARKER,"data":"opaque-data"}
        }}]});
        for (mode, action) in [
            ("monitor", "block"),
            ("enforce", "redact"),
            ("enforce", "block"),
        ] {
            let mut body = fixture.clone();
            let engine = engine(action, mode);
            let fields = engine.response_nlp_fields("test", DlpDestination::External, &mut body);
            let annotations = vec![Vec::new(); fields.len()];
            let outcome = engine
                .inspect_response_with_nlp(
                    "test",
                    DlpDestination::External,
                    &mut body,
                    None,
                    Some(&annotations),
                )
                .unwrap();
            assert_eq!(
                outcome
                    .findings
                    .iter()
                    .map(|finding| finding.count)
                    .sum::<usize>(),
                7
            );
            if mode == "monitor" {
                assert!(!outcome.is_blocked());
                assert_eq!(body, fixture);
            } else if action == "redact" {
                assert!(!body.to_string().contains(MARKER));
                assert_eq!(
                    body.pointer("/choices/0/message/audio/data").unwrap(),
                    "opaque-data"
                );
            } else {
                assert!(outcome.is_blocked());
            }
        }
    }
}
