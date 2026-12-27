use std::{sync::Arc, time::Duration};

use crate::{AppState, DlpVerdict, dlp::DlpEventContext, record_dlp_outcome_metrics};
use bytes::Bytes;
use miser_dlp::{
    DlpEngine, DlpError, Outcome,
    stream::{StreamScan, prepare_output_body},
    vault::RequestVault,
};
use miser_types::DlpDestination;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout, timeout_at};

const SCAN_TIMEOUT: Duration = Duration::from_secs(4);
// One worker, with at most three other requests waiting per process.
const OVERFLOW_CAPACITY: usize = 4;

pub(super) struct OverflowTicket {
    _admission: OwnedSemaphorePermit,
    deadline: Instant,
}

#[derive(Clone)]
pub(super) struct ScanPool {
    slots: Arc<Semaphore>,
    overflow_admission: Arc<Semaphore>,
    overflow_worker: Arc<Semaphore>,
    metrics: Arc<crate::metrics::Metrics>,
}

impl ScanPool {
    pub(super) fn new(metrics: Arc<crate::metrics::Metrics>) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        // Two tasks can be waiting on Presidio while the remaining slots
        // keep bounded in-memory scans progressing.
        Self {
            slots: Arc::new(Semaphore::new(cores.clamp(1, 4) + 2)),
            overflow_admission: Arc::new(Semaphore::new(OVERFLOW_CAPACITY)),
            overflow_worker: Arc::new(Semaphore::new(1)),
            metrics,
        }
    }

    pub(super) fn reserve(&self) -> Result<tokio::sync::OwnedSemaphorePermit, DlpError> {
        Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
            self.metrics
                .dlp_scan_unavailable_total
                .with_label_values(&["busy"])
                .inc();
            DlpError::ScanUnavailable
        })
    }

    pub(super) fn admit_overflow(&self) -> Result<OverflowTicket, DlpError> {
        let permit = Arc::clone(&self.overflow_admission).try_acquire_owned();
        match permit {
            Ok(permit) => {
                self.record_overflow("queued");
                Ok(OverflowTicket {
                    _admission: permit,
                    deadline: Instant::now() + SCAN_TIMEOUT,
                })
            }
            Err(_) => {
                self.record_overflow("full");
                Err(DlpError::ScanUnavailable)
            }
        }
    }

    fn record_overflow(&self, result: &str) {
        self.metrics
            .dlp_overflow_total
            .with_label_values(&[result])
            .inc();
    }

    async fn run_overflow<T: Send + 'static>(
        &self,
        ticket: OverflowTicket,
        work: impl FnOnce() -> Result<T, DlpError> + Send + 'static,
    ) -> Result<T, DlpError> {
        let worker = match timeout_at(
            ticket.deadline,
            Arc::clone(&self.overflow_worker).acquire_owned(),
        )
        .await
        {
            Ok(Ok(worker)) if Instant::now() < ticket.deadline => worker,
            _ => {
                self.record_overflow("queue_timeout");
                return Err(DlpError::ScanUnavailable);
            }
        };
        self.run_reserved(worker, move || {
            // Timed-out blocking work still consumes both permits until it ends.
            let _ticket = ticket;
            work()
        })
        .await
    }

    pub(super) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, DlpError> + Send + 'static,
    ) -> Result<T, DlpError> {
        self.run_reserved(self.reserve()?, work).await
    }

    pub(super) async fn run_reserved<T: Send + 'static>(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        work: impl FnOnce() -> Result<T, DlpError> + Send + 'static,
    ) -> Result<T, DlpError> {
        let job = tokio::task::spawn_blocking(move || {
            // Dropping the request or timing out does not cancel a started
            // blocking task. Release this slot only when the work stops.
            let _permit = permit;
            work()
        });
        match timeout(SCAN_TIMEOUT, job).await {
            Ok(Ok(result)) => result,
            other => {
                let reason = if other.is_err() { "deadline" } else { "worker" };
                self.metrics
                    .dlp_scan_unavailable_total
                    .with_label_values(&[reason])
                    .inc();
                Err(DlpError::ScanUnavailable)
            }
        }
    }
}

