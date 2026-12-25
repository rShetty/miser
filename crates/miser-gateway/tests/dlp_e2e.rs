//! Process-level DLP end-to-end harness.
//!
//! Starts the real gateway binary against a mock OpenAI upstream and a mock
//! Sentiel ingestion endpoint, then drives input, output, streaming (SSE split
//! across frames), per-key policy, hot policy updates, and async audit events
//! over real TCP. This is the proof that the pieces fit together outside the
//! router unit tests.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header::CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::unfold;
use serde_json::{Value, json};
use tokio::net::TcpListener;

const ADMIN: &str = "e2e-admin-secret";

fn sample_email() -> String {
    ["alice", "@", "example.com"].concat()
}

fn sample_ssn() -> String {
    ["123", "-", "45-6789"].concat()
}

fn sse_frames(chunks: &[String]) -> VecDeque<Bytes> {
    let mut frames = VecDeque::new();
    for (index, content) in chunks.iter().enumerate() {
        let frame = json!({
            "id": "chatcmpl-e2e",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {"content": content},
                "finish_reason": if index + 1 == chunks.len() { json!("stop") } else { Value::Null }
            }]
        });
        frames.push_back(Bytes::from(format!(
            "data: {}\n\n",
            serde_json::to_string(&frame).unwrap()
        )));
    }
    frames.push_back(Bytes::from("data: [DONE]\n\n"));
    frames
}

async fn upstream_chat(
    State(state): State<Arc<UpstreamState>>,
    Json(body): Json<Value>,
) -> Response {
    state.requests.lock().await.push(body.clone());
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let user = body["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find_map(|message| message["content"].as_str())
        })
        .unwrap_or_default()
        .to_string();
    if stream {
        let chunks: Vec<String> = if user.contains("STREAM_SSN") {
            vec!["my ssn is 123-".to_string(), "45-6789".to_string()]
        } else if user.contains("STREAM_EMAIL") {
            vec!["contact alice@exa".to_string(), "mple.com now".to_string()]
        } else {
            vec!["Hello".to_string(), " world".to_string()]
        };
        let frames = sse_frames(&chunks);
        let stream = unfold((frames, true), |(mut frames, first)| async move {
            if !first {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let frame = frames.pop_front()?;
            Some((Ok::<_, std::io::Error>(frame), (frames, false)))
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .expect("stream response");
    }
    let content = if user.contains("OUTPUT_EMAIL") {
        format!("reply {}", sample_email())
    } else if user.contains("OUTPUT_SSN") {
        format!("the ssn is {}", sample_ssn())
    } else {
        "ok".to_string()
    };
    Json(json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion",
        "model": "mock/model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
    }))
    .into_response()
}

#[derive(Default)]
struct UpstreamState {
    requests: tokio::sync::Mutex<Vec<Value>>,
}

#[derive(Default)]
struct SentielState {
    events: tokio::sync::Mutex<Vec<(HeaderMap, Value)>>,
}

async fn sentiel_ingest(
    State(state): State<Arc<SentielState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.events.lock().await.push((headers, body));
    Json(json!({"id": "e2e-event"}))
}

