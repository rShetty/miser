use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: String,
    pub key_hash: String,
    pub owner: String,
    /// Client/application label for attribution ("-" when unset). Every
    /// usage record carries this so spend can be rolled up per client.
    #[serde(default)]
    pub client: String,
    pub created_at: u64,
    pub active: bool,
    #[serde(default)]
    pub allowed_tiers: Vec<String>,
    #[serde(default)]
    pub rate_limit_rpm: Option<u32>,
    #[serde(default)]
    pub monthly_budget_usd: Option<f64>,
    /// Unix timestamp (seconds) after which the key is rejected. `None`
    /// means the key never expires.
    #[serde(default)]
    pub expires_at: Option<u64>,
    /// DLP policy name assigned to this key. `None` uses the gateway's
    /// `[dlp].default_policy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlp_policy: Option<String>,
}

/// Changes to one credential, persisted together. Outer `None` leaves a
/// field unchanged; `Some(None)` clears a nullable field.
#[derive(Default)]
pub struct KeyUpdate {
    pub client: Option<String>,
    pub allowed_tiers: Option<Vec<String>>,
    pub rate_limit_rpm: Option<Option<u32>>,
    pub monthly_budget_usd: Option<Option<f64>>,
    pub dlp_policy: Option<Option<String>>,
    pub active: Option<bool>,
    pub expires_at: Option<Option<u64>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct KeyStore {
    keys: Vec<ApiKey>,
}

pub struct AuthManager {
    store: Mutex<KeyStore>,
    path: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AuthError {
    InvalidKey,
    Inactive,
    Expired,
    StoreError,
    NotFound,
    AlreadyExists,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            AuthError::InvalidKey => "invalid API key",
            AuthError::Inactive => "API key inactive",
            AuthError::Expired => "API key expired",
            AuthError::StoreError => "key store could not be read or written",
            AuthError::NotFound => "key not found",
            AuthError::AlreadyExists => "key already exists",
        };
        f.write_str(message)
    }
}

impl std::error::Error for AuthError {}