pub(super) struct InspectedRequest {
    pub(super) body: Value,
    pub(super) vault: Option<RequestVault>,
    pub(super) outcome: Outcome,
}

pub(super) struct InputScan {
    pub(super) destination: DlpDestination,
    pub(super) body: Value,
    pub(super) vault: Option<RequestVault>,
    pub(super) trusted: bool,
}

pub(super) async fn inspect_request(
    state: &Arc<AppState>,
    engine: &Arc<DlpEngine>,
    policy: &str,
    scan: InputScan,
    overflow: Option<OverflowTicket>,
) -> Result<InspectedRequest, DlpError> {
    let InputScan {
        destination,
        mut body,
        mut vault,
        trusted,
    } = scan;
    let pool = state.dlp_cpu.clone();
    let state = Arc::clone(state);
    let engine = Arc::clone(engine);
    let policy = policy.to_owned();
    let work = move || {
        if vault.is_some() && miser_dlp::vault::contains_placeholder(&body) {
            return Err(DlpError::RestoreFailed);
        }
        let fields = engine.request_nlp_fields(&policy, destination, &mut body);
        let annotations = tokio::runtime::Handle::current()
            .block_on(state.nlp_annotations(fields, "input", None));
        let outcome = if let Some(vault) = vault.as_mut().filter(|_| trusted) {
            engine.inspect_request_with_nlp(
                &policy,
                destination,
                &mut body,
                Some(&mut |field, rule, value| vault.tokenize(field, rule, value)),
                annotations.as_ref(),
            )?
        } else {
            engine.inspect_request_with_nlp(
                &policy,
                destination,
                &mut body,
                None,
                annotations.as_ref(),
            )?
        };
        Ok(InspectedRequest {
            body,
            vault,
            outcome,
        })
    };
    if let Some(ticket) = overflow {
        let result = pool.run_overflow(ticket, work).await;
        pool.record_overflow(match &result {
            Ok(scan)
                if scan
                    .outcome
                    .findings
                    .iter()
                    .any(|f| f.rule == "dlp_scan_limit_exceeded") =>
            {
                "limited"
            }
            Ok(_) => "completed",
            Err(DlpError::WorkLimit | DlpError::TooLarge) => "limited",
            Err(_) => "failed",
        });
        return result;
    }
    pool.run(work).await
}

pub(super) fn defer_input(
    state: &Arc<AppState>,
    engine: &Arc<DlpEngine>,
    context: DlpEventContext,
    body: Value,
) -> DlpVerdict {
    let Ok(ticket) = state.dlp_cpu.admit_overflow() else {
        return DlpVerdict::Skipped;
    };
    let state = Arc::clone(state);
    let engine = Arc::clone(engine);
    tokio::spawn(async move {
        let result = inspect_request(
            &state,
            &engine,
            &context.policy,
            InputScan {
                destination: engine.provider_destination(),
                body,
                vault: None,
                trusted: false,
            },
            Some(ticket),
        )
        .await;
        match result {
            Ok(scan) => {
                record_dlp_outcome_metrics(&state, &context.policy, "input", &scan.outcome);
                let verdict = DlpVerdict::from_outcome(&scan.outcome);
                state.dlp.emit_findings(
                    &context,
                    &scan.outcome,
                    verdict.as_str(),
                    engine.policy_mode(&context.policy),
                );
                if !scan.outcome.is_clean() {
                    tracing::warn!(request_id = %context.request_id, policy = %context.policy, findings = scan.outcome.findings.len(), "Deferred DLP input findings");
                }
            }
            Err(error) => {
                tracing::warn!(request_id = %context.request_id, policy = %context.policy, %error, "Deferred DLP input scan failed")
            }
        }
    });
    DlpVerdict::Queued
}

