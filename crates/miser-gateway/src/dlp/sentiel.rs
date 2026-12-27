use std::io::{self, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use miser_types::DlpSentielConfig;
use serde_json::Value;
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter,
};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::resolve_sentiel_token;
use crate::metrics::Metrics;

// Compaction retains at most one copy of each byte in the canonical spool, so
// the canonical file and its single replacement together use at most 8 MiB.
const FILE_BYTES: u64 = 4 * 1024 * 1024;
const LINE_BYTES: usize = 64 * 1024; // Including the terminating newline.
const SPOOL_QUEUE_CAPACITY: usize = 128;
const BATCH_RECORDS: usize = 32;
const BATCH_WAIT: Duration = Duration::from_millis(25);

#[derive(Clone)]
pub(super) struct DlpEventSink {
    tx: mpsc::Sender<Value>,
    drops: Arc<DropReporter>,
}

impl DlpEventSink {
    pub(super) fn new(config: &DlpSentielConfig, metrics: Arc<Metrics>) -> Result<Self, String> {
        tokio::runtime::Handle::try_current()
            .map_err(|_| "dlp.sentiel requires a Tokio runtime".to_string())?;
        let delivery = SentielDelivery::new(config, Arc::clone(&metrics))?;
        let path = config.spool_path.as_ref().map(PathBuf::from);
        let (tx, rx) = mpsc::channel(config.queue_capacity.max(1));
        let drops = Arc::new(DropReporter::new(metrics, config.drop_alert_threshold));
        let worker_drops = Arc::clone(&drops);
        tokio::spawn(async move { run_sink(delivery, path, rx, &worker_drops).await });
        Ok(Self { tx, drops })
    }

    pub(super) fn try_send(&self, event: Value) {
        if self.tx.try_send(event).is_err() {
            self.drops.report(1, "live queue is full or closed");
        }
    }
}

struct DropReporter {
    metrics: Arc<Metrics>,
    total: AtomicU64,
    threshold: u64,
}

impl DropReporter {
    fn new(metrics: Arc<Metrics>, threshold: u64) -> Self {
        Self {
            metrics,
            total: AtomicU64::new(0),
            threshold,
        }
    }

    fn report(&self, count: u64, reason: &'static str) {
        if count == 0 {
            return;
        }
        self.metrics.dlp_events_dropped_total.inc_by(count);
        let previous = self.total.fetch_add(count, Ordering::Relaxed);
        let total = previous + count;
        if self.threshold > 0 && total / self.threshold > previous / self.threshold {
            tracing::error!(
                dropped = count,
                total,
                reason,
                "Dropping Sentiel DLP finding events"
            );
        } else {
            tracing::warn!(
                dropped = count,
                reason,
                "Dropping Sentiel DLP finding events"
            );
        }
    }
}

struct SentielDelivery {
    client: reqwest::Client,
    endpoint: String,
    token: Option<String>,
    max_attempts: u32,
    retry_backoff: Duration,
    metrics: Arc<Metrics>,
}

impl SentielDelivery {
    fn new(config: &DlpSentielConfig, metrics: Arc<Metrics>) -> Result<Self, String> {
        let base = config.url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("dlp.sentiel.enabled requires a non-empty dlp.sentiel.url".to_string());
        }
        let endpoint = if base.ends_with("/api/events") {
            base.to_string()
        } else {
            format!("{base}/api/events")
        };
        let token = resolve_sentiel_token(config)?;
        let timeout = Duration::from_millis(config.timeout_ms.max(1));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| format!("invalid dlp.sentiel client: {error}"))?;
        Ok(Self {
            client,
            endpoint,
            token,
            max_attempts: config.max_attempts.max(1),
            retry_backoff: Duration::from_millis(config.retry_backoff_ms.max(1)),
            metrics,
        })
    }

    async fn deliver(&self, event: &Value) -> bool {
        for attempt in 1..=self.max_attempts {
            let mut request = self.client.post(&self.endpoint).json(event);
            if let Some(token) = &self.token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    self.metrics.dlp_events_sent_total.inc();
                    return true;
                }
                Ok(response) => {
                    let status = response.status();
                    if !status.is_server_error() || attempt == self.max_attempts {
                        tracing::warn!(
                            status = status.as_u16(),
                            "Sentiel rejected a DLP finding event"
                        );
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error.without_url(), attempt, "Sentiel DLP event delivery failed");
                    if attempt == self.max_attempts {
                        break;
                    }
                }
            }
            tokio::time::sleep(self.retry_backoff).await;
        }
        self.metrics.dlp_events_failed_total.inc();
        false
    }

    async fn live(
        &self,
        mut rx: mpsc::Receiver<Value>,
        spool: Option<mpsc::Sender<Vec<u8>>>,
        drops: &DropReporter,
    ) {
        while let Some(event) = rx.recv().await {
            if self.deliver(&event).await {
                continue;
            }
            let Some(spool) = &spool else {
                drops.report(1, "no spool is configured");
                continue;
            };
            // Reserve before encoding so a busy disk cannot cause unnecessary work.
            let Ok(permit) = spool.try_reserve() else {
                drops.report(1, "spool queue is full or closed");
                continue;
            };
            match encode_line(&event) {
                Some(line) => {
                    permit.send(line);
                }
                None => drops.report(1, "event exceeds the spool line byte limit"),
            }
        }
    }
}

