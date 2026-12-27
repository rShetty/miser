use crate::cache::{DEFAULT_MAX_BYTES, header_bytes};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A semantically-similar cached response. `similarity` is the embedding
/// cosine; `prompt_text` is the original request text so the Jev judge can
/// validate answer-equivalence before the hit is served.
pub struct SemanticHit {
    pub similarity: f32,
    pub prompt_text: String,
    pub body: bytes::Bytes,
    pub status: axum::http::StatusCode,
    pub headers: axum::http::HeaderMap,
    /// The tier whose route produced this entry. A hit skips classification,
    /// so the handler needs this to enforce a per-key tier allowlist.
    pub tier: String,
    pub model: String,
}

pub struct SemanticCache {
    entries: Mutex<SemanticEntries>,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
    candidate_threshold: f32,
}

#[derive(Default)]
struct SemanticEntries {
    oldest_first: VecDeque<SemanticEntry>,
    retained_bytes: usize,
}

impl SemanticEntries {
    fn expire(&mut self, now: Instant, ttl: Duration) {
        while self
            .oldest_first
            .front()
            .is_some_and(|oldest| now.duration_since(oldest.inserted) >= ttl)
        {
            self.evict_oldest();
        }
    }

    fn evict_oldest(&mut self) {
        self.retained_bytes -= self.oldest_first.pop_front().unwrap().charge;
    }
}

struct SemanticEntry {
    embedding: Vec<f32>,
    prompt_text: String,
    body: bytes::Bytes,
    status: axum::http::StatusCode,
    headers: axum::http::HeaderMap,
    tier: String,
    model: String,
    /// The API key, DLP scope, and exact request context for this entry.
    tenant: String,
    inserted: Instant,
    charge: usize,
}

/// Everything a stored entry carries besides its embedding.
///
/// Grouped rather than passed as seven positional arguments, because the two
/// security-relevant fields -- `tier` and `tenant` -- are exactly the kind of
/// thing that gets dropped from an argument list when the next field is added.
/// Both are load-bearing: a hit skips classification, so `tier` is the only
/// thing the handler can gate a per-key allowlist on, and `tenant` is the only
/// thing stopping one key's answer being served to another.
pub struct StoredResponse {
    pub prompt_text: String,
    pub body: bytes::Bytes,
    pub status: axum::http::StatusCode,
    pub headers: axum::http::HeaderMap,
    pub tier: String,
    pub model: String,
    pub tenant: String,
}

impl SemanticCache {
    pub fn new(max_entries: usize, ttl_seconds: u64, candidate_threshold: f32) -> Self {
        Self::with_max_bytes(
            max_entries,
            ttl_seconds,
            candidate_threshold,
            DEFAULT_MAX_BYTES,
        )
    }

    fn with_max_bytes(
        max_entries: usize,
        ttl_seconds: u64,
        candidate_threshold: f32,
        max_bytes: usize,
    ) -> Self {
        Self {
            entries: Mutex::new(SemanticEntries::default()),
            max_entries,
            max_bytes,
            ttl: Duration::from_secs(ttl_seconds),
            candidate_threshold,
        }
    }

    /// Best embedding match above the candidate threshold, restricted to
    /// `tenant`. The caller must validate equivalence before serving.
    pub fn lookup(&self, embedding: &[f32], tenant: &str) -> Option<SemanticHit> {
        let mut entries = self.entries.lock().ok()?;
        let now = Instant::now();
        entries.expire(now, self.ttl);
        let mut best: Option<(f32, &SemanticEntry)> = None;
        for entry in &entries.oldest_first {
            if entry.tenant != tenant {
                continue;
            }
            let sim = cosine_similarity(embedding, &entry.embedding);
            if sim >= self.candidate_threshold && (best.is_none() || sim > best.unwrap().0) {
                best = Some((sim, entry));
            }
        }
        best.map(|(similarity, entry)| SemanticHit {
            similarity,
            prompt_text: entry.prompt_text.clone(),
            body: entry.body.clone(),
            status: entry.status,
            headers: entry.headers.clone(),
            tier: entry.tier.clone(),
            model: entry.model.clone(),
        })
    }

