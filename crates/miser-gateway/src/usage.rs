//! Rotating usage ledger and aggregation.
//!
//! Chat completions (including cache hits) and judges write JSONL rows to
//! the active segment. Reports cover it and the immediately preceding segment
//! only. Retention is by bytes in append order, not by timestamp; each report
//! applies its time window to the original timestamps in both segments.

use crate::request_controls::MAX_LABEL_BYTES;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
// Accommodates all label fields even at JSON's maximum sixfold escaping expansion.
const MAX_LINE_BYTES: usize = 16 * 1024;

/// One settled chat completion or judge call, attributed to its API key and client.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UsageRecord {
    /// Unix timestamp (seconds).
    pub ts: u64,
    #[serde(serialize_with = "serialize_label")]
    pub key_id: String,
    /// Client/application label from the key ("-" when unset).
    #[serde(serialize_with = "serialize_label")]
    pub client: String,
    #[serde(serialize_with = "serialize_label")]
    pub model: String,
    /// Model as requested by the client; "auto" routes through
    /// classification. Kept separate from `model`, which is the model that
    /// actually served the request.
    #[serde(default, serialize_with = "serialize_label")]
    pub requested_model: String,
    #[serde(serialize_with = "serialize_label")]
    pub tier: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
    pub latency_ms: u64,
    /// True when served from either response cache.
    pub cached: bool,
    /// Whether this row represents a judge call rather than a chat completion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub judge_call: bool,
    pub status: u16,
    #[serde(serialize_with = "serialize_label")]
    pub request_id: String,
}

fn serialize_label<S: serde::Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
    let mut end = value.len().min(MAX_LABEL_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    serializer.serialize_str(&value[..end])
}

/// Aggregate rollups over a window, serialised straight into the admin API.
#[derive(Clone, Debug, Default, Serialize)]
pub struct UsageSummary {
    pub requests: u64,
    pub judge_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
    pub by_model: BTreeMap<String, ModelUsage>,
    pub by_tier: BTreeMap<String, u64>,
    pub by_key: BTreeMap<String, KeyUsage>,
    pub by_client: BTreeMap<String, ClientUsage>,
    /// Usage per UTC day (YYYY-MM-DD), oldest first.
    pub by_day: BTreeMap<String, DayUsage>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ModelUsage {
    pub requests: u64,
    pub judge_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct KeyUsage {
    pub client: String,
    pub requests: u64,
    pub judge_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ClientUsage {
    pub requests: u64,
    pub judge_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DayUsage {
    pub requests: u64,
    pub judge_calls: u64,
    pub cost_usd: f64,
}

pub struct UsageLedger {
    path: PathBuf,
    previous: PathBuf,
    segment_bytes: u64,
    write_lock: Mutex<()>,
}

impl UsageLedger {
    pub fn new(path: PathBuf) -> Self {
        Self::with_segment_bytes(path, SEGMENT_BYTES)
    }

    fn with_segment_bytes(path: PathBuf, segment_bytes: u64) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let ledger = Self {
            previous: with_suffix(&path, ".1"),
            path,
            segment_bytes,
            write_lock: Mutex::new(()),
        };
        for path in [&ledger.previous, &ledger.path] {
            if let Err(error) = ledger.trim_segment(path) {
                tracing::warn!(path = %path.display(), %error, "could not trim oversized usage segment");
            }
        }
        ledger
    }

    /// Append one settled completion or judge call. Failures are best-effort
    /// analytics (the response has already been produced).
    pub fn record(&self, record: &UsageRecord) {
        let Ok(mut line) = serde_json::to_vec(record) else {
            return;
        };
        line.push(b'\n');
        if line.len() > MAX_LINE_BYTES || line.len() as u64 > self.segment_bytes {
            tracing::warn!(path = %self.path.display(), bytes = line.len(), "usage record exceeds the line or segment limit");
            return;
        }
        let Ok(_guard) = self.write_lock.lock() else {
            return;
        };
        if let Err(error) = self.append_line(&line) {
            tracing::warn!(path = %self.path.display(), %error, "could not append usage record");
        }
    }

    fn open_active(&self) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)
    }

    fn append_line(&self, line: &[u8]) -> io::Result<()> {
        let mut file = self.open_active()?;
        let mut len = file.metadata()?.len();
        if len > self.segment_bytes {
            // Retry a legacy trim that may have failed at startup.
            drop(file);
            self.trim_segment(&self.path)?;
            file = self.open_active()?;
            len = file.metadata()?.len();
        }
        let mut last_byte = *b"\n";
        if len != 0 {
            file.seek(SeekFrom::Start(len - 1))?;
            file.read_exact(&mut last_byte)?;
        }
        let needs_separator = last_byte[0] != b'\n';
        if len + u64::from(needs_separator) + line.len() as u64 > self.segment_bytes {
            drop(file);
            // Replacing the previous segment in one rename also leaves a
            // readable archive if opening the new active segment fails.
            fs::rename(&self.path, &self.previous)?;
            tracing::info!(path = %self.path.display(), archive = %self.previous.display(), segment_bytes = self.segment_bytes, "rotated usage ledger (retaining one previous segment)");
            file = self.open_active()?;
        } else if needs_separator {
            // Do not concatenate a new record to an interrupted write.
            file.write_all(b"\n")?;
        }
        file.write_all(line)
    }

    fn trim_segment(&self, path: &Path) -> io::Result<()> {
        let Some((file, metadata)) = open_segment(path)? else {
            return Ok(());
        };
        let len = metadata.len();
        if len <= self.segment_bytes {
            return Ok(());
        }
        let mut tail = retained_tail(file, len, self.segment_bytes)?;
        // Stage beside the ledger so a failed migration leaves the original
        // untouched, and retry with the same staging path after a crash.
        let staging = with_suffix(&self.path, ".retaining");
        match fs::remove_file(&staging) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)?;
        let result = (|| -> io::Result<u64> {
            output.set_permissions(metadata.permissions())?;
            let retained_bytes = io::copy(&mut tail, &mut output)?;
            output.sync_all()?;
            drop(output);
            fs::rename(&staging, path)?;
            Ok(retained_bytes)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staging);
        }
        let retained_bytes = result?;
        tracing::warn!(path = %path.display(), original_bytes = len, retained_bytes, "trimmed oversized usage segment to its newest complete lines");
        Ok(())
    }