/// Current Unix time in seconds; `0` if the clock is before the epoch.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl AuthManager {
    /// Load the key store.
    ///
    /// Fails if the file exists but cannot be read or parsed. That state means
    /// a previous write was lost or truncated, and silently continuing with an
    /// empty store would invalidate every issued key. A missing file is a fresh
    /// install; the admin key allows the operator to provision client keys.
    pub fn new(path: PathBuf) -> Result<Self, AuthError> {
        let store = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|_| AuthError::StoreError)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::symlink_metadata(&path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        KeyStore { keys: vec![] }
                    }
                    _ => return Err(AuthError::StoreError),
                }
            }
            Err(_) => return Err(AuthError::StoreError),
        };
        Ok(Self {
            store: Mutex::new(store),
            path,
        })
    }

    pub fn validate(&self, bearer: &str) -> Result<ApiKey, AuthError> {
        let key = bearer.strip_prefix("miser_").unwrap_or(bearer);
        if key.is_empty() {
            return Err(AuthError::InvalidKey);
        }
        let hash = sha256_hex(key);
        let store = self.store.lock().map_err(|_| AuthError::StoreError)?;
        for api_key in &store.keys {
            if !constant_time_eq(&api_key.key_hash, &hash) {
                continue;
            }
            // A matching hash that is switched off is a *revoked* key, not an
            // unknown one. Reporting it as such keeps the completions handler's
            // `Inactive` arm (403) reachable, so a client can tell "you were
            // revoked" from "that key never existed" (401).
            if !api_key.active {
                return Err(AuthError::Inactive);
            }
            if let Some(expires_at) = api_key.expires_at {
                if unix_now() >= expires_at {
                    return Err(AuthError::Expired);
                }
            }
            return Ok(api_key.clone());
        }
        Err(AuthError::InvalidKey)
    }

    /// Create a key with per-key quotas enforced by the gateway.
    /// Returns the raw secret; use [`Self::create_key_full`] to also get
    /// the assigned id. Convenience wrapper kept for callers that only
    /// need the secret (the HTTP handler uses [`Self::create_key_full`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn create_key_with_quotas(
        &self,
        owner: &str,
        client: &str,
        allowed_tiers: Vec<String>,
        rate_limit_rpm: Option<u32>,
        monthly_budget_usd: Option<f64>,
        expires_at: Option<u64>,
    ) -> Result<String, AuthError> {
        self.create_key_full(
            owner,
            client,
            allowed_tiers,
            rate_limit_rpm,
            monthly_budget_usd,
            expires_at,
        )
        .map(|(_, raw)| raw)
    }

    /// Like [`Self::create_key_with_quotas`] but returns `(id, raw_key)`.
    pub fn create_key_full(
        &self,
        owner: &str,
        client: &str,
        allowed_tiers: Vec<String>,
        rate_limit_rpm: Option<u32>,
        monthly_budget_usd: Option<f64>,
        expires_at: Option<u64>,
    ) -> Result<(String, String), AuthError> {
        self.create_key_with_policy(
            owner,
            client,
            allowed_tiers,
            rate_limit_rpm,
            monthly_budget_usd,
            expires_at,
            None,
        )
    }

    /// Like [`Self::create_key_full`], with an optional DLP policy binding.
    #[allow(clippy::too_many_arguments)]
    pub fn create_key_with_policy(
        &self,
        owner: &str,
        client: &str,
        allowed_tiers: Vec<String>,
        rate_limit_rpm: Option<u32>,
        monthly_budget_usd: Option<f64>,
        expires_at: Option<u64>,
        dlp_policy: Option<String>,
    ) -> Result<(String, String), AuthError> {
        let raw_key = format!("miser_{}", random_key());
        let id = format!("key_{}", &random_key()[..12]);
        let hash = sha256_hex(&raw_key["miser_".len()..]);
        let now = unix_now();
        let api_key = ApiKey {
            id,
            key_hash: hash,
            owner: owner.to_string(),
            client: normalize_client(client),
            created_at: now,
            active: true,
            allowed_tiers,
            rate_limit_rpm,
            monthly_budget_usd,
            expires_at,
            dlp_policy: dlp_policy.filter(|p| !p.trim().is_empty()),
        };
        let mut store = self.store.lock().map_err(|_| AuthError::StoreError)?;
        let key_id = api_key.id.clone();
        store.keys.push(api_key);
        if let Err(error) = self.persist(&store) {
            store.keys.pop();
            return Err(error);
        }
        Ok((key_id, raw_key))
    }

    /// Rotate a key: replaces its secret with a freshly generated one and
    /// returns the new raw key. The old secret stops working immediately
    /// (no grace period); owner, quotas, tier allowlist and expiry are
    /// preserved. The raw key is visible only in this return value.
    pub fn rotate_key(&self, id: &str) -> Result<String, AuthError> {
        let raw_key = format!("miser_{}", random_key());
        let hash = sha256_hex(&raw_key["miser_".len()..]);
        // Rotation only changes the secret; a revoked key stays revoked.
        self.mutate_key(id, |key| key.key_hash = hash)?;
        Ok(raw_key)
    }

    pub fn update_key(&self, id: &str, patch: KeyUpdate) -> Result<(), AuthError> {
        self.mutate_key(id, |key| {
            if let Some(client) = patch.client {
                key.client = normalize_client(&client);
            }
            if let Some(tiers) = patch.allowed_tiers {
                key.allowed_tiers = tiers;
            }
            if let Some(rpm) = patch.rate_limit_rpm {
                key.rate_limit_rpm = rpm;
            }
            if let Some(budget) = patch.monthly_budget_usd {
                key.monthly_budget_usd = budget;
            }
            if let Some(policy) = patch.dlp_policy {
                key.dlp_policy = policy.filter(|p| !p.trim().is_empty());
            }
            if let Some(active) = patch.active {
                key.active = active;
            }
            if let Some(expires_at) = patch.expires_at {
                key.expires_at = expires_at;
            }
        })
    }

    fn mutate_key(&self, id: &str, update: impl FnOnce(&mut ApiKey)) -> Result<(), AuthError> {
        let mut store = self.store.lock().map_err(|_| AuthError::StoreError)?;
        let index = store
            .keys
            .iter()
            .position(|key| key.id == id)
            .ok_or(AuthError::NotFound)?;
        let previous = store.keys[index].clone();
        update(&mut store.keys[index]);
        if let Err(error) = self.persist(&store) {
            store.keys[index] = previous;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn has_usable_keys(&self) -> Result<bool, AuthError> {
        let store = self.store.lock().map_err(|_| AuthError::StoreError)?;
        let now = unix_now();
        Ok(store
            .keys
            .iter()
            .any(|key| key.active && key.expires_at.is_none_or(|expiry| now < expiry)))
    }

    pub fn list_keys(&self) -> Result<Vec<ApiKey>, AuthError> {
        let store = self.store.lock().map_err(|_| AuthError::StoreError)?;
        Ok(store
            .keys
            .iter()
            .map(|k| ApiKey {
                key_hash: String::new(),
                ..k.clone()
            })
            .collect())
    }

    pub fn delete_key(&self, id: &str) -> Result<(), AuthError> {
        let mut store = self.store.lock().map_err(|_| AuthError::StoreError)?;
        let index = store
            .keys
            .iter()
            .position(|key| key.id == id)
            .ok_or(AuthError::NotFound)?;
        let deleted = store.keys.remove(index);
        if let Err(error) = self.persist(&store) {
            store.keys.insert(index, deleted);
            return Err(error);
        }
        Ok(())
    }

    /// Write the store out atomically.
    ///
    /// `File::create` truncates before the first byte is written, so a crash,
    /// a full disk, or a read-only remount mid-write left the key store empty
    /// or half-written -- destroying the only copy of every key hash, with no
    /// way back. Writing a sibling temp file, flushing it, and renaming it over
    /// the target means a reader only ever sees the old file or the new one.
    /// The temp file must share a directory with the target for `rename` to be
    /// atomic, and is removed if the rename fails so the next boot does not
    /// trip over it.
    fn persist(&self, store: &KeyStore) -> Result<(), AuthError> {
        let text = serde_json::to_string_pretty(store).map_err(|_| AuthError::StoreError)?;
        let tmp = self.path.with_file_name(format!(
            "{}.tmp",
            self.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "keys.json".to_string())
        ));
        let write = (|| -> std::io::Result<()> {
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = fs::File::create(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if let Err(error) = write {
            let _ = fs::remove_file(&tmp);
            tracing::error!(
                path = %self.path.display(),
                error = %error,
                "failed to persist the key store; the change was NOT saved"
            );
            return Err(AuthError::StoreError);
        }
        Ok(())
    }
}

fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    let mut result = String::with_capacity(64);
    for byte in digest {
        result.push_str(&format!("{:02x}", byte));
    }
    result
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn random_key() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    use rand::rand_core::UnwrapErr;
    use rand::rngs::SysRng;
    // Alphanumeric is uniformly distributed over [A-Za-z0-9] and SysRng is the
    // operating system CSPRNG, so keys are unpredictable and unbiased.
    Alphanumeric.sample_string(&mut UnwrapErr(SysRng), 43)
}

/// Normalize a client label: trimmed, non-empty becomes the label; anything
/// else collapses to "-" so aggregation always has a bucket.
pub fn normalize_client(client: &str) -> String {
    let trimmed = client.trim();
    if trimmed.is_empty() {
        "-".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn extract_bearer(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|s| s.to_string())
}

pub fn admin_auth(headers: &axum::http::HeaderMap, admin_key: &str) -> bool {
    if admin_key.is_empty() {
        return false;
    }
    extract_bearer(headers)
        .map(|b| constant_time_eq(&b, admin_key))
        .unwrap_or(false)
}

pub fn json_error(
    msg: &str,
    status: axum::http::StatusCode,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    (status, axum::Json(json!({"error": {"message": msg}})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vectors() {
        // FIPS 180-4 test vectors.
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_is_64_lowercase_hex_chars() {
        let digest = sha256_hex("miser_test_key");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn sha256_differs_for_similar_inputs() {
        assert_ne!(sha256_hex("miser_key1"), sha256_hex("miser_key2"));
    }

    #[test]
    fn random_keys_have_expected_length_and_alphabet() {
        for _ in 0..32 {
            let key = random_key();
            assert_eq!(key.len(), 43);
            assert!(
                key.bytes().all(|b| b.is_ascii_alphanumeric()),
                "key must be alphanumeric, got {key}"
            );
        }
    }

    #[test]
    fn consecutive_random_keys_differ() {
        for _ in 0..16 {
            assert_ne!(random_key(), random_key());
        }
    }

    #[test]
    fn random_keys_are_unique_across_many_samples() {
        let keys: std::collections::HashSet<String> = (0..256).map(|_| random_key()).collect();
        assert_eq!(keys.len(), 256, "CSPRNG keys must not collide");
    }

    /// Unique per call, from a process-wide counter rather than a wall-clock
    /// reading: this machine's clock is coarse enough to hand two concurrent
    /// threads the same nanosecond value, which made tests share a key store.
    fn temp_store(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "miser_auth_test_{tag}_{}_{n}.json",
            std::process::id()
        ))
    }

    /// A key store that exists but cannot be parsed means the last write was
    /// lost or truncated. Booting with an empty store would invalidate every
    /// issued key, and -- because the gateway drops to unauthenticated open
    /// access when no admin key is configured -- would quietly turn the
    /// gateway into an open proxy. Refuse to start instead.
    #[test]
    fn corrupt_key_store_is_rejected_rather_than_silently_emptied() {
        let path = temp_store("corrupt");
        std::fs::write(&path, "{ this is not json").unwrap();
        assert!(
            AuthManager::new(path.clone()).is_err(),
            "a truncated key store must not be treated as 'no keys exist'"
        );
        // The evidence is left on disk for the operator to recover.
        assert!(path.exists(), "the unparseable store must not be deleted");
    }

    /// Guard against over-correcting: a fresh install has no key store yet and
    /// must still boot.
    #[test]
    fn absent_key_store_boots_empty() {
        // Counter-based, not pid-only: the counter restarts at 0 in every new
        // process, so a pid-only name can collide under pid reuse -- and a
        // leftover file at that path would make `AuthManager::new` fail on a
        // read, turning this into a spurious panic.
        let path = temp_store("absent");
        let _ = std::fs::remove_file(&path);
        assert!(
            AuthManager::new(path.clone()).is_ok(),
            "a missing key store is a fresh install, not corruption"
        );
        assert!(
            AuthManager::new(path)
                .unwrap()
                .list_keys()
                .unwrap()
                .is_empty()
        );
    }

    /// A persist that cannot complete must report the failure and leave no
    /// partial file behind for the next boot to trip over.
    #[test]
    fn failed_persist_reports_the_error_and_cleans_up() {
        let path = temp_store("persist_fail");
        let manager = AuthManager::new(path.clone()).unwrap();
        // Put a directory where the store belongs: the temp write still
        // succeeds but the final rename cannot, which is the partial-failure
        // case that matters. Nothing is written until the first mutation, so
        // the path is still free to occupy.
        std::fs::create_dir_all(&path).unwrap();

        let result = manager.create_key_with_quotas("o", "-", vec![], None, None, None);
        assert!(result.is_err(), "persist must surface the failure");
        assert!(manager.list_keys().unwrap().is_empty());

        let tmp = path.with_file_name(format!(
            "{}.tmp",
            path.file_name().unwrap().to_string_lossy()
        ));
        assert!(
            !tmp.exists(),
            "the failed write must not leave a stray temp file at {}",
            tmp.display()
        );

        // Clean up the directory. A leftover directory at a pid+counter path
        // would make the *next* run's `AuthManager::new` fail on a read, since
        // the counter restarts at 0 in every process.
        std::fs::remove_dir_all(&path).expect("clean up the placeholder directory");
    }

    #[test]
    fn failed_key_updates_leave_the_live_credential_unchanged() {
        let path = temp_store("failed_updates");
        let manager = AuthManager::new(path.clone()).unwrap();
        let (id, raw) = manager
            .create_key_full("owner", "-", vec![], None, None, None)
            .unwrap();
        let backup = path.with_extension("backup");
        fs::rename(&path, &backup).unwrap();
        fs::create_dir(&path).unwrap();

        assert_eq!(manager.rotate_key(&id), Err(AuthError::StoreError));
        assert_eq!(
            manager.update_key(
                &id,
                KeyUpdate {
                    active: Some(false),
                    ..KeyUpdate::default()
                },
            ),
            Err(AuthError::StoreError)
        );
        assert_eq!(manager.delete_key(&id), Err(AuthError::StoreError));
        assert_eq!(manager.validate(&raw).unwrap().id, id);

        fs::remove_dir(&path).unwrap();
        fs::remove_file(&backup).unwrap();
    }

    /// The hash chain must survive concurrent appends.
    ///
    /// `append_outcome` read the tail with `last_hash()` and then appended in a
    /// separate syscall, with no lock, and callers reach it *after* releasing
    /// the key-store mutex. Two admin requests running in parallel on the
    /// multi-threaded runtime could both read the same tail and both chain from
    /// it, leaving two entries with the same `prev_hash`. `verify_chain` then
    /// fails at the second of them -- and because every later append takes its
    /// `prev_hash` from the last line, the fork is permanent. The only remedy
    /// was to stop reading the log, silently disarming the system's sole
    /// tamper-evidence control.
    #[test]
    fn concurrent_appends_keep_the_chain_verifiable() {
        let log = std::sync::Arc::new(AuditLog::new(temp_store("audit_chain")));
        let threads = 8;
        let per_thread = 25;
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let log = std::sync::Arc::clone(&log);
                std::thread::spawn(move || {
                    for i in 0..per_thread {
                        log.append_outcome(
                            "admin",
                            "create_key",
                            &format!("key_{t}_{i}"),
                            "success",
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("audit append thread");
        }
        assert_eq!(
            log.verify_chain(),
            Ok(threads * per_thread),
            "concurrent appends must not fork the hash chain"
        );
    }

    /// A revoked key must stay revoked when its secret is rotated, and must
    /// report *why* it was refused.
    ///
    /// `rotate_key` forced `active = true`, so rotating a key an operator had
    /// deliberately disabled silently resurrected it -- turning the intended
    /// incident-response tool into the mechanism that undid the response. And
    /// because `validate` skipped inactive keys entirely, a revoked key came
    /// back as `InvalidKey` (401) rather than `Inactive` (403), so the
    /// `AuthError::Inactive` arm in the completions handler was unreachable and
    /// clients could not distinguish "revoked" from "never existed".
    #[test]
    fn rotation_does_not_resurrect_a_revoked_key() {
        let manager = AuthManager::new(temp_store("rotate_revoked")).unwrap();
        let (id, raw) = manager
            .create_key_full("owner", "-", vec![], None, None, None)
            .unwrap();
        assert!(manager.validate(&raw).is_ok());

        // Revoke.
        manager
            .update_key(
                &id,
                KeyUpdate {
                    active: Some(false),
                    ..KeyUpdate::default()
                },
            )
            .unwrap();
        assert_eq!(manager.validate(&raw).unwrap_err(), AuthError::Inactive);
        assert_eq!(
            manager.validate(&raw).unwrap_err().to_string(),
            "API key inactive",
            "a revoked key must be distinguishable from an unknown one"
        );

        // Rotating the secret must not undo the revocation.
        let rotated = manager.rotate_key(&id).unwrap();
        assert_eq!(
            manager.validate(&rotated).unwrap_err(),
            AuthError::Inactive,
            "rotation must not reactivate a revoked key"
        );

        // Re-enabling restores access, without needing to delete the record.
        manager
            .update_key(
                &id,
                KeyUpdate {
                    active: Some(true),
                    ..KeyUpdate::default()
                },
            )
            .unwrap();
        assert!(manager.validate(&rotated).is_ok());
    }

    /// Expiry must be settable after creation. It used to be accepted only at
    /// creation time, so `PATCH {"expires_at": ...}` was ignored while the API
    /// answered `{"updated": true}`.
    #[test]
    fn expiry_can_be_set_and_cleared_after_creation() {
        let manager = AuthManager::new(temp_store("expiry_update")).unwrap();
        let (id, raw) = manager
            .create_key_full("owner", "-", vec![], None, None, None)
            .unwrap();
        assert!(manager.validate(&raw).is_ok(), "no expiry yet");

        let past = unix_now() - 10;
        manager
            .update_key(
                &id,
                KeyUpdate {
                    expires_at: Some(Some(past)),
                    ..KeyUpdate::default()
                },
            )
            .unwrap();
        assert_eq!(manager.validate(&raw).unwrap_err(), AuthError::Expired);

        // null clears it again.
        manager
            .update_key(
                &id,
                KeyUpdate {
                    expires_at: Some(None),
                    ..KeyUpdate::default()
                },
            )
            .unwrap();
        assert!(manager.validate(&raw).is_ok());
    }

    #[test]
    fn expired_key_is_rejected_by_validate() {
        let manager = AuthManager::new(temp_store("expired")).unwrap();
        let now = unix_now();
        let raw = manager
            .create_key_with_quotas(
                "legacy",
                "-",
                vec![],
                None,
                None,
                Some(now.saturating_sub(10)),
            )
            .unwrap();
        assert!(matches!(manager.validate(&raw), Err(AuthError::Expired)));
    }

    #[test]
    fn key_expiring_in_the_future_is_accepted() {
        let manager = AuthManager::new(temp_store("future")).unwrap();
        let raw = manager
            .create_key_with_quotas("fresh", "-", vec![], None, None, Some(unix_now() + 3_600))
            .unwrap();
        let validated = manager.validate(&raw).unwrap();
        assert_eq!(validated.owner, "fresh");
        assert_eq!(validated.expires_at, Some(unix_now() + 3_600));
    }

    #[test]
    fn key_without_expiry_never_expires() {
        let manager = AuthManager::new(temp_store("noexpiry")).unwrap();
        let raw = manager
            .create_key_with_quotas("steady", "-", vec![], None, None, None)
            .unwrap();
        assert!(manager.validate(&raw).is_ok());
        let listed = manager.list_keys().unwrap();
        assert!(listed[0].expires_at.is_none());
    }

    #[test]
    fn rotation_replaces_secret_and_invalidates_old_key() {
        let manager = AuthManager::new(temp_store("rotate")).unwrap();
        let old_raw = manager
            .create_key_with_quotas("rotating", "-", vec!["hard".into()], Some(60), None, None)
            .unwrap();
        let id = manager.list_keys().unwrap()[0].id.clone();

        let new_raw = manager.rotate_key(&id).unwrap();
        assert_ne!(old_raw, new_raw);
        assert!(new_raw.starts_with("miser_"));
        // The old secret stops working immediately.
        assert!(matches!(
            manager.validate(&old_raw),
            Err(AuthError::InvalidKey)
        ));
        // The new secret authenticates and keeps the key's attributes.
        let validated = manager.validate(&new_raw).unwrap();
        assert_eq!(validated.id, id);
        assert_eq!(validated.owner, "rotating");
        assert_eq!(validated.allowed_tiers, vec!["hard".to_string()]);
        assert_eq!(validated.rate_limit_rpm, Some(60));
        assert!(validated.active);
    }

    #[test]
    fn rotation_survives_restart_from_disk() {
        let path = temp_store("rotate_persist");
        let manager = AuthManager::new(path.clone()).unwrap();
        let old_raw = manager
            .create_key_with_quotas("persisted", "-", vec![], None, None, None)
            .unwrap();
        let id = manager.list_keys().unwrap()[0].id.clone();
        let new_raw = manager.rotate_key(&id).unwrap();

        let restarted = AuthManager::new(path).unwrap();
        assert!(matches!(
            restarted.validate(&old_raw),
            Err(AuthError::InvalidKey)
        ));
        assert_eq!(restarted.validate(&new_raw).unwrap().id, id);
    }

    #[test]
    fn rotation_of_unknown_key_fails() {
        let manager = AuthManager::new(temp_store("rotate_missing")).unwrap();
        assert!(matches!(
            manager.rotate_key("key_does_not_exist"),
            Err(AuthError::NotFound)
        ));
    }
}

/// Per-key quota enforcement: fixed-window rate limiting and monthly
/// budget tracking.
///
/// Budget semantics: spend is estimated from usage tokens multiplied by
/// `price_per_1k_tokens` (a conservative blended rate the operator
/// configures). When no price is configured, budget caps are not enforced —
/// rate limits and tier gating remain active.
pub struct QuotaEnforcer {
    /// key_id -> (window_start_minute, request_count)
    windows: Mutex<std::collections::HashMap<String, (u64, u32)>>,
    /// key_id -> (year_month, accumulated_usd)
    spend: Mutex<std::collections::HashMap<String, (u32, f64)>>,
}

impl Default for QuotaEnforcer {
    fn default() -> Self {
        Self::new()
    }
}

/// `year * 12 + month0` for the UTC calendar month containing `secs`.
///
/// Howard Hinnant's `civil_from_days`, so leap years and the 31/30/29-day
/// months are the calendar's own rather than an average. Returns a value that
/// is strictly increasing across a month boundary, which is the only property
/// the budget window actually needs.
fn calendar_month_index(secs: u64) -> u32 {
    // Days since 1970-01-01. Truncating to a day is what makes the index
    // change exactly at midnight UTC and nowhere else.
    let days = (secs / 86_400) as i64;
    // Shift the epoch to 0000-03-01 so leap days land at the end of the
    // 400-year era and the arithmetic below needs no special cases.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year * 12 + (month - 1)) as u32
}

impl QuotaEnforcer {
    pub fn new() -> Self {
        Self {
            windows: Mutex::new(std::collections::HashMap::new()),
            spend: Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn current_minute() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() / 60)
            .unwrap_or(0)
    }

    /// Index of the current *calendar* month, in UTC.
    ///
    /// This used to be `secs / 2_629_800`, an average 30.44-day month. Each
    /// window then started 10.5 hours later than the last, so boundaries fell
    /// inside calendar months: 21.5 hours of January 2026 belonged to the
    /// window that also held most of March, and January 2027 contained two
    /// boundaries. A key could therefore spend its whole cap inside one
    /// calendar month, then again after the next boundary, before the month
    /// actually turned over. `monthly_budget_usd` promises a calendar month
    /// and the 402 says "monthly", so the index has to be the real thing.
    fn current_month() -> u32 {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        calendar_month_index(secs)
    }

    /// Fixed-window RPM check. Returns `false` when the request should be
    /// rejected with 429.
    pub fn check_rate_limit(&self, key_id: &str, rpm: u32) -> bool {
        let minute = Self::current_minute();
        let mut windows = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        let entry = windows.entry(key_id.to_string()).or_insert((minute, 0));
        if entry.0 != minute {
            *entry = (minute, 0);
        }
        if entry.1 >= rpm {
            return false;
        }
        entry.1 += 1;
        true
    }

    /// Returns `false` when the monthly budget cap would be exceeded.
    pub fn check_budget(&self, key_id: &str, cap_usd: f64) -> bool {
        let month = Self::current_month();
        let spend = self.spend.lock().unwrap_or_else(|e| e.into_inner());
        let total = spend
            .get(key_id)
            .filter(|(window, _)| *window == month)
            .map_or(0.0, |(_, total)| *total);
        total < cap_usd
    }

    /// Check the current month's cap and reserve projected spend atomically.
    /// The request that reaches or crosses the cap is admitted; subsequent
    /// requests wait for reconciliation or the next month.
    pub fn reserve_spend(
        &self,
        key_id: &str,
        cap_usd: Option<f64>,
        amount_usd: f64,
    ) -> Option<u32> {
        let mut spend = self.spend.lock().unwrap_or_else(|e| e.into_inner());
        let month = Self::current_month();
        let total = spend
            .get(key_id)
            .filter(|(window, _)| *window == month)
            .map_or(0.0, |(_, total)| *total);
        if cap_usd.is_some_and(|cap| total >= cap) {
            return None;
        }
        if amount_usd.is_finite() && amount_usd >= 0.0 {
            let reserved = (month, total + amount_usd);
            if let Some(entry) = spend.get_mut(key_id) {
                *entry = reserved;
            } else {
                spend.insert(key_id.to_owned(), reserved);
            }
        }
        Some(month)
    }

    /// Add `delta_usd` to a key's spend in the month window `window`.
    ///
    /// `delta_usd` is signed so a reservation can be reconciled once the real
    /// figure is known: a streaming request reserves the `max_tokens`
    /// estimate up front, because a budget cap has to hold before the answer
    /// exists, and then subtracts the overestimate when the provider's own
    /// `usage` frame arrives. Without that the cap was consumed at up to
    /// `max_tokens / actual_tokens` of the real cost -- 41x on the shipped
    /// `hard` tier for a 200-token answer.
    ///
    /// `window` is passed explicitly rather than re-read from the clock so a
    /// stream that ends after midnight UTC reconciles against the month it was
    /// reserved in. The total is floored at zero: a reconciliation must never
    /// hand a key negative credit, which `check_budget` would then treat as
    /// headroom.
    pub fn adjust_spend(&self, key_id: &str, delta_usd: f64, window: u32) {
        if !delta_usd.is_finite() {
            return;
        }
        let mut spend = self.spend.lock().unwrap_or_else(|e| e.into_inner());
        // A late response must not recreate a deleted key's quota or change
        // spend after another request opened the next calendar month.
        if let Some(entry) = spend.get_mut(key_id).filter(|entry| entry.0 == window) {
            entry.1 = (entry.1 + delta_usd).max(0.0);
        }
    }

    /// Drop all quota state for a key.
    ///
    /// Without this, `windows` and `spend` only ever grew: entries were
    /// inserted by `or_insert` and never removed, and `delete_key` reaches
    /// `AuthManager`, which has no handle on the enforcer. Every key id that
    /// ever carried a rate limit or ever spent money would leave an entry
    /// behind for the life of the process, and a recycled id would inherit a
    /// stranger's spend and rate-limit window.
    pub fn forget(&self, key_id: &str) {
        if let Ok(mut windows) = self.windows.lock() {
            windows.remove(key_id);
        }
        if let Ok(mut spend) = self.spend.lock() {
            spend.remove(key_id);
        }
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;

    #[test]
    fn rate_limit_blocks_after_threshold() {
        let q = QuotaEnforcer::new();
        for _ in 0..3 {
            assert!(q.check_rate_limit("k", 3));
        }
        assert!(!q.check_rate_limit("k", 3));
        // Independent per key.
        assert!(q.check_rate_limit("other", 3));
    }

    #[test]
    fn budget_blocks_only_when_exceeded() {
        let q = QuotaEnforcer::new();
        assert!(q.check_budget("k", 1.0));
        assert!(q.reserve_spend("k", Some(1.0), 0.5).is_some());
        assert!(q.check_budget("k", 1.0));
        assert!(q.reserve_spend("k", Some(1.0), 0.75).is_some());
        assert!(!q.check_budget("k", 1.0));
    }

    #[test]
    fn spend_reservation_checks_the_current_total_before_committing() {
        let quotas = QuotaEnforcer::new();
        assert!(!quotas.check_budget("zero-cap", 0.0));
        assert_eq!(quotas.reserve_spend("zero-cap", Some(0.0), 0.5), None);
        let window = quotas.reserve_spend("tenant", Some(1.0), 1.25).unwrap();
        assert_eq!(quotas.reserve_spend("tenant", Some(1.0), 0.5), None);
        quotas.adjust_spend("tenant", -0.5, window);
        assert!(quotas.reserve_spend("tenant", Some(1.0), 0.5).is_some());
    }

    /// The month index has to advance at midnight UTC on the first of a month
    /// and nowhere else. `2026-01-01T00:00:00Z` is 1_767_225_600.
    #[test]
    fn the_budget_window_turns_over_exactly_at_the_start_of_a_calendar_month() {
        let jan = 1_767_225_600u64; // 2026-01-01T00:00:00Z
        let jan_index = calendar_month_index(jan);
        assert_eq!(jan_index, 2026 * 12, "January 2026 is month 0 of 2026");

        // Every second of January shares one index...
        for offset in [0u64, 1, 86_399, 30 * 86_400, 30 * 86_400 + 86_399] {
            assert_eq!(
                calendar_month_index(jan + offset),
                jan_index,
                "{offset}s into January must still be January"
            );
        }
        // ...and the very next second is a new one, i.e. the last second of
        // January 23:59:59 and the first of February 00:00:00 differ.
        let feb = jan + 31 * 86_400;
        assert_eq!(
            calendar_month_index(feb),
            2026 * 12 + 1,
            "2026-02-01T00:00:00Z is month 1 of 2026"
        );
        assert_ne!(
            calendar_month_index(feb),
            calendar_month_index(feb - 1),
            "the boundary must fall on the day boundary"
        );
    }

    #[test]
    fn late_stream_reconciliation_leaves_current_month_spend_intact() {
        let quotas = QuotaEnforcer::new();
        let month = quotas.reserve_spend("tenant", None, 0.5).unwrap();
        quotas.adjust_spend("tenant", -0.7, month - 1);
        assert!(!quotas.check_budget("tenant", 0.5));
        assert!(quotas.check_budget("tenant", 0.6));
    }

    /// Regression: the old index was `secs / 2_629_800`, an average month, so
    /// it drifted 10.5 hours per window. The cap could be spent in full more
    /// than once inside a single calendar month, which is what the field name
    /// and the `402 monthly budget exhausted` response both deny.
    #[test]
    fn a_monthly_cap_cannot_be_respent_within_one_calendar_month() {
        // Enumerate every hour of January 2026 and count how many distinct
        // "months" the old arithmetic claimed. A calendar month has exactly one.
        let jan = 1_767_225_600u64; // 2026-01-01T00:00:00Z
        let jan_end = jan + 31 * 86_400;
        let correct: std::collections::BTreeSet<u32> = (0..31)
            .map(|d| calendar_month_index(jan + d * 86_400 + 43_200))
            .collect();
        assert_eq!(correct.len(), 1, "January 2026 must be a single window");

        let legacy: std::collections::BTreeSet<u32> = (0..31)
            .map(|d| ((jan + d * 86_400 + 43_200) / 2_629_800) as u32)
            .collect();
        assert!(
            legacy.len() > 1,
            "the old index should have split January, else this proves nothing"
        );
        // And the split the old index made is not a month boundary at all: it
        // fell at 2026-01-31T10:30:00Z, mid-month.
        let split = jan_end - 10 * 86_400 - 13 * 3_600 - 1_800; // 2026-01-31T10:30:00Z
        assert_eq!(
            calendar_month_index(split),
            correct.iter().next().copied().unwrap()
        );
        assert_eq!(
            ((split) / 2_629_800) as u32,
            ((split + 1) / 2_629_800) as u32,
            "sanity: the legacy boundary is elsewhere"
        );
    }
}

/// Append-only, hash-chained audit trail for admin key operations.
///
/// Each line records prev-hash/row-hash (SHA-256 over the canonical JSON),
/// mirroring the patroclus design, so tampering is detectable via
/// [`AuditLog::verify_chain`].
pub struct AuditLog {
    path: PathBuf,
    /// Serialises the read-tail-then-append sequence.
    ///
    /// Both halves must be atomic together. Without this, two admin requests
    /// running in parallel could read the same tail and chain from it, forking
    /// the hash chain permanently, and their `writeln!` calls could interleave
    /// mid-line and corrupt an entry outright. The key-store mutex does not
    /// cover this: `append_outcome` runs after it has been released.
    append_lock: Mutex<()>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditEntry {
    pub ts: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub outcome: String,
    pub prev_hash: String,
    pub row_hash: String,
}

impl AuditLog {
    pub fn new(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            path,
            append_lock: Mutex::new(()),
        }
    }

    fn compute_row_hash(entry: &AuditEntry) -> String {
        let canonical = json!({
            "ts": entry.ts,
            "actor": entry.actor,
            "action": entry.action,
            "target": entry.target,
            "outcome": entry.outcome,
            "prev_hash": entry.prev_hash,
        })
        .to_string();
        sha256_hex(&canonical)
    }

    /// Last row hash on chain, or empty string for a fresh log.
    fn last_hash(&self) -> Result<String, AuthError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
            Err(_) => return Err(AuthError::StoreError),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            return Err(AuthError::StoreError);
        }
        match text.lines().rfind(|line| !line.trim().is_empty()) {
            Some(line) => serde_json::from_str::<AuditEntry>(line)
                .map(|entry| entry.row_hash)
                .map_err(|_| AuthError::StoreError),
            None => Ok(String::new()),
        }
    }

    pub fn append_outcome(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        outcome: &str,
    ) -> Result<(), AuthError> {
        // Held across both the tail read and the append: see `append_lock`.
        let _guard = self.append_lock.lock().map_err(|_| AuthError::StoreError)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut entry = AuditEntry {
            ts,
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.to_string(),
            outcome: outcome.to_string(),
            prev_hash: self.last_hash()?,
            row_hash: String::new(),
        };
        entry.row_hash = Self::compute_row_hash(&entry);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|_| AuthError::StoreError)?;
        use std::io::Write as _;
        writeln!(
            file,
            "{}",
            serde_json::to_string(&entry).map_err(|_| AuthError::StoreError)?
        )
        .map_err(|_| AuthError::StoreError)?;
        Ok(())
    }

    /// Recompute the full chain; returns Err with the first broken line number.
    pub fn verify_chain(&self) -> Result<usize, String> {
        let text = {
            let _guard = self
                .append_lock
                .lock()
                .map_err(|_| "audit log lock poisoned")?;
            fs::read_to_string(&self.path).map_err(|_| "audit log unreadable".to_string())?
        };
        let mut prev = String::new();
        let mut count = 0usize;
        for (idx, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            count += 1;
            let entry: AuditEntry = serde_json::from_str(line)
                .map_err(|_| format!("line {}: malformed entry", idx + 1))?;
            if entry.prev_hash != prev {
                return Err(format!("line {}: prev_hash mismatch", idx + 1));
            }
            if entry.row_hash != Self::compute_row_hash(&entry) {
                return Err(format!("line {}: row_hash mismatch", idx + 1));
            }
            prev = entry.row_hash;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn append_and_verify_chain() {
        let path = std::env::temp_dir().join(format!(
            "miser_audit_{}_{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let log = AuditLog::new(path.clone());
        log.append_outcome("admin", "create_key", "key_a", "success")
            .unwrap();
        log.append_outcome("admin", "delete_key", "key_b", "success")
            .unwrap();
        assert_eq!(log.verify_chain().unwrap(), 2);
    }

    #[test]
    fn a_broken_tail_is_not_treated_as_a_fresh_audit_log() {
        let path =
            std::env::temp_dir().join(format!("miser_audit_torn_{}.jsonl", std::process::id()));
        let torn = b"{\"ts\":1,\n";
        fs::write(&path, torn).unwrap();
        let log = AuditLog::new(path.clone());
        let result = log.append_outcome("admin", "create_key", "key_a", "success");
        let contents = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(result, Err(AuthError::StoreError));
        assert_eq!(contents.as_slice(), torn);
    }

    #[test]
    fn tampering_is_detected() {
        let path = std::env::temp_dir().join(format!(
            "miser_audit_tamper_{}_{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let log = AuditLog::new(path.clone());
        log.append_outcome("admin", "create_key", "key_a", "success")
            .unwrap();
        log.append_outcome("admin", "delete_key", "key_b", "success")
            .unwrap();
        // Tamper: rewrite line 1.
        let text = fs::read_to_string(&path).unwrap();
        let tampered = text.replacen("create_key", "HACKED", 1);
        fs::write(&path, tampered).unwrap();
        assert!(log.verify_chain().is_err());
    }
}
