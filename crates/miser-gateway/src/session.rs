use miser_types::{
    ChatCompletionRequest, ComplexityTier, ContentPart, KnownContentPart, MessageContent,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SessionKey([u8; 32]);

pub struct SessionTracker {
    sessions: Mutex<HashMap<SessionKey, (ComplexityTier, Instant)>>,
    max_entries: usize,
    ttl: Duration,
}

impl SessionTracker {
    pub fn new(max_entries: usize, ttl_seconds: u64) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            max_entries,
            ttl: Duration::from_secs(ttl_seconds),
        }
    }

    pub fn get(&self, key: &SessionKey) -> Option<ComplexityTier> {
        let mut sessions = self.sessions.lock().ok()?;
        if let Some((tier, instant)) = sessions.get(key) {
            if instant.elapsed() < self.ttl {
                return Some(*tier);
            }
            sessions.remove(key);
        }
        None
    }

    pub fn update(&self, key: &SessionKey, tier: ComplexityTier) {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return;
        }
        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        let now = Instant::now();
        if let Some((saved_tier, inserted)) = sessions.get_mut(key) {
            *saved_tier = if now.duration_since(*inserted) < self.ttl {
                (*saved_tier).max(tier)
            } else {
                tier
            };
            *inserted = now;
            return;
        }
        if sessions.len() >= self.max_entries {
            if let Some(oldest_key) = sessions
                .iter()
                .min_by_key(|(_, (_, instant))| *instant)
                .map(|(k, _)| *k)
            {
                sessions.remove(&oldest_key);
            }
        }
        sessions.insert(*key, (tier, now));
    }
}

