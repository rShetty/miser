use crate::{ADMIN_KEY_ATTRIBUTION_ID, AppState, auth, dlp_change_error, metrics, unix_now};
use axum::{
    Json,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use miser_dlp::DlpEngine;
use serde_json::Value;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(super) const MIN_OPERATOR_KEY_BYTES: usize = 32;
pub(super) const PEER_ATTEMPTS: u16 = 16;
const GLOBAL_ATTEMPTS: u16 = 256;
const WINDOW: Duration = Duration::from_secs(60);

type AuthError = (StatusCode, Json<Value>);
type Peer = Option<IpAddr>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Completion,
    Models,
    Admin,
    Metrics,
    DlpProposer,
    DlpApprover,
}

#[derive(Clone)]
pub(super) struct CompletionIdentity {
    pub key: auth::ApiKey,
    pub engine: Arc<DlpEngine>,
    pub generation: u64,
}

#[derive(Default)]
pub(super) struct AttemptLimit {
    client: Mutex<Window>,
    admin: Mutex<Window>,
    metrics: Mutex<Window>,
    proposer: Mutex<Window>,
    approver: Mutex<Window>,
}

impl AttemptLimit {
    fn window(&self, access: Access) -> &Mutex<Window> {
        match access {
            Access::Completion | Access::Models => &self.client,
            Access::Admin => &self.admin,
            Access::Metrics => &self.metrics,
            Access::DlpProposer => &self.proposer,
            Access::DlpApprover => &self.approver,
        }
    }
}

struct Window {
    start: Instant,
    total: u16,
    attempts: HashMap<Peer, u16>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            total: 0,
            attempts: HashMap::new(),
        }
    }
}

impl Window {
    /// Charge pending attempts too, so concurrent failures cannot all pass an
    /// empty counter. The global bound also bounds the number of peer entries.
    fn begin(&mut self, peer: Peer, now: Instant) -> Option<Instant> {
        if now.duration_since(self.start) >= WINDOW {
            self.start = now;
            self.total = 0;
            self.attempts.clear();
        }
        if self.total >= GLOBAL_ATTEMPTS
            || self
                .attempts
                .get(&peer)
                .is_some_and(|n| *n >= PEER_ATTEMPTS)
        {
            return None;
        }
        self.total += 1;
        *self.attempts.entry(peer).or_default() += 1;
        Some(self.start)
    }

