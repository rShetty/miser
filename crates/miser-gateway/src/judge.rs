//! Prepared Jev quality and semantic cache questions, with a shared transport.

use std::{borrow::Cow, fmt, time::Duration};

use bytes::{Bytes, BytesMut};
use miser_types::{ChatCompletionRequest, ClassifierEndpointConfig, MessageContent};
use reqwest::{StatusCode, header::CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;

const MAX_INPUT_CHARS: usize = 3000;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

const CRITERIA: [&str; 5] = [
    "Completely wrong, irrelevant, or empty - fails to address the prompt at all",
    "Major errors, missing most required concepts, or significant tangents",
    "Partially correct but with notable gaps in required concepts or minor errors",
    "Mostly correct and complete with only minor issues",
    "Correct, complete, and directly relevant - covers all required concepts accurately",
];

const SCORE_INSTRUCTIONS: &str = "Score this AI response for correctness (factually accurate, no hallucinations), completeness (covers all required concepts and addresses the full prompt), and relevance (directly answers what was asked, no tangents). Weight correctness highest, then completeness, then relevance.";

const EQUIVALENCE_INSTRUCTIONS: &str = "Decide whether both requests ask for the same thing such that one shared response answers both. Requests that differ only in trivial wording, whitespace, or phrasing of the identical task are equivalent. Requests that change the subject, add constraints, request a different artifact, or ask about a different entity are different.";

#[derive(Clone)]
pub struct QualityJudge {
    http: Result<reqwest::Client, Failure>,
    url: String,
    model: String,
    api_key: String,
}

pub(super) struct Query<T> {
    body: Vec<u8>,
    parse: fn(&Value) -> Option<T>,
}

impl<T> Query<T> {
    pub(super) fn input_tokens_estimate(&self) -> u64 {
        // Deliberately cautious: count each byte of the outgoing JSON as a token.
        self.body.len() as u64
    }
}

pub(super) struct Reply<T> {
    pub(super) result: Result<T, Failure>,
    pub(super) http_status: Option<StatusCode>,
    pub(super) body: Option<Value>,
}

impl<T> Reply<T> {
    fn failed(failure: Failure, http_status: Option<StatusCode>) -> Self {
        Self {
            result: Err(failure),
            http_status,
            body: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Failure {
    Timeout,
    Transport,
    HttpError,
    InvalidResponse,
    ResponseLimit,
}

impl Failure {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::HttpError => "http_error",
            Self::InvalidResponse => "invalid_response",
            Self::ResponseLimit => "response_limit",
        }
    }

    fn from_request_error(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Transport
        }
    }
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    state: State<'a>,
    questions: Questions,
}

#[derive(Serialize)]
struct State<'a> {
    request: fmt::Arguments<'a>,
    tools: [(); 0],
    tool_history: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Questions {
    Quality {
        #[serde(rename = "type")]
        kind: &'static str,
        instructions: &'static str,
        criteria: &'static [&'static str],
    },
    Equivalence {
        #[serde(rename = "type")]
        kind: &'static str,
        instructions: &'static str,
        criteria: EquivalenceCriteria,
    },
}

#[derive(Serialize)]
struct EquivalenceCriteria {
    equivalent: &'static str,
    different: &'static str,
}