    pub fn store(&self, embedding: Vec<f32>, stored: StoredResponse) {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return;
        }
        let StoredResponse {
            prompt_text,
            body,
            status,
            headers,
            tier,
            model,
            tenant,
        } = stored;
        let charge = size_of::<SemanticEntry>()
            .saturating_add(body.len())
            .saturating_add(header_bytes(&headers))
            .saturating_add(tier.capacity())
            .saturating_add(model.capacity())
            .saturating_add(prompt_text.capacity())
            .saturating_add(tenant.capacity())
            .saturating_add(embedding.capacity().saturating_mul(size_of::<f32>()));
        if charge > self.max_bytes {
            return;
        }
        if let Ok(mut entries) = self.entries.lock() {
            let now = Instant::now();
            entries.expire(now, self.ttl);
            while entries.oldest_first.len() >= self.max_entries
                || entries.retained_bytes > self.max_bytes - charge
            {
                entries.evict_oldest();
            }
            entries.oldest_first.push_back(SemanticEntry {
                embedding,
                prompt_text,
                body,
                status,
                headers,
                tier,
                model,
                tenant,
                inserted: now,
                charge,
            });
            entries.retained_bytes += charge;
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> (usize, usize) {
        let entries = self
            .entries
            .lock()
            .map(|e| e.oldest_first.len())
            .unwrap_or(0);
        (entries, self.max_entries)
    }
}

/// Feature-hashed bag-of-words embedding. Tokens hash into a fixed 512-
/// dimensional space so every prompt lives in the same coordinate system —
/// the previous implementation took `HashMap::values()` in arbitrary order,
/// making cosines between different prompts meaningless noise.
pub fn embed_prompt(text: &str) -> Vec<f32> {
    const DIM: usize = 512;
    let mut bag = vec![0.0f32; DIM];
    let lower = text.to_lowercase();
    for token in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty() && s.len() > 2)
    {
        let idx = fnv1a(token) as usize % DIM;
        bag[idx] += 1.0;
    }
    let magnitude = bag.iter().map(|v| v * v).sum::<f32>().sqrt();
    if magnitude > 0.0 {
        for v in &mut bag {
            *v /= magnitude;
        }
    }
    bag
}

fn fnv1a(token: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in token.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut mag_a = 0.0;
    let mut mag_b = 0.0;
    let len = a.len().min(b.len());
    for i in 0..len {
        dot += a[i] * b[i];
        mag_a += a[i] * a[i];
        mag_b += b[i] * b[i];
    }
    let denom = mag_a.sqrt() * mag_b.sqrt();
    if denom > 0.0 { dot / denom } else { 0.0 }
}

