use std::{sync::Arc, time::Duration};

use crate::AppState;
use bytes::Bytes;
use miser_dlp::{
    DlpEngine, DlpError, Outcome,
    stream::{StreamScan, prepare_output_body},
    vault::RequestVault,
};
use miser_types::DlpDestination;
use serde_json::Value;
use tokio::sync::Semaphore;

#[derive(Clone)]
pub(super) struct ScanPool {
    slots: Arc<Semaphore>,
    metrics: Arc<crate::metrics::Metrics>,
}

impl ScanPool {
    pub(super) fn new(metrics: Arc<crate::metrics::Metrics>) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        // Two tasks can be waiting on Presidio while the remaining slots
        // keep bounded in-memory scans progressing.
        Self {
            slots: Arc::new(Semaphore::new(cores.clamp(1, 4) + 2)),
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
        match tokio::time::timeout(Duration::from_secs(4), job).await {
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

pub(super) async fn inspect_request(
    state: &Arc<AppState>,
    engine: &Arc<DlpEngine>,
    policy: &str,
    destination: DlpDestination,
    mut body: Value,
    mut vault: Option<RequestVault>,
    trusted: bool,
) -> Result<Option<InspectedRequest>, DlpError> {
    let required = vault.is_some() || engine.enforces_input_for(policy, destination);
    let pool = state.dlp_cpu.clone();
    let state = Arc::clone(state);
    let engine = Arc::clone(engine);
    let policy = policy.to_owned();
    let result = pool
        .run(move || {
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
        })
        .await;
    match result {
        Err(DlpError::ScanUnavailable) if !required => Ok(None),
        other => other.map(Some),
    }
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
    async fn a_busy_scan_neither_blocks_tokio_nor_releases_its_slot_when_cancelled() {
        let pool = ScanPool {
            slots: Arc::new(Semaphore::new(1)),
            metrics: Arc::new(Default::default()),
        };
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
