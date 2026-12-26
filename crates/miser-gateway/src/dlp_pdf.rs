//! Opt-in attachment inspection. The parser runs outside the gateway and
//! receives only bounded bytes on stdin, never credentials or a file path.
use axum::http::StatusCode;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    time::{Instant, timeout_at},
};

const PDF_BYTES: usize = 512 * 1024;
const TOTAL_PDF_BYTES: usize = 1024 * 1024;
const MAX_PDFS: usize = 4;
const MAX_FIELDS: usize = 4096;
pub(super) const TEXT_BYTES: usize = 256 * 1024;
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;
const WALL_TIME: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(super) struct LocalPdf {
    worker: Option<PathBuf>,
    slots: Arc<Semaphore>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PdfError {
    Malformed,
    Encrypted,
    Limit,
    NoText,
    Unavailable,
    Unsupported,
}

impl PdfError {
    pub(super) fn status_code(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as Status;
        match self {
            Self::Malformed => (
                Status::UNPROCESSABLE_ENTITY,
                "dlp_pdf_malformed",
                "Malformed PDF cannot be inspected",
            ),
            Self::Encrypted => (
                Status::UNPROCESSABLE_ENTITY,
                "dlp_pdf_encrypted",
                "Encrypted PDF cannot be inspected",
            ),
            Self::Limit => (
                Status::PAYLOAD_TOO_LARGE,
                "dlp_pdf_limit_exceeded",
                "PDF inspection limit exceeded",
            ),
            Self::NoText => (
                Status::UNPROCESSABLE_ENTITY,
                "dlp_pdf_no_text",
                "PDF contains a page without extractable text",
            ),
            Self::Unavailable => (
                Status::SERVICE_UNAVAILABLE,
                "dlp_pdf_unavailable",
                "Required local PDF inspection is unavailable",
            ),
            Self::Unsupported => (
                Status::UNPROCESSABLE_ENTITY,
                "dlp_pdf_unsupported",
                "Only inline base64 PDF attachments can be inspected",
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WorkerReply {
    Success { fields: Vec<ExtractedField> },
    Failure { error: PdfError },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FieldKind {
    Page,
    Annotation,
    Metadata,
    EmbeddedName,
}

#[derive(Deserialize)]
struct ExtractedField {
    kind: FieldKind,
    page: Option<usize>,
    index: usize,
    text: String,
}

impl ExtractedField {
    fn path(&self, base: &str) -> Option<String> {
        if self.index >= MAX_FIELDS || self.page.is_some_and(|p| p >= 32) {
            return None;
        }
        match (&self.kind, self.page) {
            (FieldKind::Page, Some(page)) if self.index == 0 => {
                Some(format!("{base}.page[{page}]"))
            }
            (FieldKind::Annotation, Some(page)) => {
                Some(format!("{base}.page[{page}].annotation[{}]", self.index))
            }
            (FieldKind::Metadata, None) => Some(format!("{base}.metadata[{}]", self.index)),
            (FieldKind::EmbeddedName, None) => {
                Some(format!("{base}.embedded_name[{}]", self.index))
            }
            (FieldKind::EmbeddedName, Some(page)) => {
                Some(format!("{base}.page[{page}].embedded_name[{}]", self.index))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct PdfFields {
    pub fields: Vec<(String, String)>,
    pub failures: Vec<(String, PdfError)>,
}

fn pdf_mime(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|mime| mime.eq_ignore_ascii_case("application/pdf"))
}

fn pdf_filename(value: &str) -> bool {
    value
        .get(value.len().saturating_sub(4)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".pdf"))
}

fn remote_pdf(value: &str) -> bool {
    let scheme = value.get(..8).unwrap_or(value);
    (scheme
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        || scheme.eq_ignore_ascii_case("https://"))
        && reqwest::Url::parse(value)
            .ok()
            .is_some_and(|url| pdf_filename(url.path()))
}

fn pdf_magic_base64(value: &str) -> bool {
    // Eight base64 characters cover the five required PDF magic bytes.
    value.get(..8).is_some_and(|prefix| {
        let mut bytes = [0; 6];
        STANDARD.decode_slice(prefix, &mut bytes).is_ok() && bytes.starts_with(b"%PDF-")
    })
}

fn pdf_payload(part: &Value) -> Option<Result<&str, PdfError>> {
    match part.get("type")?.as_str()? {
        "file" => {
            let file = part.get("file")?;
            let data = file.get("file_data").and_then(Value::as_str);
            let declared = file
                .get("filename")
                .and_then(Value::as_str)
                .is_some_and(pdf_filename)
                || file
                    .get("mime_type")
                    .and_then(Value::as_str)
                    .is_some_and(pdf_mime);
            if let Some(data) = data {
                if let Some(url) = data.strip_prefix("data:") {
                    let (prefix, payload) = url.split_once(',').unwrap_or((url, ""));
                    if declared || pdf_mime(prefix) || pdf_magic_base64(payload) {
                        return Some(
                            if prefix
                                .rsplit(';')
                                .next()
                                .is_some_and(|p| p.eq_ignore_ascii_case("base64"))
                            {
                                Ok(payload)
                            } else {
                                Err(PdfError::Unsupported)
                            },
                        );
                    }
                } else if remote_pdf(data) || (declared && data.contains("://")) {
                    return Some(Err(PdfError::Unsupported));
                } else if declared || pdf_magic_base64(data) {
                    return Some(Ok(data));
                }
            }
            if declared
                || file
                    .get("file_url")
                    .and_then(Value::as_str)
                    .is_some_and(remote_pdf)
            {
                return Some(Err(PdfError::Unsupported));
            }
            None
        }
        "image_url" => part
            .pointer("/image_url/url")
            .and_then(Value::as_str)
            .filter(|value| remote_pdf(value) || value.strip_prefix("data:").is_some_and(pdf_mime))
            .map(|_| Err(PdfError::Unsupported)),
        _ => None,
    }
}

fn decode_pdf(payload: &str, remaining: usize) -> Result<Vec<u8>, PdfError> {
    let limit = PDF_BYTES.min(remaining);
    if payload.len() > limit.div_ceil(3) * 4 {
        return Err(PdfError::Limit);
    }
    let bytes = STANDARD.decode(payload).map_err(|_| PdfError::Malformed)?;
    if bytes.len() > limit {
        return Err(PdfError::Limit);
    }
    if !bytes.starts_with(b"%PDF-") {
        return Err(PdfError::Malformed);
    }
    Ok(bytes)
}

impl LocalPdf {
    pub(super) fn new(worker: Option<PathBuf>) -> Self {
        Self {
            worker,
            slots: Arc::new(Semaphore::new(2)),
        }
    }

    pub(super) fn from_env() -> anyhow::Result<Self> {
        let worker = std::env::var_os("MISER_DLP_PDF_WORKER")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        if worker.as_ref().is_some_and(|path| !path.is_absolute()) {
            anyhow::bail!("MISER_DLP_PDF_WORKER must be an absolute executable path");
        }
        Ok(Self::new(worker))
    }

    pub(super) async fn extract(&self, body: &Value, required: bool, budget: usize) -> PdfFields {
        let mut result = PdfFields::default();
        let Some(messages) = body.get("messages").and_then(Value::as_array) else {
            return result;
        };
        let mut decoded = 0;
        let mut extracted = 0;
        let mut count = 0;
        let mut lease = None;
        let deadline = Instant::now() + WALL_TIME;
        'messages: for (message, value) in messages.iter().enumerate() {
            let Some(parts) = value.get("content").and_then(Value::as_array) else {
                continue;
            };
            for (part, value) in parts.iter().enumerate() {
                let Some(payload) = pdf_payload(value) else {
                    continue;
                };
                let field = format!("messages[{message}].content[{part}].file.pdf");
                if count == MAX_PDFS {
                    result.failures.push((field, PdfError::Limit));
                    break 'messages;
                }
                count += 1;
                let inspected = async {
                    let payload = payload?;
                    let worker = self.worker.as_ref().ok_or(PdfError::Unavailable)?;
                    if lease.is_none() {
                        lease = Some(
                            self.slots
                                .try_acquire()
                                .map_err(|_| PdfError::Unavailable)?,
                        );
                    }
                    let bytes = decode_pdf(payload, TOTAL_PDF_BYTES - decoded)?;
                    decoded += bytes.len();
                    let fields = timeout_at(deadline, extract_one(worker, &bytes))
                        .await
                        .map_err(|_| PdfError::Unavailable)??;
                    let bytes: usize = fields.iter().map(|field| field.text.len()).sum();
                    if bytes > budget.min(TEXT_BYTES) - extracted
                        || fields.len() > MAX_FIELDS - result.fields.len()
                    {
                        return Err(PdfError::Limit);
                    }
                    let fields = fields
                        .into_iter()
                        .map(|entry| {
                            entry
                                .path(&field)
                                .map(|path| (path, entry.text))
                                .ok_or(PdfError::Unavailable)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    extracted += bytes;
                    Ok(fields)
                }
                .await;
                match inspected {
                    Ok(fields) => result.fields.extend(fields),
                    Err(error) => {
                        result.failures.push((field, error));
                        if required {
                            break 'messages;
                        }
                    }
                }
            }
        }
        result
    }
}

async fn extract_one(worker: &Path, bytes: &[u8]) -> Result<Vec<ExtractedField>, PdfError> {
    let mut child = Command::new(worker)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| PdfError::Unavailable)?;
    let mut stdin = child.stdin.take().ok_or(PdfError::Unavailable)?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or(PdfError::Unavailable)?
        .take(MAX_OUTPUT + 1);
    let mut reply = Vec::new();
    let write = async move { stdin.write_all(bytes).await };
    tokio::try_join!(write, stdout.read_to_end(&mut reply)).map_err(|_| PdfError::Unavailable)?;
    if reply.len() as u64 > MAX_OUTPUT
        || !child
            .wait()
            .await
            .map_err(|_| PdfError::Unavailable)?
            .success()
    {
        return Err(PdfError::Unavailable);
    }
    match serde_json::from_slice(&reply).map_err(|_| PdfError::Unavailable)? {
        WorkerReply::Success { fields }
            if fields.iter().any(|f| matches!(f.kind, FieldKind::Page)) =>
        {
            Ok(fields)
        }
        WorkerReply::Success { .. } => Err(PdfError::Unavailable),
        WorkerReply::Failure { error } => Err(error),
    }
}