pub(super) async fn inspect_json_response(
    state: &Arc<AppState>,
    engine: &Arc<DlpEngine>,
    policy: &str,
    destination: DlpDestination,
    body: Bytes,
) -> Result<(Bytes, Outcome), DlpError> {
    let pool = state.dlp_cpu.clone();
    let state = Arc::clone(state);
    let engine = Arc::clone(engine);
    let policy = policy.to_owned();
    pool.run(move || {
        let mut value: Value =
            serde_json::from_slice(&body).map_err(|_| DlpError::MalformedStream)?;
        if !value.is_object() {
            return Err(DlpError::MalformedStream);
        }
        let fields = engine.response_nlp_fields(&policy, destination, &mut value);
        let annotations = tokio::runtime::Handle::current()
            .block_on(state.nlp_annotations(fields, "output", None));
        let outcome = engine.inspect_response_with_nlp(
            &policy,
            destination,
            &mut value,
            None,
            annotations.as_ref(),
        )?;
        let body = if outcome.is_blocked() {
            Bytes::new()
        } else if outcome.changed {
            Bytes::from(serde_json::to_vec(&value).map_err(|_| DlpError::MalformedStream)?)
        } else {
            body
        };
        Ok((body, outcome))
    })
    .await
}

pub(super) struct WireScan {
    pub(super) engine: Arc<DlpEngine>,
    pub(super) policy: String,
    pub(super) destination: DlpDestination,
    pub(super) content_type: String,
    pub(super) body: Bytes,
}

pub(super) enum WireNlp {
    Auto,
    Reserved(tokio::sync::OwnedSemaphorePermit),
    Skip,
}

impl WireScan {
    pub(super) fn scan(self, state: &AppState, nlp: WireNlp) -> Result<StreamScan, DlpError> {
        let mut prepared = prepare_output_body(
            &self.engine,
            &self.policy,
            self.destination,
            &self.content_type,
            &self.body,
        )?;
        let annotations = match nlp {
            WireNlp::Skip => None,
            other => {
                let permit = match other {
                    WireNlp::Reserved(permit) => Some(permit),
                    _ => None,
                };
                tokio::runtime::Handle::current().block_on(state.nlp_annotations(
                    prepared.nlp_fields(),
                    "output",
                    permit,
                ))
            }
        };
        prepared.scan(annotations.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_overflow_work_is_not_started_and_releases_admission() {
        let pool = ScanPool::new(Arc::new(Default::default()));
        let mut expired = pool.admit_overflow().unwrap();
        expired.deadline = Instant::now();
        let result: Result<(), _> = pool
            .run_overflow(expired, || panic!("expired overflow scan started"))
            .await;
        assert_eq!(result, Err(DlpError::ScanUnavailable));
        let waiting: Vec<_> = (0..OVERFLOW_CAPACITY)
            .map(|_| pool.admit_overflow().unwrap())
            .collect();
        assert!(matches!(
            pool.admit_overflow(),
            Err(DlpError::ScanUnavailable)
        ));
        assert_eq!(
            pool.run_overflow(waiting.into_iter().next().unwrap(), || Ok(17))
                .await,
            Ok(17)
        );
    }

    #[tokio::test]
    async fn a_busy_scan_neither_blocks_tokio_nor_releases_its_slot_when_cancelled() {
        let mut pool = ScanPool::new(Arc::new(Default::default()));
        pool.slots = Arc::new(Semaphore::new(1));
        let (entered, running) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let job = tokio::spawn({
            let pool = pool.clone();
            async move {
                pool.run(move || {
                    entered.send(()).unwrap();
                    resume.recv().unwrap();
                    Ok(())
                })
                .await
            }
        });
        running.await.unwrap();
        let other_task = tokio::spawn(async { 1 });
        assert_eq!(other_task.await.unwrap(), 1);
        assert_eq!(pool.run(|| Ok(())).await, Err(DlpError::ScanUnavailable));
        job.abort();
        let _ = job.await;
        assert_eq!(pool.run(|| Ok(())).await, Err(DlpError::ScanUnavailable));
        release.send(()).unwrap();
        let permit = tokio::time::timeout(
            Duration::from_secs(2),
            Arc::clone(&pool.slots).acquire_owned(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pool.run_reserved(permit, || Ok(2)).await, Ok(2));
        assert!(
            pool.metrics
                .render()
                .unwrap()
                .contains("miser_dlp_scan_unavailable_total{reason=\"busy\"} 2")
        );
    }
}