impl QualityJudge {
    pub fn new(endpoint: &ClassifierEndpointConfig, api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(endpoint.timeout_ms))
            // Do not replay judge inputs to an endpoint other than the one configured.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Failure::from_request_error);
        let base_url = endpoint.base_url.trim_end_matches('/');
        let url = match endpoint.path.as_deref() {
            Some("") | None => format!("{base_url}/evaluate"),
            Some(path) if path.starts_with("http://") || path.starts_with("https://") => {
                path.to_owned()
            }
            Some(path) if path.starts_with('/') => format!("{base_url}{path}"),
            Some(path) => format!("{base_url}/{path}"),
        };
        Self {
            http,
            url,
            model: endpoint.model.clone(),
            api_key,
        }
    }

    pub(super) fn model(&self) -> &str {
        &self.model
    }

    pub(super) fn has_key(&self) -> bool {
        !self.api_key.is_empty()
    }

    pub(super) fn score_query(&self, prompt: &str, response: &str) -> Option<Query<f32>> {
        if overflow_index(prompt).is_some() {
            return None;
        }
        let response = &response[..overflow_index(response).unwrap_or(response.len())];
        Some(self.prepare(
            format_args!(
                "Task: {prompt}\n\nResponse (truncated to {MAX_INPUT_CHARS} chars): {response}"
            ),
            Questions::Quality {
                kind: "score",
                instructions: SCORE_INSTRUCTIONS,
                criteria: &CRITERIA,
            },
            parse_score,
        ))
    }

    pub(super) fn equivalence_query(&self, prompt: &str, cached: &str) -> Option<Query<bool>> {
        // A constraint omitted from either tail can invalidate a cache hit.
        if overflow_index(prompt).is_some() || overflow_index(cached).is_some() {
            return None;
        }
        Some(self.prepare(
            format_args!(
                "Cached request: {cached}\n\nNew request: {prompt}\n\nWould the exact same response fully and correctly satisfy the new request, or does the new request ask for something materially different?"
            ),
            Questions::Equivalence {
                kind: "choice",
                instructions: EQUIVALENCE_INSTRUCTIONS,
                criteria: EquivalenceCriteria {
                    equivalent: "Both requests ask for the same task or question; one response correctly answers both",
                    different: "The requests differ in subject, requested artifact, constraints, entities, or any material aspect that changes the correct response",
                },
            },
            parse_equivalence,
        ))
    }

    fn prepare<T>(
        &self,
        request: fmt::Arguments<'_>,
        questions: Questions,
        parse: fn(&Value) -> Option<T>,
    ) -> Query<T> {
        let body = serde_json::to_vec(&Request {
            model: self.model(),
            state: State {
                request,
                tools: [],
                tool_history: false,
            },
            questions,
        })
        .expect("judge request is serializable as JSON");
        Query { body, parse }
    }

    pub(super) async fn send<T>(&self, query: Query<T>) -> Reply<T> {
        let http = match &self.http {
            Ok(http) => http,
            Err(failure) => return Reply::failed(*failure, None),
        };
        let response = match http
            .post(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .bearer_auth(&self.api_key)
            .body(query.body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => return Reply::failed(Failure::from_request_error(error), None),
        };
        let status = response.status();
        if !status.is_success() {
            return Reply::failed(Failure::HttpError, Some(status));
        }
        let bytes = match read_body(response).await {
            Ok(bytes) => bytes,
            Err(failure) => return Reply::failed(failure, Some(status)),
        };
        let Ok(body) = serde_json::from_slice(&bytes) else {
            return Reply::failed(Failure::InvalidResponse, Some(status));
        };
        Reply {
            result: (query.parse)(&body).ok_or(Failure::InvalidResponse),
            http_status: Some(status),
            body: Some(body),
        }
    }
}

fn overflow_index(text: &str) -> Option<usize> {
    if text.len() <= MAX_INPUT_CHARS {
        return None;
    }
    text.char_indices()
        .nth(MAX_INPUT_CHARS)
        .map(|(index, _)| index)
}

async fn read_body(mut response: reqwest::Response) -> Result<Bytes, Failure> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return Err(Failure::ResponseLimit);
    }
    let first = response
        .chunk()
        .await
        .map_err(Failure::from_request_error)?
        .ok_or(Failure::InvalidResponse)?;
    if first.len() > MAX_RESPONSE_BYTES {
        return Err(Failure::ResponseLimit);
    }
    let Some(mut chunk) = response
        .chunk()
        .await
        .map_err(Failure::from_request_error)?
    else {
        return Ok(first);
    };
    let mut bytes = BytesMut::from(first);
    loop {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err(Failure::ResponseLimit);
        }
        bytes.extend_from_slice(&chunk);
        match response
            .chunk()
            .await
            .map_err(Failure::from_request_error)?
        {
            Some(next) => chunk = next,
            None => return Ok(bytes.freeze()),
        }
    }
}

fn parse_score(body: &Value) -> Option<f32> {
    let answer = &body["answers"]["quality"];
    // Direct TypeSafe scores can already be normalized. Gateway probabilities
    // are keyed by level indices on the 0..=4 scale, even when the mean is <= 1.
    if let Some(explicit) = answer["score"].as_f64() {
        if !(0.0..=4.0).contains(&explicit) {
            return None;
        }
        let normalized = if explicit > 1.0 {
            explicit / 4.0
        } else {
            explicit
        };
        return Some(normalized as f32);
    }

    let mut total = 0.0;
    let mut weighted = 0.0;
    for (level, probability) in answer["probabilities"].as_object()? {
        let level = match level.as_bytes() {
            [digit @ b'0'..=b'4'] => f64::from(*digit - b'0'),
            _ => return None,
        };
        let probability = probability.as_f64()?;
        if !(0.0..=1.0).contains(&probability) {
            return None;
        }
        weighted += level * probability;
        total += probability;
    }
    if total == 0.0 {
        return None;
    }
    Some((weighted / total / 4.0) as f32)
}