    fn refund(&mut self, peer: Peer, ticket: Instant) {
        if self.start != ticket {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.attempts.entry(peer) {
            self.total -= 1;
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

pub(super) async fn require(
    State((state, access, limits)): State<(
        Arc<AppState>,
        Access,
        Arc<crate::request_limits::RequestLimits>,
    )>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let response = match rejection(&state, access, &mut request) {
        Some(response) => response,
        None => {
            let permit = limits.enter().await;
            if access == Access::Completion {
                request.extensions_mut().insert(limits);
            }
            crate::request_limits::hold_response(next.run(request).await, permit)
        }
    };
    if access == Access::Completion {
        state
            .metrics
            .requests_total
            .with_label_values(&[metrics::COMPLETIONS_ROUTE, response.status().as_str()])
            .inc();
        state
            .metrics
            .request_duration_seconds
            .with_label_values(&[metrics::COMPLETIONS_ROUTE])
            .observe(started.elapsed().as_secs_f64());
    }
    response
}

fn rejection(state: &AppState, access: Access, request: &mut Request) -> Option<Response> {
    // Trust the transport peer only, never client-supplied forwarding headers.
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_canonical());
    let bearer = auth::extract_bearer(request.headers()).filter(|token| !token.is_empty());
    let window = state.auth_attempts.window(access);
    let ticket = if bearer.is_some() {
        match window
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin(peer, Instant::now())
        {
            Some(ticket) => Some(ticket),
            None => {
                let (status, body) = auth::json_error(
                    "too many authentication failures",
                    StatusCode::TOO_MANY_REQUESTS,
                );
                return Some((status, [(header::RETRY_AFTER, "60")], body).into_response());
            }
        }
    } else {
        None
    };
    let identity = authorize(state, access, request.headers(), bearer.unwrap_or_default());
    if let Some(ticket) = ticket {
        if !matches!(
            &identity,
            Err((StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _))
        ) {
            window
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .refund(peer, ticket);
        }
    }
    match identity {
        Ok(Some(identity)) => {
            request.extensions_mut().insert(identity);
        }
        Ok(None) => {}
        Err(error) => return Some(error.into_response()),
    }
    None
}

fn authorize(
    state: &AppState,
    access: Access,
    headers: &HeaderMap,
    bearer: &str,
) -> Result<Option<CompletionIdentity>, AuthError> {
    match access {
        Access::Admin => {
            if !auth::admin_auth(headers, &state.admin_key) {
                return Err(auth::json_error(
                    "admin access required",
                    StatusCode::UNAUTHORIZED,
                ));
            }
        }
        Access::Metrics => {
            if !auth::admin_auth(headers, &state.admin_key)
                && !state
                    .metrics_key
                    .as_deref()
                    .is_some_and(|key| auth::admin_auth(headers, key))
            {
                return Err(auth::json_error(
                    "metrics access required",
                    StatusCode::UNAUTHORIZED,
                ));
            }
        }
        Access::DlpProposer => state
            .dlp
            .authorize_proposer(bearer)
            .map_err(dlp_change_error)?,
        Access::DlpApprover => state
            .dlp
            .authorize_approver(bearer)
            .map_err(dlp_change_error)?,
        Access::Models => {
            authenticate_client(state, headers, bearer)?;
        }
        Access::Completion => {
            let _bindings = state
                .dlp_bindings
                .read()
                .unwrap_or_else(|error| error.into_inner());
            let key = authenticate_client(state, headers, bearer)?.unwrap_or_else(admin_identity);
            let (engine, generation) = state.dlp.snapshot_with_generation();
            return Ok(Some(CompletionIdentity {
                key,
                engine,
                generation,
            }));
        }
    }
    Ok(None)
}

fn authenticate_client(
    state: &AppState,
    headers: &HeaderMap,
    bearer: &str,
) -> Result<Option<auth::ApiKey>, AuthError> {
    match state.auth.validate(bearer) {
        Ok(key) => Ok(Some(key)),
        Err(auth::AuthError::Inactive) => {
            Err(auth::json_error("API key inactive", StatusCode::FORBIDDEN))
        }
        Err(auth::AuthError::Expired) => {
            Err(auth::json_error("API key expired", StatusCode::FORBIDDEN))
        }
        Err(_) if auth::admin_auth(headers, &state.admin_key) => Ok(None),
        Err(_) => Err(auth::json_error(
            "invalid API key",
            StatusCode::UNAUTHORIZED,
        )),
    }
}

fn admin_identity() -> auth::ApiKey {
    auth::ApiKey {
        id: ADMIN_KEY_ATTRIBUTION_ID.to_owned(),
        key_hash: String::new(),
        owner: "admin-key".to_owned(),
        client: "admin-key".to_owned(),
        created_at: unix_now(),
        active: true,
        allowed_tiers: Vec::new(),
        rate_limit_rpm: None,
        monthly_budget_usd: None,
        expires_at: None,
        dlp_policy: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globally_bounded_attempts_expire_without_refunding_a_new_window() {
        let mut window = Window::default();
        let now = window.start;
        for index in 0..GLOBAL_ATTEMPTS {
            let peer = Some(IpAddr::from([192, 0, 2, index as u8]));
            assert!(window.begin(peer, now).is_some());
        }
        let peer = Some(IpAddr::from([198, 51, 100, 1]));
        assert!(
            window
                .begin(peer, now + WINDOW - Duration::from_secs(1))
                .is_none()
        );
        let ticket = window.begin(peer, now + WINDOW).unwrap();
        window.refund(peer, now);
        assert_eq!(window.total, 1);
        window.refund(peer, ticket);
        assert_eq!(window.total, 0);
        assert!(window.attempts.is_empty());
    }
}
