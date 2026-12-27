use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) const DEFAULT_MAX_BYTES: usize = 32 * 1024 * 1024;

pub struct ResponseCache {
    entries: Mutex<ExactEntries>,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
}

#[derive(Default)]
struct ExactEntries {
    by_key: HashMap<u64, CacheEntry>,
    // Sequence numbers also give deterministic eviction when timestamps tie.
    oldest_first: BTreeMap<u64, u64>,
    next_sequence: u64,
    retained_bytes: usize,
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
    sequence: u64,
    charge: usize,
}

impl ExactEntries {
    fn remove(&mut self, key: u64) {
        if let Some(entry) = self.by_key.remove(&key) {
            self.oldest_first.remove(&entry.sequence);
            self.retained_bytes -= entry.charge;
        }
    }
}

/// Charge logical header bytes plus per-value bookkeeping, even when backing
/// storage is shared. Iteration includes repeated values of the same header.
pub(super) fn header_bytes(headers: &axum::http::HeaderMap) -> usize {
    use axum::http::{HeaderName, HeaderValue};

    let slots = headers.capacity().max(headers.len());
    let overhead = slots.saturating_mul(size_of::<HeaderName>() + size_of::<HeaderValue>());
    headers.iter().fold(overhead, |total, (name, value)| {
        total
            .saturating_add(name.as_str().len())
            .saturating_add(value.len())
    })
}

impl ResponseCache {
    pub fn new(max_entries: usize, ttl_seconds: u64) -> Self {
        Self::with_max_bytes(max_entries, ttl_seconds, DEFAULT_MAX_BYTES)
    }

    fn with_max_bytes(max_entries: usize, ttl_seconds: u64, max_bytes: usize) -> Self {
        Self {
            entries: Mutex::new(ExactEntries::default()),
            max_entries,
            max_bytes,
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
        if let Some(entry) = entries.by_key.get(&key) {
            if entry.inserted.elapsed() < self.ttl {
                return Some((
                    entry.body.clone(),
                    entry.status,
                    entry.headers.clone(),
                    entry.tier.clone(),
                    entry.model.clone(),
                ));
            }
            entries.remove(key);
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
        let charge = size_of::<CacheEntry>()
            .saturating_add(body.len())
            .saturating_add(header_bytes(&headers))
            .saturating_add(tier.capacity())
            .saturating_add(model.capacity());
        if charge > self.max_bytes {
            return;
        }
        if let Ok(mut entries) = self.entries.lock() {
            let now = Instant::now();
            entries.remove(key);
            while let Some((_, &oldest_key)) = entries.oldest_first.first_key_value() {
                let oldest = &entries.by_key[&oldest_key];
                if now.duration_since(oldest.inserted) < self.ttl
                    && entries.by_key.len() < self.max_entries
                    && entries.retained_bytes <= self.max_bytes - charge
                {
                    break;
                }
                entries.remove(oldest_key);
            }
            let sequence = entries.next_sequence;
            entries.next_sequence += 1;
            entries.oldest_first.insert(sequence, key);
            entries.by_key.insert(
                key,
                CacheEntry {
                    body,
                    status,
                    headers,
                    tier,
                    model,
                    inserted: now,
                    sequence,
                    charge,
                },
            );
            entries.retained_bytes += charge;
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> (usize, usize) {
        let entries = self.entries.lock().map(|e| e.by_key.len()).unwrap_or(0);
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
    fn zero_ttl_disables_storage() {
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
        assert!(cache.get(key).is_none());
        assert_eq!(cache.stats().0, 0);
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

    fn store_bytes(cache: &ResponseCache, key: u64, len: usize) {
        cache.store(
            key,
            bytes::Bytes::from(vec![b'x'; len]),
            axum::http::StatusCode::OK,
            Default::default(),
            String::new(),
            String::new(),
        );
    }

    #[test]
    fn byte_pressure_evicts_multiple_entries_in_insertion_order() {
        let entry = size_of::<CacheEntry>();
        let cache = ResponseCache::with_max_bytes(10, 60, 3 * entry + 15);
        store_bytes(&cache, 3, 4);
        store_bytes(&cache, 2, 5);
        store_bytes(&cache, 1, 6);
        assert!(cache.get(3).is_some()); // A hit does not refresh eviction order.

        store_bytes(&cache, 4, entry + 6);
        assert!(cache.get(3).is_none());
        assert!(cache.get(2).is_none());
        assert!(cache.get(1).is_some());
        assert_eq!(cache.get(4).unwrap().0.len(), entry + 6);
    }

    #[test]
    fn replacement_reclaims_old_charge_and_uses_new_insertion_order() {
        let entry = size_of::<CacheEntry>();
        let cache = ResponseCache::with_max_bytes(10, 60, 2 * entry + 12);
        store_bytes(&cache, 1, 8);
        store_bytes(&cache, 2, 4);
        store_bytes(&cache, 1, 4);
        assert_eq!(cache.get(1).unwrap().0.len(), 4);
        assert!(cache.get(2).is_some());

        store_bytes(&cache, 3, 8);
        assert!(cache.get(2).is_none());
        assert!(cache.get(1).is_some());
        assert!(cache.get(3).is_some());

        store_bytes(&cache, 1, 9);
        assert_eq!(cache.get(1).unwrap().0.len(), 9);
        assert!(cache.get(3).is_none());
    }

    #[test]
    fn oversized_replacements_leave_existing_responses_untouched() {
        use axum::http::HeaderValue;

        let cache = ResponseCache::with_max_bytes(10, 60, size_of::<CacheEntry>() + 256);
        store_bytes(&cache, 1, 8);
        store_bytes(&cache, 1, 257);
        assert_eq!(cache.get(1).unwrap().0.len(), 8);

        let wide = "x".repeat(257);
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-cache-test", HeaderValue::from_static("small"));
        headers.append("x-cache-test", HeaderValue::from_str(&wide).unwrap());
        for (headers, tier, model) in [
            (headers, String::new(), String::new()),
            (Default::default(), wide.clone(), String::new()),
            (Default::default(), String::new(), wide),
        ] {
            cache.store(
                1,
                bytes::Bytes::new(),
                axum::http::StatusCode::OK,
                headers,
                tier,
                model,
            );
            assert_eq!(cache.get(1).unwrap().0.len(), 8);
        }
    }

    #[test]
    fn expired_lookup_releases_bytes_for_the_next_store() {
        let entry = size_of::<CacheEntry>();
        let cache = ResponseCache::with_max_bytes(10, 60, 2 * entry + 12);
        store_bytes(&cache, 1, 8);
        store_bytes(&cache, 2, 4);
        {
            let mut entries = cache.entries.lock().unwrap();
            entries.by_key.get_mut(&1).unwrap().inserted = Instant::now() - cache.ttl;
        }
        assert!(cache.get(1).is_none());

        store_bytes(&cache, 3, 8);
        assert!(cache.get(2).is_some());
        assert!(cache.get(3).is_some());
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
