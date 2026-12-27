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