async fn run_sink(
    delivery: SentielDelivery,
    path: Option<PathBuf>,
    rx: mpsc::Receiver<Value>,
    drops: &DropReporter,
) {
    let Some(path) = path else {
        delivery.live(rx, None, drops).await;
        return;
    };
    let (spool_tx, mut spool_rx) = mpsc::channel(SPOOL_QUEUE_CAPACITY);
    let disk = async {
        match Spool::open(path, drops).await {
            Ok(spool) => {
                // The long-running HTTP replay never holds the append lock.
                // Live delivery and its failure queue also run during spool startup.
                tokio::join!(spool.write_batches(&mut spool_rx, drops), async {
                    if let Err(error) = spool.replay(&delivery, drops).await {
                        tracing::warn!(%error, "failed to replay Sentiel DLP spool");
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "failed to open Sentiel DLP spool");
                spool_rx.close();
                let mut count = 0;
                while spool_rx.recv().await.is_some() {
                    count += 1;
                }
                drops.report(count, "spool could not be opened");
            }
        }
    };
    tokio::join!(delivery.live(rx, Some(spool_tx), drops), disk);
}

fn encode_line(event: &Value) -> Option<Vec<u8>> {
    struct BoundedLine(Vec<u8>);

    impl Write for BoundedLine {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() >= LINE_BYTES - self.0.len() {
                return Err(io::Error::other("Sentiel spool line is too large"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut line = BoundedLine(Vec::new());
    serde_json::to_writer(&mut line, event).ok()?;
    line.0.push(b'\n');
    Some(line.0)
}

struct Spool {
    path: PathBuf,
    replacement: PathBuf,
    startup_bytes: u64,
    // Appends and the final replay commit serialize here. None means a failed
    // rollback or rename sync made continuing unsafe until the next startup.
    bytes: Mutex<Option<u64>>,
}

impl Spool {
    async fn open(path: PathBuf, drops: &DropReporter) -> io::Result<Self> {
        let mut replacement_name = path
            .file_name()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid Sentiel spool path")
            })?
            .to_os_string();
        replacement_name.push(".miser-replay.tmp");
        let replacement = path.with_file_name(replacement_name);
        let directory = parent(&path);
        fs::create_dir_all(directory).await?;
        remove_if_present(&replacement).await?;

        // Older versions left UUID-named replacements after an interruption.
        // Their contents were only copies: the canonical path was never removed.
        let mut entries = fs::read_dir(directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let candidate = Path::new(&name);
            if candidate
                .extension()
                .is_some_and(|extension| extension == "tmp")
                && candidate.file_stem().map(Path::new).is_some_and(|stem| {
                    stem.file_stem() == path.file_stem()
                        && stem
                            .extension()
                            .and_then(|id| id.to_str())
                            .is_some_and(|id| id.len() == 36 && Uuid::parse_str(id).is_ok())
                })
            {
                remove_if_present(&entry.path()).await?;
            }
        }

        let mut file = private_file()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .await?;
        let original = file.metadata().await?.len();
        let startup_bytes = last_complete_line(&mut file, original.min(FILE_BYTES)).await?;
        if startup_bytes < original {
            file.seek(SeekFrom::Start(startup_bytes)).await?;
            let dropped = count_records((&mut file).take(original - startup_bytes)).await?;
            file.set_len(startup_bytes).await?;
            drops.report(
                dropped,
                "discarding a spool tail beyond the byte limit or without a newline",
            );
        }
        file.sync_all().await?;
        sync_directory(directory).await?;
        Ok(Self {
            path,
            replacement,
            startup_bytes,
            bytes: Mutex::new(Some(startup_bytes)),
        })
    }

    async fn write_batches(&self, rx: &mut mpsc::Receiver<Vec<u8>>, drops: &DropReporter) {
        let mut batch = Vec::with_capacity(BATCH_RECORDS);
        let mut data = Vec::new();
        while rx.recv_many(&mut batch, BATCH_RECORDS).await != 0 {
            let deadline = Instant::now() + BATCH_WAIT;
            while batch.len() < BATCH_RECORDS {
                let remaining = BATCH_RECORDS - batch.len();
                if !matches!(
                    timeout_at(deadline, rx.recv_many(&mut batch, remaining)).await,
                    Ok(1..)
                ) {
                    break;
                }
            }
            self.append_batch(&batch, &mut data, drops).await;
            batch.clear();
        }
    }

    async fn append_batch(&self, batch: &[Vec<u8>], data: &mut Vec<u8>, drops: &DropReporter) {
        let mut bytes = self.bytes.lock().await;
        let Some(previous) = *bytes else {
            drops.report(batch.len() as u64, "spool is unavailable");
            return;
        };
        data.clear();
        let mut kept = 0;
        for line in batch {
            if previous + (data.len() + line.len()) as u64 <= FILE_BYTES {
                data.extend_from_slice(line);
                kept += 1;
            }
        }
        drops.report(batch.len() as u64 - kept, "spool byte limit reached");
        if data.is_empty() {
            return;
        }

        let result = async {
            let mut file = OpenOptions::new().append(true).open(&self.path).await?;
            let result = async {
                file.write_all(data).await?;
                file.flush().await?;
                file.sync_data().await
            }
            .await;
            if result.is_err() {
                drop(file);
                let rollback = async {
                    OpenOptions::new()
                        .write(true)
                        .open(&self.path)
                        .await?
                        .set_len(previous)
                        .await
                }
                .await;
                if let Err(error) = rollback {
                    tracing::warn!(%error, "failed to roll back a Sentiel DLP spool batch");
                    *bytes = None;
                }
            }
            result
        }
        .await;
        match result {
            Ok(()) => *bytes = Some(previous + data.len() as u64),
            Err(error) => {
                tracing::warn!(%error, "failed to persist a Sentiel DLP spool batch");
                drops.report(kept, "spool batch could not be persisted");
            }
        }
    }

    async fn replay(&self, delivery: &SentielDelivery, drops: &DropReporter) -> io::Result<()> {
        if self.startup_bytes == 0 {
            return Ok(());
        }
        let result = self.compact(delivery, drops).await;
        let cleanup = remove_if_present(&self.replacement).await;
        result.and(cleanup)
    }

    async fn compact(&self, delivery: &SentielDelivery, drops: &DropReporter) -> io::Result<()> {
        let mut source = BufReader::new(File::open(&self.path).await?.take(self.startup_bytes));
        let mut retained = BufWriter::new(
            private_file()
                .write(true)
                .create_new(true)
                .open(&self.replacement)
                .await?,
        );
        let mut line = Vec::new();
        let mut retained_bytes = 0;
        let mut invalid = 0;
        while (&mut source)
            .take(LINE_BYTES as u64)
            .read_until(b'\n', &mut line)
            .await?
            != 0
        {
            if !line.ends_with(b"\n") {
                // A legacy line may be arbitrarily long. Drain it without growing the buffer.
                discard_line_tail(&mut source).await?;
                invalid += 1;
            } else if let Ok(event) = serde_json::from_slice::<Value>(&line) {
                if !delivery.deliver(&event).await {
                    retained.write_all(&line).await?;
                    retained_bytes += line.len() as u64;
                }
            } else {
                invalid += 1;
            }
            line.clear();
        }
        if retained_bytes == self.startup_bytes {
            return Ok(());
        }
        drop(source);

        // Preserve all durable appends after the startup snapshot. Until the new
        // file is synced and renamed, the old file still holds every record.
        let mut bytes = self.bytes.lock().await;
        let current = bytes.ok_or_else(|| io::Error::other("Sentiel spool is unavailable"))?;
        let appended = current - self.startup_bytes;
        if appended > 0 {
            let mut tail = File::open(&self.path).await?;
            tail.seek(SeekFrom::Start(self.startup_bytes)).await?;
            if tokio::io::copy(&mut tail.take(appended), &mut retained).await? != appended {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete Sentiel spool tail",
                ));
            }
        }
        retained.flush().await?;
        retained.get_ref().sync_all().await?;
        drop(retained);
        fs::rename(&self.replacement, &self.path).await?;
        *bytes = None;
        sync_directory(parent(&self.path)).await?;
        *bytes = Some(retained_bytes + appended);
        drops.report(invalid, "discarding malformed or oversized spool lines");
        Ok(())
    }
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    options
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

async fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(directory).await?.sync_all().await?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

async fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

async fn last_complete_line(file: &mut File, mut end: u64) -> io::Result<u64> {
    let mut buf = [0; 8192];
    while end > 0 {
        let size = end.min(buf.len() as u64) as usize;
        let start = end - size as u64;
        file.seek(SeekFrom::Start(start)).await?;
        file.read_exact(&mut buf[..size]).await?;
        if let Some(newline) = buf[..size].iter().rposition(|&byte| byte == b'\n') {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

async fn discard_line_tail(input: &mut (impl AsyncBufRead + Unpin)) -> io::Result<()> {
    loop {
        let buf = input.fill_buf().await?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(newline) = buf.iter().position(|&byte| byte == b'\n') {
            input.consume(newline + 1);
            return Ok(());
        }
        let len = buf.len();
        input.consume(len);
    }
}

async fn count_records(file: impl tokio::io::AsyncRead + Unpin) -> io::Result<u64> {
    let mut input = BufReader::new(file);
    let mut count = 0;
    let mut partial = false;
    loop {
        let buf = input.fill_buf().await?;
        if buf.is_empty() {
            return Ok(count + u64::from(partial));
        }
        count += buf.iter().filter(|&&byte| byte == b'\n').count() as u64;
        partial = !buf.ends_with(b"\n");
        let len = buf.len();
        input.consume(len);
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::*;

    const DEADLINE: Duration = Duration::from_secs(5);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("miser-spool-{}", Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("audit.jsonl")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn endpoint<F, Fut>(handler: F) -> (DlpSentielConfig, JoinHandle<()>)
    where
        F: Fn(Value) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = StatusCode> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = DlpSentielConfig {
            url: format!("http://{}", listener.local_addr().unwrap()),
            token_env: String::new(),
            timeout_ms: 5_000,
            max_attempts: 1,
            retry_backoff_ms: 1,
            ..DlpSentielConfig::default()
        };
        let app = axum::Router::new().route(
            "/api/events",
            axum::routing::post(move |axum::Json(event): axum::Json<Value>| handler(event)),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (config, server)
    }

    fn jsonl(events: &[Value]) -> Vec<u8> {
        let mut lines = Vec::new();
        for event in events {
            serde_json::to_writer(&mut lines, event).unwrap();
            lines.push(b'\n');
        }
        lines
    }

    fn full_line(extra: usize) -> Value {
        let mut event = json!({"session_id": "length fixture", "data": ""});
        let padding = LINE_BYTES - jsonl(std::slice::from_ref(&event)).len() + extra;
        event["data"] = Value::String("x".repeat(padding));
        event
    }

    #[tokio::test]
    async fn spool_replay_retires_only_acknowledged_events() {
        let dir = TestDirectory::new();
        let path = dir.path();
        let acknowledged = json!({"session_id": "accepted"});
        let retained = json!({"session_id": "retry-on-restart"});
        let appended = json!({"session_id": "spooled-during-replay"});
        let original = jsonl(&[acknowledged.clone(), full_line(1), retained.clone()]);
        fs::write(&path, &original).await.unwrap();

        let (received, mut requests) = mpsc::channel(4);
        let permit = Arc::new(Notify::new());
        let handler_permit = Arc::clone(&permit);
        let (mut config, server) = endpoint(move |event| {
            let received = received.clone();
            let permit = Arc::clone(&handler_permit);
            async move {
                let accept = event["session_id"] == "accepted";
                received.send(event).await.unwrap();
                if accept {
                    permit.notified().await;
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }
        })
        .await;
        config.max_attempts = 2;
        let metrics = Arc::new(Metrics::new().unwrap());
        let delivery = SentielDelivery::new(&config, Arc::clone(&metrics)).unwrap();
        let drops = DropReporter::new(Arc::clone(&metrics), 0);
        let spool = Spool::open(path.clone(), &drops).await.unwrap();
        let (result, ()) = timeout(DEADLINE, async {
            tokio::join!(spool.replay(&delivery, &drops), async {
                assert_eq!(requests.recv().await, Some(acknowledged));
                assert_eq!(
                    fs::read(&path).await.unwrap(),
                    original,
                    "backlog must survive until acknowledgement"
                );
                spool
                    .append_batch(&[encode_line(&appended).unwrap()], &mut Vec::new(), &drops)
                    .await;
                permit.notify_one();
            })
        })
        .await
        .unwrap();
        result.unwrap();

        assert_eq!(
            fs::read(&path).await.unwrap(),
            jsonl(&[retained.clone(), appended])
        );
        assert_eq!(requests.try_recv().unwrap(), retained);
        assert_eq!(requests.try_recv().unwrap(), retained);
        assert!(requests.try_recv().is_err());
        assert_eq!(metrics.dlp_events_sent_total.get(), 1);
        assert_eq!(metrics.dlp_events_failed_total.get(), 1);
        assert_eq!(
            metrics.dlp_events_dropped_total.get(),
            1,
            "overlong line was retired without delivery"
        );
        server.abort();
    }

    #[tokio::test]
    async fn spool_caps_disk_and_meters_drops_during_sustained_failure() {
        let dir = TestDirectory::new();
        let path = dir.path();
        let (config, server) =
            endpoint(|_| std::future::ready(StatusCode::SERVICE_UNAVAILABLE)).await;
        let metrics = Arc::new(Metrics::new().unwrap());
        let delivery = SentielDelivery::new(&config, Arc::clone(&metrics)).unwrap();
        let drops = DropReporter::new(Arc::clone(&metrics), 0);
        let fits = FILE_BYTES as usize / LINE_BYTES;
        let failures = fits + 33;
        let (tx, rx) = mpsc::channel(failures);
        tx.try_send(full_line(1)).unwrap();
        let event = full_line(0);
        for _ in 1..failures {
            tx.try_send(event.clone()).unwrap();
        }
        drop(tx);
        timeout(DEADLINE, run_sink(delivery, Some(path.clone()), rx, &drops))
            .await
            .unwrap();

        assert_eq!(metrics.dlp_events_failed_total.get(), failures as u64);
        assert_eq!(
            metrics.dlp_events_dropped_total.get(),
            (failures - fits) as u64
        );
        assert_eq!(fs::read(path).await.unwrap(), jsonl(&[event]).repeat(fits));
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn spool_live_delivery_does_not_wait_for_slow_startup_backlog() {
        let dir = TestDirectory::new();
        let path = dir.path();
        let backlog: Vec<_> = (0..256).map(|id| json!({"backlog": id})).collect();
        fs::write(&path, jsonl(&backlog)).await.unwrap();
        let (received, mut requests) = mpsc::channel(2);
        let permit = Arc::new(Notify::new());
        let handler_permit = Arc::clone(&permit);
        let (config, server) = endpoint(move |event| {
            let received = received.clone();
            let permit = Arc::clone(&handler_permit);
            async move {
                if event["backlog"] == 0 {
                    received.send(event).await.unwrap();
                    permit.notified().await;
                } else if event["session_id"] == "live" {
                    received.send(event).await.unwrap();
                }
                StatusCode::OK
            }
        })
        .await;
        let metrics = Arc::new(Metrics::new().unwrap());
        let delivery = SentielDelivery::new(&config, Arc::clone(&metrics)).unwrap();
        let drops = DropReporter::new(Arc::clone(&metrics), 0);
        let (tx, rx) = mpsc::channel(1);
        let worker_path = path.clone();
        let worker =
            tokio::spawn(async move { run_sink(delivery, Some(worker_path), rx, &drops).await });

        let live = json!({"session_id": "live"});
        timeout(DEADLINE, async {
            assert_eq!(requests.recv().await.as_ref(), backlog.first());
            tx.try_send(live.clone()).unwrap();
            assert_eq!(requests.recv().await, Some(live));
            drop(tx);
            permit.notify_one();
            worker.await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(
            metrics.dlp_events_sent_total.get(),
            (backlog.len() + 1) as u64
        );
        assert!(fs::read(path).await.unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn spool_recovery_caps_legacy_file_and_removes_replay_artifacts() {
        let dir = TestDirectory::new();
        let path = dir.path();
        let line = jsonl(&[full_line(0)]);
        let preserved = line.repeat(FILE_BYTES as usize / LINE_BYTES);
        let mut original = preserved.clone();
        original.extend_from_slice(&line);
        original.extend_from_slice(b"{\"unfinished\":");
        fs::write(&path, original).await.unwrap();
        let legacy = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        let replacement = path.with_file_name("audit.jsonl.miser-replay.tmp");
        fs::write(&legacy, &line).await.unwrap();
        fs::write(&replacement, &line).await.unwrap();
        let unrelated = dir.0.join(format!("other.{}.tmp", Uuid::new_v4()));
        fs::write(&unrelated, &line).await.unwrap();

        let metrics = Arc::new(Metrics::new().unwrap());
        let drops = DropReporter::new(Arc::clone(&metrics), 0);
        Spool::open(path.clone(), &drops).await.unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), preserved);
        assert_eq!(fs::read(&unrelated).await.unwrap(), line);
        assert!(!legacy.exists());
        assert!(!replacement.exists());
        assert_eq!(metrics.dlp_events_dropped_total.get(), 2);
    }
}