    /// [`Self::summarize`] off the async runtime.
    ///
    /// `summarize` is synchronous blocking IO with no await point, so calling it
    /// straight from an async handler blocked a runtime worker for the whole
    /// scan and the surrounding `TimeoutLayer` could not interrupt it -- the
    /// work ran to completion (or to OOM) regardless of the deadline.
    pub async fn summarize_blocking(
        self: &std::sync::Arc<Self>,
        since_ts: Option<u64>,
        key_id: Option<String>,
        client: Option<String>,
    ) -> UsageSummary {
        let ledger = std::sync::Arc::clone(self);
        match tokio::task::spawn_blocking(move || {
            ledger.summarize(since_ts, key_id.as_deref(), client.as_deref())
        })
        .await
        {
            Ok(summary) => summary,
            Err(error) => {
                // Report the failed scan to operators even though this best-effort
                // endpoint has no error field in its summary response.
                tracing::error!(
                    error = %error,
                    "usage aggregation failed; reporting an empty summary"
                );
                UsageSummary::default()
            }
        }
    }

    /// Aggregate retained usage records matching the time and attribution
    /// filters. The selected window can reach further back than retention.
    pub fn summarize(
        &self,
        since_ts: Option<u64>,
        key_id: Option<&str>,
        client: Option<&str>,
    ) -> UsageSummary {
        let segments = {
            let Ok(_guard) = self.write_lock.lock() else {
                return UsageSummary::default();
            };
            // Open and size both files under one lock so a concurrent rotation
            // cannot make a scan miss or double-count a segment. The handles
            // survive renames; parsing never holds up usage writes.
            [&self.previous, &self.path].map(|path| match open_segment(path) {
                Ok(segment) => segment.map(|(file, metadata)| (path, file, metadata.len())),
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "could not open usage segment");
                    None
                }
            })
        };
        let mut summary = UsageSummary::default();
        let mut line = Vec::new();
        for (path, file, len) in segments.into_iter().flatten() {
            if len > self.segment_bytes {
                tracing::warn!(path = %path.display(), bytes = len, segment_bytes = self.segment_bytes, "reporting only the tail of an oversized usage segment");
            }
            let result = retained_tail(file, len, self.segment_bytes).and_then(|reader| {
                scan_segment(reader, &mut line, |record| {
                    if !since_ts.is_some_and(|since| record.ts < since)
                        && !key_id.is_some_and(|want| record.key_id != want)
                        && !client.is_some_and(|want| record.client != want)
                    {
                        summary.add(record);
                    }
                })
            });
            match result {
                Ok(0) => {}
                Ok(skipped) => {
                    tracing::warn!(path = %path.display(), skipped, "skipped oversized lines in usage segment");
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "could not read usage segment");
                }
            }
        }
        summary.round_costs();
        summary
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn open_segment(path: &Path) -> io::Result<Option<(fs::File, fs::Metadata)>> {
    match fs::File::open(path) {
        Ok(file) => {
            let metadata = file.metadata()?;
            Ok(Some((file, metadata)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn retained_tail(
    mut file: fs::File,
    len: u64,
    segment_bytes: u64,
) -> io::Result<io::BufReader<io::Take<fs::File>>> {
    let start = len.saturating_sub(segment_bytes);
    let mut previous_byte = *b"\n";
    if start != 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        file.read_exact(&mut previous_byte)?;
    }
    let mut reader = io::BufReader::new(file.take(len - start));
    if previous_byte[0] != b'\n' {
        // A suffix of a discarded row must never be interpreted as a record.
        reader.skip_until(b'\n')?;
    }
    Ok(reader)
}

fn scan_segment(
    mut reader: impl BufRead,
    line: &mut Vec<u8>,
    mut visit: impl FnMut(UsageRecord),
) -> io::Result<usize> {
    let mut oversized = 0;
    loop {
        line.clear();
        if (&mut reader)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', line)?
            == 0
        {
            return Ok(oversized);
        }
        if line.len() > MAX_LINE_BYTES {
            oversized += 1;
            if line.last() != Some(&b'\n') {
                reader.skip_until(b'\n')?;
            }
        } else if let Ok(record) = serde_json::from_slice(line) {
            visit(record);
        }
    }
}

impl UsageSummary {
    fn add(&mut self, record: UsageRecord) {
        let requests = u64::from(!record.judge_call);
        let judge_calls = u64::from(record.judge_call);
        self.requests += requests;
        self.judge_calls += judge_calls;
        self.prompt_tokens = self.prompt_tokens.saturating_add(record.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(record.completion_tokens);
        self.cost_usd += record.cost_usd;

        let model = self.by_model.entry(record.model).or_default();
        model.requests += requests;
        model.judge_calls += judge_calls;
        model.prompt_tokens = model.prompt_tokens.saturating_add(record.prompt_tokens);
        model.completion_tokens = model
            .completion_tokens
            .saturating_add(record.completion_tokens);
        model.cost_usd += record.cost_usd;

        if !record.judge_call {
            *self.by_tier.entry(record.tier).or_default() += 1;
        }

        let key = self.by_key.entry(record.key_id).or_default();
        if key.client != record.client {
            key.client.clone_from(&record.client);
        }
        key.requests += requests;
        key.judge_calls += judge_calls;
        key.prompt_tokens = key.prompt_tokens.saturating_add(record.prompt_tokens);
        key.completion_tokens = key
            .completion_tokens
            .saturating_add(record.completion_tokens);
        key.cost_usd += record.cost_usd;

        let client = self.by_client.entry(record.client).or_default();
        client.requests += requests;
        client.judge_calls += judge_calls;
        client.prompt_tokens = client.prompt_tokens.saturating_add(record.prompt_tokens);
        client.completion_tokens = client
            .completion_tokens
            .saturating_add(record.completion_tokens);
        client.cost_usd += record.cost_usd;

        let day = day_of(record.ts).unwrap_or_else(|| "unknown".into());
        let day = self.by_day.entry(day).or_default();
        day.requests += requests;
        day.judge_calls += judge_calls;
        day.cost_usd += record.cost_usd;
    }

    fn round_costs(&mut self) {
        // Round once after both segments have contributed to each bucket.
        self.cost_usd = round_micros(self.cost_usd);
        for v in self.by_model.values_mut() {
            v.cost_usd = round_micros(v.cost_usd);
        }
        for v in self.by_key.values_mut() {
            v.cost_usd = round_micros(v.cost_usd);
        }
        for v in self.by_client.values_mut() {
            v.cost_usd = round_micros(v.cost_usd);
        }
        for v in self.by_day.values_mut() {
            v.cost_usd = round_micros(v.cost_usd);
        }
    }
}

/// UTC calendar day (YYYY-MM-DD) for a unix timestamp.
fn day_of(ts: u64) -> Option<String> {
    let days = ts / 86_400;
    // Days since epoch to civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// Trim floating-point noise from a reported dollar amount without destroying
/// small values.
///
/// This used to round to whole cents, which silently reported any bucket under
/// half a cent as `$0.00` -- and a single cheap completion costs a small
/// fraction of a cent, so per-request, per-model, per-key, per-client and
/// per-day costs all read as free. Six decimals keeps the sums free of
/// `0.30000000000000004`-style artefacts while staying far below the precision
/// any real spend is quoted at.
fn round_micros(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(label: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "miser_test_usage_{}_{}_{seq}_{label}.jsonl",
            std::process::id(),
            nanos
        ))
    }

    fn record(
        ts: u64,
        key_id: &str,
        client: &str,
        model: &str,
        requested: &str,
        cost: f64,
    ) -> UsageRecord {
        UsageRecord {
            ts,
            key_id: key_id.into(),
            client: client.into(),
            model: model.into(),
            requested_model: requested.into(),
            tier: "standard".into(),
            prompt_tokens: 100,
            completion_tokens: 50,
            cost_usd: cost,
            latency_ms: 10,
            cached: false,
            judge_call: false,
            status: 200,
            request_id: format!("r-{ts}-{key_id}-{model}"),
        }
    }

    #[test]
    fn summarize_aggregates_totals_and_attribution() {
        let path = temp_path("aggregate");
        let ledger = UsageLedger::new(path);
        ledger.record(&record(1000, "k1", "cli", "m/served", "auto", 0.111));
        ledger.record(&record(1001, "k2", "web", "m/served", "m/served", 0.111));
        ledger.record(&record(1002, "k1", "cli", "m/other", "auto", 1.0));

        let summary = ledger.summarize(None, None, None);
        assert_eq!(summary.requests, 3);
        assert_eq!(summary.prompt_tokens, 300);
        assert_eq!(summary.completion_tokens, 150);
        // Reported to micro-dollar precision, not whole cents: 0.111 + 0.111 +
        // 1.0 is 1.222, and truncating it to 1.22 would both lose real spend
        // and, at the small end of the range, report a whole request as free.
        assert!(
            (summary.cost_usd - 1.222).abs() < 1e-9,
            "cost should keep micro-dollar precision: {}",
            summary.cost_usd
        );
        // Float noise is still trimmed: 0.1 + 0.2 must not serialise as
        // 0.30000000000000004.
        let noisy = UsageLedger::new(temp_path("noise"));
        noisy.record(&record(1, "k", "c", "m", "t", 0.1));
        noisy.record(&record(2, "k", "c", "m", "t", 0.2));
        assert_eq!(noisy.summarize(None, None, None).cost_usd, 0.3);

        // Attribution uses the serving model; requested_model is carried on
        // the record but never merged into by_model buckets.
        assert_eq!(summary.by_model["m/served"].requests, 2);
        assert_eq!(summary.by_model["m/served"].prompt_tokens, 200);
        assert_eq!(summary.by_model["m/other"].requests, 1);
        assert_eq!(summary.by_tier["standard"], 3);

        let k1 = &summary.by_key["k1"];
        assert_eq!(k1.client, "cli");
        assert_eq!(k1.requests, 2);
        assert_eq!(k1.prompt_tokens, 200);
        assert_eq!(summary.by_key["k2"].client, "web");

        assert_eq!(summary.by_client["cli"].requests, 2);
        assert_eq!(summary.by_client["web"].requests, 1);
    }

    #[test]
    fn judge_usage_adds_spend_and_tokens_but_not_completion_requests() {
        let path = temp_path("judge");
        fs::write(
            &path,
            concat!(
                r#"{"ts":1,"key_id":"k1","client":"cli","model":"answer","tier":"standard","#,
                r#""prompt_tokens":10,"completion_tokens":5,"cost_usd":0.0000016,"#,
                r#""latency_ms":1,"cached":false,"status":200,"request_id":"first"}"#,
                "\n"
            ),
        )
        .unwrap();
        let ledger = UsageLedger::new(path.clone());
        let mut cached = record(2, "k1", "cli", "answer", "auto", 0.0);
        cached.cached = true;
        cached.prompt_tokens = 0;
        cached.completion_tokens = 0;
        ledger.record(&cached);

        let mut judge = record(3, "k1", "cli", "judge", "auto", 0.0000026);
        judge.judge_call = true;
        judge.tier = "judge".into();
        judge.prompt_tokens = 7;
        judge.completion_tokens = 2;
        judge.request_id = "first".into();
        ledger.record(&judge);
        let other_judge = UsageRecord {
            ts: 86_400,
            key_id: "k2".into(),
            client: "web".into(),
            request_id: "other".into(),
            ..judge
        };
        ledger.record(&other_judge);

        let all = ledger.summarize(None, None, None);
        let filtered = ledger.summarize(None, Some("k1"), None);
        let later = ledger.summarize(Some(86_400), None, Some("web"));
        fs::remove_file(path).unwrap();

        assert_eq!((all.requests, all.judge_calls), (2, 2));
        assert_eq!((all.prompt_tokens, all.completion_tokens), (24, 9));
        assert_eq!(all.cost_usd, 0.000007);
        assert_eq!(all.by_model["judge"].judge_calls, 2);
        assert_eq!(all.by_key["k2"].judge_calls, 1);
        assert_eq!(all.by_client["web"].judge_calls, 1);
        assert_eq!(all.by_day["1970-01-02"].judge_calls, 1);
        assert_eq!((later.requests, later.judge_calls), (0, 1));
        assert_eq!((later.prompt_tokens, later.completion_tokens), (7, 2));
        assert_eq!(later.cost_usd, 0.000003);
        assert!(later.by_tier.is_empty());

        assert_eq!((filtered.requests, filtered.judge_calls), (2, 1));
        assert_eq!(
            (filtered.prompt_tokens, filtered.completion_tokens),
            (17, 7)
        );
        assert_eq!(filtered.cost_usd, 0.000004);
        assert_eq!(filtered.by_tier, BTreeMap::from([("standard".into(), 2)]));
        let answer = &filtered.by_model["answer"];
        assert_eq!((answer.requests, answer.judge_calls), (2, 0));
        let judge = &filtered.by_model["judge"];
        assert_eq!((judge.requests, judge.judge_calls), (0, 1));
        assert_eq!((judge.prompt_tokens, judge.completion_tokens), (7, 2));
        assert_eq!(judge.cost_usd, 0.000003);
        let key = &filtered.by_key["k1"];
        assert_eq!((key.requests, key.judge_calls), (2, 1));
        assert_eq!((key.prompt_tokens, key.completion_tokens), (17, 7));
        assert_eq!(key.cost_usd, 0.000004);
        let client = &filtered.by_client["cli"];
        assert_eq!((client.requests, client.judge_calls), (2, 1));
        assert_eq!((client.prompt_tokens, client.completion_tokens), (17, 7));
        assert_eq!(client.cost_usd, 0.000004);
        let day = &filtered.by_day["1970-01-01"];
        assert_eq!((day.requests, day.judge_calls), (2, 1));
        assert_eq!(day.cost_usd, 0.000004);
    }

    #[test]
    fn a_token_total_beyond_the_counter_range_does_not_erase_usage() {
        let path = temp_path("large_total");
        let ledger = UsageLedger::new(path.clone());
        let mut large = record(1000, "k", "cli", "m", "m", 0.1);
        large.prompt_tokens = u64::MAX;
        ledger.record(&large);
        ledger.record(&record(1001, "k", "cli", "m", "m", 0.1));
        let summary = ledger.summarize(None, None, None);
        fs::remove_file(path).unwrap();
        assert_eq!(summary.requests, 2);
        assert_eq!(summary.prompt_tokens, u64::MAX);
        assert_eq!(summary.by_model["m"].prompt_tokens, u64::MAX);
        assert_eq!(summary.by_key["k"].prompt_tokens, u64::MAX);
        assert_eq!(summary.by_client["cli"].prompt_tokens, u64::MAX);
    }

    #[test]
    fn summarize_filters_by_since_key_and_client() {
        let path = temp_path("filters");
        let ledger = UsageLedger::new(path);
        ledger.record(&record(1000, "k1", "cli", "m", "m", 0.5));
        ledger.record(&record(2000, "k1", "cli", "m", "m", 0.5));
        ledger.record(&record(3000, "k2", "cli", "m", "m", 0.5));
        ledger.record(&record(4000, "k1", "web", "m", "m", 0.5));

        assert_eq!(
            ledger.summarize(Some(2000), None, None).requests,
            3,
            "since excludes older"
        );
        assert_eq!(
            ledger.summarize(None, Some("k1"), None).requests,
            3,
            "key filter"
        );
        assert_eq!(
            ledger.summarize(None, None, Some("web")).requests,
            1,
            "client filter"
        );
        assert_eq!(
            ledger
                .summarize(Some(2000), Some("k1"), Some("cli"))
                .requests,
            1,
            "filters combine"
        );
    }

    #[test]
    fn summarize_tolerates_missing_and_corrupt_files() {
        let path = temp_path("corrupt");
        // Missing file: default summary, not a panic.
        assert_eq!(
            UsageLedger::new(path.clone())
                .summarize(None, None, None)
                .requests,
            0
        );

        std::fs::write(
            &path,
            "{\"ts\":1,\"key_id\":\"k\",\"client\":\"c\",\"model\":\"m\",\
             \"requested_model\":\"m\",\"tier\":\"trivial\",\"prompt_tokens\":1,\
             \"completion_tokens\":1,\"cost_usd\":0.0,\"latency_ms\":1,\"cached\":false,\
             \"status\":200,\"request_id\":\"ok\"}\n\
             this line is not json\n\
             {\"ts\":2\n",
        )
        .unwrap();
        let summary = UsageLedger::new(path).summarize(None, None, None);
        assert_eq!(
            summary.requests, 1,
            "corrupt lines skipped, valid ones counted"
        );
    }

    #[test]
    fn records_after_a_torn_tail_still_count() {
        let path = temp_path("torn");
        fs::write(&path, b"{\"ts\":1,").unwrap();
        let ledger = UsageLedger::new(path.clone());
        ledger.record(&record(2, "k", "cli", "actual-model", "auto", 0.01));
        let summary = ledger.summarize(None, None, None);
        fs::remove_file(path).unwrap();
        assert_eq!(summary.requests, 1);
        assert_eq!(summary.by_model["actual-model"].requests, 1);
    }

    #[test]
    fn records_append_across_ledger_instances_and_create_parent_dirs() {
        let nested = temp_path("append").with_extension("d").join("usage.jsonl");
        {
            let first = UsageLedger::new(nested.clone());
            first.record(&record(1, "k", "cli", "m", "m", 0.1));
        }
        assert!(nested.exists(), "record creates missing parent directories");
        let second = UsageLedger::new(nested.clone());
        second.record(&record(2, "k", "cli", "m", "m", 0.1));
        let summary = second.summarize(None, None, None);
        assert_eq!(summary.requests, 2, "append-only ledger survives re-open");
        assert_eq!(summary.by_key["k"].requests, 2);
    }

    #[test]
    fn rotation_retains_one_previous_segment_and_uses_record_timestamps() {
        let path = temp_path("rotation");
        // Append out of timestamp order to verify filters never infer a row's time
        // from its segment or take the newest rows to be those in the active file.
        let oldest = record(259_200, "old", "cli", "old", "auto", 1.0);
        let mut judge = record(172_800, "k", "cli", "judge", "auto", 0.0000004);
        judge.judge_call = true;
        let mut cached = record(60, "k", "cli", "answer", "auto", 0.0000004);
        cached.cached = true;
        let segment_bytes = [&oldest, &judge, &cached]
            .map(|row| serde_json::to_vec(row).unwrap().len() as u64 + 1)
            .into_iter()
            .max()
            .unwrap();
        let ledger = UsageLedger::with_segment_bytes(path.clone(), segment_bytes);
        ledger.record(&oldest);
        ledger.record(&judge);
        let first = ledger.summarize(None, None, None);
        assert_eq!((first.requests, first.judge_calls), (1, 1));
        drop(ledger);

        let ledger = UsageLedger::with_segment_bytes(path.clone(), segment_bytes);
        ledger.record(&cached);
        let all = ledger.summarize(None, None, None);
        let recent = ledger.summarize(Some(86_400), Some("k"), Some("cli"));
        for path in [&path, &ledger.previous] {
            assert!(fs::metadata(path).unwrap().len() <= segment_bytes);
            fs::remove_file(path).unwrap();
        }
        assert_eq!((all.requests, all.judge_calls), (1, 1));
        assert!(!all.by_model.contains_key("old"));
        assert_eq!(all.by_key["k"].cost_usd, 0.000001);
        assert_eq!(all.by_tier["standard"], 1);
        assert_eq!((recent.requests, recent.judge_calls), (0, 1));
        assert_eq!(recent.by_day["1970-01-03"].judge_calls, 1);
    }

    #[test]
    fn oversized_legacy_segment_keeps_only_whole_retained_rows() {
        let path = temp_path("legacy_trim");
        let mut bytes = vec![b' '; 320];
        let cut = bytes.len();
        let discarded = record(86_400, "k", "cli", "old", "auto", 1.0);
        serde_json::to_writer(&mut bytes, &discarded).unwrap();
        bytes.push(b'\n');
        let keep = serde_json::to_vec(&record(2, "k", "cli", "kept", "auto", 0.5)).unwrap();
        bytes.extend_from_slice(&keep);
        fs::write(&path, &bytes).unwrap();

        // The size cutoff lands exactly at the JSON inside the first line;
        // even a parseable suffix is not a whole retained line.
        let ledger = UsageLedger::with_segment_bytes(path.clone(), (bytes.len() - cut) as u64);
        let all = ledger.summarize(None, None, None);
        let recent = ledger.summarize(Some(86_400), None, None);
        assert_eq!(fs::read(&path).unwrap(), keep);
        fs::remove_file(path).unwrap();
        assert_eq!(all.requests, 1);
        assert_eq!(all.by_day["1970-01-01"].cost_usd, 0.5);
        assert_eq!(recent.requests, 0);
    }

    #[test]
    fn oversized_historical_line_does_not_consume_the_following_row() {
        let path = temp_path("oversized_line");
        let mut bytes = vec![b' '; MAX_LINE_BYTES * 2];
        let discarded = record(86_400, "k", "cli", "discarded", "auto", 1.0);
        serde_json::to_writer(&mut bytes, &discarded).unwrap();
        bytes.push(b'\n');
        serde_json::to_writer(&mut bytes, &record(2, "k", "cli", "kept", "auto", 0.5)).unwrap();
        fs::write(&path, bytes).unwrap();
        let ledger = UsageLedger::new(path.clone());
        let all = ledger.summarize(None, None, None);
        let recent = ledger.summarize(Some(86_400), None, None);
        fs::remove_file(path).unwrap();
        assert_eq!(all.requests, 1);
        assert_eq!(all.by_model["kept"].cost_usd, 0.5);
        assert_eq!(recent.requests, 0);
    }

    #[test]
    fn cached_usage_written_directly_has_bounded_utf8_labels() {
        let path = temp_path("bounded_labels");
        let ledger = UsageLedger::new(path.clone());
        // NUL exercises JSON escaping; the next character crosses the byte cap.
        let prefix = "\0".repeat(255);
        let label = format!("{prefix}é-trailing");
        let mut cached = record(1, &label, &label, &label, &label, 0.0);
        cached.tier = label.clone();
        cached.request_id = label;
        cached.cached = true;
        ledger.record(&cached);

        let written: UsageRecord = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let summary = ledger.summarize(None, Some(&prefix), Some(&prefix));
        fs::remove_file(path).unwrap();
        for label in [
            written.key_id,
            written.client,
            written.model,
            written.requested_model,
            written.tier,
            written.request_id,
        ] {
            assert_eq!(label, prefix);
        }
        assert_eq!(summary.requests, 1);
        assert_eq!(summary.by_model[&prefix].requests, 1);
    }

    #[test]
    fn summarize_buckets_by_utc_calendar_day() {
        let path = temp_path("days");
        let ledger = UsageLedger::new(path);
        // 2026-01-01T00:00:00Z, 2026-01-01T23:59:59Z, 2026-01-02T00:00:00Z.
        let day_start: u64 = 1_767_225_600;
        ledger.record(&record(day_start, "k", "c", "m", "m", 0.25));
        ledger.record(&record(day_start + 86_399, "k", "c", "m", "m", 0.25));
        ledger.record(&record(day_start + 86_400, "k", "c", "m", "m", 1.0));

        let summary = ledger.summarize(None, None, None);
        let days: Vec<String> = summary.by_day.keys().cloned().collect();
        assert_eq!(
            days,
            vec!["2026-01-01", "2026-01-02"],
            "UTC days, oldest first"
        );
        assert_eq!(summary.by_day["2026-01-01"].requests, 2);
        assert!((summary.by_day["2026-01-01"].cost_usd - 0.5).abs() < 1e-9);
        assert_eq!(summary.by_day["2026-01-02"].requests, 1);
    }

    /// The time filter must exclude any out-of-window row, regardless of the
    /// number of rows before it in the retained segments.
    #[test]
    fn summarize_streams_and_filters_by_window() {
        let path = temp_path("stream");
        let ledger = UsageLedger::new(path.clone());
        // 5_000 out-of-window records, then 3 inside it.
        for i in 0..5_000u64 {
            ledger.record(&record(1_000 + i, "key_old", "-", "m/one", "simple", 1.0));
        }
        for i in 0..3u64 {
            ledger.record(&record(9_000 + i, "key_new", "-", "m/one", "simple", 2.0));
        }
        let size = std::fs::metadata(&path).expect("ledger written").len();
        assert!(size > 100_000, "fixture must be large to be meaningful");

        let summary = ledger.summarize(Some(9_000), None, None);
        assert_eq!(summary.requests, 3, "only in-window records may be counted");
        assert!(
            (summary.cost_usd - 6.0).abs() < 1e-9,
            "in-window cost must be the 3 in-window records only, got {}",
            summary.cost_usd
        );

        // An unbounded window still counts everything.
        assert_eq!(ledger.summarize(None, None, None).requests, 5_003);
        let _ = std::fs::remove_file(&path);
    }

    /// A final line written without a trailing newline must still be counted.
    #[test]
    fn summarize_counts_a_final_line_without_a_trailing_newline() {
        let path = temp_path("no_newline");
        std::fs::write(
            &path,
            format!(
                "{}\n{}",
                serde_json::to_string(&record(1, "k", "-", "m/one", "simple", 1.0)).unwrap(),
                serde_json::to_string(&record(2, "k", "-", "m/one", "simple", 1.0)).unwrap()
            ),
        )
        .unwrap();
        let ledger = UsageLedger::new(path.clone());
        assert_eq!(ledger.summarize(None, None, None).requests, 2);
        let _ = std::fs::remove_file(&path);
    }

    /// A malformed line must be skipped, not abort the whole rollup -- a
    /// half-written tail from a crash should not blank the dashboard.
    #[test]
    fn summarize_skips_malformed_lines() {
        let path = temp_path("malformed");
        std::fs::write(
            &path,
            format!(
                "{}\nnot json at all\n{{\"partial\":\n{}\n",
                serde_json::to_string(&record(1, "k", "-", "m/one", "simple", 1.0)).unwrap(),
                serde_json::to_string(&record(2, "k", "-", "m/one", "simple", 3.0)).unwrap(),
            ),
        )
        .unwrap();
        let ledger = UsageLedger::new(path.clone());
        let summary = ledger.summarize(None, None, None);
        assert_eq!(summary.requests, 2, "good records must survive");
        assert!((summary.cost_usd - 4.0).abs() < 1e-9);
        let _ = std::fs::remove_file(&path);
    }
    /// Sub-cent spend must not be rounded away to zero.
    ///
    /// Every cost in the summary was passed through `round2`, which rounds to
    /// whole cents. A single cheap request costs a fraction of a cent -- 3
    /// prompt + 5 completion tokens at $0.001/1k is $0.000008 -- so
    /// `(0.000008 * 100).round() / 100` is `0.0` and the report said the request
    /// cost nothing. The same applied to every per-model, per-key, per-client
    /// and per-day bucket, so any bucket under half a cent was reported as
    /// $0.00 and cost attribution quietly stopped working for exactly the
    /// small-spend case it is most needed for.
    #[test]
    fn sub_cent_costs_are_preserved_in_the_rollup() {
        let path = temp_path("subcent");
        let ledger = UsageLedger::new(path.clone());
        ledger.record(&record(1, "k", "c", "m/one", "simple", 0.000008));
        ledger.record(&record(2, "k", "c", "m/one", "simple", 0.000004));

        let summary = ledger.summarize(None, None, None);
        assert!(
            summary.cost_usd > 0.0,
            "a fraction of a cent must not round to zero"
        );
        assert!(
            (summary.cost_usd - 0.000012).abs() < 1e-9,
            "got {}",
            summary.cost_usd
        );
        for (label, value) in [
            ("by_model", summary.by_model["m/one"].cost_usd),
            ("by_key", summary.by_key["k"].cost_usd),
            ("by_client", summary.by_client["c"].cost_usd),
        ] {
            assert!(value > 0.0, "{label} must not round to zero, got {value}");
        }
        let _ = std::fs::remove_file(&path);
    }
}
