//! Process-level DLP end-to-end harness.
//!
//! Spins up the real `miser-gateway` binary against a mock OpenAI-compatible
//! upstream (including delayed chunked SSE) and a mock Sentiel ingestion
//! endpoint, then drives the DLP matrix over real TCP:
//! all modes (off/monitor/enforce), all actions (block/redact/tag/allow),
//! input and response paths, custom regex rules, per-key policies, streaming
//! output across SSE chunks, cache hits, async Sentiel metadata, hot policy
//! updates, and absence of raw values from logs, metrics, errors, and events.
//!
//! `pdf_ocr_` also covers attachment OCR over a Unix socket. For the real
//! worker case, set both `MISER_TEST_PDF_OCR_PYTHON` (the pinned virtualenv's
//! Python) and `MISER_TEST_PDF_OCR_TESSDATA` (the pinned language data directory).

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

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

const ADMIN: &str = "fixture-admin-key-not-a-real-secret";
const PROPOSER: &str = "fixture-proposer-role-not-a-real-secret";
const APPROVER: &str = "fixture-approver-role-not-a-real-secret";

fn sample_email() -> String {
    ["alice", "@", "example.com"].concat()
}

fn email_prefix() -> &'static str {
    "alice@exa"
}

fn email_suffix() -> &'static str {
    "mple.com"
}

fn sample_ssn() -> String {
    ["123", "-", "45-6789"].concat()
}

fn sample_phone() -> String {
    ["555", "-123", "-4567"].concat()
}

fn sample_custom() -> String {
    ["PROJ", "-123456"].concat()
}

fn sample_entropy() -> String {
    ["Zx9Qm2Lp7Rt4Vw8", "Yb3Nc6Kf1Hj5Sd0Ga"].concat()
}

fn sse_content(body: &str) -> String {
    let mut content = String::new();
    for line in body.lines() {
        let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let value: Value = serde_json::from_str(payload).expect("sse json");
        if let Some(chunk) = value["choices"][0]["delta"]["content"].as_str() {
            content.push_str(chunk);
        }
    }
    content
}

