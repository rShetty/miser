//! Startup-only DLP authorizers, bounded change proposals, and generation attestations.

use std::env;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use miser_types::DlpConfig;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, Signature, UnparsedPublicKey};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::dlp::DlpChangeError;

pub const PROPOSER_PRINCIPAL: &str = "dlp_proposer";
pub const APPROVER_PRINCIPAL: &str = "dlp_approver";
const PROPOSER_TOKEN_ENV: &str = "MISER_DLP_PROPOSER_TOKEN";
const APPROVER_TOKEN_ENV: &str = "MISER_DLP_APPROVER_TOKEN";
const SIGNING_SEED_ENV: &str = "MISER_DLP_SIGNING_SEED";
const SIGNATURE_SCHEMA: &str = "miser.dlp.generation.v1";
const PENDING_LIMIT: usize = 16;
const PENDING_TTL: Duration = Duration::from_secs(300);
pub(crate) const MAX_CANDIDATE_BYTES: usize = 2 * 1024 * 1024;

/// Credentials and the Ed25519 signer are deliberately not serializable and
/// cannot be changed by a DLP update or configuration reload.
pub struct DlpApprovalConfig {
    proposer_digest: [u8; 32],
    approver_digest: [u8; 32],
    signer: Ed25519KeyPair,
}

impl DlpApprovalConfig {
    pub fn from_env(admin_key: &str) -> Result<Option<Self>, String> {
        let proposer = read_secret(PROPOSER_TOKEN_ENV)?;
        let approver = read_secret(APPROVER_TOKEN_ENV)?;
        let seed = read_secret(SIGNING_SEED_ENV)?;
        match (proposer, approver, seed) {
            (None, None, None) => Ok(None),
            (Some(proposer), Some(approver), Some(seed)) => {
                let invalid_seed =
                    |_| format!("{SIGNING_SEED_ENV} must be a Base64-encoded 32-byte Ed25519 seed");
                let seed = Zeroizing::new(STANDARD.decode(seed.as_bytes()).map_err(invalid_seed)?);
                Self::new(&proposer, &approver, seed.as_slice(), admin_key).map(Some)
            }
            _ => Err(format!(
                "DLP approval requires {PROPOSER_TOKEN_ENV}, {APPROVER_TOKEN_ENV}, and {SIGNING_SEED_ENV}"
            )),
        }
    }

    pub(crate) fn new(
        proposer: &str,
        approver: &str,
        seed: &[u8],
        admin_key: &str,
    ) -> Result<Self, String> {
        if !valid_token(proposer) || !valid_token(approver) {
            return Err(format!(
                "{PROPOSER_TOKEN_ENV} and {APPROVER_TOKEN_ENV} must be 32–512 character Bearer tokens"
            ));
        }
        let proposer_digest = token_digest(proposer);
        let approver_digest = token_digest(approver);
        let admin_digest = token_digest(admin_key);
        if bool::from(
            proposer_digest.ct_eq(&approver_digest)
                | proposer_digest.ct_eq(&admin_digest)
                | approver_digest.ct_eq(&admin_digest),
        ) {
            return Err(
                "DLP proposer, DLP approver, and shared admin credentials must be distinct"
                    .to_string(),
            );
        }
        let signer = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| {
            format!("{SIGNING_SEED_ENV} must be a Base64-encoded 32-byte Ed25519 seed")
        })?;
        Ok(Self {
            proposer_digest,
            approver_digest,
            signer,
        })
    }

    pub(crate) fn is_proposer(&self, credential: &str) -> bool {
        bool::from(self.proposer_digest.ct_eq(&token_digest(credential)))
    }

    pub(crate) fn is_approver(&self, credential: &str) -> bool {
        bool::from(self.approver_digest.ct_eq(&token_digest(credential)))
    }

    pub(crate) fn sign(
        &self,
        generation: u64,
        config_hash: String,
        approval: Option<ApprovalRecord>,
    ) -> Result<SignedGeneration, DlpChangeError> {
        let payload = signed_payload(generation, &config_hash, approval.as_ref());
        let signature = self.signer.sign(payload.as_bytes());
        self.verify_signature(&payload, &signature)?;
        Ok(SignedGeneration {
            config_hash,
            payload,
            signature,
            approval,
        })
    }

    pub(crate) fn verify(
        &self,
        generation: u64,
        config_hash: &str,
        signed: &SignedGeneration,
    ) -> Result<(), DlpChangeError> {
        let payload = signed_payload(generation, config_hash, signed.approval.as_ref());
        if config_hash != signed.config_hash || payload != signed.payload {
            return Err(DlpChangeError::Integrity);
        }
        self.verify_signature(&payload, &signed.signature)
    }

    fn verify_signature(&self, payload: &str, signature: &Signature) -> Result<(), DlpChangeError> {
        UnparsedPublicKey::new(&ED25519, self.signer.public_key().as_ref())
            .verify(payload.as_bytes(), signature.as_ref())
            .map_err(|_| DlpChangeError::Integrity)
    }

    pub(crate) fn signing_metadata(&self, signed: &SignedGeneration) -> Value {
        json!({
            "algorithm": "Ed25519",
            "public_key": STANDARD.encode(self.signer.public_key().as_ref()),
            "signature": STANDARD.encode(signed.signature.as_ref()),
            "payload": signed.payload,
        })
    }
}

