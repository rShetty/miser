use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use axum::{
    body::{Body, BodyDataStream, Bytes},
    response::Response,
};
use futures_util::Stream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(super) struct RequestLimits {
    global: Arc<Semaphore>,
    streams: Mutex<HashMap<String, usize>>,
    max_streams_per_key: usize,
}

impl RequestLimits {
    pub(super) fn new(global: usize, max_streams_per_key: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(global)),
            streams: Mutex::default(),
            max_streams_per_key,
        }
    }

    pub(super) async fn enter(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.global)
            .acquire_owned()
            .await
            .expect("gateway semaphore remains open")
    }

    pub(super) fn try_stream(self: &Arc<Self>, key_id: &str) -> Option<KeyStream> {
        let mut streams = self.streams.lock().expect("stream counters");
        if let Some(in_use) = streams.get_mut(key_id) {
            if *in_use >= self.max_streams_per_key {
                return None;
            }
            *in_use += 1;
        } else {
            streams.insert(key_id.to_owned(), 1);
        }
        Some(KeyStream {
            limits: Arc::clone(self),
            key_id: key_id.to_owned(),
        })
    }
}

pub(super) struct KeyStream {
    limits: Arc<RequestLimits>,
    key_id: String,
}

impl Drop for KeyStream {
    fn drop(&mut self) {
        let mut streams = self.limits.streams.lock().expect("stream counters");
        // Remove the last entry rather than retaining IDs for deleted keys.
        if let Some(count) = streams.get_mut(&self.key_id) {
            *count -= 1;
            if *count == 0 {
                streams.remove(&self.key_id);
            }
        }
    }
}

/// Attached only to live upstream streams. Buffered responses never hold a
/// gateway permit after the handler finishes.
#[derive(Clone, Copy)]
pub(super) struct Streaming;

pub(super) fn hold_response(mut response: Response, permit: OwnedSemaphorePermit) -> Response {
    if response.extensions_mut().remove::<Streaming>().is_none() {
        return response;
    }
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::from_stream(PermittedBody {
            body: body.into_data_stream(),
            permit: Some(permit),
        }),
    )
}

struct PermittedBody {
    body: BodyDataStream,
    permit: Option<OwnedSemaphorePermit>,
}

impl Stream for PermittedBody {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let item = Pin::new(&mut self.body).poll_next(cx);
        if matches!(&item, Poll::Ready(None | Some(Err(_)))) {
            drop(self.permit.take());
        }
        item
    }
}