fn chunks_to_sse_frames(chunks: &[String]) -> VecDeque<Bytes> {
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

fn tool_frames() -> VecDeque<Bytes> {
    let first = json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "send_email", "arguments": format!("{{\"email\":\"{}", email_prefix())}
            }]}
        }]
    });
    let second = json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "function": {"arguments": format!("{}\"}}", email_suffix())}
            }]},
            "finish_reason": "tool_calls"
        }]
    });
    let mut frames = VecDeque::new();
    frames.push_back(Bytes::from(format!("data: {first}\n\n")));
    frames.push_back(Bytes::from(format!("data: {second}\n\n")));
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
        let bounded = user == "STREAM_BOUNDED";
        let frames = if bounded {
            chunks_to_sse_frames(&[
                "safe prefix! ".into(),
                "audit".into(),
                "marker done! ".into(),
            ])
        } else if user.contains("STREAM_PERSON") {
            chunks_to_sse_frames(&["🌿 ask vela ".into(), "fernvale later".into()])
        } else if user.contains("STREAM_TOOL") {
            tool_frames()
        } else if user.contains("STREAM_SSN") {
            chunks_to_sse_frames(&["my ssn is 123-".to_string(), "45-6789".to_string()])
        } else if user.contains("STREAM_EMAIL") {
            chunks_to_sse_frames(&[
                format!("contact {}", email_prefix()),
                format!("{} now", email_suffix()),
            ])
        } else if user.contains("STREAM_PHONE") {
            chunks_to_sse_frames(&["call 555-123-".to_string(), "4567".to_string()])
        } else if user.contains("STREAM_CUSTOM") {
            chunks_to_sse_frames(&["code PROJ-12".to_string(), "3456".to_string()])
        } else {
            chunks_to_sse_frames(&["Hello".to_string(), " world".to_string()])
        };
        let stream = unfold(
            (frames, 0, state),
            move |(mut frames, index, state)| async move {
                let frame = frames.pop_front()?;
                if bounded && index == 1 {
                    state.release_stream.notified().await;
                } else if !bounded && index > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Some((Ok::<_, std::io::Error>(frame), (frames, index + 1, state)))
            },
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .expect("stream response");
    }
    let tool_argument = if let Some(text) = user.strip_prefix("VAULT_TOOL ") {
        Some(text.to_owned())
    } else if user == "VAULT_REPLAY" {
        state
            .requests
            .lock()
            .await
            .iter()
            .rev()
            .find_map(|request| {
                request["messages"][0]["content"]
                    .as_str()?
                    .strip_prefix("VAULT_TOOL ")
                    .map(str::to_owned)
            })
    } else {
        None
    };
    if let Some(tool_argument) = tool_argument {
        return Json(
            json!({"choices": [{"index":0, "message": {"role":"assistant", "tool_calls":[{
                "id":"fixture-call", "type":"function", "function":{
                    "name":"send_email", "arguments":json!({"email":tool_argument}).to_string()
                }
            }]}}]}),
        )
        .into_response();
    }
    let content = if user.contains("OUTPUT_EMAIL") || user.contains("CACHE_EMAIL") {
        format!("reply {}", sample_email())
    } else if user.contains("OUTPUT_PERSON") {
        "🌿 ask vela fernvale later".into()
    } else if user.contains("OUTPUT_SSN") {
        format!("the ssn is {}", sample_ssn())
    } else if user.contains("OUTPUT_PHONE") {
        format!("call {}", sample_phone())
    } else if user.contains("OUTPUT_CUSTOM") {
        format!("code {}", sample_custom())
    } else if user.contains("OUTPUT_ENTROPY") {
        format!("key {}", sample_entropy())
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
    release_stream: tokio::sync::Notify,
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

struct Harness {
    base: String,
    client: reqwest::Client,
    upstream: Arc<UpstreamState>,
    sentiel: Arc<SentielState>,
    dir: PathBuf,
    log_path: PathBuf,
    child: ChildGuard,
    upstream_handle: tokio::task::JoinHandle<()>,
    sentiel_handle: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with_approval(false).await
    }

    async fn start_with_approval(approval: bool) -> Self {
        Self::start_configured(approval, None).await
    }

    async fn start_configured(approval: bool, nlp_socket: Option<&Path>) -> Self {
        Self::start_with_pdf(approval, nlp_socket, None).await
    }

    async fn start_with_pdf(approval: bool, nlp_socket: Option<&Path>, pdf: Option<&Path>) -> Self {
        Self::start_with_workers(approval, nlp_socket, pdf, None).await
    }

    async fn start_with_workers(
        approval: bool,
        nlp_socket: Option<&Path>,
        pdf: Option<&Path>,
        pdf_ocr_socket: Option<&Path>,
    ) -> Self {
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

        let loopback = Ipv4Addr::LOCALHOST.to_string();

        // Concurrent tests can observe the same system-clock tick. Each
        // process needs private config, credentials, and readiness logs.
        let dir = std::env::temp_dir().join(format!("miser_dlp_e2e_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).expect("create isolated e2e dir");
        let config_path = dir.join("miser.toml");
        let config = format!(
            r#"
host = "{loopback}"
port = 0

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
enabled = true
max_entries = 128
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
phone = {{ action = "tag", severity = "low" }}
custom_code = {{ action = "block", severity = "high", pattern = "PROJ-[0-9]{{6}}" }}

[dlp.policies.strict]
direction = "both"
on_match = "block"
[dlp.policies.strict.rules]
email = {{ action = "block", severity = "high" }}
ssn = {{ action = "block", severity = "critical" }}
custom_code = {{ action = "block", severity = "high", pattern = "PROJ-[0-9]{{6}}" }}

[dlp.policies.allow_only]
direction = "both"
on_match = "allow"
[dlp.policies.allow_only.rules]
email = {{ action = "allow", severity = "low" }}

 [dlp.policies.output_only]
direction = "output"
on_match = "redact"
[dlp.policies.output_only.rules]
email = {{ action = "redact", severity = "medium" }}

[dlp.policies.phase3]
direction = "both"
on_match = "redact"
allowlist = ["^support@example\\.com$"]
[dlp.policies.phase3.rules]
email = {{ action = "redact", severity = "medium" }}
entropy_secret = {{ action = "block", severity = "high" }}

[dlp.sentiel]
enabled = true
url = "http://{sentiel_addr}"
token_env = "E2E_SENTIEL_TOKEN_UNSET"
token = "ingest-secret"
timeout_ms = 1000
queue_capacity = 256
"#
        );
        std::fs::write(&config_path, config).expect("write gateway config");
        let log_path = dir.join("gateway.log");
        let log = std::fs::File::create(&log_path).expect("create gateway log");

        let executable = std::env::var_os("MISER_E2E_GATEWAY_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_miser-gateway").into());
        let mut command = tokio::process::Command::new(executable);
        command
            .env_remove("MISER_DLP_PROPOSER_TOKEN")
            .env_remove("MISER_DLP_APPROVER_TOKEN")
            .env_remove("MISER_DLP_SIGNING_SEED")
            .env_remove("MISER_DLP_NLP_SOCKET")
            .env_remove("MISER_DLP_PDF_WORKER")
            .env_remove("MISER_DLP_PDF_OCR_SOCKET");
        if let Some(worker) = pdf {
            command.env("MISER_DLP_PDF_WORKER", worker);
        }
        if let Some(socket) = pdf_ocr_socket {
            command.env("MISER_DLP_PDF_OCR_SOCKET", socket);
        }
        if let Some(socket) = nlp_socket {
            command.env("MISER_DLP_NLP_SOCKET", socket);
        }
        if approval {
            use base64::Engine as _;
            command
                .env("MISER_DLP_PROPOSER_TOKEN", PROPOSER)
                .env("MISER_DLP_APPROVER_TOKEN", APPROVER)
                .env(
                    "MISER_DLP_SIGNING_SEED",
                    base64::engine::general_purpose::STANDARD.encode([17u8; 32]),
                );
        }
        let child = command
            .arg("--config")
            .arg(&config_path)
            .env("MISER_ADMIN_KEY", ADMIN)
            .env("MISER_KEYS_FILE", dir.join("keys.json"))
            .env("MISER_USAGE_FILE", dir.join("usage.jsonl"))
            .env("MISER_AUDIT_FILE", dir.join("audit.jsonl"))
            .env("OPENROUTER_API_KEY", "test-key")
            .env("RUST_LOG", "info")
            .env_remove("RUST_LOG_FORMAT")
            .env("NO_COLOR", "1")
            .stdout(Stdio::from(log.try_clone().expect("clone log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn gateway binary");
        let mut child = ChildGuard(child);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("http client");
        // Let the child bind an ephemeral port. Reserving and then dropping a
        // parent listener leaves a race with the other harness or OS clients.
        let deadline = Instant::now() + Duration::from_secs(15);
        let base = loop {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            let address = log.lines().find_map(|line| {
                let (_, fields) = line.split_once("miser gateway listening")?;
                let raw = fields
                    .split_whitespace()
                    .find_map(|word| word.strip_prefix("address="))?;
                raw.parse::<SocketAddr>().ok()
            });
            if let Some(address) = address {
                let base = format!("http://{address}");
                if let Ok(response) = client
                    .get(format!("{base}/health/live"))
                    .timeout(Duration::from_millis(500))
                    .send()
                    .await
                {
                    if response.status().is_success() {
                        break base;
                    }
                }
            }
            if let Ok(Some(status)) = child.0.try_wait() {
                panic!("gateway exited early with {status}; log:\n{log}");
            }
            assert!(
                Instant::now() < deadline,
                "gateway did not become healthy; log:\n{log}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        Self {
            base,
            client,
            upstream: upstream_state,
            sentiel: sentiel_state,
            dir,
            log_path,
            child,
            upstream_handle,
            sentiel_handle,
        }
    }

    async fn create_key(&self, policy: Option<&str>) -> String {
        self.create_key_record(policy).await["key"]
            .as_str()
            .expect("raw key")
            .to_owned()
    }

    async fn create_key_record(&self, policy: Option<&str>) -> Value {
        let mut body = json!({"owner": "e2e", "client": "e2e"});
        if let Some(policy) = policy {
            body["dlp_policy"] = json!(policy);
        }
        let response = self
            .client
            .post(format!("{}/admin/keys", self.base))
            .bearer_auth(ADMIN)
            .json(&body)
            .send()
            .await
            .expect("create key request");
        let status = response.status();
        let value: Value = response.json().await.expect("create key json");
        assert_eq!(status, StatusCode::OK, "create key failed: {value}");
        value
    }

    async fn chat(&self, key: &str, prompt: &str, stream: bool) -> reqwest::Response {
        let body = json!({
            "model": "auto",
            "stream": stream,
            "max_tokens": 32,
            "messages": [{"role": "user", "content": prompt}]
        });
        self.client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .expect("chat request")
    }

    #[cfg(feature = "pdf-worker")]
    async fn pdf_chat(&self, key: &str, part: &Value) -> reqwest::Response {
        self.pdf_chat_parts(key, std::slice::from_ref(part)).await
    }

    #[cfg(feature = "pdf-worker")]
    async fn pdf_chat_parts(&self, key: &str, parts: &[Value]) -> reqwest::Response {
        let prompt = json!({"type":"text", "text":"Summarize the attached report."});
        let content: Vec<_> = std::iter::once(&prompt).chain(parts).collect();
        let body = json!({"model":"auto", "messages":[{"role":"user", "content":content}]});
        self.client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .expect("PDF chat request")
    }

    async fn set_dlp_policy(&self, name: &str, policy: Value) {
        let (status, body) = self
            .admin_json("PUT", &format!("/admin/dlp/policies/{name}"), policy)
            .await;
        assert_eq!(status, StatusCode::OK, "policy update failed: {body}");
    }

    async fn patch_dlp(&self, body: Value) {
        let response = self
            .client
            .patch(format!("{}/admin/dlp", self.base))
            .bearer_auth(ADMIN)
            .json(&body)
            .send()
            .await
            .expect("patch dlp");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "patch dlp failed: {}",
            response.text().await.unwrap_or_default()
        );
    }

    async fn admin_json(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let url = format!("{}{path}", self.base);
        let request = match method {
            "GET" => self.client.get(url).bearer_auth(ADMIN),
            "POST" => self.client.post(url).bearer_auth(ADMIN).json(&body),
            "PUT" => self.client.put(url).bearer_auth(ADMIN).json(&body),
            other => panic!("unsupported method {other}"),
        };
        let response = request.send().await.expect("admin request");
        let status = response.status();
        let value = response.json::<Value>().await.unwrap_or(Value::Null);
        (status, value)
    }

    async fn upstream_count(&self) -> usize {
        self.upstream.requests.lock().await.len()
    }

    async fn last_upstream_content(&self) -> String {
        let requests = self.upstream.requests.lock().await;
        requests
            .last()
            .and_then(|request| request["messages"][0]["content"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    async fn sentiel_events(&self) -> Vec<(HeaderMap, Value)> {
        self.sentiel.events.lock().await.clone()
    }

    async fn wait_for_sentiel(&self, mut predicate: impl FnMut(&[(HeaderMap, Value)]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let events = self.sentiel_events().await;
            if predicate(&events) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Sentiel events; got {events:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_for_sentiel_stable(&self) {
        let mut last = self.sentiel_events().await.len();
        loop {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let current = self.sentiel_events().await.len();
            if current == last {
                return;
            }
            last = current;
        }
    }

    async fn shutdown(mut self) -> String {
        let _ = self.child.0.kill().await;
        let _ = self.child.0.wait().await;
        self.upstream_handle.abort();
        self.sentiel_handle.abort();
        let log = std::fs::read_to_string(&self.log_path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&self.dir);
        log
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

fn header<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

#[cfg(feature = "pdf-worker")]
const PDF_WORKER: Option<&str> = Some(env!("CARGO_BIN_EXE_miser-pdf-worker"));
#[cfg(not(feature = "pdf-worker"))]
const PDF_WORKER: Option<&str> = None;

fn pdf_worker() -> Option<&'static Path> {
    PDF_WORKER.map(Path::new)
}

#[cfg(feature = "pdf-worker")]
fn pdf_fixture(
    text: &str,
    title: Option<&str>,
    note: Option<&str>,
    pages: usize,
    encrypted: bool,
) -> Vec<u8> {
    save_pdf(pdf_document(text, title, note, pages, encrypted))
}

#[cfg(feature = "pdf-worker")]
fn pdf_document(
    text: &str,
    title: Option<&str>,
    note: Option<&str>,
    pages: usize,
    encrypted: bool,
) -> lopdf::Document {
    use lopdf::{Document, Object, Stream, dictionary, text_string};
    let mut pdf = Document::with_version("1.7");
    let tree = pdf.new_object_id();
    let font = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding"
    });
    let content = pdf.add_object(Stream::new(
        dictionary! {},
        format!("BT /F1 12 Tf ({text}) Tj ET").into_bytes(),
    ));
    let mut kids = Vec::new();
    for _ in 0..pages {
        let mut page = dictionary! { "Type" => "Page", "Parent" => tree, "Contents" => content };
        if let Some(note) = note {
            page.set("Annots", vec![dictionary! {"Type" => "Annot", "Subtype" => "Text", "Contents" => text_string(note),
                "Rect" => vec![0.into(), 0.into(), 100.into(), 100.into()]}.into()]);
        }
        kids.push(Object::Reference(pdf.add_object(page)));
    }
    pdf.objects.insert(
        tree,
        dictionary! {"Type" => "Pages", "Kids" => kids, "Count" => pages as i64,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {"Font" => dictionary! {"F1" => font}}}
        .into(),
    );
    let catalog = pdf.add_object(dictionary! {"Type" => "Catalog", "Pages" => tree});
    pdf.trailer.set("Root", catalog);
    if let Some(title) = title {
        let info = pdf.add_object(dictionary! {"Title" => text_string(title)});
        pdf.trailer.set("Info", info);
    }
    if encrypted {
        // The worker must reject the encryption flag without processing it.
        pdf.trailer.set("Encrypt", Object::Null);
    }
    pdf
}

#[cfg(feature = "pdf-worker")]
fn save_pdf(mut pdf: lopdf::Document) -> Vec<u8> {
    let mut bytes = Vec::new();
    pdf.save_to(&mut bytes).unwrap();
    bytes
}

#[cfg(feature = "pdf-worker")]
#[derive(Clone, Copy, Debug)]
enum PdfSurface {
    Form,
    Widget,
    Outline,
    Alt,
    ActualText,
    Appearance,
    UnreadableAppearance,
}

#[cfg(feature = "pdf-worker")]
fn pdf_structure_fixture(surface: PdfSurface, value: &str) -> Vec<u8> {
    use lopdf::{Object, Stream, dictionary, text_string};

    let mut pdf = pdf_document("Quarterly summary", None, None, 1, false);
    let page = pdf.get_pages()[&1];
    let catalog = pdf.trailer.get(b"Root").unwrap().as_reference().unwrap();
    let bbox = || vec![0.into(), 0.into(), 140.into(), 25.into()];
    match surface {
        PdfSurface::Form => {
            let group = pdf.new_object_id();
            let field = pdf.add_object(dictionary! {
                "FT" => "Tx", "T" => text_string("Fixture field"), "V" => text_string(value), "Parent" => group,
            });
            pdf.objects.insert(
                group,
                dictionary! {
                    "T" => text_string("Group"), "Kids" => vec![Object::Reference(field)],
                }
                .into(),
            );
            pdf.get_dictionary_mut(catalog).unwrap().set(
                "AcroForm",
                dictionary! {
                    "Fields" => vec![Object::Reference(group)],
                },
            );
        }
        PdfSurface::Widget => {
            let widget = pdf.add_object(dictionary! {
                "Type" => "Annot", "Subtype" => "Widget", "Rect" => bbox(), "P" => page,
                "FT" => "Tx", "T" => text_string("Fixture widget"), "V" => text_string(value),
            });
            pdf.get_dictionary_mut(page)
                .unwrap()
                .set("Annots", vec![Object::Reference(widget)]);
            pdf.get_dictionary_mut(catalog).unwrap().set(
                "AcroForm",
                dictionary! {
                    "Fields" => vec![Object::Reference(widget)],
                },
            );
        }
        PdfSurface::Outline => {
            let outline = pdf.new_object_id();
            let bookmark = pdf.add_object(dictionary! {
                "Title" => text_string(value), "Parent" => outline,
                "Dest" => vec![Object::Reference(page), Object::Name(b"Fit".to_vec())],
            });
            pdf.objects.insert(
                outline,
                dictionary! {
                    "Type" => "Outlines", "First" => bookmark, "Last" => bookmark, "Count" => 1,
                }
                .into(),
            );
            pdf.get_dictionary_mut(catalog)
                .unwrap()
                .set("Outlines", outline);
        }
        PdfSurface::Alt | PdfSurface::ActualText => {
            let root = pdf.new_object_id();
            let mut element =
                dictionary! { "Type" => "StructElem", "S" => "Figure", "P" => root, "Pg" => page };
            let key = match surface {
                PdfSurface::Alt => "Alt",
                _ => "ActualText",
            };
            element.set(key, text_string(value));
            let element = pdf.add_object(element);
            pdf.objects.insert(
                root,
                dictionary! { "Type" => "StructTreeRoot", "K" => element }.into(),
            );
            let catalog = pdf.get_dictionary_mut(catalog).unwrap();
            catalog.set("StructTreeRoot", root);
            catalog.set("MarkInfo", dictionary! { "Marked" => true });
        }
        PdfSurface::Appearance | PdfSurface::UnreadableAppearance => {
            let mut appearance =
                dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => bbox() };
            let content = if matches!(surface, PdfSurface::UnreadableAppearance) {
                appearance.set("Resources", dictionary! { "Font" => dictionary! {
                    "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type0", "Encoding" => "Identity-H" },
                } });
                if !value.is_empty() {
                    let info = pdf.add_object(dictionary! { "Title" => text_string(value) });
                    pdf.trailer.set("Info", info);
                }
                b"BT /F1 12 Tf <0001> Tj ET".to_vec()
            } else {
                let font = pdf.add_object(dictionary! {
                    "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
                });
                appearance.set(
                    "Resources",
                    dictionary! { "Font" => dictionary! { "F1" => font } },
                );
                format!("BT /F1 12 Tf 4 6 Td ({value}) Tj ET").into_bytes()
            };
            let appearance = pdf.add_object(Stream::new(appearance, content));
            let stamp = dictionary! {
                "Type" => "Annot", "Subtype" => "Stamp", "Rect" => bbox(),
                "AP" => dictionary! { "N" => appearance },
            };
            pdf.get_dictionary_mut(page)
                .unwrap()
                .set("Annots", vec![Object::Dictionary(stamp)]);
        }
    }
    save_pdf(pdf)
}

#[cfg(feature = "pdf-worker")]
fn pdf_part(bytes: &[u8], data_url: bool) -> Value {
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    json!({"type":"file","file":{"filename":"fixture.pdf","file_data":if data_url {
        format!("data:application/pdf;base64,{data}")
    } else { data }}})
}

#[cfg(feature = "pdf-worker")]
#[tokio::test]
async fn pdf_attachments_enforce_or_observe_without_rewriting() {
    let h = Harness::start_with_pdf(false, None, pdf_worker()).await;
    for (name, policy) in [
        (
            "pdf-block",
            json!({"mode":"enforce","pdf_attachments":true,"rules":{"email":{"action":"block"},"api_key":{"action":"block"},"aadhaar_india":{"action":"block"}}}),
        ),
        (
            "pdf-redact",
            json!({"mode":"enforce","pdf_attachments":true,"rules":{"email":{"action":"redact"}}}),
        ),
        (
            "pdf-monitor",
            json!({"mode":"monitor","pdf_attachments":true,"rules":{"email":{"action":"block"}}}),
        ),
        (
            "pdf-shadow",
            json!({"mode":"enforce","shadow_policies":["pdf-monitor"],"rules":["email"]}),
        ),
    ] {
        h.set_dlp_policy(name, policy).await;
    }
    let block = h.create_key(Some("pdf-block")).await;
    let redact = h.create_key(Some("pdf-redact")).await;
    let monitor = h.create_key(Some("pdf-monitor")).await;
    let shadow = h.create_key(Some("pdf-shadow")).await;
    let off = h.create_key(Some("standard")).await;
    let email = sample_email();
    let clean = pdf_part(
        &pdf_fixture("Quarterly summary", None, None, 1, false),
        true,
    );
    let email_pdf = pdf_part(&pdf_fixture(&email, None, None, 1, false), true);
    let metadata = pdf_part(
        &pdf_fixture("Quarterly summary", Some(&email), None, 1, false),
        false,
    );
    let annotation = pdf_part(
        &pdf_fixture("Quarterly summary", None, Some(&email), 1, false),
        false,
    );
    let credential = ["api_key=", "synthetic_pdf_31c679b43d025ee79"].concat();
    let aadhaar = ["2341", "2341", "2346"].join(" ");
    let labelled_aadhaar = format!("Aadhaar number: {aadhaar}");
    let unlabelled_pdf = pdf_part(&pdf_fixture(&aadhaar, None, None, 1, false), false);
    for part in [
        &email_pdf,
        &metadata,
        &annotation,
        &pdf_part(&pdf_fixture(&credential, None, None, 1, false), false),
        &pdf_part(&pdf_fixture(&labelled_aadhaar, None, None, 1, false), false),
    ] {
        let reply = h.pdf_chat(&block, part).await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
        assert_eq!(header(&reply, "x-miser-dlp"), Some("blocked"));
        let text = reply.text().await.unwrap();
        assert!(
            text.contains("dlp_blocked")
                && !text.contains(&email)
                && !text.contains(&credential)
                && !text.contains(&aadhaar)
        );
    }
    let reply = h.pdf_chat(&redact, &email_pdf).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_pdf_redaction_unsupported"
    );
    assert_eq!(h.upstream_count().await, 0);
    for (key, part, verdict) in [
        (&block, &clean, "clean"),
        (&block, &unlabelled_pdf, "clean"),
        (&monitor, &email_pdf, "tagged"),
        (&shadow, &metadata, "clean"),
        (&off, &email_pdf, "clean"),
    ] {
        let reply = h.pdf_chat(key, part).await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(header(&reply, "x-miser-dlp"), Some(verdict));
        assert_eq!(
            h.upstream.requests.lock().await.last().unwrap()["messages"][0]["content"][1],
            *part
        );
    }
    h.wait_for_sentiel(|events| {
        let found = |rule: &str, suffix: &str, policy: &str| {
            events.iter().any(|(_, e)| {
                e["data"]["policy"] == policy
                    && e["data"]["findings"].as_array().is_some_and(|findings| {
                        findings.iter().any(|f| {
                            f["rule"] == rule
                                && f["field"].as_str().is_some_and(|field| {
                                    field.starts_with("messages[0].content[1].file.pdf.")
                                        && field.ends_with(suffix)
                                })
                        })
                    })
            })
        };
        found("email", "page[0]", "pdf-block")
            && found("email", "metadata[0]", "pdf-block")
            && found("email", "annotation[0]", "pdf-block")
            && found("email", "metadata[0]", "pdf-monitor")
            && found("api_key", "page[0]", "pdf-block")
            && found("aadhaar_india", "page[0]", "pdf-block")
    })
    .await;
    let events = serde_json::to_string(
        &h.sentiel_events()
            .await
            .into_iter()
            .map(|(_, e)| e)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let logs = h.shutdown().await;
    for raw in [&email, &credential, &aadhaar] {
        assert!(!events.contains(raw) && !logs.contains(raw));
    }
}

#[cfg(feature = "pdf-worker")]
#[tokio::test]
async fn pdf_structured_text_enforces_with_clean_equivalents() {
    let h = Harness::start_with_pdf(false, None, pdf_worker()).await;
    h.set_dlp_policy(
        "pdf-structured",
        json!({"mode":"enforce","pdf_attachments":true,"rules":{"email":{"action":"block"}}}),
    )
    .await;
    let key = h.create_key(Some("pdf-structured")).await;
    let email = sample_email();
    for surface in [
        PdfSurface::Form,
        PdfSurface::Widget,
        PdfSurface::Outline,
        PdfSurface::Alt,
        PdfSurface::ActualText,
        PdfSurface::Appearance,
    ] {
        let before = h.upstream_count().await;
        let blocked = pdf_part(&pdf_structure_fixture(surface, &email), false);
        let reply = h.pdf_chat(&key, &blocked).await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{surface:?}");
        assert_eq!(header(&reply, "x-miser-dlp"), Some("blocked"));
        let body = reply.text().await.unwrap();
        assert!(body.contains("dlp_blocked") && !body.contains(&email));
        assert_eq!(h.upstream_count().await, before);

        let clean = pdf_part(&pdf_structure_fixture(surface, "Ordinary project"), false);
        let reply = h.pdf_chat(&key, &clean).await;
        assert_eq!(reply.status(), StatusCode::OK, "{surface:?}");
        assert_eq!(header(&reply, "x-miser-dlp"), Some("clean"));
        let requests = h.upstream.requests.lock().await;
        assert_eq!(requests.len(), before + 1);
        assert_eq!(requests[before]["messages"][0]["content"][1], clean);
    }
    let before = h.upstream_count().await;
    let unknown = pdf_part(
        &pdf_structure_fixture(PdfSurface::UnreadableAppearance, ""),
        false,
    );
    let reply = h.pdf_chat(&key, &unknown).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_pdf_no_text"
    );
    assert_eq!(h.upstream_count().await, before);
    assert!(!h.shutdown().await.contains(&email));
}

#[cfg(feature = "pdf-worker")]
#[tokio::test]
async fn pdf_attachments_fail_closed_on_malformed_unavailable_and_bounded_inputs() {
    let h = Harness::start_with_pdf(false, None, pdf_worker()).await;
    let passed = json!({"pdf_attachments":true,"rules":{"email":{"action":"block"}}});
    h.set_dlp_policy("pdf-required", passed.clone()).await;
    h.set_dlp_policy(
        "pdf-observe",
        json!({"mode":"monitor","pdf_attachments":true,"rules":["email"]}),
    )
    .await;
    let enforce = h.create_key(Some("pdf-required")).await;
    let observe = h.create_key(Some("pdf-observe")).await;
    let malformed = pdf_part(b"%PDF-1.7\n%%EOF\n", false);
    let oversized = pdf_part(&vec![b' '; 512 * 1024 + 1], false);
    for (part, status, code) in [
        (&malformed, 422, "dlp_pdf_malformed"),
        (
            &pdf_part(&pdf_fixture("Synthetic page", None, None, 1, true), false),
            422,
            "dlp_pdf_encrypted",
        ),
        (&oversized, 413, "dlp_pdf_limit_exceeded"),
        (
            &pdf_part(&pdf_fixture("Synthetic page", None, None, 33, false), false),
            413,
            "dlp_pdf_limit_exceeded",
        ),
        (
            &pdf_part(&pdf_fixture("", None, None, 1, false), false),
            422,
            "dlp_pdf_no_text",
        ),
        (
            &json!({"type":"file","file":{"filename":"unavailable.pdf","file_data":"https://example.invalid/report.pdf"}}),
            422,
            "dlp_pdf_unsupported",
        ),
    ] {
        let reply = h.pdf_chat(&enforce, part).await;
        assert_eq!(reply.status().as_u16(), status);
        assert_eq!(header(&reply, "x-miser-dlp"), Some("blocked"));
        assert_eq!(reply.json::<Value>().await.unwrap()["error"]["code"], code);
    }
    assert_eq!(h.upstream_count().await, 0);
    let allowed = h.pdf_chat(&observe, &malformed).await;
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(header(&allowed, "x-miser-dlp"), Some("tagged"));
    h.wait_for_sentiel(|events| {
        events.iter().any(|(_, e)| {
            e["data"]["policy"] == "pdf-observe"
                && e["data"]["findings"][0]["rule"] == "pdf_inspection_failed"
        })
    })
    .await;
    h.shutdown().await;

    let absent = Harness::start().await;
    absent.set_dlp_policy("pdf-required", passed).await;
    let key = absent.create_key(Some("pdf-required")).await;
    let clean = pdf_part(&pdf_fixture("Synthetic page", None, None, 1, false), false);
    let reply = absent.pdf_chat(&key, &clean).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_pdf_unavailable"
    );
    assert_eq!(absent.upstream_count().await, 0);
    absent.shutdown().await;
}

#[cfg(all(unix, feature = "pdf-worker"))]
#[tokio::test]
async fn pdf_attachments_time_out_before_forwarding() {
    use std::os::unix::fs::PermissionsExt;
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let fixture =
        Fixture(std::env::temp_dir().join(format!("pdf-timeout-{}", uuid::Uuid::new_v4())));
    std::fs::write(&fixture.0, "#!/bin/sh\nexec /bin/sleep 12\n").unwrap();
    std::fs::set_permissions(&fixture.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = Harness::start_with_pdf(false, None, Some(&fixture.0)).await;
    h.set_dlp_policy(
        "pdf-required",
        json!({"mode":"enforce", "pdf_attachments":true, "rules":["email"]}),
    )
    .await;
    let key = h.create_key(Some("pdf-required")).await;
    let part = pdf_part(&pdf_fixture("Synthetic page", None, None, 1, false), false);
    let start = Instant::now();
    let reply = h.pdf_chat(&key, &part).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_pdf_unavailable"
    );
    assert!((Duration::from_secs(2)..Duration::from_secs(10)).contains(&start.elapsed()));
    assert_eq!(h.upstream_count().await, 0);
    h.shutdown().await;
}

#[cfg(all(unix, feature = "pdf-worker"))]
mod pdf_ocr_e2e {
    use super::*;
    use std::os::fd::OwnedFd;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::time::timeout;

    const PAGE_PIXELS: u32 = 3_000_000;
    const REQUEST_PIXELS: u32 = 16_000_000;
    const UNAVAILABLE: &str = "dlp_pdf_ocr_unavailable";
    const LIMIT: &str = "dlp_pdf_ocr_limit_exceeded";
    const INCOMPLETE: &str = "dlp_pdf_ocr_incomplete";

    struct SocketPath(PathBuf);

    impl SocketPath {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("ocr-{}.sock", uuid::Uuid::new_v4().simple())))
        }

        fn bind(&self) -> UnixListener {
            UnixListener::bind(&self.0).expect("bind isolated OCR socket")
        }

        async fn gateway(&self) -> Harness {
            Harness::start_with_workers(false, None, pdf_worker(), Some(&self.0)).await
        }
    }

    impl Drop for SocketPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn policy(mode: &str, action: &str) -> Value {
        json!({"mode":mode,"pdf_attachments":true,"pdf_ocr":true,"rules":{"email":{"action":action}}})
    }

    async fn enforcing_key(h: &Harness) -> String {
        h.set_dlp_policy("ocr-required", policy("enforce", "block"))
            .await;
        h.create_key(Some("ocr-required")).await
    }

    async fn blocked(reply: reqwest::Response, status: u16, code: &str) -> String {
        let actual_status = reply.status().as_u16();
        let verdict = header(&reply, "x-miser-dlp").map(str::to_owned);
        let body = reply.text().await.unwrap();
        let actual_code = serde_json::from_str::<Value>(&body).unwrap()["error"]["code"].clone();
        assert_eq!(actual_status, status, "expected {code}, got {actual_code}");
        assert_eq!(verdict.as_deref(), Some("blocked"));
        assert_eq!(actual_code, code);
        body
    }

    async fn forwarded(h: &Harness, key: &str, part: &Value, verdict: &str) -> (String, String) {
        let before = h.upstream_count().await;
        let reply = h.pdf_chat(key, part).await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(header(&reply, "x-miser-dlp"), Some(verdict));
        let request_id = header(&reply, "x-miser-request-id").unwrap().to_owned();
        {
            let requests = h.upstream.requests.lock().await;
            assert_eq!(requests.len(), before + 1);
            assert_eq!(requests[before]["messages"][0]["content"][1], *part);
        }
        (request_id, reply.text().await.unwrap())
    }

    async fn read_request(
        listener: &UnixListener,
        pdf: &[u8],
        pages: u32,
        pixels: u32,
    ) -> UnixStream {
        timeout(Duration::from_secs(8), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read_u32().await.unwrap(), pages);
            assert_eq!(stream.read_u32().await.unwrap(), pixels);
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            assert!(bytes == pdf, "OCR did not receive the original PDF bytes");
            stream
        })
        .await
        .expect("gateway sent an OCR request")
    }

    #[tokio::test]
    async fn preserves_digital_findings_when_appearance_needs_ocr() {
        let socket = SocketPath::new();
        let listener = socket.bind();
        let h = socket.gateway().await;
        let key = enforcing_key(&h).await;
        let email = sample_email();
        let pdf = pdf_structure_fixture(PdfSurface::UnreadableAppearance, &email);
        let part = pdf_part(&pdf, false);
        let server = async {
            let mut stream = read_request(&listener, &pdf, 1, REQUEST_PIXELS).await;
            let clean = json!({"pixels":PAGE_PIXELS,"pages":["Fixture inventory"]});
            stream
                .write_all(clean.to_string().as_bytes())
                .await
                .unwrap();
        };
        let (reply, ()) = tokio::join!(h.pdf_chat(&key, &part), server);
        assert!(!blocked(reply, 403, "dlp_blocked").await.contains(&email));
        assert_eq!(h.upstream_count().await, 0);
        h.shutdown().await;
    }

    #[tokio::test]
    async fn unavailable_and_opt_out() {
        let absent = Harness::start_with_pdf(false, None, pdf_worker()).await;
        let socket = SocketPath::new();
        // The path exists but no process is listening (a stale worker socket).
        drop(socket.bind());
        let stale = socket.gateway().await;
        let clean = pdf_part(&pdf_fixture("Synthetic report", None, None, 1, false), true);
        for h in [absent, stale] {
            let key = enforcing_key(&h).await;
            blocked(h.pdf_chat(&key, &clean).await, 503, UNAVAILABLE).await;
            assert_eq!(h.upstream_count().await, 0);

            h.set_dlp_policy("ocr-observe", policy("monitor", "block"))
                .await;
            let monitor = h.create_key(Some("ocr-observe")).await;
            forwarded(&h, &monitor, &clean, "tagged").await;
            h.wait_for_sentiel(|events| {
                events.iter().any(|(_, e)| {
                    e["data"]["policy"] == "ocr-observe"
                        && e["data"]["mode"] == "monitor"
                        && e["data"]["findings"][0]["rule"] == "pdf_ocr_inspection_failed"
                })
            })
            .await;

            h.set_dlp_policy(
                "text-only",
                json!({"mode":"enforce","pdf_attachments":true,"rules":["email"]}),
            )
            .await;
            let text = h.create_key(Some("text-only")).await;
            forwarded(&h, &text, &clean, "clean").await;
            let pdf_email = pdf_part(&pdf_fixture(&sample_email(), None, None, 1, false), true);
            h.set_dlp_policy(
                "ocr-default-mode",
                json!({"pdf_attachments":true,"pdf_ocr":true,"rules":["email"]}),
            )
            .await;
            let inherits_mode = h.create_key(Some("ocr-default-mode")).await;
            h.patch_dlp(json!({"mode":"off"})).await;
            forwarded(&h, &inherits_mode, &pdf_email, "clean").await;
            h.shutdown().await;
        }
    }

    #[tokio::test]
    async fn worker_errors_and_request_budgets() {
        let socket = SocketPath::new();
        let listener = socket.bind();
        let h = socket.gateway().await;
        let key = enforcing_key(&h).await;
        let pdf = pdf_fixture("Synthetic inventory report", None, None, 1, false);
        let part = pdf_part(&pdf, false);
        for (wire, status, code) in [
            (r#"{"error":"incomplete"}"#, 422, INCOMPLETE),
            (r#"{"error":"limit"}"#, 413, LIMIT),
            (r#"{"error":"unavailable"}"#, 503, UNAVAILABLE),
            (r#"{"pixels":3000000,"pages":[]}"#, 422, INCOMPLETE),
            (r#"{"pixels":3000000,"pages":["truncated"#, 503, UNAVAILABLE),
        ] {
            let server = async {
                let mut stream = read_request(&listener, &pdf, 1, REQUEST_PIXELS).await;
                stream.write_all(wire.as_bytes()).await.unwrap();
            };
            let (reply, ()) = tokio::join!(h.pdf_chat(&key, &part), server);
            blocked(reply, status, code).await;
        }

        let five_pages = pdf_part(
            &pdf_fixture("Synthetic inventory report", None, None, 5, false),
            false,
        );
        blocked(h.pdf_chat(&key, &five_pages).await, 413, LIMIT).await;

        let four_pages = pdf_fixture("Synthetic inventory report", None, None, 4, false);
        let parts = [pdf_part(&four_pages, false), part.clone()];
        let server = async {
            let pages = ["Inventory"; 4];
            let reply = json!({"pixels":4 * PAGE_PIXELS,"pages":pages});
            let mut stream = read_request(&listener, &four_pages, 4, REQUEST_PIXELS).await;
            stream
                .write_all(reply.to_string().as_bytes())
                .await
                .unwrap();
        };
        let (reply, ()) = tokio::join!(h.pdf_chat_parts(&key, &parts), server);
        blocked(reply, 413, LIMIT).await;

        let parts = [part, pdf_part(&pdf, true)];
        let server = async {
            let reply = json!({"pixels":PAGE_PIXELS,"pages":["Fixture inventory"]});
            let mut first = read_request(&listener, &pdf, 1, REQUEST_PIXELS).await;
            first.write_all(reply.to_string().as_bytes()).await.unwrap();
            drop(first);
            let mut second = read_request(&listener, &pdf, 1, REQUEST_PIXELS - PAGE_PIXELS).await;
            second.write_all(br#"{"error":"limit"}"#).await.unwrap();
        };
        let (reply, ()) = tokio::join!(h.pdf_chat_parts(&key, &parts), server);
        blocked(reply, 413, LIMIT).await;
        assert_eq!(h.upstream_count().await, 0);
        h.shutdown().await;
    }

    #[tokio::test]
    async fn busy_and_timeout_do_not_forward_or_hold_text_slots() {
        let socket = SocketPath::new();
        let listener = socket.bind();
        let h = socket.gateway().await;
        let key = enforcing_key(&h).await;
        h.set_dlp_policy(
            "text-only",
            json!({"mode":"enforce","pdf_attachments":true,"rules":{"email":{"action":"block"}}}),
        )
        .await;
        let text = h.create_key(Some("text-only")).await;
        let pdf = pdf_fixture("Synthetic inventory report", None, None, 1, false);
        let part = pdf_part(&pdf, false);
        let start = Instant::now();
        let server = async {
            // Hold the accepted connection open without any reply. The gateway
            // has acquired its one OCR slot and sent the complete request.
            let held = read_request(&listener, &pdf, 1, REQUEST_PIXELS).await;
            let competing = timeout(Duration::from_secs(3), h.pdf_chat(&key, &part))
                .await
                .expect("busy OCR must fail promptly, not wait for the first call");
            blocked(competing, 503, UNAVAILABLE).await;
            let pdf_email = pdf_part(&pdf_fixture(&sample_email(), None, None, 1, false), true);
            blocked(h.pdf_chat(&text, &pdf_email).await, 403, "dlp_blocked").await;
            assert_eq!(h.upstream_count().await, 0);
            forwarded(&h, &text, &part, "clean").await;
            held
        };
        // Keep the peer alive until the HTTP request completes; reading the
        // request already observed the gateway's write half-close, not a timeout.
        let (reply, held) = tokio::join!(
            timeout(Duration::from_secs(8), h.pdf_chat(&key, &part)),
            server,
        );
        blocked(
            reply.expect("stalled OCR hits its deadline"),
            503,
            UNAVAILABLE,
        )
        .await;
        drop(held);
        assert!(
            start.elapsed() >= Duration::from_secs(4),
            "OCR failed before its deadline",
        );
        assert_eq!(h.upstream_count().await, 1);

        let recovered = async {
            let mut stream = read_request(&listener, &pdf, 1, REQUEST_PIXELS).await;
            let reply = json!({"pixels":PAGE_PIXELS,"pages":["Fixture inventory"]});
            stream
                .write_all(reply.to_string().as_bytes())
                .await
                .unwrap();
        };
        tokio::join!(forwarded(&h, &key, &part, "clean"), recovered);
        h.shutdown().await;
    }

    async fn generate_fixture(python: &Path, addon: &Path, name: &str) -> Vec<u8> {
        let output = tokio::process::Command::new(python)
            .arg("-B")
            .arg(addon.join("fixtures.py"))
            .arg(name)
            .kill_on_drop(true)
            .output()
            .await
            .expect("generate synthetic OCR PDF");
        assert!(
            output.status.success(),
            "fixture generation failed: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        output.stdout
    }

    // As with systemd Accept=yes, each child gets the connection on stdin and
    // stdout. Keep native code and OCR data outside the test and gateway processes.
    async fn run_sidecar(
        listener: UnixListener,
        python: PathBuf,
        addon: PathBuf,
        tessdata: PathBuf,
        mut stop: tokio::sync::oneshot::Receiver<()>,
    ) -> String {
        let mut diagnostics = String::new();
        loop {
            let socket = tokio::select! {
                _ = &mut stop => return diagnostics,
                accepted = listener.accept() => accepted.unwrap().0,
            }
            .into_std()
            .unwrap();
            socket.set_nonblocking(false).unwrap();
            let stdout = OwnedFd::from(socket.try_clone().unwrap());
            let stdin = OwnedFd::from(socket);
            let child = tokio::process::Command::new(&python)
                .arg("-B")
                .arg(addon.join("worker.py"))
                .arg(&tessdata)
                .env("OMP_THREAD_LIMIT", "1")
                .env("OMP_NUM_THREADS", "1")
                .stdin(Stdio::from(stdin))
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("start real PDF OCR worker");
            let result = timeout(Duration::from_secs(8), child.wait_with_output())
                .await
                .expect("OCR worker exited")
                .expect("OCR worker status");
            assert!(
                result.status.success(),
                "OCR worker failed with {}",
                result.status,
            );
            diagnostics.push_str(&String::from_utf8_lossy(&result.stderr));
        }
    }

    #[tokio::test]
    async fn real_sidecar() {
        let (python, tessdata) = match (
            std::env::var_os("MISER_TEST_PDF_OCR_PYTHON"),
            std::env::var_os("MISER_TEST_PDF_OCR_TESSDATA"),
        ) {
            (Some(python), Some(tessdata)) => (PathBuf::from(python), PathBuf::from(tessdata)),
            (None, None) => {
                eprintln!(
                    "Skipping real OCR worker: MISER_TEST_PDF_OCR_PYTHON and MISER_TEST_PDF_OCR_TESSDATA are unset"
                );
                return;
            }
            _ => panic!("configure both MISER_TEST_PDF_OCR_PYTHON and MISER_TEST_PDF_OCR_TESSDATA"),
        };
        let addon = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../addons/pdf-ocr");
        let image = pdf_part(
            &generate_fixture(&python, &addon, "image-positive").await,
            true,
        );
        let mixed = pdf_part(
            &generate_fixture(&python, &addon, "mixed-positive").await,
            false,
        );
        let rotated = pdf_part(
            &generate_fixture(&python, &addon, "rotated-positive").await,
            false,
        );
        let clean = pdf_part(
            &generate_fixture(&python, &addon, "image-negative").await,
            true,
        );
        let socket = SocketPath::new();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let sidecar = tokio::spawn(run_sidecar(socket.bind(), python, addon, tessdata, stopped));
        let h = socket.gateway().await;
        let enforce = enforcing_key(&h).await;
        for (name, spec) in [
            ("ocr-monitor", policy("monitor", "block")),
            ("ocr-tag", policy("enforce", "tag")),
            ("ocr-redact", policy("enforce", "redact")),
            ("ocr-shadow", policy("monitor", "block")),
            (
                "text-with-shadow",
                json!({"mode":"enforce","pdf_attachments":true,"pdf_ocr":false,"rules":{"email":{"action":"block"}},"shadow_policies":["ocr-shadow"]}),
            ),
            (
                "text-alone",
                json!({"mode":"enforce","pdf_attachments":true,"pdf_ocr":false,"rules":{"email":{"action":"block"}}}),
            ),
            ("ocr-off", policy("off", "block")),
        ] {
            h.set_dlp_policy(name, spec).await;
        }
        let mut responses = String::new();
        for part in [&image, &mixed, &rotated] {
            responses
                .push_str(&blocked(h.pdf_chat(&enforce, part).await, 403, "dlp_blocked").await);
        }
        let redact = h.create_key(Some("ocr-redact")).await;
        responses.push_str(
            &blocked(
                h.pdf_chat(&redact, &image).await,
                403,
                "dlp_pdf_redaction_unsupported",
            )
            .await,
        );
        let text_with_shadow = h.create_key(Some("text-with-shadow")).await;
        responses.push_str(
            &blocked(
                h.pdf_chat(&text_with_shadow, &image).await,
                422,
                "dlp_pdf_no_text",
            )
            .await,
        );
        assert_eq!(h.upstream_count().await, 0);
        responses.push_str(&forwarded(&h, &enforce, &clean, "clean").await.1);
        let (shadow_request, reply) = forwarded(&h, &text_with_shadow, &mixed, "clean").await;
        responses.push_str(&reply);
        for (name, part, verdict) in [
            ("ocr-monitor", &image, "tagged"),
            ("ocr-tag", &image, "tagged"),
            ("text-alone", &mixed, "clean"),
            ("ocr-off", &image, "clean"),
        ] {
            let key = h.create_key(Some(name)).await;
            responses.push_str(&forwarded(&h, &key, part, verdict).await.1);
        }

        h.wait_for_sentiel(|events| {
            let findings = |name: &'static str| {
                events.iter().map(|(_, e)| &e["data"]).filter(move |e| {
                    e["policy"] == name
                        && e["findings"].as_array().is_some_and(|findings| {
                            findings.iter().any(|f| {
                                f["rule"] == "email"
                                    && f["field"] == "messages[0].content[1].file.pdf.page[0].ocr"
                            })
                        })
                })
            };
            findings("ocr-required")
                .filter(|e| e["verdict"] == "blocked")
                .count()
                >= 3
                && findings("ocr-monitor")
                    .any(|e| e["mode"] == "monitor" && e["verdict"] == "tagged")
                && findings("ocr-shadow")
                    .any(|e| e["enforced"] == false && e["request_id"] == shadow_request)
        })
        .await;
        let events: Vec<_> = h
            .sentiel_events()
            .await
            .into_iter()
            .map(|(_, e)| e)
            .collect();
        assert!(
            !events.iter().any(|e| {
                e["data"]["policy"] == "text-with-shadow"
                    && e["data"]["findings"]
                        .as_array()
                        .is_some_and(|findings| findings.iter().any(|f| f["rule"] == "email"))
            }),
            "OCR-only shadow findings must not be attributed to the text-only primary",
        );
        let events = serde_json::to_string(&events).unwrap();
        let logs = h.shutdown().await;
        stop.send(()).expect("sidecar still serving");
        let worker_logs = sidecar.await.expect("join sidecar");
        for raw in [
            "willow@example.test",
            "river@example.test",
            "robin@example.test",
            "synthetic_demo_6c78b321",
            "synthetic_trial_79d27bc4",
            "synthetic_mail_73f2bc9d",
            "2341 2341 2346",
        ] {
            assert!(
                [&events, &responses, &logs, &worker_logs]
                    .iter()
                    .all(|surface| !surface.contains(raw)),
                "raw OCR value leaked",
            );
        }
    }
}

#[tokio::test]
async fn dlp_full_matrix_end_to_end() {
    let harness = Harness::start().await;
    let standard = harness.create_key(Some("standard")).await;
    let strict = harness.create_key(Some("strict")).await;
    let allow_only = harness.create_key(Some("allow_only")).await;
    let output_only = harness.create_key(Some("output_only")).await;
    let phase3 = harness.create_key(Some("phase3")).await;
    let email = sample_email();
    let ssn = sample_ssn();
    let phone = sample_phone();
    let custom = sample_custom();
    let entropy = sample_entropy();
    let allowed_email = ["support", "@", "example.com"].concat();

    // --- INPUT: enforce block/redact/tag/custom/per-key ---
    let before = harness.upstream_count().await;
    let response = harness
        .chat(&standard, &format!("plain {ssn}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "x-miser-dlp"), Some("blocked"));
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked"), "{body}");
    assert!(!body.contains(&ssn), "raw SSN leaked: {body}");
    assert_eq!(harness.upstream_count().await, before);

    let prompt = format!("please contact {email}");
    let response = harness.chat(&standard, &prompt, false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        "please contact [REDACTED:email]"
    );

    let response = harness
        .chat(&standard, &format!("call {phone}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("tagged"));
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        format!("call {phone}")
    );

    let before = harness.upstream_count().await;
    let response = harness
        .chat(&standard, &format!("ticket {custom}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked"), "{body}");
    assert!(!body.contains(&custom), "custom code leaked: {body}");
    assert_eq!(harness.upstream_count().await, before);

    let before = harness.upstream_count().await;
    let response = harness
        .chat(&strict, &format!("strict {email}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked"), "{body}");
    assert!(!body.contains(&email));
    assert_eq!(harness.upstream_count().await, before);

    let response = harness
        .chat(&allow_only, &format!("allow contact {email}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        format!("allow contact {email}")
    );

    let response = harness
        .chat(&output_only, &format!("output-only contact {email}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("clean"));
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        format!("output-only contact {email}")
    );

    // --- RESPONSE: non-streaming enforce block/redact/tag/allow/custom/per-key ---
    let response = harness.chat(&standard, "OUTPUT_EMAIL", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "reply [REDACTED:email]"
    );
    assert!(!body.to_string().contains(&email));

    let response = harness.chat(&standard, "OUTPUT_SSN", false).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "x-miser-dlp"), Some("blocked"));
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&ssn), "raw SSN leaked: {body}");

    let response = harness.chat(&standard, "OUTPUT_PHONE", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("tagged"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        format!("call {phone}")
    );

    let response = harness.chat(&standard, "OUTPUT_CUSTOM", false).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&custom), "raw custom code leaked: {body}");

    let response = harness.chat(&standard, "OUTPUT_CLEAN", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("clean"));
    let _ = response.text().await.unwrap();

    let response = harness.chat(&strict, "strict OUTPUT_EMAIL", false).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&email));

    let response = harness
        .chat(&output_only, "output-only OUTPUT_EMAIL", false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "reply [REDACTED:email]"
    );
    assert!(!body.to_string().contains(&email));

    let response = harness.chat(&allow_only, "allow OUTPUT_EMAIL", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        format!("reply {email}")
    );

    // --- RESPONSE: streaming output across chunk boundaries ---
    let response = harness.chat(&standard, "STREAM_EMAIL", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    assert_eq!(header(&response, "content-type"), Some("text/event-stream"));
    let body = response.text().await.unwrap();
    assert!(body.contains("[REDACTED:email]"), "{body}");
    assert!(!body.contains(&email), "raw email leaked in SSE: {body}");
    assert!(body.contains("[DONE]"), "{body}");
    assert_eq!(sse_content(&body), "contact [REDACTED:email] now");

    let response = harness.chat(&standard, "STREAM_SSN", true).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "x-miser-dlp"), Some("blocked"));
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&ssn), "raw SSN leaked: {body}");

    let response = harness.chat(&standard, "STREAM_PHONE", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("tagged"));
    let body = response.text().await.unwrap();
    assert_eq!(sse_content(&body), format!("call {phone}"));

    let response = harness.chat(&standard, "STREAM_CUSTOM", true).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&custom));

    let response = harness.chat(&strict, "strict STREAM_EMAIL", true).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&email));

    let response = harness.chat(&standard, "STREAM_TOOL", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let body = response.text().await.unwrap();
    assert!(body.contains("[REDACTED:email]"), "{body}");
    assert!(
        !body.contains(&email),
        "raw email leaked in tool SSE: {body}"
    );

    // --- CACHE: sanitized responses only; cache hits stay sanitized ---
    let before = harness.upstream_count().await;
    let response = harness.chat(&standard, "CACHE_EMAIL", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "reply [REDACTED:email]"
    );
    let response = harness.chat(&standard, "CACHE_EMAIL", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-cache"), Some("hit-exact"));
    let body = response.text().await.unwrap();
    assert!(
        !body.contains(&email),
        "raw email leaked from cache: {body}"
    );
    assert!(body.contains("[REDACTED:email]"), "{body}");
    assert_eq!(harness.upstream_count().await, before + 1);

    // --- PHASE 3: allowlist, entropy detector, admin simulate ---
    let response = harness
        .chat(&phase3, &format!("allowed {allowed_email}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("clean"));
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        format!("allowed {allowed_email}")
    );

    let response = harness
        .chat(&phase3, &format!("blocked {email}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        "blocked [REDACTED:email]"
    );

    let before = harness.upstream_count().await;
    let response = harness
        .chat(&phase3, &format!("key {entropy}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked"), "{body}");
    assert!(!body.contains(&entropy), "raw entropy token leaked: {body}");
    assert_eq!(harness.upstream_count().await, before);

    let response = harness.chat(&phase3, "OUTPUT_ENTROPY", false).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(!body.contains(&entropy), "raw entropy token leaked: {body}");

    let (status, simulated) = harness
        .admin_json(
            "POST",
            "/admin/dlp/simulate",
            json!({
                "policy": "phase3",
                "direction": "input",
                "text": format!("mail {email}")
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{simulated}");
    assert_eq!(simulated["action"], "redact");
    assert_eq!(simulated["findings"][0]["rule"], "email");
    assert_eq!(simulated["text"], "mail [REDACTED:email]");

    let (status, blocked) = harness
        .admin_json(
            "POST",
            "/admin/dlp/simulate",
            json!({
                "policy": "phase3",
                "direction": "input",
                "text": format!("key {entropy}")
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{blocked}");
    assert_eq!(blocked["action"], "block");
    assert!(blocked["text"].is_null());

    // --- SENTIEL: metadata-only events for input and output phases ---
    harness
        .wait_for_sentiel(|events| {
            let has_input = events.iter().any(|(_, event)| {
                event["data"]["phase"] == "input" && event["data"]["findings"][0]["rule"] == "email"
            });
            let has_output = events.iter().any(|(_, event)| {
                event["data"]["phase"] == "output"
                    && event["data"]["findings"][0]["rule"] == "email"
            });
            has_input && has_output
        })
        .await;

    // --- MODES: monitor detects/tags without mutating input or response ---
    harness.patch_dlp(json!({"mode": "monitor"})).await;
    let response = harness
        .chat(&standard, &format!("monitor plain {ssn}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("tagged"));
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        format!("monitor plain {ssn}")
    );

    let response = harness.chat(&standard, "monitor OUTPUT_SSN", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("tagged"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        format!("the ssn is {ssn}")
    );

    let response = harness.chat(&standard, "monitor STREAM_SSN", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("tagged"));
    let body = response.text().await.unwrap();
    assert_eq!(sse_content(&body), format!("my ssn is {ssn}"));

    harness
        .wait_for_sentiel(|events| {
            events
                .iter()
                .any(|(_, event)| event["data"]["verdict"] == "tagged")
        })
        .await;

    // --- MODES: off is a true bypass (no mutation, no header, no new events) ---
    harness.wait_for_sentiel_stable().await;
    let events_before_off = harness.sentiel_events().await.len();
    harness.patch_dlp(json!({"mode": "off"})).await;
    let response = harness
        .chat(&standard, &format!("off plain {ssn}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), None);
    let _ = response.text().await.unwrap();
    assert_eq!(
        harness.last_upstream_content().await,
        format!("off plain {ssn}")
    );

    let response = harness.chat(&standard, "off OUTPUT_SSN", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), None);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        format!("the ssn is {ssn}")
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        harness.sentiel_events().await.len(),
        events_before_off,
        "off mode must not emit findings"
    );

    // --- ADMIN hot policy update over real HTTP ---
    harness.patch_dlp(json!({"mode": "enforce"})).await;
    let (status, updated) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/custom",
            json!({
                "direction": "input",
                "on_match": "block",
                "rules": {"email": {"action": "block", "severity": "high"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let response = harness
        .client
        .patch(format!("{}/admin/dlp", harness.base))
        .bearer_auth(ADMIN)
        .json(&json!({"default_policy": "custom"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let default_key = harness.create_key(None).await;
    let before = harness.upstream_count().await;
    let response = harness
        .chat(&default_key, &format!("mail {email}"), false)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(harness.upstream_count().await, before);

    // --- No raw values in metrics or gateway logs ---
    let metrics = harness
        .client
        .get(format!("{}/metrics", harness.base))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    for forbidden in [&email, &ssn, &phone, &custom, &entropy, &allowed_email] {
        assert!(!metrics.contains(forbidden), "raw value in metrics");
    }

    let events = harness.sentiel_events().await;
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
        for forbidden in [&email, &ssn, &phone, &custom, &entropy, &allowed_email] {
            assert!(
                !serialized.contains(forbidden),
                "raw value in Sentiel event: {serialized}"
            );
        }
        assert!(
            !serialized.contains("[REDACTED"),
            "placeholder in Sentiel event: {serialized}"
        );
    }

    let log = harness.shutdown().await;
    for forbidden in [&email, &ssn, &phone, &custom, &entropy, &allowed_email] {
        assert!(
            !log.contains(forbidden),
            "raw value leaked into gateway log"
        );
    }
}

#[tokio::test]
async fn dlp_v2_routes_shadow_and_local_entities() {
    let harness = Harness::start().await;
    let (status, _) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/shadow",
            json!({
                "mode":"monitor", "direction":"input", "on_match":"block", "rules":["email"]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/staged",
            json!({
                "mode":"enforce", "shadow_policies":["shadow"], "rules":["email"],
                "route":[
                    {"direction":"input", "action":"block", "destinations":["external"]},
                    {"direction":"input", "action":"allow", "destinations":["internal"]},
                    {"direction":"output", "action":"redact"}
                ]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = harness.admin_json("PUT", "/admin/dlp/policies/contextual", json!({
        "mode":"enforce", "experimental_pii":true, "on_match":"redact", "rules":["person_name"]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let staged = harness.create_key(Some("staged")).await;
    let monitor = harness.create_key(Some("shadow")).await;
    let entity = harness.create_key(Some("contextual")).await;
    harness.patch_dlp(json!({"mode":"off"})).await;
    let email = sample_email();
    let prompt = format!("{email} OUTPUT_EMAIL");
    assert_eq!(
        harness.chat(&staged, &prompt, false).await.status(),
        StatusCode::FORBIDDEN
    );
    let observed = harness.chat(&monitor, &prompt, false).await;
    assert_eq!(header(&observed, "x-miser-dlp"), Some("tagged"));
    assert_eq!(harness.last_upstream_content().await, prompt);
    harness
        .patch_dlp(json!({"provider_destination":"internal"}))
        .await;
    let response = harness.chat(&staged, &prompt, false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    assert!(response.text().await.unwrap().contains("[REDACTED:email]"));
    assert_eq!(harness.last_upstream_content().await, prompt);
    harness
        .wait_for_sentiel(|events| {
            events.iter().any(|(_, event)| {
                event["data"]["policy"] == "shadow" && event["data"]["enforced"] == false
            })
        })
        .await;
    let (status, _) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/cache-destination",
            json!({
                "mode":"enforce", "rules":["email"],
                "route":[
                    {"direction":"output", "action":"allow", "destinations":["internal"]},
                    {"direction":"output", "action":"redact", "destinations":["cache"]}
                ]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let cache_key = harness.create_key(Some("cache-destination")).await;
    let fresh = harness
        .chat(&cache_key, "separate OUTPUT_EMAIL", false)
        .await;
    assert!(fresh.text().await.unwrap().contains(&email));
    let cached = harness
        .chat(&cache_key, "separate OUTPUT_EMAIL", false)
        .await;
    assert_eq!(header(&cached, "x-miser-cache"), Some("hit-exact"));
    let cached = cached.text().await.unwrap();
    assert!(cached.contains("[REDACTED:email]") && !cached.contains(&email));
    let response = harness.chat(&entity, "Patient: Avery North", false).await;
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    assert!(
        harness
            .last_upstream_content()
            .await
            .contains("[REDACTED:person_name]")
    );
    let (_, versions) = harness
        .admin_json("GET", "/admin/dlp/versions", Value::Null)
        .await;
    assert!(versions["versions"].as_array().unwrap().iter().any(|v| {
        v["current"] == true
            && v["policy_metadata"]["staged"]["policy_hash"]
                .as_str()
                .is_some()
    }));
    harness.shutdown().await;
}

#[tokio::test]
async fn dlp_large_context_respects_policy_limits_and_scans_the_entire_prompt() {
    const STRICT_LIMIT: usize = 48 * 1024;
    const DEFAULT_LIMIT: usize = 64 * 1024;
    const LARGE_LIMIT: usize = 192 * 1024;
    let harness = Harness::start().await;
    let policy = json!({
        "mode": "enforce", "direction": "input", "experimental_pii": true,
        "on_match": "redact", "rules": ["person_name"]
    });
    for (name, limit) in [
        ("contextual-default", None),
        ("contextual-strict", Some(STRICT_LIMIT)),
        ("contextual-large", Some(LARGE_LIMIT)),
    ] {
        let mut body = policy.clone();
        if let Some(limit) = limit {
            body["max_context_bytes"] = json!(limit);
        }
        let (status, response) = harness
            .admin_json("PUT", &format!("/admin/dlp/policies/{name}"), body)
            .await;
        assert_eq!(status, StatusCode::OK, "policy update failed: {response}");
    }
    for limit in [0, 1_048_577] {
        let mut invalid = policy.clone();
        invalid["max_context_bytes"] = json!(limit);
        let (status, _) = harness
            .admin_json("PUT", "/admin/dlp/policies/contextual-large", invalid)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let default = harness.create_key(Some("contextual-default")).await;
    let strict = harness.create_key(Some("contextual-strict")).await;
    let large = harness.create_key(Some("contextual-large")).await;

    let line = "ordinary review notes and draft text.\n";
    let mut prompt = line.repeat(LARGE_LIMIT.div_ceil(line.len()));
    prompt.truncate(LARGE_LIMIT);
    let clean = harness.chat(&large, &prompt, false).await;
    assert_eq!(clean.status(), StatusCode::OK);
    assert_eq!(header(&clean, "x-miser-dlp"), Some("clean"));
    assert_eq!(harness.last_upstream_content().await, prompt);

    prompt.push('!');
    for (key, text) in [
        (&strict, &prompt[..STRICT_LIMIT + 1]),
        (&default, &prompt[..DEFAULT_LIMIT + 1]),
        (&large, prompt.as_str()),
    ] {
        let denied = harness.chat(key, text, false).await;
        assert_eq!(denied.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            denied.json::<Value>().await.unwrap()["error"]["code"],
            "dlp_scan_limit_exceeded"
        );
    }
    assert_eq!(harness.upstream_count().await, 1);
    prompt.pop();

    // One synthetic entity spans the old 64 KiB boundary; the other is far
    // into the document with more than 16 KiB of ordinary text after it.
    let marker = "\npatient: Alvina Testvale.\n";
    for offset in [DEFAULT_LIMIT - "\npatient: Alvina ".len(), 175 * 1024] {
        prompt.replace_range(offset..offset + marker.len(), marker);
    }
    let redacted = harness.chat(&large, &prompt, false).await;
    assert_eq!(redacted.status(), StatusCode::OK);
    assert_eq!(header(&redacted, "x-miser-dlp"), Some("redacted"));
    assert_eq!(
        harness.last_upstream_content().await,
        prompt.replace("Alvina Testvale", "[REDACTED:person_name]")
    );

    harness
        .patch_dlp(json!({"max_scan_bytes": 128 * 1024}))
        .await;
    let denied = harness.chat(&large, &prompt, false).await;
    assert_eq!(denied.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_scan_limit_exceeded"
    );
    assert_eq!(harness.upstream_count().await, 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "release-mode HTTP latency budget; run separately from concurrent tests"]
async fn dlp_http_load_budget() {
    const SIZES_KIB: [usize; 3] = [64, 256, 1024];
    const P99_LIMIT_MS: [u64; 3] = [75, 150, 300];
    const CLIENTS: usize = 2;
    const SAMPLES_PER_SIZE_PER_CLIENT: usize = 50;
    const INTERVAL: Duration = Duration::from_millis(100);
    const PARAGRAPH: &str = "Project name: Harbor Atlas (project name).\n\
        Exhibit: 314 Sandbox Review Lane.\n\
        This draft compares the runtime and memory cost of two indexing strategies. \
        Use the checklist to validate the new schema on a staging dataset before deployment.\n";
    let h = Harness::start().await;
    h.set_dlp_policy("http-load", json!({
        "mode": "enforce", "direction": "input", "on_match": "redact",
        "experimental_pii": true, "input_overflow_threshold_bytes": 65_536,
        "max_context_bytes": 1_048_576,
        "rules": ["person_name", "postal_address", "email", "ssn", "api_key", "credit_card", "phone", "entropy_secret"]
    })).await;
    let key = h.create_key(Some("http-load")).await;
    let prompts = SIZES_KIB.map(|kib| {
        let bytes = kib * 1024;
        let mut text = PARAGRAPH.repeat(bytes.div_ceil(PARAGRAPH.len()));
        text.truncate(bytes);
        text
    });
    async fn round_trip(h: &Harness, key: &str, text: &str) {
        let reply = h.chat(key, text, false).await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(header(&reply, "x-miser-dlp"), Some("clean"));
        assert_eq!(
            reply.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
            "ok"
        );
    }
    for prompt in &prompts {
        round_trip(&h, &key, prompt).await;
    }

    let start = tokio::time::Instant::now();
    let samples = futures_util::future::join_all((0..CLIENTS).map(|client| {
        let (h, key, prompts) = (&h, &key, &prompts);
        async move {
            let mut timings: [Vec<Duration>; 3] =
                std::array::from_fn(|_| Vec::with_capacity(SAMPLES_PER_SIZE_PER_CLIENT));
            let mut next = start + INTERVAL * client as u32 / CLIENTS as u32;
            for i in 0..SAMPLES_PER_SIZE_PER_CLIENT * SIZES_KIB.len() {
                let idx = (client + i) % SIZES_KIB.len();
                let mut text = prompts[idx].clone();
                // Keep the size exact and force a cache miss for every sample.
                let revision = format!("revision {client}:{i:03}\n");
                text.replace_range(..revision.len(), &revision);
                tokio::time::sleep_until(next).await;
                let sent = tokio::time::Instant::now();
                round_trip(h, key, &text).await;
                timings[idx].push(sent.elapsed());
                next = sent + INTERVAL;
            }
            timings
        }
    }))
    .await;
    let count = CLIENTS * SAMPLES_PER_SIZE_PER_CLIENT * SIZES_KIB.len();
    let rps = count as f64 / start.elapsed().as_secs_f64();
    let forwarded = h.upstream_count().await;
    h.shutdown().await;
    assert_eq!(
        forwarded,
        count + SIZES_KIB.len(),
        "some benchmark requests did not reach the mock upstream"
    );
    println!("http_dlp requests={count} clients={CLIENTS} observed_rps={rps:.1} errors=0");
    for (idx, (&kib, &limit)) in SIZES_KIB.iter().zip(&P99_LIMIT_MS).enumerate() {
        let mut samples: Vec<_> = samples
            .iter()
            .flat_map(|client| client[idx].iter().copied())
            .collect();
        samples.sort_unstable();
        let p50 = samples[(samples.len() * 50).div_ceil(100) - 1];
        let p99 = samples[(samples.len() * 99).div_ceil(100) - 1];
        println!(
            "http_dlp input={kib}KiB p50_ms={:.2} p99_ms={:.2} limit_p99_ms={limit}",
            p50.as_secs_f64() * 1000.0,
            p99.as_secs_f64() * 1000.0
        );
        assert!(
            p99 <= Duration::from_millis(limit),
            "HTTP DLP p99 budget exceeded for {kib} KiB"
        );
    }
    assert!(rps >= 17.0, "HTTP DLP load fell short of 17 requests/sec");
}

#[cfg(unix)]
#[tokio::test]
async fn dlp_overflow_queues_monitoring_and_never_forwards_unchecked_enforcement() {
    use tokio::sync::{Semaphore, mpsc};
    let socket = std::env::temp_dir().join(format!("nlp-overflow-{}.sock", uuid::Uuid::new_v4()));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    struct SocketGuard(PathBuf, tokio::task::JoinHandle<()>);
    impl Drop for SocketGuard {
        fn drop(&mut self) {
            self.1.abort();
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let gate = Arc::new(Semaphore::new(0));
    let (started, mut scans) = mpsc::channel(8);
    let analyzer = Router::new().route("/analyze", post({
        let gate = Arc::clone(&gate);
        move |Json(body): Json<Value>| {
            let gate = Arc::clone(&gate);
            let started = started.clone();
            async move {
                started.send(()).await.unwrap();
                gate.acquire().await.unwrap().forget();
                Json(json!({"fields": vec![Vec::<Value>::new(); body["fields"].as_array().unwrap().len()]}))
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, analyzer).await.unwrap() });
    let _guard = SocketGuard(socket.clone(), server);
    let h = Harness::start_with_pdf(false, Some(&socket), None).await;
    let mut policy = json!({
        "mode": "monitor", "experimental_pii": true, "direction": "input",
        "rules": ["person_name"], "nlp_entities": ["person_name"], "on_match": "redact",
        "input_overflow_threshold_bytes": 65_536, "max_context_bytes": 128 * 1024
    });
    h.set_dlp_policy("overflow-monitor", policy.clone()).await;
    policy["mode"] = json!("enforce");
    h.set_dlp_policy("overflow-enforce", policy.clone()).await;
    policy["input_overflow_threshold_bytes"] = policy["max_context_bytes"].clone();
    let (status, _) = h
        .admin_json("PUT", "/admin/dlp/policies/overflow-invalid", policy)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let monitor = h.create_key(Some("overflow-monitor")).await;
    let enforce = h.create_key(Some("overflow-enforce")).await;
    let prompt = format!("{}\npatient: Alvina Testvale.", " ".repeat(70 * 1024));

    let mut ids = Vec::new();
    for i in 0..4 {
        let text = format!("{prompt}\nsource revision {i}");
        let reply = tokio::time::timeout(Duration::from_secs(2), h.chat(&monitor, &text, false))
            .await
            .expect("monitor response must not wait for the blocked analyzer");
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(header(&reply, "x-miser-dlp"), Some("queued"));
        ids.push(header(&reply, "x-miser-request-id").unwrap().to_owned());
        assert_eq!(h.last_upstream_content().await, text);
    }
    tokio::time::timeout(Duration::from_secs(2), scans.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(h.sentiel_events().await.is_empty());
    let skipped = h.chat(&monitor, &prompt, false).await;
    assert_eq!(skipped.status(), StatusCode::OK);
    assert_eq!(header(&skipped, "x-miser-dlp"), Some("skipped"));
    let busy = h.chat(&enforce, &prompt, false).await;
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        busy.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_scan_unavailable"
    );
    assert_eq!(h.upstream_count().await, 5);

    gate.add_permits(4);
    h.wait_for_sentiel(|events| {
        ids.iter().all(|id| {
            events.iter().any(|(_, event)| {
                let data = &event["data"];
                data["request_id"] == id.as_str()
                    && data["phase"] == "input"
                    && data["verdict"] == "tagged"
                    && data["findings"][0]["rule"] == "person_name"
                    && !event.to_string().contains("Alvina Testvale")
            })
        })
    })
    .await;
    for _ in 0..3 {
        scans.recv().await.unwrap();
    }

    let enforce_reply = async {
        let pending = h.chat(&enforce, &prompt, false);
        tokio::pin!(pending);
        tokio::select! {
            reply = &mut pending => panic!("enforcement returned before scanning: {}", reply.status()),
            Some(()) = scans.recv() => {}
        }
        assert_eq!(h.upstream_count().await, 5);
        gate.add_permits(1);
        pending.await
    }.await;
    assert_eq!(enforce_reply.status(), StatusCode::OK);
    assert_eq!(header(&enforce_reply, "x-miser-dlp"), Some("redacted"));
    assert_eq!(
        h.last_upstream_content().await,
        prompt.replace("Alvina Testvale", "[REDACTED:person_name]")
    );

    // A normalized copy can exceed the contextual budget even though the
    // original text fit. That queued scan must also fail closed.
    gate.add_permits(1);
    let normalized_overflow = format!("{prompt}\u{2060}");
    let denied = h.chat(&enforce, &normalized_overflow, false).await;
    assert_eq!(denied.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_scan_limit_exceeded"
    );
    assert_eq!(h.upstream_count().await, 6);
    h.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn dlp_nlp_batches_labels_and_keeps_enforcement_fail_closed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    const MODEL_ONLY: &str = "vela fernvale";
    const LOCAL_NAME: &str = "Avery North";
    const DOB: &str = "12 May 1987";
    const POLICY: &str = "with-nlp";
    let socket = std::env::temp_dir().join(format!("nlp-{}.sock", uuid::Uuid::new_v4()));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    struct SocketGuard(PathBuf, tokio::task::JoinHandle<()>);
    impl Drop for SocketGuard {
        fn drop(&mut self) {
            self.1.abort();
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let invalid = Arc::new(AtomicBool::new(false));
    let analyzer = Router::new().route(
        "/analyze",
        post({
            let invalid = Arc::clone(&invalid);
            move |Json(body): Json<Value>| {
                let invalid = Arc::clone(&invalid);
                async move {
                    let fields = body["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|field| {
                            let text = field["text"].as_str().unwrap();
                            let entities = field["entities"].as_array().unwrap();
                            let mut spans = Vec::new();
                            for (entity, sample) in [
                                ("person_name", MODEL_ONLY),
                                ("person_name", LOCAL_NAME),
                                ("date_of_birth", DOB),
                            ] {
                                if let Some(start) = text.find(sample) {
                                    assert!(entities.iter().any(|label| label == entity));
                                    let (start, end) = if invalid.load(Ordering::Relaxed) {
                                        (1, text.len() + 1)
                                    } else {
                                        (start, start + sample.len())
                                    };
                                    spans.push(json!({"entity":entity, "start":start, "end":end}));
                                }
                            }
                            spans
                        })
                        .collect::<Vec<_>>();
                    Json(json!({"fields":fields}))
                }
            }
        }),
    );
    let handle = tokio::spawn(async move {
        axum::serve(listener, analyzer).await.unwrap();
    });
    let _socket_guard = SocketGuard(socket.clone(), handle);
    let harness = Harness::start_with_pdf(false, Some(&socket), pdf_worker()).await;
    #[cfg(feature = "pdf-worker")]
    let (pdf_key, birth_pdf) = {
        harness
            .set_dlp_policy(
                "pdf-nlp",
                json!({"mode":"enforce", "direction":"input", "pdf_attachments":true,
            "nlp_entities":["date_of_birth"], "rules":{"date_of_birth":{"action":"block"}}}),
            )
            .await;
        let key = harness.create_key(Some("pdf-nlp")).await;
        let part = pdf_part(
            &pdf_fixture(&format!("Date of birth: {DOB}"), None, None, 1, false),
            true,
        );
        let blocked = harness.pdf_chat(&key, &part).await;
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            blocked.json::<Value>().await.unwrap()["error"]["code"],
            "dlp_blocked"
        );
        assert_eq!(harness.upstream_count().await, 0);
        (key, part)
    };
    let policy_path = format!("/admin/dlp/policies/{POLICY}");
    let mut policy = json!({"direction":"both", "experimental_pii":true,
        "nlp_entities":["person_name", "date_of_birth"],
        "rules":{"person_name":{"action":"redact"}, "date_of_birth":{"action":"redact"}, "ssn":{"action":"block"}}});
    let (status, body) = harness
        .admin_json("PUT", &policy_path, policy.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let key = harness.create_key(Some(POLICY)).await;
    let prompt = "🌿 Patient: Avery North. DOB: 12 May 1987. Also ask vela fernvale. OUTPUT_PERSON";
    let reply = harness.chat(&key, prompt, false).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(header(&reply, "x-miser-dlp"), Some("redacted"));
    let sent = harness.last_upstream_content().await;
    assert!(!sent.contains(LOCAL_NAME) && !sent.contains(MODEL_ONLY));
    assert_eq!(sent.matches("[REDACTED:person_name]").count(), 2);
    assert!(sent.contains("DOB: [REDACTED:date_of_birth]"));
    assert!(!sent.contains(DOB));
    let body: Value = reply.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "🌿 ask [REDACTED:person_name] later"
    );
    let blocked = harness
        .chat(&key, &format!("{MODEL_ONLY}, {}", sample_ssn()), false)
        .await;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let stream = harness.chat(&key, "STREAM_PERSON", true).await;
    assert_eq!(header(&stream, "x-miser-dlp"), Some("redacted"));
    assert_eq!(
        sse_content(&stream.text().await.unwrap()),
        "🌿 ask [REDACTED:person_name] later"
    );

    invalid.store(true, Ordering::Relaxed);
    let upstream_count = harness.upstream_count().await;
    #[cfg(feature = "pdf-worker")]
    {
        let failed_pdf = harness.pdf_chat(&pdf_key, &birth_pdf).await;
        assert_eq!(failed_pdf.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            failed_pdf.json::<Value>().await.unwrap()["error"]["code"],
            "dlp_nlp_unavailable"
        );
    }
    let failed = harness.chat(&key, prompt, false).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        failed.json::<Value>().await.unwrap()["error"]["code"],
        "dlp_nlp_unavailable"
    );
    assert_eq!(harness.upstream_count().await, upstream_count);
    let failed_output = harness.chat(&key, "STREAM_PERSON", true).await;
    assert_eq!(failed_output.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!failed_output.text().await.unwrap().contains(MODEL_ONLY));

    policy["mode"] = json!("monitor");
    let (status, _) = harness.admin_json("PUT", &policy_path, policy).await;
    assert_eq!(status, StatusCode::OK);
    let continued = harness.chat(&key, prompt, false).await;
    assert_eq!(continued.status(), StatusCode::OK);
    assert_eq!(header(&continued, "x-miser-dlp"), Some("tagged"));
    assert_eq!(harness.last_upstream_content().await, prompt);

    invalid.store(false, Ordering::Relaxed);
    let (status, _) = harness.admin_json("PUT", "/admin/dlp/policies/nlp-shadow", json!({
        "mode":"monitor", "direction":"output", "experimental_pii":true, "nlp_fallback":true,
        "rules":{"person_name":{"action":"block"}}
    })).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = harness.admin_json("PUT", "/admin/dlp/policies/with-shadow", json!({
        "direction":"input", "shadow_policies":["nlp-shadow"], "rules":{"ssn":{"action":"block"}}
    })).await;
    assert_eq!(status, StatusCode::OK);
    let shadow_key = harness.create_key(Some("with-shadow")).await;
    let streamed = harness
        .chat(&shadow_key, "STREAM_PERSON shadow", true)
        .await;
    assert_eq!(streamed.status(), StatusCode::OK);
    assert_eq!(header(&streamed, "x-miser-dlp"), Some("clean"));
    assert_eq!(
        sse_content(&streamed.text().await.unwrap()),
        "🌿 ask vela fernvale later"
    );
    harness
        .wait_for_sentiel(|events| {
            events.iter().any(|(_, event)| {
                event["data"]["policy"] == "nlp-shadow" && event["data"]["enforced"] == false
            })
        })
        .await;
    assert!(
        !harness
            .sentiel_events()
            .await
            .iter()
            .any(|(_, event)| event.to_string().contains(MODEL_ONLY))
    );
    assert!(!harness.shutdown().await.contains(MODEL_ONLY));
}

#[cfg(unix)]
#[tokio::test]
async fn dlp_enforcing_nlp_without_a_socket_never_forwards_the_input() {
    let harness = Harness::start().await;
    let (status, _) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/require-nlp",
            json!({
                "experimental_pii":true, "nlp_fallback":true, "direction":"input",
                "rules":{"person_name":{"action":"redact"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let key = harness.create_key(Some("require-nlp")).await;
    let reply = harness
        .chat(&key, "text requiring a local inspection", false)
        .await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(harness.upstream_count().await, 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn dlp_bounded_stream_releases_before_the_upstream_finishes() {
    let harness = Harness::start().await;
    let (status, _) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/bounded",
            json!({
                "direction":"output", "bounded_stream":true,
                "rules":{"fixture":{"pattern":"auditmarker", "action":"redact"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let key = harness.create_key(Some("bounded")).await;
    let mut response = tokio::time::timeout(
        Duration::from_secs(3),
        harness.chat(&key, "STREAM_BOUNDED", true),
    )
    .await
    .unwrap();
    assert_eq!(header(&response, "x-miser-dlp"), Some("pending"));
    let first = tokio::time::timeout(Duration::from_secs(3), response.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("safe prefix!"));
    harness.upstream.release_stream.notify_one();
    let tail = response.text().await.unwrap();
    let body = format!("{}{tail}", String::from_utf8_lossy(&first));
    assert_eq!(sse_content(&body), "safe prefix! [REDACTED:fixture] done! ");
    assert!(body.contains("data: [DONE]"));
    harness.shutdown().await;
}

#[tokio::test]
async fn dlp_vault_restores_only_for_the_trusted_exchange() {
    let harness = Harness::start().await;
    let (status, _) = harness
        .admin_json(
            "PUT",
            "/admin/dlp/policies/tools",
            json!({
                "direction":"input", "rules":{"email":{"action":"redact"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let trusted = harness.create_key_record(Some("tools")).await;
    let untrusted = harness.create_key(Some("tools")).await;
    let key = trusted["key"].as_str().unwrap();
    let (status, _) = harness.admin_json("PUT", "/admin/dlp/policies/tools", json!({
        "direction":"input", "rules":{"email":{"action":"redact"}},
        "restore":{"trusted_key_ids":[trusted["id"]],"fields":["/choices/0/message/tool_calls/0/function/arguments/email"]}
    })).await;
    assert_eq!(status, StatusCode::OK);
    let email = sample_email();
    let reply = harness
        .chat(key, &format!("VAULT_TOOL {email}"), false)
        .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(header(&reply, "x-miser-cache"), Some("miss"));
    let body: Value = reply.json().await.unwrap();
    let arguments: Value = serde_json::from_str(
        body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(arguments["email"], email);
    let upstream = harness.last_upstream_content().await;
    assert!(upstream.starts_with("VAULT_TOOL MZ_VAULT_"));
    assert!(!upstream.contains(&email));
    for credential in [key, untrusted.as_str()] {
        let stale = harness.chat(credential, "VAULT_REPLAY", false).await;
        assert_eq!(stale.status(), StatusCode::FORBIDDEN);
        let error = stale.text().await.unwrap();
        assert!(!error.contains("MZ_VAULT_") && !error.contains(&email));
    }
    assert_eq!(
        harness.chat(key, "stream", true).await.status(),
        StatusCode::BAD_REQUEST
    );
    harness.wait_for_sentiel(|events| !events.is_empty()).await;
    assert!(
        !harness
            .sentiel_events()
            .await
            .iter()
            .any(|(_, e)| e.to_string().contains(&email))
    );
    assert!(!harness.shutdown().await.contains(&email));
}

#[tokio::test]
async fn dlp_signed_generation_requires_separate_admin_approver() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let harness = Harness::start_with_approval(true).await;
    let initial = harness.admin_json("GET", "/admin/dlp", Value::Null).await.1;
    let public_key = STANDARD
        .decode(initial["signing"]["public_key"].as_str().unwrap())
        .unwrap();
    let direct = harness
        .client
        .patch(format!("{}/admin/dlp", harness.base))
        .bearer_auth(ADMIN)
        .json(&json!({"mode":"monitor"}))
        .send()
        .await
        .unwrap();
    assert_eq!(direct.status(), StatusCode::CONFLICT);
    let proposer = harness.client.post(format!("{}/admin/dlp/proposals", harness.base)).bearer_auth(PROPOSER)
        .json(&json!({"mode":"monitor", "default_policy":"standard", "policies":{"standard":{"direction":"input","rules":["email"]}}}))
        .send().await.unwrap();
    assert_eq!(proposer.status(), StatusCode::OK);
    let proposal: Value = proposer.json().await.unwrap();
    let preview_url = format!(
        "{}/admin/dlp/proposals/{}",
        harness.base,
        proposal["proposal_id"].as_str().unwrap()
    );
    let reviewed = harness
        .client
        .get(&preview_url)
        .bearer_auth(APPROVER)
        .send()
        .await
        .unwrap();
    assert_eq!(reviewed.status(), StatusCode::OK);
    let reviewed: Value = reviewed.json().await.unwrap();
    assert_eq!(reviewed["candidate_hash"], proposal["candidate_hash"]);
    let canonical = reviewed["canonical_candidate"].as_str().unwrap();
    use sha2::{Digest, Sha256};
    assert_eq!(
        format!("{:x}", Sha256::digest(canonical.as_bytes())),
        reviewed["candidate_hash"]
    );
    assert!(!canonical.contains("ingest-secret"));
    let candidate: Value = serde_json::from_str(canonical).unwrap();
    assert_eq!(candidate["mode"], "monitor");
    let endpoint = format!("{preview_url}/approve");
    let self_approval = harness
        .client
        .post(&endpoint)
        .bearer_auth(PROPOSER)
        .body("not JSON")
        .send()
        .await
        .unwrap();
    assert_eq!(self_approval.status(), StatusCode::UNAUTHORIZED);
    let approve = || {
        harness
            .client
            .post(&endpoint)
            .bearer_auth(APPROVER)
            .json(&json!({"candidate_hash":proposal["candidate_hash"]}))
            .send()
    };
    let approved = approve().await.unwrap();
    assert_eq!(approved.status(), StatusCode::OK);
    let status: Value = approved.json().await.unwrap();
    assert_eq!(status["mode"], "monitor");
    assert_eq!(status["audit_recorded"], true);
    let signed = &status["signing"];
    let payload = signed["payload"].as_str().unwrap();
    let signature = STANDARD
        .decode(signed["signature"].as_str().unwrap())
        .unwrap();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(payload.as_bytes(), &signature)
        .unwrap();
    let attestation: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(attestation["config_hash"], status["config_hash"]);
    assert_eq!(
        attestation["approval"]["proposal_id"],
        proposal["proposal_id"]
    );
    assert_eq!(approve().await.unwrap().status(), StatusCode::NOT_FOUND);
    harness.shutdown().await;
}

#[tokio::test]
async fn dlp_multi_tenant_cache_isolation() {
    let harness = Harness::start().await;
    let allow_only = harness.create_key(Some("allow_only")).await;
    let strict = harness.create_key(Some("strict")).await;
    let standard = harness.create_key(Some("standard")).await;
    let email = sample_email();
    let prompt = "shared OUTPUT_EMAIL";

    // Tenant A's permissive policy can reuse its own response, but not
    // a differently governed tenant's cache entry.
    let response = harness.chat(&allow_only, prompt, false).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert!(body.to_string().contains(&email));
    let upstream_after_first = harness.upstream_count().await;

    // Tenant B must see its own output policy applied to a fresh response.
    let response = harness.chat(&strict, prompt, false).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(&response, "x-miser-dlp"), Some("blocked"));
    let body = response.text().await.unwrap();
    assert!(body.contains("dlp_blocked_output"), "{body}");
    assert!(
        !body.contains(&email),
        "raw email leaked across tenants: {body}"
    );
    assert_eq!(
        harness.upstream_count().await,
        upstream_after_first + 1,
        "the strict policy cannot reuse tenant A's cached response"
    );

    // Tenant C caches only its redacted response. Tenant B cannot reuse it.
    let response = harness.chat(&standard, prompt, false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "x-miser-dlp"), Some("redacted"));
    let body = response.text().await.unwrap();
    assert!(
        !body.contains(&email),
        "raw email leaked across tenants: {body}"
    );
    assert!(body.contains("[REDACTED:email]"), "{body}");
    assert_eq!(harness.upstream_count().await, upstream_after_first + 2);
    let cached = harness.chat(&standard, prompt, false).await;
    assert_eq!(header(&cached, "x-miser-cache"), Some("hit-exact"));
    let strict_response = harness.chat(&strict, prompt, false).await;
    assert_eq!(strict_response.status(), StatusCode::FORBIDDEN);
    assert_eq!(harness.upstream_count().await, upstream_after_first + 3);

    let log = harness.shutdown().await;
    assert!(!log.contains(&email), "raw email leaked into gateway log");
}