fn read_secret(name: &str) -> Result<Option<Zeroizing<String>>, String> {
    match env::var(name) {
        Ok(value) => Ok(Some(Zeroizing::new(value))),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8")),
    }
}

fn valid_token(token: &str) -> bool {
    (32..=512).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte))
}

fn token_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub(crate) struct SignedGeneration {
    pub(crate) config_hash: String,
    payload: String,
    signature: Signature,
    approval: Option<ApprovalRecord>,
}

fn signed_payload(generation: u64, config_hash: &str, approval: Option<&ApprovalRecord>) -> String {
    #[derive(Serialize)]
    struct Payload<'a> {
        schema: &'static str,
        generation: u64,
        config_hash: &'a str,
        approval: Option<&'a ApprovalRecord>,
    }
    serde_json::to_string(&Payload {
        schema: SIGNATURE_SCHEMA,
        generation,
        config_hash,
        approval,
    })
    .expect("generation attestation contains only JSON primitives")
}

#[derive(Serialize)]
pub(crate) struct ApprovalRecord {
    proposal_id: String,
    base_generation: u64,
    proposer: &'static str,
    approver: &'static str,
    rollback_generation: Option<u64>,
}

#[derive(Default)]
pub(crate) struct PendingChanges(Vec<PendingChange>);

struct PendingChange {
    id: Uuid,
    base_generation: u64,
    candidate_hash: String,
    config: DlpConfig,
    expires_at: Instant,
    rollback_generation: Option<u64>,
}

impl PendingChanges {
    pub(crate) fn insert(
        &mut self,
        base_generation: u64,
        candidate_hash: String,
        config: DlpConfig,
        rollback_generation: Option<u64>,
    ) -> Result<Value, DlpChangeError> {
        let now = Instant::now();
        self.0
            .retain(|change| change.expires_at > now && change.base_generation == base_generation);
        if self.0.len() == PENDING_LIMIT {
            return Err(DlpChangeError::PendingFull);
        }
        let id = Uuid::new_v4();
        let received = json!({
            "proposal_id": id.to_string(),
            "base_generation": base_generation,
            "candidate_hash": candidate_hash,
            "expires_in_seconds": PENDING_TTL.as_secs(),
            "proposer": PROPOSER_PRINCIPAL,
            "rollback_generation": rollback_generation,
        });
        self.0.push(PendingChange {
            id,
            base_generation,
            candidate_hash,
            config,
            expires_at: now + PENDING_TTL,
            rollback_generation,
        });
        Ok(received)
    }

