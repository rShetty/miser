//! Jev quality judge over produced responses.
//!
//! One typed `score` question against the same Jev endpoint the classifier
//! uses, asked about the response instead of the prompt. Returns the
//! probability-weighted level index normalized to 0..=1 so the
//! `minimum_score` threshold compares like with like.

use miser_types::ClassifierEndpointConfig;
use serde_json::json;

pub struct QualityJudge {
    http: reqwest::Client,
    endpoint: ClassifierEndpointConfig,
    api_key: String,
}

impl Clone for QualityJudge {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            endpoint: self.endpoint.clone(),
            api_key: self.api_key.clone(),
        }
    }
}

const CRITERIA: [&str; 5] = [
    "Completely wrong, irrelevant, or empty - fails to address the prompt at all",
    "Major errors, missing most required concepts, or significant tangents",
    "Partially correct but with notable gaps in required concepts or minor errors",
    "Mostly correct and complete with only minor issues",
    "Correct, complete, and directly relevant - covers all required concepts accurately",
];

const SCORE_INSTRUCTIONS: &str = "Score this AI response for correctness (factually accurate, no hallucinations), completeness (covers all required concepts and addresses the full prompt), and relevance (directly answers what was asked, no tangents). Weight correctness highest, then completeness, then relevance.";

impl QualityJudge {
    pub fn new(endpoint: &ClassifierEndpointConfig, api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(endpoint.timeout_ms))
            .build()
            .unwrap_or_default();
        Self {
            http,
            endpoint: endpoint.clone(),
            api_key,
        }
    }

    fn url(&self) -> String {
        let path = match self.endpoint.path.as_deref() {
            Some("") | None => "/evaluate",
            Some(p) if p.starts_with("http://") || p.starts_with("https://") => {
                return p.to_string();
            }
            Some(p) if p.starts_with('/') => p,
            Some(p) => &format!("/{p}"),
        };
        format!("{}{}", self.endpoint.base_url.trim_end_matches('/'), path)
    }

    /// Score one response. `None` on transport or parse failure — callers
    /// treat it as "judge unavailable" and fall back to deterministic checks.
    pub async fn score(&self, prompt: &str, response_text: &str) -> Option<f32> {
        let truncated: String = response_text.chars().take(3000).collect();
        let body = json!({
            "model": self.endpoint.model,
            "state": {
                "request": format!("Task: {prompt}\n\nResponse (truncated to 3000 chars): {truncated}"),
                "tools": [],
                "tool_history": false
            },
            "questions": {
                "quality": {
                    "type": "score",
                    "instructions": SCORE_INSTRUCTIONS,
                    "criteria": CRITERIA,
                }
            }
        });
        let url = self.url();
        let payload: serde_json::Value = self
            .http
            .post(&url)
            .json(&body)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let answer = &payload["answers"]["quality"];
        // Two different contracts land in this payload and they must be
        // normalized differently.
        //
        // - TypeSafe direct returns an explicit `score` whose scale is not
        //   guaranteed, so it needs the `> 1.0` guess.
        // - The Gateway contract carries only `probabilities`, keyed by 0-4
        //   level index. A weighted mean of level indices is therefore
        //   ALWAYS on the 0-4 scale and must ALWAYS be divided by 4.
        //
        // Guessing the scale with `raw > 1.0` is undecidable for the second
        // contract, and it fails in the worst possible direction: 0.0..=1.0
        // is exactly the range that means "bad response". A level-1 verdict
        // ("major errors, missing most required concepts, or significant
        // tangents") scored a perfect 1.0 and therefore never failed
        // `minimum_score`, so the quality gate silently stopped escalating
        // precisely the responses it exists to catch.
        let score = if let Some(explicit) = answer["score"].as_f64() {
            if !(0.0..=4.0).contains(&explicit) {
                return None;
            }
            if explicit > 1.0 {
                explicit / 4.0
            } else {
                explicit
            }
        } else {
            let probs = answer["probabilities"].as_object()?;
            let mut total = 0.0;
            let mut weighted = 0.0;
            for (level, probability) in probs {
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
            weighted / total / 4.0
        };
        Some(score as f32)
    }

    /// Jev equivalence validation for the semantic cache: asks whether the
    /// same response would satisfy both requests. `None` on transport or
    /// parse failure — callers treat it as "no hit".
    pub async fn equivalent(&self, prompt: &str, cached_prompt: &str) -> Option<bool> {
        // A partial comparison cannot establish equivalence: a constraint
        // omitted from either tail may be the only material difference.
        if prompt.chars().nth(3000).is_some() || cached_prompt.chars().nth(3000).is_some() {
            return None;
        }
        let body = json!({
            "model": self.endpoint.model,
            "state": {
                "request": format!(
                    "Cached request: {cached_prompt}\n\nNew request: {prompt}\n\nWould the exact same response fully and correctly satisfy the new request, or does the new request ask for something materially different?"
                ),
                "tools": [],
                "tool_history": false
            },
            "questions": {
                "equivalence": {
                    "type": "choice",
                    "instructions": "Decide whether both requests ask for the same thing such that one shared response answers both. Requests that differ only in trivial wording, whitespace, or phrasing of the identical task are equivalent. Requests that change the subject, add constraints, request a different artifact, or ask about a different entity are different.",
                    "criteria": {
                        "equivalent": "Both requests ask for the same task or question; one response correctly answers both",
                        "different": "The requests differ in subject, requested artifact, constraints, entities, or any material aspect that changes the correct response"
                    }
                }
            }
        });
        let url = self.url();
        let payload: serde_json::Value = self
            .http
            .post(&url)
            .json(&body)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        Some(payload["answers"]["equivalence"]["choice"].as_str()? == "equivalent")
    }
}

