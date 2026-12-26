//! Local analyzer transport. The sidecar sees opted-in fields only; transport
//! failures are recorded without logging a request, response, or socket path.

use std::{path::Path, sync::Arc};

use miser_dlp::{DlpError, NlpField, NlpFindings};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_FINDINGS: usize = 4096;

#[derive(Clone)]
pub(crate) struct LocalAnalyzer {
    client: reqwest::Client,
    slots: Arc<Semaphore>,
}

#[derive(Serialize)]
struct Analyze<'a> {
    fields: &'a [NlpField],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Analyzed {
    fields: NlpFindings,
}

impl LocalAnalyzer {
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(path) = std::env::var_os("MISER_DLP_NLP_SOCKET") else {
            return Ok(None);
        };
        Self::new(Path::new(&path)).map(Some)
    }

    #[cfg(unix)]
    fn new(path: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(
            path.is_absolute(),
            "MISER_DLP_NLP_SOCKET must be an absolute Unix socket path"
        );
        let client = reqwest::Client::builder()
            .unix_socket(path)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .timeout(std::time::Duration::from_secs(3))
            .build()?;
        Ok(Self {
            client,
            slots: Arc::new(Semaphore::new(2)),
        })
    }

    #[cfg(not(unix))]
    fn new(_: &Path) -> anyhow::Result<Self> {
        anyhow::bail!("local DLP NLP requires Unix sockets")
    }

    pub(crate) fn try_reserve(&self) -> Result<OwnedSemaphorePermit, DlpError> {
        Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| DlpError::NlpUnavailable)
    }

    pub(crate) async fn analyze(&self, fields: &[NlpField]) -> Result<NlpFindings, DlpError> {
        let _slot = self.try_reserve()?;
        self.analyze_reserved(fields).await
    }

    pub(crate) async fn analyze_reserved(
        &self,
        fields: &[NlpField],
    ) -> Result<NlpFindings, DlpError> {
        let unavailable = |_| DlpError::NlpUnavailable;
        let mut response = self
            .client
            .post("http://localhost/analyze")
            .json(&Analyze { fields })
            .send()
            .await
            .map_err(unavailable)?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
        {
            return Err(DlpError::NlpUnavailable);
        }
        let mut raw = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unavailable)? {
            if chunk.len() > MAX_RESPONSE_BYTES - raw.len() {
                return Err(DlpError::NlpUnavailable);
            }
            raw.extend_from_slice(&chunk);
        }
        let reply: Analyzed = serde_json::from_slice(&raw).map_err(|_| DlpError::NlpUnavailable)?;
        if fields.len() != reply.fields.len()
            || reply.fields.iter().map(Vec::len).sum::<usize>() > MAX_FINDINGS
            || fields.iter().zip(&reply.fields).any(|(field, spans)| {
                spans.iter().any(|span| {
                    !field.entities.contains(&span.entity)
                        || span.start >= span.end
                        || field.text.get(span.start..span.end).is_none()
                })
            })
        {
            return Err(DlpError::NlpUnavailable);
        }
        Ok(reply.fields)
    }
}