    pub(crate) fn preview(&self, id: Uuid, generation: u64) -> Result<Value, DlpChangeError> {
        let now = Instant::now();
        let change = self
            .0
            .iter()
            .find(|change| change.id == id && change.expires_at > now)
            .ok_or(DlpChangeError::PendingNotFound)?;
        if change.base_generation != generation {
            return Err(DlpChangeError::StaleGeneration);
        }
        let canonical =
            serde_json::to_string(&change.config).map_err(|_| DlpChangeError::Integrity)?;
        Ok(json!({
            "proposal_id": id.to_string(),
            "base_generation": change.base_generation,
            "candidate_hash": change.candidate_hash,
            "canonical_candidate": canonical,
            "expires_in_seconds": change.expires_at.saturating_duration_since(now).as_secs(),
            "proposer": PROPOSER_PRINCIPAL,
            "rollback_generation": change.rollback_generation,
        }))
    }

    /// Only an authenticated approver can call this. Consume the proposal on
    /// its first authenticated use, even when stale, mismatched, or rejected.
    pub(crate) fn take(
        &mut self,
        id: Uuid,
        generation: u64,
        candidate_hash: &str,
    ) -> Result<(DlpConfig, ApprovalRecord), DlpChangeError> {
        let now = Instant::now();
        self.0.retain(|change| change.expires_at > now);
        let index = self
            .0
            .iter()
            .position(|change| change.id == id)
            .ok_or(DlpChangeError::PendingNotFound)?;
        let change = self.0.swap_remove(index);
        if change.base_generation != generation {
            return Err(DlpChangeError::StaleGeneration);
        }
        if change.candidate_hash != candidate_hash {
            return Err(DlpChangeError::CandidateMismatch);
        }
        Ok((
            change.config,
            ApprovalRecord {
                proposal_id: id.to_string(),
                base_generation: generation,
                proposer: PROPOSER_PRINCIPAL,
                approver: APPROVER_PRINCIPAL,
                rollback_generation: change.rollback_generation,
            },
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const PROPOSER: &str = "synthetic-dlp-proposer-for-tests-only";
    pub(crate) const APPROVER: &str = "synthetic-dlp-approver-for-tests-only";
    pub(crate) const SEED: [u8; 32] = [42; 32];

    #[test]
    fn distinct_roles_cannot_reuse_shared_admin_or_each_others_credential() {
        assert!(DlpApprovalConfig::new(PROPOSER, PROPOSER, &SEED, "").is_err());
        assert!(DlpApprovalConfig::new(PROPOSER, APPROVER, &SEED, PROPOSER).is_err());
        assert!(DlpApprovalConfig::new(PROPOSER, APPROVER, &SEED, APPROVER).is_err());
        let config = DlpApprovalConfig::new(PROPOSER, APPROVER, &SEED, "").unwrap();
        assert!(config.is_proposer(PROPOSER));
        assert!(config.is_approver(APPROVER));
        assert!(!config.is_proposer(APPROVER));
        assert!(!config.is_approver(PROPOSER));
    }

    #[test]
    fn signature_tampering_is_rejected_even_with_unchanged_public_payload() {
        let config = DlpApprovalConfig::new(PROPOSER, APPROVER, &SEED, "").unwrap();
        let mut signed = config.sign(1, "fixture-config-hash".into(), None).unwrap();
        signed.signature = config.signer.sign(b"different payload");
        assert!(matches!(
            config.verify(1, "fixture-config-hash", &signed),
            Err(DlpChangeError::Integrity)
        ));
    }

    #[test]
    fn pending_changes_bound_capacity_and_expire_without_waiting() {
        let candidate = DlpConfig::default();
        let mut pending = PendingChanges::default();
        for _ in 0..PENDING_LIMIT {
            pending
                .insert(1, "fixture".into(), candidate.clone(), None)
                .unwrap();
        }
        assert!(matches!(
            pending.insert(1, "fixture".into(), candidate.clone(), None),
            Err(DlpChangeError::PendingFull)
        ));
        let id = pending.0[0].id;
        pending.0[0].expires_at = Instant::now();
        assert!(matches!(
            pending.take(id, 1, "fixture"),
            Err(DlpChangeError::PendingNotFound)
        ));
        pending
            .insert(1, "fixture".into(), candidate, None)
            .unwrap();
    }
}