/// Last user message text, for the judge's task description.
pub fn last_user_text(request: &miser_types::ChatCompletionRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.to_text())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use miser_types::ChatCompletionRequest;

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
}

#[cfg(test)]
mod equivalence_tests {
    use super::*;
    use miser_types::ClassifierEndpointConfig;

    fn judge_for(base_url: &str) -> QualityJudge {
        let endpoint = ClassifierEndpointConfig {
            enabled: true,
            model: "jev-latest".into(),
            base_url: base_url.to_string(),
            api_key: Some("test-key".into()),
            path: Some("/evaluate".into()),
            timeout_ms: 2000,
            extra: Default::default(),
        };
        QualityJudge::new(&endpoint, "test-key".into())
    }

    /// One-connection mock Jev server answering with the given equivalence
    /// choice; returns the base URL.
    async fn spawn_mock(choice: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let mut data = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if data.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let payload = format!(
                r#"{{"answers": {{"equivalence": {{"choice": "{}"}}}}}}"#,
                choice
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = sock.write_all(response.as_bytes()).await;
        });
        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn equivalent_choice_maps_to_true() {
        let base = spawn_mock("equivalent").await;
        assert_eq!(judge_for(&base).equivalent("a", "b").await, Some(true));
    }

    #[tokio::test]
    async fn different_choice_maps_to_false() {
        let base = spawn_mock("different").await;
        assert_eq!(judge_for(&base).equivalent("a", "b").await, Some(false));
    }

    #[tokio::test]
    async fn transport_failure_is_none_not_error() {
        // Port 1 refuses connections; the judge must degrade to None so the
        // caller treats it as "no semantic hit" rather than an error.
        assert_eq!(
            judge_for("http://127.0.0.1:1").equivalent("a", "b").await,
            None
        );
    }
}

#[cfg(test)]
mod score_scale_tests {
    use super::*;
    use miser_types::ClassifierEndpointConfig;

    fn judge_for(base_url: &str) -> QualityJudge {
        let endpoint = ClassifierEndpointConfig {
            enabled: true,
            model: "jev-latest".into(),
            base_url: base_url.to_owned(),
            api_key: Some("test-key".into()),
            path: Some("/evaluate".into()),
            timeout_ms: 2000,
            extra: Default::default(),
        };
        QualityJudge::new(&endpoint, "test-key".into())
    }

    /// Mock Jev returning a `score`-question answer with only `probabilities`
    /// (the Gateway contract), keyed by 0-4 level index.
    async fn spawn_score_mock(body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let mut data = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if data.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(response.as_bytes()).await;
        });
        format!("http://{}", addr)
    }

    /// `probabilities` are keyed by 0-4 level index, so the weighted mean is
    /// ALWAYS on the 0-4 scale and must always be divided by 4. Guessing the
    /// scale with `if raw > 1.0` silently leaves every raw score in 0..=1.0
    /// un-normalized, which is exactly the range that means "bad response".
    #[tokio::test]
    async fn level_one_probabilities_normalize_to_the_bottom_of_the_scale() {
        let base = spawn_score_mock(r#"{"answers":{"quality":{"probabilities":{"1":1.0}}}}"#).await;
        // Level 1 == "Major errors, missing most required concepts" => 1/4.
        assert_eq!(judge_for(&base).score("p", "r").await, Some(0.25));
    }

    #[tokio::test]
    async fn level_one_dominant_mixture_normalizes_to_the_bottom_of_the_scale() {
        let base =
            spawn_score_mock(r#"{"answers":{"quality":{"probabilities":{"1":0.8,"0":0.2}}}}"#)
                .await;
        // 0.8*1 + 0.2*0 = 0.8 on the 0-4 scale => 0.2 normalized.
        assert_eq!(judge_for(&base).score("p", "r").await, Some(0.2));
    }

    #[tokio::test]
    async fn invalid_levels_do_not_turn_into_a_quality_verdict() {
        let base =
            spawn_score_mock(r#"{"answers":{"quality":{"probabilities":{"4":0.5,"NaN":0.5}}}}"#)
                .await;
        assert_eq!(judge_for(&base).score("p", "r").await, None);
    }

    /// The levels that already exceed 1.0 were normalized correctly; guard
    /// against a regression in the other direction.
    #[tokio::test]
    async fn higher_levels_still_normalize_by_four() {
        for (body, expected) in [
            (
                r#"{"answers":{"quality":{"probabilities":{"4":1.0}}}}"#,
                1.0,
            ),
            (
                r#"{"answers":{"quality":{"probabilities":{"3":1.0}}}}"#,
                0.75,
            ),
            (
                r#"{"answers":{"quality":{"probabilities":{"2":1.0}}}}"#,
                0.5,
            ),
            (
                r#"{"answers":{"quality":{"probabilities":{"0":1.0}}}}"#,
                0.0,
            ),
        ] {
            let base = spawn_score_mock(body).await;
            assert_eq!(judge_for(&base).score("p", "r").await, Some(expected));
        }
    }
}
