//! Opt-in attachment inspection. Parsing and rendering run outside the gateway;
//! workers receive only bounded bytes, never credentials or an input file path.
use axum::http::StatusCode;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use miser_dlp::PdfScope;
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
const MAX_PAGES: u32 = 32;
const MAX_FIELDS: usize = 4096;
pub(super) const TEXT_BYTES: usize = 256 * 1024;
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;
const WALL_TIME: Duration = Duration::from_secs(3);
const OCR_MAX_PAGES: u32 = 4;
const OCR_MAX_PIXELS: u32 = 16_000_000;
const OCR_WALL_TIME: Duration = Duration::from_secs(5);
#[cfg(unix)]
const OCR_MAX_PAGE_PIXELS: u32 = 4_000_000;
#[cfg(unix)]
const OCR_MAX_OUTPUT: u64 = (6 * TEXT_BYTES + 128) as u64;

#[derive(Clone)]
pub(super) struct LocalPdf {
    worker: Option<PathBuf>,
    slots: Arc<Semaphore>,
    ocr: Option<LocalOcr>,
}

#[derive(Clone)]
struct LocalOcr {
    socket: PathBuf,
    slot: Arc<Semaphore>,
}

pub(super) struct PdfWorkPlan {
    pub text_required: bool,
    pub text_only_required: bool,
    pub ocr_enabled: bool,
    pub ocr_required: bool,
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
    #[cfg(unix)]
    #[serde(skip_deserializing)]
    OcrIncomplete,
    #[serde(skip_deserializing)]
    OcrLimit,
    #[serde(skip_deserializing)]
    OcrUnavailable,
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
                "PDF text could not be fully inspected",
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
            #[cfg(unix)]
            Self::OcrIncomplete => (
                Status::UNPROCESSABLE_ENTITY,
                "dlp_pdf_ocr_incomplete",
                "PDF pages could not be fully inspected by OCR",
            ),
            Self::OcrLimit => (
                Status::PAYLOAD_TOO_LARGE,
                "dlp_pdf_ocr_limit_exceeded",
                "PDF OCR inspection limit exceeded",
            ),
            Self::OcrUnavailable => (
                Status::SERVICE_UNAVAILABLE,
                "dlp_pdf_ocr_unavailable",
                "Required local PDF OCR is unavailable",
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum WorkerReply {
    Success(WorkerSuccess),
    Failure { error: PdfError },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSuccess {
    fields: Vec<ExtractedField>,
    page_count: u32,
    text_complete: bool,
}

impl WorkerSuccess {
    fn validate(&self, allow_empty_pages: bool) -> Result<(), PdfError> {
        if !(1..=MAX_PAGES).contains(&self.page_count)
            || (!allow_empty_pages && !self.text_complete)
            || self.fields.len() > MAX_FIELDS
        {
            return Err(PdfError::Unavailable);
        }
        let mut seen_pages = 0u32;
        for field in &self.fields {
            if field.page.is_some_and(|page| page >= self.page_count)
                || field.text.trim().is_empty()
            {
                return Err(PdfError::Unavailable);
            }
            if let FieldKind::Page = field.kind {
                let page = field.page.ok_or(PdfError::Unavailable)?;
                let bit = 1 << page;
                if seen_pages & bit != 0 || !has_visible_text(&field.text) {
                    return Err(PdfError::Unavailable);
                }
                seen_pages |= bit;
            }
        }
        // An unsupported appearance can leave text incomplete even with visible page text.
        if self.text_complete && seen_pages.count_ones() != self.page_count {
            return Err(PdfError::Unavailable);
        }
        Ok(())
    }
}

fn has_visible_text(text: &str) -> bool {
    text.chars()
        .any(|ch| !ch.is_whitespace() && !ch.is_control())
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
    page: Option<u32>,
    index: usize,
    text: String,
}

impl ExtractedField {
    fn path(&self, base: &str) -> Option<String> {
        if self.index >= MAX_FIELDS {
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
    pub ocr_fields: Vec<(String, String)>,
    pub failures: Vec<PdfFailure>,
}

pub(super) struct PdfFailure {
    pub(super) field: String,
    pub(super) error: PdfError,
    pub(super) scope: PdfScope,
}

impl PdfFields {
    fn fail(&mut self, field: String, error: PdfError, scope: PdfScope) {
        self.failures.push(PdfFailure {
            field,
            error,
            scope,
        });
    }
}

#[derive(Clone, Copy)]
struct TextBudget {
    fields: usize,
    bytes: usize,
}

impl TextBudget {
    fn claim(&mut self, fields: usize, bytes: usize) -> bool {
        if fields > self.fields || bytes > self.bytes {
            return false;
        }
        self.fields -= fields;
        self.bytes -= bytes;
        true
    }

    fn append_digital(
        &mut self,
        base: &str,
        fields: Vec<ExtractedField>,
        output: &mut Vec<(String, String)>,
    ) -> Result<(), PdfError> {
        let mut remaining = *self;
        if !remaining.claim(
            fields.len(),
            fields.iter().map(|field| field.text.len()).sum(),
        ) {
            return Err(PdfError::Limit);
        }
        let start = output.len();
        for field in fields {
            let Some(path) = field.path(base) else {
                output.truncate(start);
                return Err(PdfError::Unavailable);
            };
            output.push((path, field.text));
        }
        *self = remaining;
        Ok(())
    }
}

struct OcrJob {
    field: String,
    pdf: Vec<u8>,
    page_count: u32,
    partial: Vec<(String, String)>,
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum OcrReply {
    Success { pixels: u32, pages: Vec<String> },
    Failure { error: OcrError },
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum OcrError {
    Limit,
    Incomplete,
    Unavailable,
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
            ocr: None,
        }
    }

    pub(super) fn from_env() -> anyhow::Result<Self> {
        let worker = std::env::var_os("MISER_DLP_PDF_WORKER")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        if worker.as_ref().is_some_and(|path| !path.is_absolute()) {
            anyhow::bail!("MISER_DLP_PDF_WORKER must be an absolute executable path");
        }
        let mut pdf = Self::new(worker);
        if let Some(socket) = std::env::var_os("MISER_DLP_PDF_OCR_SOCKET").filter(|p| !p.is_empty())
        {
            anyhow::ensure!(cfg!(unix), "local PDF OCR requires Unix sockets");
            let socket = PathBuf::from(socket);
            anyhow::ensure!(
                socket.is_absolute(),
                "MISER_DLP_PDF_OCR_SOCKET must be an absolute Unix socket path"
            );
            pdf.ocr = Some(LocalOcr {
                socket,
                slot: Arc::new(Semaphore::new(1)),
            });
        }
        Ok(pdf)
    }

    pub(super) async fn extract(
        &self,
        body: &Value,
        plan: PdfWorkPlan,
        budget: usize,
    ) -> PdfFields {
        let mut result = PdfFields::default();
        let Some(messages) = body.get("messages").and_then(Value::as_array) else {
            return result;
        };
        let mut decoded = 0;
        let mut count = 0;
        let mut text_budget = TextBudget {
            fields: MAX_FIELDS,
            bytes: budget.min(TEXT_BYTES),
        };
        // Stage incomplete digital results separately so OCR-only input cannot exhaust
        // the budget for complete digital results. Reconcile against the shared cap below.
        let mut partial_budget = text_budget;
        let mut ocr_jobs = Vec::new();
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
                    result.fail(field, PdfError::Limit, PdfScope::All);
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
                    let reply = timeout_at(deadline, extract_one(worker, &bytes, plan.ocr_enabled))
                        .await
                        .map_err(|_| PdfError::Unavailable)??;
                    Ok((plan.ocr_enabled.then_some(bytes), reply))
                }
                .await;
                let (pdf, reply) = match inspected {
                    Ok(extracted) => extracted,
                    Err(error) => {
                        result.fail(field, error, PdfScope::All);
                        if plan.text_required {
                            break 'messages;
                        }
                        continue;
                    }
                };

                let mut partial = Vec::new();
                let added = if reply.text_complete {
                    text_budget.append_digital(&field, reply.fields, &mut result.fields)
                } else {
                    partial_budget.append_digital(&field, reply.fields, &mut partial)
                };
                match added {
                    Ok(()) => {}
                    Err(PdfError::Limit) if !reply.text_complete => {
                        result.fail(field.clone(), PdfError::OcrLimit, PdfScope::Ocr);
                    }
                    Err(error) => {
                        result.fail(field, error, PdfScope::All);
                        if plan.text_required {
                            break 'messages;
                        }
                        continue;
                    }
                }
                if !reply.text_complete {
                    result.fail(field.clone(), PdfError::NoText, PdfScope::TextOnly);
                }
                if let Some(pdf) = pdf {
                    ocr_jobs.push(OcrJob {
                        field,
                        pdf,
                        page_count: reply.page_count,
                        partial,
                    });
                }
                if !reply.text_complete && plan.text_only_required {
                    break 'messages;
                }
            }
        }
        drop(lease);

        for job in &mut ocr_jobs {
            let partial = std::mem::take(&mut job.partial);
            if text_budget.claim(
                partial.len(),
                partial.iter().map(|(_, text)| text.len()).sum(),
            ) {
                result.ocr_fields.extend(partial);
            } else {
                result.fail(job.field.clone(), PdfError::OcrLimit, PdfScope::Ocr);
            }
        }
        if !ocr_jobs.is_empty()
            && !result.failures.iter().any(|failure| match failure.scope {
                PdfScope::All => plan.text_required,
                PdfScope::TextOnly => plan.text_only_required,
                PdfScope::Ocr => plan.ocr_required,
            })
        {
            self.extract_ocr(ocr_jobs, text_budget, &mut result).await;
        }
        result
    }

    async fn extract_ocr(&self, jobs: Vec<OcrJob>, mut budget: TextBudget, result: &mut PdfFields) {
        let deadline = Instant::now() + OCR_WALL_TIME;
        let mut pages_left = OCR_MAX_PAGES;
        let mut pixels_left = OCR_MAX_PIXELS;
        let mut lease = None;
        for job in jobs {
            let inspected = async {
                if job.page_count > pages_left || pixels_left == 0 {
                    return Err(PdfError::OcrLimit);
                }
                let ocr = self.ocr.as_ref().ok_or(PdfError::OcrUnavailable)?;
                if lease.is_none() {
                    lease = Some(
                        ocr.slot
                            .try_acquire()
                            .map_err(|_| PdfError::OcrUnavailable)?,
                    );
                }
                let (pixels, pages) = timeout_at(
                    deadline,
                    ocr_one(&ocr.socket, &job.pdf, job.page_count, pixels_left),
                )
                .await
                .map_err(|_| PdfError::OcrUnavailable)??;
                pages_left -= job.page_count;
                pixels_left -= pixels;
                if !budget.claim(
                    pages.iter().filter(|page| !page.is_empty()).count(),
                    pages.iter().map(String::len).sum(),
                ) {
                    return Err(PdfError::OcrLimit);
                }
                Ok(pages)
            }
            .await;
            match inspected {
                Ok(pages) => result.ocr_fields.extend(
                    pages
                        .into_iter()
                        .enumerate()
                        .filter(|(_, text)| !text.is_empty())
                        .map(|(page, text)| (format!("{}.page[{page}].ocr", job.field), text)),
                ),
                Err(error) => {
                    result.fail(job.field, error, PdfScope::Ocr);
                    // A failed worker may have rendered pages without returning a pixel total.
                    break;
                }
            }
        }
    }
}

async fn extract_one(
    worker: &Path,
    bytes: &[u8],
    allow_empty_pages: bool,
) -> Result<WorkerSuccess, PdfError> {
    let mut command = Command::new(worker);
    if allow_empty_pages {
        command.arg("--allow-empty-pages");
    }
    let mut child = command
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
        WorkerReply::Success(reply) => {
            reply.validate(allow_empty_pages)?;
            Ok(reply)
        }
        WorkerReply::Failure { error } => Err(error),
    }
}

#[cfg(unix)]
async fn ocr_one(
    socket: &Path,
    pdf: &[u8],
    page_count: u32,
    pixels_left: u32,
) -> Result<(u32, Vec<String>), PdfError> {
    use tokio::net::UnixStream;

    let unavailable = |_| PdfError::OcrUnavailable;
    let mut stream = UnixStream::connect(socket).await.map_err(unavailable)?;
    let mut header = [0; 8];
    header[..4].copy_from_slice(&page_count.to_be_bytes());
    header[4..].copy_from_slice(&pixels_left.to_be_bytes());
    stream.write_all(&header).await.map_err(unavailable)?;
    stream.write_all(pdf).await.map_err(unavailable)?;
    stream.shutdown().await.map_err(unavailable)?;
    let mut reply = Vec::new();
    stream
        .take(OCR_MAX_OUTPUT + 1)
        .read_to_end(&mut reply)
        .await
        .map_err(unavailable)?;
    if reply.len() as u64 > OCR_MAX_OUTPUT {
        return Err(PdfError::OcrLimit);
    }
    match serde_json::from_slice(&reply).map_err(|_| PdfError::OcrUnavailable)? {
        OcrReply::Success { pixels, pages } => {
            if pixels > pixels_left
                || pixels > page_count * OCR_MAX_PAGE_PIXELS
                || pages.iter().map(String::len).sum::<usize>() > TEXT_BYTES
            {
                return Err(PdfError::OcrLimit);
            }
            // An empty string certifies a blank raster; nonblank pages must yield text.
            if pixels < page_count
                || pages.len() != page_count as usize
                || pages
                    .iter()
                    .any(|text| !text.is_empty() && !has_visible_text(text))
            {
                return Err(PdfError::OcrIncomplete);
            }
            Ok((pixels, pages))
        }
        OcrReply::Failure { error } => Err(match error {
            OcrError::Limit => PdfError::OcrLimit,
            OcrError::Incomplete => PdfError::OcrIncomplete,
            OcrError::Unavailable => PdfError::OcrUnavailable,
        }),
    }
}

#[cfg(not(unix))]
async fn ocr_one(_: &Path, _: &[u8], _: u32, _: u32) -> Result<(u32, Vec<String>), PdfError> {
    Err(PdfError::OcrUnavailable)
}