struct ChildGuard(tokio::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

async fn spawn_server(app: Router, addr: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(addr).await.expect("bind mock server");
    let address = listener.local_addr().expect("mock local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (address, handle)
}

async fn create_key(client: &reqwest::Client, base: &str, policy: Option<&str>) -> String {
    let mut body = json!({"owner": "e2e", "client": "e2e"});
    if let Some(policy) = policy {
        body["dlp_policy"] = json!(policy);
    }
    let response = client
        .post(format!("{base}/admin/keys"))
        .bearer_auth(ADMIN)
        .json(&body)
        .send()
        .await
        .expect("create key request");
    let status = response.status();
    let value: Value = response.json().await.expect("create key json");
    assert_eq!(status, StatusCode::OK, "create key failed: {value}");
    value["key"].as_str().expect("raw key").to_string()
}

async fn chat(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    prompt: &str,
    stream: bool,
) -> reqwest::Response {
    let body = json!({
        "model": "auto",
        "stream": stream,
        "max_tokens": 32,
        "messages": [{"role": "user", "content": prompt}]
    });
    client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
        .expect("chat request")
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn dlp_end_to_end_with_streaming_and_sentiel() {
    let upstream_state = Arc::new(UpstreamState::default());
    let upstream_app = Router::new()
        .route("/chat/completions", post(upstream_chat))
        .with_state(Arc::clone(&upstream_state));
    let (upstream_addr, upstream_handle) =
        spawn_server(upstream_app, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await;

    let sentiel_state = Arc::new(SentielState::default());
    let sentiel_app = Router::new()
        .route("/api/events", post(sentiel_ingest))
        .with_state(Arc::clone(&sentiel_state));
    let (sentiel_addr, sentiel_handle) =
        spawn_server(sentiel_app, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await;

    let free = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .expect("reserve gateway port");
    let gateway_port = free.local_addr().unwrap().port();
    drop(free);
    let loopback = Ipv4Addr::LOCALHOST.to_string();
    let gateway_base = format!("http://{loopback}:{gateway_port}");

    let dir = std::env::temp_dir().join(format!(
        "miser_dlp_e2e_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create e2e dir");
    let config_path = dir.join("miser.toml");
    let config = format!(
        r#"
host = "{loopback}"
port = {gateway_port}

[classifier]
mode = "heuristic"

[quality]
enabled = false

[provider]
base_url = "http://{upstream_addr}"
api_key = "test-key"

[routing]
mode = "fixed"

[cache]
enabled = false
semantic_enabled = false

[session]
enabled = false

[tiers.trivial]
model = "mock/model"
[tiers.simple]
model = "mock/model"
[tiers.standard]
model = "mock/model"
[tiers.hard]
model = "mock/model"
[tiers.reasoning]
model = "mock/model"

[dlp]
mode = "enforce"
default_policy = "standard"
max_scan_bytes = 1048576

[dlp.policies.standard]
direction = "both"
on_match = "redact"
[dlp.policies.standard.rules]
email = {{ action = "redact", severity = "medium" }}
ssn = {{ action = "block", severity = "critical" }}

[dlp.policies.strict]
direction = "both"
on_match = "block"
[dlp.policies.strict.rules]
email = {{ action = "block", severity = "high" }}
ssn = {{ action = "block", severity = "critical" }}

[dlp.sentiel]
enabled = true
url = "http://{sentiel_addr}"
token_env = "E2E_SENTIEL_TOKEN_UNSET"
token = "ingest-secret"
timeout_ms = 1000
queue_capacity = 128
"#
    );
    std::fs::write(&config_path, config).expect("write gateway config");
    let log_path = dir.join("gateway.log");
    let log = std::fs::File::create(&log_path).expect("create gateway log");

    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_miser-gateway"))
        .arg("--config")
        .arg(&config_path)
        .env("MISER_ADMIN_KEY", ADMIN)
        .env("MISER_KEYS_FILE", dir.join("keys.json"))
        .env("MISER_USAGE_FILE", dir.join("usage.jsonl"))
        .env("MISER_AUDIT_FILE", dir.join("audit.jsonl"))
        .env("OPENROUTER_API_KEY", "test-key")
        .env("RUST_LOG", "warn")
        .stdout(Stdio::from(log.try_clone().expect("clone log")))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn gateway binary");
    let mut gateway = ChildGuard(child);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("http client");
    let health = format!("{gateway_base}/health/live");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(response) = client.get(&health).send().await {
            if response.status().is_success() {
                break;
            }
        }
        if let Ok(Some(status)) = gateway.0.try_wait() {
            panic!(
                "gateway exited early with {status}; log:\n{}",
                std::fs::read_to_string(&log_path).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < deadline,
            "gateway did not become healthy; log:\n{}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let standard = create_key(&client, &gateway_base, Some("standard")).await;
    let strict = create_key(&client, &gateway_base, Some("strict")).await;
    let email = sample_email();
    let ssn = sample_ssn();

    // 1. Input block happens before any upstream call.
    let response = chat(
        &client,
        &gateway_base,
        &standard,
        &format!("plain {ssn}"),
        false,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "x-miser-dlp"), Some("blocked"));
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked"), "{body}");
    assert!(!body.contains(&ssn), "raw SSN leaked: {body}");
    assert_eq!(upstream_state.requests.lock().await.len(), 0);

    // 2. Input redaction reaches upstream sanitized.
    let prompt = format!("please contact {email}");
    let response = chat(&client, &gateway_base, &standard, &prompt, false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let _ = response.text().await.unwrap();
    {
        let requests = upstream_state.requests.lock().await;
        let sent = requests.last().expect("upstream request");
        let content = sent["messages"][0]["content"].as_str().unwrap_or_default();
        assert_eq!(content, "please contact [REDACTED:email]");
        assert!(!content.contains(&email));
    }

    // 3. Output redaction on a non-streaming completion.
    let response = chat(&client, &gateway_base, &standard, "OUTPUT_EMAIL", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "reply [REDACTED:email]"
    );
    assert!(!body.to_string().contains(&email));

    // 4. Strict key blocks the same input before upstream.
    let before = upstream_state.requests.lock().await.len();
    let response = chat(
        &client,
        &gateway_base,
        &strict,
        &format!("mail {email}"),
        false,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked"), "{body}");
    assert_eq!(upstream_state.requests.lock().await.len(), before);

    // 5. Streaming output redaction catches an email split across SSE chunks.
    let response = chat(&client, &gateway_base, &standard, "STREAM_EMAIL", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    assert_eq!(header(&response, "content-type"), Some("text/event-stream"));
    let body = response.text().await.unwrap();
    assert!(body.contains("[REDACTED:email]"), "{body}");
    assert!(!body.contains(&email), "raw email leaked in SSE: {body}");
    assert!(body.contains("[DONE]"), "{body}");

    // 6. Streaming output block returns 403 before any SSE bytes are emitted.
    let response = chat(&client, &gateway_base, &standard, "STREAM_SSN", true).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "x-miser-dlp"), Some("blocked"));
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&ssn), "raw SSN leaked: {body}");

    // 7. Strict output policy blocks a streamed email too.
    let response = chat(&client, &gateway_base, &strict, "STREAM_EMAIL", true).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&email), "raw email leaked: {body}");

    // 8. Sentiel receives metadata-only DLP events for input and output phases.
    let deadline = Instant::now() + Duration::from_secs(5);
    let events = loop {
        let events = sentiel_state.events.lock().await.clone();
        let has_input = events.iter().any(|(_, event)| {
            event["data"]["phase"] == "input" && event["data"]["findings"][0]["rule"] == "email"
        });
        let has_output = events.iter().any(|(_, event)| {
            event["data"]["phase"] == "output" && event["data"]["findings"][0]["rule"] == "email"
        });
        if has_input && has_output {
            break events;
        }
        assert!(
            Instant::now() < deadline,
            "expected input and output DLP events, got {events:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    for (headers, event) in &events {
        assert_eq!(
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer ingest-secret")
        );
        assert_eq!(event["source"], "miser");
        assert_eq!(event["event_type"], "llm_cost");
        assert_eq!(event["data"]["kind"], "dlp_finding");
        let serialized = event.to_string();
        assert!(
            !serialized.contains(&email),
            "raw email in event: {serialized}"
        );
        assert!(!serialized.contains(&ssn), "raw SSN in event: {serialized}");
        assert!(
            !serialized.contains("[REDACTED"),
            "placeholder in event: {serialized}"
        );
    }

    // 9. Hot policy update takes effect without a restart.
    let response = client
        .put(format!("{gateway_base}/admin/dlp/policies/custom"))
        .bearer_auth(ADMIN)
        .json(&json!({
            "direction": "input",
            "on_match": "block",
            "rules": {"email": {"action": "block", "severity": "high"}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = client
        .patch(format!("{gateway_base}/admin/dlp"))
        .bearer_auth(ADMIN)
        .json(&json!({"default_policy": "custom"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let custom_key = create_key(&client, &gateway_base, None).await;
    let before = upstream_state.requests.lock().await.len();
    let response = chat(
        &client,
        &gateway_base,
        &custom_key,
        &format!("mail {email}"),
        false,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(upstream_state.requests.lock().await.len(), before);

    // 10. Admin simulate dry-runs the active engine.
    let response = client
        .post(format!("{gateway_base}/admin/dlp/simulate"))
        .bearer_auth(ADMIN)
        .json(&json!({
            "policy": "standard",
            "direction": "input",
            "text": format!("mail {email}")
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let simulated: Value = response.json().await.unwrap();
    assert_eq!(simulated["action"], "redact");
    assert_eq!(simulated["findings"][0]["rule"], "email");
    assert_eq!(simulated["text"], "mail [REDACTED:email]");

    let _ = gateway.0.kill().await;
    let _ = gateway.0.wait().await;
    upstream_handle.abort();
    sentiel_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
