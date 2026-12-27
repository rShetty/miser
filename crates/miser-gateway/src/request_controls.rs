use miser_types::{
    ChatCompletionRequest, ClientRequestExtension, ContentPart, KnownContentPart, MessageContent,
};
use serde_json::Value;

const MAX_CHOICES: u64 = 4;
pub(super) const MAX_LABEL_BYTES: usize = 256;

/// Validate request limits and remove fields outside the supported Chat
/// Completions contract before DLP, routing, caching, or forwarding. Returns
/// the validated number of outputs.
pub(super) fn constrain(
    request: &mut ChatCompletionRequest,
    extensions: &[ClientRequestExtension],
    budgeted: bool,
) -> Result<u64, &'static str> {
    if request.model.len() > MAX_LABEL_BYTES {
        return Err("model must not exceed 256 UTF-8 bytes");
    }
    if request
        .user
        .as_ref()
        .is_some_and(|user| user.len() > MAX_LABEL_BYTES)
    {
        return Err("user must not exceed 256 UTF-8 bytes");
    }
    if request.max_tokens == Some(0) || request.max_completion_tokens == Some(0) {
        return Err("the output token limit must be positive");
    }
    if request.max_tokens.is_some() && request.max_completion_tokens.is_some() {
        return Err("specify only one output token limit");
    }
    if request
        .tools
        .iter()
        .flatten()
        .any(|tool| tool.get("type").and_then(Value::as_str) != Some("function"))
    {
        return Err("only function tools are supported");
    }
    if budgeted && request.messages.iter().any(|message| {
        matches!(&message.content, MessageContent::Parts(parts) if parts.iter().any(|part| {
            !matches!(part, ContentPart::Known(KnownContentPart::Text { .. } | KnownContentPart::Refusal { .. }))
        }))
    }) {
        return Err("media attachments are not supported with a monthly budget");
    }
    let allowed_choices = if extensions.contains(&ClientRequestExtension::N) {
        MAX_CHOICES
    } else {
        1
    };
    let choices = match request.extra.get("n") {
        None => 1,
        Some(n) => n
            .as_u64()
            .filter(|n| (1..=allowed_choices).contains(n))
            .ok_or("unsupported number of completions")?,
    };
    let allow_plugins = extensions.contains(&ClientRequestExtension::Plugins);
    if let Some(plugins) = request.extra.get("plugins").filter(|_| allow_plugins) {
        let Some(plugins) = plugins.as_array() else {
            return Err("plugins must be an array");
        };
        if !plugins.is_empty() {
            if budgeted {
                return Err("plugins are not supported with a monthly budget");
            }
            if plugins.len() != 1 || !pdf_parser_plugin(&plugins[0]) {
                return Err("only the configured PDF file-parser plugin is supported");
            }
        }
    }
    request.extra.retain(|key, value| match key.as_str() {
        "n" => true,
        "plugins" => allow_plugins && value.as_array().is_some_and(|plugins| !plugins.is_empty()),
        "frequency_penalty"
        | "presence_penalty"
        | "logit_bias"
        | "logprobs"
        | "top_logprobs"
        | "parallel_tool_calls"
        | "stream_options"
        | "functions"
        | "function_call"
        | "prediction" => true,
        _ => false,
    });
    Ok(choices)
}

fn pdf_parser_plugin(value: &Value) -> bool {
    let Some(plugin) = value.as_object() else {
        return false;
    };
    let Some(pdf) = plugin.get("pdf").and_then(Value::as_object) else {
        return false;
    };
    plugin.len() == 2
        && plugin.get("id").and_then(Value::as_str) == Some("file-parser")
        && pdf.len() == 1
        && matches!(
            pdf.get("engine").and_then(Value::as_str),
            Some("native" | "cloudflare-ai" | "mistral-ocr")
        )
}

/// A four-bytes-per-token approximation, including JSON structure around
/// messages, tool definitions, and requested structured output. It is not a
/// provider tokenizer or a guarantee about the eventual bill.
pub(super) fn prompt_tokens(body: &Value) -> u64 {
    [
        "messages",
        "tools",
        "functions",
        "response_format",
        "prediction",
    ]
    .into_iter()
    .filter_map(|name| body.get(name))
    .map(estimated_bytes)
    .sum::<u64>()
    .div_ceil(4)
}

fn estimated_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64 + 2,
        Value::Array(items) => {
            2 + items
                .iter()
                .map(|item| 1 + estimated_bytes(item))
                .sum::<u64>()
        }
        Value::Object(fields) => {
            2 + fields
                .iter()
                .map(|(key, item)| key.len() as u64 + 4 + estimated_bytes(item))
                .sum::<u64>()
        }
        Value::Bool(_) | Value::Null => 5,
        Value::Number(_) => 16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_and_user_limits_are_utf8_bytes() {
        let at_limit = "é".repeat(128);
        for (field, error) in [
            ("model", "model must not exceed 256 UTF-8 bytes"),
            ("user", "user must not exceed 256 UTF-8 bytes"),
        ] {
            let mut payload = json!({
                "model": "auto",
                "messages": [{"role": "user", "content": "hi"}]
            });
            payload[field] = json!(&at_limit);
            let mut request: ChatCompletionRequest =
                serde_json::from_value(payload.clone()).unwrap();
            assert_eq!(constrain(&mut request, &[], false), Ok(1));
            let accepted = if field == "model" {
                request.model.as_str()
            } else {
                request.user.as_deref().unwrap()
            };
            assert_eq!(accepted, at_limit);

            payload[field] = json!(format!("{at_limit}a"));
            let mut request = serde_json::from_value(payload).unwrap();
            assert_eq!(constrain(&mut request, &[], false), Err(error));
        }
    }
}
