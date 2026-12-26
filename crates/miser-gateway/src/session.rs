use miser_types::{
    ChatCompletionRequest, ComplexityTier, ContentPart, KnownContentPart, MessageContent,
};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct SessionTracker {
    sessions: Mutex<HashMap<String, (ComplexityTier, Instant)>>,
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

    pub fn get(&self, key: &str) -> Option<ComplexityTier> {
        let mut sessions = self.sessions.lock().ok()?;
        if let Some((tier, instant)) = sessions.get(key) {
            if instant.elapsed() < self.ttl {
                return Some(*tier);
            }
            sessions.remove(key);
        }
        None
    }

    pub fn update(&self, key: &str, tier: ComplexityTier) {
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
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest_key);
            }
        }
        sessions.insert(key.to_string(), (tier, now));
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
/// `403` for a tier the victim's key is not allowed. Prefixing the API key id
/// keeps the tenancy boundary at the credential the gateway already trusts.
pub fn session_key(request: &ChatCompletionRequest, tenant: &str) -> Option<String> {
    if let Some(user) = &request.user {
        if !user.is_empty() {
            return Some(format!("{tenant}:user:{user}"));
        }
    }
    request.messages.iter().find(|m| m.role == "user").map(|m| {
        let content = match &m.content {
            MessageContent::Text(t) => t.clone(),
            MessageContent::Parts(p) => p
                .iter()
                .map(|part| match part {
                    ContentPart::Known(KnownContentPart::Text { text, .. }) => text.clone(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join(" "),
            MessageContent::Null | MessageContent::Missing => String::new(),
        };
        let hash = fnv_hash(content.as_bytes());
        format!("{tenant}:msg:{hash:016x}")
    })
}

fn fnv_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 14695981039346656037;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_tracker_keeps_max_tier() {
        let tracker = SessionTracker::new(100, 60);
        tracker.update("s1", ComplexityTier::Hard);
        assert_eq!(tracker.get("s1"), Some(ComplexityTier::Hard));
        tracker.update("s1", ComplexityTier::Simple);
        assert_eq!(
            tracker.get("s1"),
            Some(ComplexityTier::Hard),
            "should not downgrade"
        );
        tracker.update("s1", ComplexityTier::Reasoning);
        assert_eq!(tracker.get("s1"), Some(ComplexityTier::Reasoning));
    }

    #[test]
    fn refreshing_the_only_session_preserves_its_tier() {
        let tracker = SessionTracker::new(1, 60);
        tracker.update("session", ComplexityTier::Hard);
        tracker.update("session", ComplexityTier::Trivial);
        assert_eq!(tracker.get("session"), Some(ComplexityTier::Hard));
    }

    #[test]
    fn updating_an_expired_session_does_not_restore_its_previous_tier() {
        let tracker = SessionTracker::new(2, 60);
        let expired = Instant::now() - Duration::from_secs(120);
        tracker
            .sessions
            .lock()
            .unwrap()
            .insert("session".into(), (ComplexityTier::Hard, expired));
        tracker.update("session", ComplexityTier::Trivial);
        assert_eq!(tracker.get("session"), Some(ComplexityTier::Trivial));
    }

    #[test]
    fn zero_capacity_disables_session_tracking() {
        let tracker = SessionTracker::new(0, 60);
        tracker.update("session", ComplexityTier::Hard);
        assert!(tracker.get("session").is_none());
    }

    #[test]
    fn session_key_uses_user_field() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role":"user","content":"hello"}],
            "user": "session-abc"
        }))
        .unwrap();
        assert_eq!(
            session_key(&request, "key_a"),
            Some("key_a:user:session-abc".into())
        );
    }

    #[test]
    fn session_key_falls_back_to_first_message() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role":"user","content":"build the project"}]
        }))
        .unwrap();
        let key = session_key(&request, "key_a");
        assert!(key.is_some());
        assert!(key.unwrap().starts_with("key_a:msg:"));
    }

    #[test]
    fn entries_expire_after_ttl() {
        let tracker = SessionTracker::new(10, 0);
        tracker.update("s1", ComplexityTier::Hard);
        assert_eq!(
            tracker.get("s1"),
            None,
            "ttl=0 sessions must expire immediately"
        );
    }

    #[test]
    fn entry_cap_evicts_oldest_session() {
        let tracker = SessionTracker::new(2, 60);
        tracker.update("early", ComplexityTier::Trivial);
        std::thread::sleep(std::time::Duration::from_millis(2));
        tracker.update("mid", ComplexityTier::Simple);
        std::thread::sleep(std::time::Duration::from_millis(2));
        tracker.update("late", ComplexityTier::Hard);
        assert_eq!(tracker.get("early"), None, "oldest session evicted at cap");
        assert_eq!(tracker.get("mid"), Some(ComplexityTier::Simple));
        assert_eq!(tracker.get("late"), Some(ComplexityTier::Hard));
    }

    #[test]
    fn update_refreshes_entry_against_eviction() {
        let tracker = SessionTracker::new(2, 60);
        tracker.update("stale", ComplexityTier::Trivial);
        tracker.update("refreshed", ComplexityTier::Simple);
        std::thread::sleep(std::time::Duration::from_millis(2));
        // Touching "refreshed" moves its timestamp forward; tier stays at
        // the max of what the session has seen.
        tracker.update("refreshed", ComplexityTier::Simple);
        tracker.update("newcomer", ComplexityTier::Hard);
        assert_eq!(
            tracker.get("stale"),
            None,
            "untouched session is the one evicted"
        );
        assert_eq!(tracker.get("refreshed"), Some(ComplexityTier::Simple));
        assert_eq!(tracker.get("newcomer"), Some(ComplexityTier::Hard));
    }

    #[test]
    fn session_key_ignores_empty_user_and_hashes_parts_content() {
        let empty_user: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}],
            "user": ""
        }))
        .unwrap();
        let key = session_key(&empty_user, "key_a").unwrap();
        assert!(
            key.starts_with("key_a:msg:"),
            "empty user must fall back to message hash (got {})",
            key.split_once(':').map_or("", |(_, rest)| rest)
        );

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
        // The same tenant is still stable across turns.
        assert_eq!(
            session_key(&with_user("alice"), "key_a"),
            session_key(&with_user("alice"), "key_a")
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
        assert!(
            session_key(&no_user, "key_a")
                .unwrap()
                .starts_with("key_a:msg:")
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
