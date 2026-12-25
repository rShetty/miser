use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct ResponseCache {
    entries: Mutex<HashMap<u64, CacheEntry>>,
    max_entries: usize,
    ttl: Duration,
}

struct CacheEntry {
    body: bytes::Bytes,
    status: axum::http::StatusCode,
    headers: axum::http::HeaderMap,
    /// The tier whose route produced this entry.
    ///
    /// A cache hit short-circuits classification, so without this the handler
    /// cannot enforce a per-key `allowed_tiers` allowlist on the hit path --
    /// the entry would be served to a key that is not permitted to see that
    /// tier at all. Storing the tier keeps the authorization decision on the
    /// same footing as the rate-limit and budget checks, which are already
    /// applied before the lookup.
    tier: String,
    model: String,
    inserted: Instant,
}

impl ResponseCache {
    pub fn new(max_entries: usize, ttl_seconds: u64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_entries,
            ttl: Duration::from_secs(ttl_seconds),
        }
    }

    pub fn get(
        &self,
        key: u64,
    ) -> Option<(
        bytes::Bytes,
        axum::http::StatusCode,
        axum::http::HeaderMap,
        String,
        String,
    )> {
        let mut entries = self.entries.lock().ok()?;
        if let Some(entry) = entries.get(&key) {
            if entry.inserted.elapsed() < self.ttl {
                return Some((
                    entry.body.clone(),
                    entry.status,
                    entry.headers.clone(),
                    entry.tier.clone(),
                    entry.model.clone(),
                ));
            }
            entries.remove(&key);
        }
        None
    }

    pub fn store(
        &self,
        key: u64,
        body: bytes::Bytes,
        status: axum::http::StatusCode,
        headers: axum::http::HeaderMap,
        tier: String,
        model: String,
    ) {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return;
        }
        if let Ok(mut entries) = self.entries.lock() {
            if entries.len() >= self.max_entries && !entries.contains_key(&key) {
                if let Some(&oldest_key) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.inserted)
                    .map(|(k, _)| k)
                {
                    entries.remove(&oldest_key);
                }
            }
            entries.insert(
                key,
                CacheEntry {
                    body,
                    status,
                    headers,
                    tier,
                    model,
                    inserted: Instant::now(),
                },
            );
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> (usize, usize) {
        let entries = self.entries.lock().map(|e| e.len()).unwrap_or(0);
        (entries, self.max_entries)
    }
}

#[cfg(test)]
fn request_hash(body: &serde_json::Value) -> u64 {
    scoped_request_hash(body, None)
}

