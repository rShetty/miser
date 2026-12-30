//! HTTP transport shared by all Jev evaluations.

use std::{sync::LazyLock, time::Duration};

use miser_types::ClassifierEndpointConfig;
use reqwest::{StatusCode, header::CONTENT_TYPE};
use serde_json::Value;

use crate::{ClassifierError, strip_code_fence};

const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Resolve a relative endpoint path or an explicit absolute URL.
pub fn endpoint_url(endpoint: &ClassifierEndpointConfig) -> String {
    let path = endpoint
        .path
        .as_deref()
        .filter(|path| !path.is_empty())
        .unwrap_or("/evaluate");
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_owned();
    }
    let base = endpoint.base_url.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

pub struct Reply {
    pub status: Option<StatusCode>,
    pub payload: Result<Value, Failure>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    Timeout,
    Transport,
    HttpError,
    InvalidResponse,
    ResponseLimit,
}

impl Failure {
    pub fn label(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::HttpError => "http_error",
            Self::InvalidResponse => "invalid_response",
            Self::ResponseLimit => "response_limit",
        }
    }

    pub(crate) fn classifier_error(&self) -> ClassifierError {
        match self {
            Self::InvalidResponse => ClassifierError::Format,
            failure => {
                ClassifierError::Backend(format!("Jev evaluation failed: {}", failure.label()))
            }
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

/// Do not replay evaluation inputs or credentials to an unconfigured endpoint.
pub async fn send(url: &str, api_key: &str, timeout_ms: u64, body: Vec<u8>) -> Reply {
    static CLIENT: LazyLock<Result<reqwest::Client, Failure>> = LazyLock::new(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Failure::from_request_error)
    });
    let client = match &*CLIENT {
        Ok(client) => client,
        Err(failure) => {
            return Reply {
                status: None,
                payload: Err(*failure),
            };
        }
    };
    let mut response = match client
        .post(url)
        .timeout(Duration::from_millis(timeout_ms))
        .header(CONTENT_TYPE, "application/json")
        .bearer_auth(api_key)
        .body(body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return Reply {
                status: None,
                payload: Err(Failure::from_request_error(error)),
            };
        }
    };
    let status = Some(response.status());
    // Even a rejection can carry billed usage; retain any readable body.
    Reply {
        status,
        payload: read_payload(&mut response).await,
    }
}

async fn read_payload(response: &mut reqwest::Response) -> Result<Value, Failure> {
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
        return parse_payload(&first);
    };
    let mut bytes = first.to_vec();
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
            None => return parse_payload(&bytes),
        }
    }
}

fn parse_payload(bytes: &[u8]) -> Result<Value, Failure> {
    serde_json::from_slice(bytes)
        .or_else(|_| serde_json::from_str(strip_code_fence(&String::from_utf8_lossy(bytes)).trim()))
        .map_err(|_| Failure::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn padded_json(total: usize) -> Vec<u8> {
        // {"pad":"..."} is 10 bytes of framing around the padding.
        format!("{{\"pad\":\"{}\"}}", "x".repeat(total - 10)).into_bytes()
    }

    fn response(chunks: Vec<Vec<u8>>) -> reqwest::Response {
        // A streamed body has no known content-length, which is how the
        // chunk-boundary checks are reached in production.
        let stream = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(Ok::<Vec<u8>, std::io::Error>)
                .collect::<Vec<_>>(),
        );
        let built = http::Response::builder()
            .status(200)
            .body(reqwest::Body::wrap_stream(stream))
            .expect("valid response");
        reqwest::Response::from(built)
    }

    fn sized_response(body: Vec<u8>) -> reqwest::Response {
        // A sized body reports its length as the content-length, exercising
        // the advertised-length check before any chunk is read.
        let built = http::Response::builder()
            .status(200)
            .body(body)
            .expect("valid response");
        reqwest::Response::from(built)
    }

    fn read(chunks: Vec<Vec<u8>>) -> Result<Value, Failure> {
        let mut response = response(chunks);
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(read_payload(&mut response))
    }

    fn read_sized(body: Vec<u8>) -> Result<Value, Failure> {
        let mut response = sized_response(body);
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(read_payload(&mut response))
    }

    #[test]
    fn failure_labels_are_exact() {
        // Verify #260: replacing the whole label match with "" or "xyzzy"
        // survived because nothing asserted the metered outcome strings.
        assert_eq!(Failure::Timeout.label(), "timeout");
        assert_eq!(Failure::Transport.label(), "transport");
        assert_eq!(Failure::HttpError.label(), "http_error");
        assert_eq!(Failure::InvalidResponse.label(), "invalid_response");
        assert_eq!(Failure::ResponseLimit.label(), "response_limit");
        // The label is what operators see in the backend error.
        assert!(matches!(
            Failure::ResponseLimit.classifier_error(),
            ClassifierError::Backend(message) if message.contains("response_limit")
        ));
    }

    #[test]
    fn payload_at_exactly_the_limit_is_accepted() {
        // Kills `64 * 1024` -> `64 + 1024`, and the `>` -> `>=`/`==`
        // mutants on both the content-length check and the first-chunk
        // check: a body of exactly MAX_RESPONSE_BYTES is legitimate.
        let body = padded_json(MAX_RESPONSE_BYTES);
        assert_eq!(body.len(), 65_536);
        let value = read_sized(body.clone()).expect("exactly-at-limit advertised length");
        assert_eq!(value["pad"].as_str().unwrap().len(), 65_536 - 10);
        read(vec![body]).expect("exactly-at-limit payload without content-length");
    }

    #[test]
    fn advertised_length_over_the_limit_is_rejected() {
        let err = read_sized(padded_json(MAX_RESPONSE_BYTES + 1))
            .expect_err("advertised length one over the limit");
        assert_eq!(err, Failure::ResponseLimit);
    }

    #[test]
    fn single_chunk_over_the_limit_is_rejected() {
        // Kills the first-chunk `>` -> `==` mutant, which would wave a
        // MAX+1 chunk through to the parser.
        let err = read(vec![padded_json(MAX_RESPONSE_BYTES + 1)])
            .expect_err("single chunk one over the limit");
        assert_eq!(err, Failure::ResponseLimit);
    }

    #[test]
    fn multi_chunk_payload_boundaries_are_exact() {
        // The accumulating loop: a second chunk that lands the total
        // exactly on the limit is accepted (kills `>` -> `==`), and one
        // byte more is rejected (kills `>` -> `<` and `>` -> `==`).
        let body = padded_json(MAX_RESPONSE_BYTES);
        let (first, rest) = body.split_at(40_000);
        let value = read(vec![first.to_vec(), rest.to_vec()])
            .expect("two chunks totalling exactly the limit");
        assert_eq!(value["pad"].as_str().unwrap().len(), 65_536 - 10);

        let body = padded_json(MAX_RESPONSE_BYTES + 1);
        let (first, rest) = body.split_at(40_000);
        let err = read(vec![first.to_vec(), rest.to_vec()])
            .expect_err("two chunks totalling one over the limit");
        assert_eq!(err, Failure::ResponseLimit);
    }
}