/// Identity of the session stream, namespaced by API key.
///
/// Both inputs are client-supplied and neither is trustworthy on its own:
/// `user` is whatever the SDK was configured with (frequently a hardcoded
/// string, and identical across different customers of the same app), and the
/// message-hash fallback collides on any shared opening message such as
/// "hello". Because [`SessionTracker::update`] only ever raises a session's
/// tier, a shared key let one tenant's expensive conversation pull every other
/// tenant up to that tier -- a cross-tenant cost leak, and a way to earn a
/// `403` for a tier the victim's key is not allowed. Include the trusted API
/// key id in the digest, with an explicit length so tenant boundaries are
/// unambiguous, and keep user labels and message hashes in separate domains.
pub fn session_key(request: &ChatCompletionRequest, tenant: &str) -> Option<SessionKey> {
    let mut digest = Sha256::new();
    digest.update((tenant.len() as u64).to_le_bytes());
    digest.update(tenant.as_bytes());
    if let Some(user) = request.user.as_deref().filter(|user| !user.is_empty()) {
        digest.update(b"user");
        digest.update(user.as_bytes());
    } else {
        let message = request
            .messages
            .iter()
            .find(|message| message.role == "user")?;
        digest.update(b"msg\0");
        match &message.content {
            MessageContent::Text(text) => digest.update(text.as_bytes()),
            MessageContent::Parts(parts) => {
                // Match the space-joined text (non-text parts are empty)
                // without allocating a copy of any message content.
                for (index, part) in parts.iter().enumerate() {
                    if index != 0 {
                        digest.update(b" ");
                    }
                    if let ContentPart::Known(KnownContentPart::Text { text, .. }) = part {
                        digest.update(text.as_bytes());
                    }
                }
            }
            MessageContent::Null | MessageContent::Missing => {}
        }
    }
    Some(SessionKey(digest.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_tracker_keeps_max_tier() {
        let tracker = SessionTracker::new(100, 60);
        let key = SessionKey([1; 32]);
        tracker.update(&key, ComplexityTier::Hard);
        assert_eq!(tracker.get(&key), Some(ComplexityTier::Hard));
        tracker.update(&key, ComplexityTier::Simple);
        assert_eq!(
            tracker.get(&key),
            Some(ComplexityTier::Hard),
            "should not downgrade"
        );
        tracker.update(&key, ComplexityTier::Reasoning);
        assert_eq!(tracker.get(&key), Some(ComplexityTier::Reasoning));
    }

    #[test]
    fn refreshing_the_only_session_preserves_its_tier() {
        let tracker = SessionTracker::new(1, 60);
        let key = SessionKey([1; 32]);
        tracker.update(&key, ComplexityTier::Hard);
        tracker.update(&key, ComplexityTier::Trivial);
        assert_eq!(tracker.get(&key), Some(ComplexityTier::Hard));
    }

    #[test]
    fn updating_an_expired_session_does_not_restore_its_previous_tier() {
        let tracker = SessionTracker::new(2, 60);
        let key = SessionKey([1; 32]);
        let expired = Instant::now() - Duration::from_secs(120);
        tracker
            .sessions
            .lock()
            .unwrap()
            .insert(key, (ComplexityTier::Hard, expired));
        tracker.update(&key, ComplexityTier::Trivial);
        assert_eq!(tracker.get(&key), Some(ComplexityTier::Trivial));
    }

    #[test]
    fn zero_capacity_disables_session_tracking() {
        let tracker = SessionTracker::new(0, 60);
        let key = SessionKey([1; 32]);
        tracker.update(&key, ComplexityTier::Hard);
        assert!(tracker.get(&key).is_none());
    }

    #[test]
    fn session_key_uses_user_field() {
        let mut request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role":"user","content":"hello"}],
            "user": "session-abc"
        }))
        .unwrap();
        let first_key = session_key(&request, "key_a").unwrap();
        request.messages.clear();
        assert_eq!(session_key(&request, "key_a"), Some(first_key));
        request.user = Some("session-def".into());
        assert_ne!(session_key(&request, "key_a").unwrap(), first_key);
    }

    #[test]
    fn session_key_falls_back_to_first_user_message() {
        let mut request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [
                {"role":"system","content":"answer briefly"},
                {"role":"user","content":"build the project"},
                {"role":"user","content":"and run the tests"}
            ]
        }))
        .unwrap();
        let first_key = session_key(&request, "key_a").unwrap();
        request.messages.remove(0);
        request.messages.truncate(1);
        assert_eq!(session_key(&request, "key_a"), Some(first_key));
    }

    #[test]
    fn entries_expire_after_ttl() {
        let tracker = SessionTracker::new(10, 0);
        let key = SessionKey([1; 32]);
        tracker.update(&key, ComplexityTier::Hard);
        assert_eq!(
            tracker.get(&key),
            None,
            "ttl=0 sessions must expire immediately"
        );
    }

    #[test]
    fn entry_cap_evicts_oldest_session() {
        let tracker = SessionTracker::new(2, 60);
        let [early, mid, late] = [1, 2, 3].map(|byte| SessionKey([byte; 32]));
        tracker.sessions.lock().unwrap().insert(
            early,
            (
                ComplexityTier::Trivial,
                Instant::now() - Duration::from_secs(1),
            ),
        );
        tracker.update(&mid, ComplexityTier::Simple);
        tracker.update(&late, ComplexityTier::Hard);
        assert_eq!(tracker.get(&early), None, "oldest session evicted at cap");
        assert_eq!(tracker.get(&mid), Some(ComplexityTier::Simple));
        assert_eq!(tracker.get(&late), Some(ComplexityTier::Hard));
    }

    #[test]
    fn update_refreshes_entry_against_eviction() {
        let tracker = SessionTracker::new(2, 60);
        let [stale, refreshed, newcomer] = [1, 2, 3].map(|byte| SessionKey([byte; 32]));
        tracker.sessions.lock().unwrap().insert(
            refreshed,
            (
                ComplexityTier::Simple,
                Instant::now() - Duration::from_secs(1),
            ),
        );
        tracker.update(&stale, ComplexityTier::Trivial);
        tracker.update(&refreshed, ComplexityTier::Trivial);
        tracker.update(&newcomer, ComplexityTier::Hard);
        assert_eq!(tracker.get(&stale), None, "untouched session is evicted");
        assert_eq!(tracker.get(&refreshed), Some(ComplexityTier::Simple));
        assert_eq!(tracker.get(&newcomer), Some(ComplexityTier::Hard));
    }

    #[test]
    fn session_key_ignores_empty_user_and_hashes_parts_content() {
        let mut empty_user: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}],
            "user": ""
        }))
        .unwrap();
        let key = session_key(&empty_user, "key_a").unwrap();
        empty_user.user = None;
        assert_eq!(session_key(&empty_user, "key_a"), Some(key));

        // Multi-part user content hashes the joined text, so a plain-text
        // request with the same words maps to the same session.
        let with_parts: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "part one"},
                {"type": "text", "text": "part two"}
            ]}]
        }))
        .unwrap();
        let joined: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "part one part two"}]
        }))
        .unwrap();
        assert_eq!(
            session_key(&with_parts, "key_a"),
            session_key(&joined, "key_a"),
            "parts content must hash as the joined text"
        );
    }

    #[test]
    fn session_key_is_scoped_to_its_tenant() {
        let with_user = |user: &str| -> ChatCompletionRequest {
            serde_json::from_value(json!({
                "model": "auto",
                "messages": [{"role": "user", "content": "hello"}],
                "user": user
            }))
            .unwrap()
        };
        // Two different API keys, same client-supplied `user`. Without tenant
        // scoping these collide, and because the tracker only ever raises a
        // session's tier, one tenant's expensive conversation drags the
        // other onto the same (or a higher) tier.
        assert_ne!(
            session_key(&with_user("alice"), "key_a"),
            session_key(&with_user("alice"), "key_b")
        );

        // The same guarantee for the message-hash fallback, which is what
        // clients that omit `user` collide on.
        let no_user: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        assert_ne!(
            session_key(&no_user, "key_a"),
            session_key(&no_user, "key_b")
        );
        assert_ne!(
            session_key(&with_user("hello"), "key_a"),
            session_key(&no_user, "key_a"),
            "an explicit user label cannot alias the message fallback"
        );
    }

    #[test]
    fn session_key_is_stable_per_text() {
        let make = |text: &str| -> ChatCompletionRequest {
            serde_json::from_value(json!({
                "model": "auto",
                "messages": [{"role": "user", "content": text}]
            }))
            .unwrap()
        };
        assert_eq!(
            session_key(&make("build it"), "key_a"),
            session_key(&make("build it"), "key_a")
        );
        assert_ne!(
            session_key(&make("build it"), "key_a"),
            session_key(&make("ship it"), "key_a")
        );
    }
}