/// Only the final user message's plain text can vary between semantic hits.
/// Keep the rest of the request in an exact-match context key, rather than
/// letting similar wording outvote a changed system message or constraint.
pub fn semantic_request(body: &Value) -> Option<(&str, String)> {
    let fields = body.as_object()?;
    let (last, history) = fields.get("messages")?.as_array()?.split_last()?;
    let last = last.as_object()?;
    if last.get("role")?.as_str()? != "user" {
        return None;
    }
    let prompt = last.get("content")?.as_str()?;
    let options: BTreeMap<_, _> = fields
        .iter()
        .filter(|(key, _)| key.as_str() != "messages")
        .collect();
    let metadata: BTreeMap<_, _> = last
        .iter()
        .filter(|(key, _)| key.as_str() != "content")
        .collect();
    let context = serde_json::to_string(&(options, history, metadata)).ok()?;
    Some((prompt, context))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cache() -> SemanticCache {
        SemanticCache::new(10, 300, 0.75)
    }

    /// A stored response with the metadata the handler needs on a hit.
    fn stored(prompt: &str, body: &'static [u8]) -> StoredResponse {
        StoredResponse {
            prompt_text: prompt.to_owned(),
            body: bytes::Bytes::from_static(body),
            status: axum::http::StatusCode::OK,
            headers: axum::http::HeaderMap::new(),
            tier: "trivial".into(),
            model: "provider/model".into(),
            tenant: "acme".into(),
        }
    }

    #[test]
    fn store_then_lookup_returns_prompt_text_and_body() {
        let cache = cache();
        let emb = embed_prompt("fix the login bug in the auth service");
        cache.store(emb, stored("fix the login bug in the auth service", b"{}"));
        let hit = cache
            .lookup(
                &embed_prompt("please fix the login bug in the auth service"),
                "acme",
            )
            .expect("near-duplicate should candidate");
        assert!(hit.similarity >= 0.75);
        assert_eq!(hit.prompt_text, "fix the login bug in the auth service");
    }

    #[test]
    fn a_zero_capacity_cache_is_disabled_rather_than_a_one_entry_cache() {
        // LLD section 6 documents `max_entries: 0` as the switch that turns
        // this cache off. It used to be a live panic instead: the eviction
        // branch called `Vec::remove(0)` on an empty vector, and a panic
        // inside the lock poisons it, so the cache was dead for the life of
        // the process and every later store was a silent no-op.
        let cache = SemanticCache::new(0, 300, 0.75);
        let emb = embed_prompt("fix the login bug in the auth service");
        cache.store(
            emb.clone(),
            stored("fix the login bug in the auth service", b"{}"),
        );
        // And it must stay empty rather than retaining exactly one reachable
        // entry, which is what the exact cache's keyed lookup gets away with.
        assert!(cache.lookup(&emb, "acme").is_none());
        assert_eq!(cache.stats().0, 0);
    }

    #[test]
    fn a_one_capacity_cache_keeps_exactly_the_newest_entry() {
        let cache = SemanticCache::new(1, 300, 0.75);
        cache.store(
            embed_prompt("first prompt about database indexes"),
            stored("first prompt about database indexes", b"{\"n\":1}"),
        );
        cache.store(
            embed_prompt("second prompt about database indexes"),
            stored("second prompt about database indexes", b"{\"n\":2}"),
        );
        assert_eq!(cache.stats().0, 1);
        let hit = cache
            .lookup(
                &embed_prompt("second prompt about database indexes"),
                "acme",
            )
            .expect("newest entry is still served");
        assert_eq!(hit.body, bytes::Bytes::from_static(b"{\"n\":2}"));
    }

    #[test]
    fn dissimilar_prompts_do_not_candidate() {
        let cache = cache();
        cache.store(
            embed_prompt("write a sonnet about autumn leaves"),
            stored("write a sonnet about autumn leaves", b"{}"),
        );
        assert!(
            cache
                .lookup(
                    &embed_prompt("explain database transaction isolation levels"),
                    "acme"
                )
                .is_none()
        );
    }

    #[test]
    fn zero_ttl_disables_storage() {
        let cache = SemanticCache::new(10, 0, 0.75);
        cache.store(
            embed_prompt("hello world example"),
            stored("hello world example", b"{}"),
        );
        assert!(
            cache
                .lookup(&embed_prompt("hello world example"), "acme")
                .is_none()
        );
    }

    fn store_entry(
        cache: &SemanticCache,
        embedding: Vec<f32>,
        prompt: &str,
        status: axum::http::StatusCode,
        headers: &axum::http::HeaderMap,
    ) {
        cache.store(
            embedding,
            StoredResponse {
                prompt_text: prompt.to_owned(),
                body: bytes::Bytes::from(format!("body-of:{prompt}")),
                status,
                headers: headers.clone(),
                tier: "trivial".into(),
                model: "provider/model".into(),
                tenant: "acme".into(),
            },
        );
    }

    #[test]
    fn hit_preserves_body_status_and_headers() {
        let cache = cache();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/json"),
        );
        let prompt = "explain the borrow checker";
        store_entry(
            &cache,
            embed_prompt(prompt),
            prompt,
            axum::http::StatusCode::OK,
            &headers,
        );
        let hit = cache
            .lookup(&embed_prompt(prompt), "acme")
            .expect("identical prompt must hit");
        assert_eq!(
            hit.body,
            bytes::Bytes::from_static(b"body-of:explain the borrow checker")
        );
        assert_eq!(hit.status, axum::http::StatusCode::OK);
        assert_eq!(hit.headers, headers);
        assert_eq!(hit.prompt_text, prompt);
    }

    #[test]
    fn candidate_threshold_boundary_is_inclusive() {
        // cos([1,0], [0.6,0.8]) = 0.6 exactly in f32.
        let emb_a = vec![1.0f32, 0.0];
        let emb_b = vec![0.6f32, 0.8];

        let inclusive = SemanticCache::new(10, 300, 0.6);
        store_entry(
            &inclusive,
            emb_a.clone(),
            "a",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        let hit = inclusive
            .lookup(&emb_b, "acme")
            .expect("similarity == threshold must candidate");
        assert!((hit.similarity - 0.6).abs() < 1e-6);

        let exclusive = SemanticCache::new(10, 300, 0.65);
        store_entry(
            &exclusive,
            emb_a,
            "a",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        assert!(
            exclusive.lookup(&emb_b, "acme").is_none(),
            "similarity below threshold must not candidate"
        );
    }

    #[test]
    fn lookup_returns_the_most_similar_entry() {
        let cache = cache();
        store_entry(
            &cache,
            vec![1.0, 0.0],
            "x-axis prompt",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        store_entry(
            &cache,
            vec![0.0, 1.0],
            "y-axis prompt",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        // Query closer to the y-axis entry.
        let hit = cache
            .lookup(&[0.05, 1.0], "acme")
            .expect("close match must candidate");
        assert_eq!(hit.prompt_text, "y-axis prompt");
    }

    #[test]
    fn cap_eviction_drops_oldest_stored_entry() {
        let cache = SemanticCache::new(2, 300, 0.75);
        store_entry(
            &cache,
            embed_prompt("first prompt"),
            "first prompt",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        store_entry(
            &cache,
            embed_prompt("second prompt"),
            "second prompt",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        store_entry(
            &cache,
            embed_prompt("third prompt"),
            "third prompt",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        assert!(
            cache
                .lookup(&embed_prompt("first prompt"), "acme")
                .is_none(),
            "oldest entry evicted at cap"
        );
        assert!(
            cache
                .lookup(&embed_prompt("second prompt"), "acme")
                .is_some()
        );
        assert!(
            cache
                .lookup(&embed_prompt("third prompt"), "acme")
                .is_some()
        );
        assert_eq!(cache.stats().0, 2);
    }

    #[test]
    fn byte_pressure_evicts_multiple_entries_in_insertion_order() {
        let entry = size_of::<SemanticEntry>()
            + 4 * size_of::<f32>()
            + "acme".len()
            + "trivial".len()
            + "provider/model".len();
        let cache = SemanticCache::with_max_bytes(10, 300, 0.75, 3 * entry + 15);
        let first = [1.0, 0.0, 0.0, 0.0];
        let second = [0.0, 1.0, 0.0, 0.0];
        let third = [0.0, 0.0, 1.0, 0.0];
        let fourth = [0.0, 0.0, 0.0, 1.0];
        for (embedding, prompt) in [(first, "aaaa"), (second, "bbbbb"), (third, "cccccc")] {
            cache.store(embedding.to_vec(), stored(prompt, b""));
        }
        assert!(cache.lookup(&first, "acme").is_some());

        let prompt = "d".repeat(entry + 6);
        cache.store(fourth.to_vec(), stored(&prompt, b""));
        assert!(cache.lookup(&first, "acme").is_none());
        assert!(cache.lookup(&second, "acme").is_none());
        assert!(cache.lookup(&third, "acme").is_some());
        assert_eq!(cache.lookup(&fourth, "acme").unwrap().prompt_text, prompt);
    }

    #[test]
    fn oversized_prompt_tenant_or_embedding_does_not_displace_an_existing_hit() {
        let cache = SemanticCache::with_max_bytes(10, 300, 0.75, size_of::<SemanticEntry>() + 256);
        cache.store(vec![1.0, 0.0], stored("original", b"answer"));

        let oversize = "x".repeat(257);
        let mut tenant_response = stored("new", b"");
        tenant_response.tenant.clone_from(&oversize);
        let mut embedding = vec![0.0; 65];
        embedding[1] = 1.0;
        for (embedding, response) in [
            (vec![0.0, 1.0], stored(&oversize, b"")),
            (vec![0.0, 1.0], tenant_response),
            (embedding, stored("new", b"")),
        ] {
            let tenant = response.tenant.clone();
            cache.store(embedding, response);
            assert!(cache.lookup(&[0.0, 1.0], &tenant).is_none());
            assert_eq!(
                cache.lookup(&[1.0, 0.0], "acme").unwrap().prompt_text,
                "original"
            );
        }
    }

    #[test]
    fn expired_lookup_releases_bytes_for_the_next_store() {
        let entry = size_of::<SemanticEntry>()
            + 2 * size_of::<f32>()
            + "acme".len()
            + "trivial".len()
            + "provider/model".len();
        let cache = SemanticCache::with_max_bytes(10, 300, 0.75, 2 * entry + 10);
        cache.store(vec![1.0, 0.0], stored("first", b""));
        cache.store(vec![0.0, 1.0], stored("other", b""));
        cache.entries.lock().unwrap().oldest_first[0].inserted = Instant::now() - cache.ttl;
        assert!(cache.lookup(&[1.0, 0.0], "acme").is_none());

        cache.store(vec![-1.0, 0.0], stored("third", b""));
        assert!(cache.lookup(&[0.0, 1.0], "acme").is_some());
        assert!(cache.lookup(&[-1.0, 0.0], "acme").is_some());
    }

    #[test]
    fn embed_prompt_is_deterministic_and_case_insensitive() {
        let upper = embed_prompt("Fix the Login Bug");
        let lower = embed_prompt("fix the login bug");
        assert_eq!(upper.len(), 512, "fixed 512-dim feature space");
        assert_eq!(upper, lower, "token hashing must be case-insensitive");
    }

    #[test]
    fn empty_embedding_never_candidates() {
        let cache = cache();
        // A prompt with no tokens (>2 alphanumeric chars) embeds to the zero
        // vector; cosine is defined as 0 there, below any sane threshold.
        store_entry(
            &cache,
            embed_prompt("!! ??"),
            "punctuation only",
            axum::http::StatusCode::OK,
            &axum::http::HeaderMap::new(),
        );
        assert!(cache.lookup(&embed_prompt("!! ??"), "acme").is_none());
    }

    #[test]
    fn semantic_context_isolates_options_and_the_conversation_history() {
        let cache = cache();
        let mut request = json!({
            "max_tokens": 8,
            "messages": [
                {"role": "system", "content": "Answer in English"},
                {"role": "user", "content": "list the first three prime numbers"}
            ]
        });
        let (prompt, context) = semantic_request(&request).unwrap();
        let mut response = stored(prompt, b"original");
        response.tenant = context;
        cache.store(embed_prompt(prompt), response);

        request["messages"][1]["content"] = json!("list the first  three prime numbers");
        let (prompt, context) = semantic_request(&request).unwrap();
        let hit = cache.lookup(&embed_prompt(prompt), &context).unwrap();
        assert_eq!(hit.model, "provider/model");

        request["max_tokens"] = json!(4096);
        let (prompt, context) = semantic_request(&request).unwrap();
        assert!(cache.lookup(&embed_prompt(prompt), &context).is_none());

        request["max_tokens"] = json!(8);
        request["messages"][0]["content"] = json!("Answer in Spanish");
        let (prompt, context) = semantic_request(&request).unwrap();
        assert!(cache.lookup(&embed_prompt(prompt), &context).is_none());
    }

    /// Two tenants must never share a semantic entry, however similar their
    /// prompts. The cache is process-global, so without the partition one key's
    /// answer -- generated under its own system prompt -- is served to another.
    #[test]
    fn a_lookup_never_crosses_tenants() {
        let cache = cache();
        let prompt = "summarise the quarterly reconciliation discrepancies across the three \
                      payment processors and explain which are timing differences rather than \
                      genuinely lost transactions, and what evidence to pull before deciding";
        cache.store(
            embed_prompt(&format!("You are AcmeCorp billing. {prompt} ")),
            StoredResponse {
                prompt_text: prompt.to_owned(),
                body: bytes::Bytes::from_static(b"{\"tenant\":\"acme\"}"),
                status: axum::http::StatusCode::OK,
                headers: axum::http::HeaderMap::new(),
                tier: "trivial".into(),
                model: "provider/model".into(),
                tenant: "key_acme".into(),
            },
        );
        let other = embed_prompt(&format!("Be brief. {prompt} "));
        assert!(
            cosine_similarity(
                &other,
                &embed_prompt(&format!("You are AcmeCorp billing. {prompt} "))
            ) > 0.92,
            "test premise: the two prompts must be similar enough that only the \
             tenant boundary can separate them"
        );
        assert!(
            cache.lookup(&other, "key_globex").is_none(),
            "another tenant's entry must be invisible"
        );
        assert!(
            cache.lookup(&other, "key_acme").is_some(),
            "the owning tenant must still hit its own entry"
        );
    }

    #[test]
    fn final_multimodal_message_is_not_semantically_cacheable() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "Describe this image"},
                            {"type": "image_url", "image_url": {"url": "https://example.com/image.png"}}]
            }]
        });
        assert!(semantic_request(&body).is_none());
    }
}