/// Hash the complete request, including routing inputs and the sampling seed.
/// Include the DLP policy identity and generation when it governs the output.
pub fn scoped_request_hash(body: &serde_json::Value, scope: Option<(&str, u64)>) -> u64 {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    scope.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store_all(cache: &ResponseCache, entries: &[(u64, &str)]) {
        for (i, (key, body)) in entries.iter().enumerate() {
            // Separate insertion timestamps so "oldest" eviction is
            // deterministic even at coarse timer resolution.
            std::thread::sleep(Duration::from_millis(2));
            cache.store(
                *key,
                bytes::Bytes::from(format!("{body}{i}")),
                axum::http::StatusCode::OK,
                axum::http::HeaderMap::new(),
                "trivial".into(),
                "provider/model".into(),
            );
        }
    }

    #[test]
    fn zero_capacity_does_not_retain_responses() {
        let cache = ResponseCache::new(0, 60);
        cache.store(
            1,
            bytes::Bytes::from_static(b"response"),
            axum::http::StatusCode::OK,
            Default::default(),
            "trivial".into(),
            "provider/model".into(),
        );
        assert!(cache.get(1).is_none());
    }

    #[test]
    fn get_misses_on_unknown_key() {
        let cache = ResponseCache::new(10, 60);
        let key = request_hash(&json!({"messages": [{"role": "user", "content": "hi"}]}));
        assert!(cache.get(key).is_none(), "empty cache must miss");
    }

    #[test]
    fn store_then_get_round_trips_body_status_headers() {
        let cache = ResponseCache::new(10, 60);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/json"),
        );
        let key = request_hash(&json!({"messages": [{"role": "user", "content": "hi"}]}));
        cache.store(
            key,
            bytes::Bytes::from_static(b"{\"answer\":42}"),
            axum::http::StatusCode::OK,
            headers.clone(),
            "trivial".into(),
            "provider/model".into(),
        );
        let (body, status, got_headers, tier, model) =
            cache.get(key).expect("just-stored entry hits");
        assert_eq!(model, "provider/model");
        assert_eq!(body, bytes::Bytes::from_static(b"{\"answer\":42}"));
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(got_headers, headers, "headers must survive the round trip");
        assert_eq!(
            tier, "trivial",
            "the producing tier must survive the round trip"
        );
    }

    #[test]
    fn entries_expire_after_ttl() {
        let cache = ResponseCache::new(10, 0);
        let key = request_hash(&json!({"messages": []}));
        cache.store(
            key,
            bytes::Bytes::from_static(b"{}"),
            axum::http::StatusCode::OK,
            axum::http::HeaderMap::new(),
            "trivial".into(),
            "provider/model".into(),
        );
        assert!(cache.get(key).is_none(), "ttl=0 entries must not be served");
        assert!(
            cache.get(key).is_none(),
            "expired entry is dropped, not left to hit later"
        );
    }

    #[test]
    fn capacity_eviction_drops_oldest_inserted_entry() {
        let cache = ResponseCache::new(2, 60);
        let k1 = request_hash(&json!({"n": 1}));
        let k2 = request_hash(&json!({"n": 2}));
        let k3 = request_hash(&json!({"n": 3}));
        store_all(&cache, &[(k1, "one"), (k2, "two"), (k3, "three")]);
        assert!(
            cache.get(k1).is_none(),
            "oldest-inserted entry evicted at cap"
        );
        assert!(cache.get(k2).is_some());
        assert!(cache.get(k3).is_some());
        assert_eq!(cache.stats(), (2, 2), "cap enforced, not exceeded");
    }

    #[test]
    fn re_store_overwrites_entry_without_growing() {
        let cache = ResponseCache::new(2, 60);
        let key = request_hash(&json!({"messages": []}));
        let other_key = request_hash(&json!({"messages": ["other"]}));
        store_all(&cache, &[(other_key, "other")]);
        cache.store(
            key,
            bytes::Bytes::from_static(b"old"),
            axum::http::StatusCode::OK,
            axum::http::HeaderMap::new(),
            "trivial".into(),
            "provider/model".into(),
        );
        cache.store(
            key,
            bytes::Bytes::from_static(b"new"),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::http::HeaderMap::new(),
            "trivial".into(),
            "provider/model".into(),
        );
        let (body, status, _, tier, _) = cache.get(key).unwrap();
        assert_eq!(body, bytes::Bytes::from_static(b"new"));
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(cache.get(other_key).is_some(), "overwrite must not evict");
        assert_eq!(tier, "trivial", "overwrite must not clear the stored tier");
    }

    #[test]
    fn response_cache_separates_sampling_seeds_and_routing_inputs() {
        let cache = ResponseCache::new(10, 60);
        let base = json!({
            "model": "a", "user": "u", "seed": 1,
            "messages": [{"role": "user", "content": "hi"}],
        });
        store_all(&cache, &[(request_hash(&base), "answer")]);
        for (field, value) in [
            ("model", json!("b")),
            ("user", json!("v")),
            ("seed", json!(2)),
        ] {
            let mut variant = base.clone();
            variant[field] = value;
            assert!(
                cache.get(request_hash(&variant)).is_none(),
                "different {field}"
            );
        }
    }

    #[test]
    fn request_hash_is_stable_for_non_object_bodies() {
        // Non-object payloads bypass field filtering but still hash stably.
        let array = json!([1, 2, 3]);
        assert_eq!(request_hash(&array), request_hash(&json!([1, 2, 3])));
        assert_ne!(request_hash(&array), request_hash(&json!([1, 2])));
    }
}