fn parse_equivalence(body: &Value) -> Option<bool> {
    match body["answers"]["equivalence"]["choice"].as_str()? {
        "equivalent" => Some(true),
        "different" => Some(false),
        _ => None,
    }
}

/// Last user message text, for the judge's task description.
pub fn last_user_text(request: &ChatCompletionRequest) -> Cow<'_, str> {
    match request
        .messages
        .iter()
        .rfind(|m| m.role == "user")
        .map(|m| &m.content)
    {
        Some(MessageContent::Text(text)) => Cow::Borrowed(text),
        Some(content @ MessageContent::Parts(_)) => Cow::Owned(content.to_text()),
        _ => Cow::Borrowed(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn judge() -> QualityJudge {
        let endpoint = ClassifierEndpointConfig {
            enabled: true,
            model: "jev-latest".into(),
            base_url: "http://127.0.0.1".into(),
            api_key: None,
            path: None,
            timeout_ms: 2000,
            extra: Default::default(),
        };
        QualityJudge::new(&endpoint, "test-key".into())
    }

    #[test]
    fn last_user_text_prefers_the_final_user_message() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "reply"},
                {"role": "user", "content": "second"}
            ]
        }))
        .unwrap();
        assert_eq!(last_user_text(&request), "second");
    }

    #[test]
    fn score_query_keeps_the_full_prompt_and_truncates_on_a_char_boundary() {
        let judge = judge();
        let prompt = "é".repeat(MAX_INPUT_CHARS);
        let full_response = format!("{prompt}尾");
        let query = judge.score_query(&prompt, &full_response).unwrap();
        let body: Value = serde_json::from_slice(&query.body).unwrap();
        assert_eq!(
            body["state"]["request"],
            format!("Task: {prompt}\n\nResponse (truncated to {MAX_INPUT_CHARS} chars): {prompt}")
        );
        assert_eq!(body["questions"]["quality"]["type"], "score");
        assert_eq!(query.input_tokens_estimate(), query.body.len() as u64);
        assert!(judge.score_query(&full_response, "response").is_none());
    }

    #[test]
    fn equivalence_query_never_compares_partial_prompts() {
        let judge = judge();
        let prompt = "é".repeat(MAX_INPUT_CHARS);
        let over_limit = format!("{prompt}尾");
        assert!(judge.equivalence_query(&over_limit, &prompt).is_none());
        assert!(judge.equivalence_query(&prompt, &over_limit).is_none());
        let query = judge.equivalence_query(&prompt, "cached").unwrap();
        let body: Value = serde_json::from_slice(&query.body).unwrap();
        assert!(
            body["state"]["request"]
                .as_str()
                .unwrap()
                .starts_with(&format!(
                    "Cached request: cached\n\nNew request: {prompt}\n\n"
                ))
        );
        assert_eq!(body["questions"]["equivalence"]["type"], "choice");
    }

    #[test]
    fn equivalence_requires_an_explicit_choice() {
        for (choice, expected) in [
            (json!("equivalent"), Some(true)),
            (json!("different"), Some(false)),
            (json!("undecided"), None),
            (json!(null), None),
        ] {
            let body = json!({"answers": {"equivalence": {"choice": choice}}});
            assert_eq!(parse_equivalence(&body), expected);
        }
    }

    #[test]
    fn scores_normalize_according_to_each_wire_contract() {
        for (answer, expected) in [
            (json!({"score": 1.0}), 1.0),
            (json!({"score": 3.0}), 0.75),
            (json!({"probabilities": {"0": 1.0}}), 0.0),
            (json!({"probabilities": {"1": 1.0}}), 0.25),
            (json!({"probabilities": {"0": 0.2, "1": 0.8}}), 0.2),
            (json!({"probabilities": {"2": 1.0}}), 0.5),
            (json!({"probabilities": {"3": 1.0}}), 0.75),
            (json!({"probabilities": {"4": 1.0}}), 1.0),
        ] {
            let body = json!({"answers": {"quality": answer}});
            assert_eq!(parse_score(&body), Some(expected));
        }
    }

    #[test]
    fn invalid_scores_do_not_turn_into_a_quality_verdict() {
        for answer in [
            json!({"score": 4.1}),
            json!({"probabilities": {"4": 0.5, "NaN": 0.5}}),
            json!({"probabilities": {"2": 1.1}}),
            json!({"probabilities": {"1": 0.0}}),
        ] {
            let body = json!({"answers": {"quality": answer}});
            assert_eq!(parse_score(&body), None);
        }
    }
}
