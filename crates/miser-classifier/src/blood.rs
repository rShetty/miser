//! Blood classifier backend.
//!
//! Loads `libmiser_blood_classifier` (built from `experiments/blood-classifier`)
//! and calls its `miser_blood_classify` FFI export with the JSON envelope
//! `{config, request}`. The same config/result types are used as the Rust
//! classifier, so the two engines are interchangeable at runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use libloading::Library;
use miser_types::{ChatCompletionRequest, ClassificationResult, ClassifierConfig, ClassifierMode};

use crate::{ClassifierBackend, ClassifierError};

const EXPORT_NAME: &[u8] = b"miser_blood_classify\0";
const OUTPUT_CAPACITY: usize = 256 * 1024;

type ClassifyFn = unsafe extern "C" fn(*const u8, usize, *mut u8, usize) -> i64;

pub struct BloodClassifier {
    config: ClassifierConfig,
    library: Arc<Library>,
    func: ClassifyFn,
}

fn library_filename() -> &'static str {
    if cfg!(target_os = "macos") {
        "libmiser_blood_classifier.dylib"
    } else if cfg!(target_os = "windows") {
        "miser_blood_classifier.dll"
    } else {
        "libmiser_blood_classifier.so"
    }
}

fn candidate_paths(explicit: Option<&str>) -> Vec<PathBuf> {
    let filename = library_filename();
    let mut candidates = Vec::new();
    if let Some(path) = explicit {
        let p = Path::new(path);
        if p.is_dir() {
            candidates.push(p.join(filename));
        } else {
            candidates.push(p.to_path_buf());
        }
    }
    if let Some(env_path) = std::env::var_os("MISER_BLOOD_CLASSIFIER_LIB") {
        let p = PathBuf::from(env_path);
        if p.is_dir() {
            candidates.push(p.join(filename));
        } else {
            candidates.push(p);
        }
    }
    candidates.push(PathBuf::from("experiments/blood-classifier").join(filename));
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    candidates.push(
        manifest_dir
            .join("../../experiments/blood-classifier")
            .join(filename),
    );
    candidates.push(manifest_dir.join("../../target/blood").join(filename));
    candidates
}

fn resolve_library(explicit: Option<&str>) -> Result<PathBuf, ClassifierError> {
    let candidates = candidate_paths(explicit);
    for candidate in &candidates {
        if candidate.is_file() {
            return std::path::absolute(candidate).map_err(|error| {
                ClassifierError::Backend(format!("resolve {}: {error}", candidate.display()))
            });
        }
    }
    let tried = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(ClassifierError::Backend(format!(
        "Blood classifier library not found (tried: {tried}); build it with \
         `experiments/blood-classifier/build.sh`"
    )))
}

impl BloodClassifier {
    pub fn new(config: ClassifierConfig) -> Result<Self, ClassifierError> {
        let path = resolve_library(config.blood_lib.as_deref())?;
        // SAFETY: loading a shared object runs its initializers. The library
        // is the locally built Blood classifier; `miser_blood_classify` has
        // the documented C ABI.
        let library = unsafe { Library::new(&path) }
            .map_err(|e| ClassifierError::Backend(format!("load {}: {e}", path.display())))?;
        let func = unsafe {
            let symbol = library
                .get::<ClassifyFn>(EXPORT_NAME)
                .map_err(|e| ClassifierError::Backend(format!("symbol lookup: {e}")))?;
            *symbol
        };
        Ok(Self {
            config,
            library: Arc::new(library),
            func,
        })
    }

    fn mode_name_for(mode: &ClassifierMode) -> &'static str {
        match mode {
            ClassifierMode::Heuristic => "heuristic",
            ClassifierMode::LocalLlm => "local_llm",
            ClassifierMode::CloudLlm => "cloud_llm",
            ClassifierMode::Jev => "jev",
            ClassifierMode::Hybrid => "hybrid",
        }
    }
}

#[async_trait::async_trait]
impl ClassifierBackend for BloodClassifier {
    async fn classify(
        &self,
        request: &ChatCompletionRequest,
    ) -> Result<ClassificationResult, ClassifierError> {
        #[derive(serde::Serialize)]
        struct Envelope<'a> {
            config: &'a ClassifierConfig,
            request: &'a ChatCompletionRequest,
        }
        let input = serde_json::to_vec(&Envelope {
            config: &self.config,
            request,
        })?;
        let func = self.func;
        let library = Arc::clone(&self.library);
        tokio::task::spawn_blocking(move || {
            // The blocking task can outlive an aborted classification future.
            let _library = library;
            with_output_buffer(|out| {
                // SAFETY: the library is still loaded and both buffers are valid for the call.
                unsafe { func(input.as_ptr(), input.len(), out.as_mut_ptr(), out.len()) }
            })
        })
        .await
        .map_err(|e| ClassifierError::Backend(format!("blood join error: {e}")))?
    }

    fn mode_name(&self) -> &'static str {
        Self::mode_name_for(&self.config.mode)
    }

    fn engine_name(&self) -> &'static str {
        "blood"
    }
}

fn with_output_buffer(
    call: impl FnOnce(&mut [u8]) -> i64,
) -> Result<ClassificationResult, ClassifierError> {
    let mut out = vec![0; OUTPUT_CAPACITY];
    let status = call(&mut out);
    decode_reply(status, &out)
}

fn decode_reply(status: i64, out: &[u8]) -> Result<ClassificationResult, ClassifierError> {
    match status {
        0 | -3 => Err(ClassifierError::Format),
        len if len > 0 => {
            let bytes = usize::try_from(len)
                .ok()
                .and_then(|len| out.get(..len))
                .ok_or_else(|| {
                    ClassifierError::Backend(format!("invalid FFI output length {len}"))
                })?;
            Ok(serde_json::from_slice(bytes)?)
        }
        -2 => {
            let end = out.iter().position(|&b| b == 0).unwrap_or(out.len());
            let payload: serde_json::Value = serde_json::from_slice(&out[..end])?;
            let risk = payload
                .get("risk")
                .and_then(serde_json::Value::as_f64)
                .filter(|risk| (0.0..=1.0).contains(risk))
                .ok_or(ClassifierError::Format)?;
            Err(ClassifierError::SecurityRefused { risk: risk as f32 })
        }
        -1 => Err(ClassifierError::Config),
        -4 => Err(ClassifierError::Backend("output buffer too small".into())),
        other => Err(ClassifierError::Backend(format!(
            "unexpected FFI status {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invalid_length_is_reported_as_a_backend_error() {
        assert!(matches!(
            decode_reply(3, b"{}"),
            Err(ClassifierError::Backend(_))
        ));
        assert!(matches!(decode_reply(0, b""), Err(ClassifierError::Format)));
    }

    #[test]
    fn successful_reply_uses_the_reported_byte_length() {
        let body = br#"{"tier":"hard","confidence":0.75,"reasons":[],"classifier":"heuristic","latency_ms":0}"#;
        let mut buffer = [0xff; 256];
        buffer[..body.len()].copy_from_slice(body);

        let result = decode_reply(body.len() as i64, &buffer).unwrap();
        assert_eq!(result.tier, miser_types::ComplexityTier::Hard);
        assert_eq!(result.confidence, 0.75);
    }

    #[test]
    fn an_extended_classifier_explanation_survives_the_output_buffer() {
        let reason =
            "This edit spans configuration, validation, and integration tests. ".repeat(30);
        let body = serde_json::json!({
            "tier": "hard", "confidence": 0.75, "reasons": [reason],
            "classifier": "local_llm", "latency_ms": 0,
        })
        .to_string();
        let result = with_output_buffer(|out| {
            let Some(dest) = out.get_mut(..body.len()) else {
                return -4; // Native ABI: caller's buffer is too small.
            };
            dest.copy_from_slice(body.as_bytes());
            body.len() as i64
        })
        .unwrap();
        assert_eq!(result.reasons, [reason]);
    }

    #[test]
    fn a_refusal_preserves_the_risk_from_the_zero_padded_buffer() {
        assert!(matches!(
            with_output_buffer(|out| {
                let body = br#"{"risk":0.25}"#;
                out[..body.len()].copy_from_slice(body);
                -2
            }),
            Err(ClassifierError::SecurityRefused { risk }) if risk == 0.25
        ));
    }

    #[test]
    fn an_explicit_library_directory_resolves_its_platform_library() {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("miser-blood-{}-{id}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let library = dir.join(format!(
            "{}miser_blood_classifier{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        // Resolution only checks the file path; this fixture is never loaded.
        std::fs::File::create(&library).unwrap();
        let resolved = resolve_library(Some(dir.to_str().unwrap()));
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(resolved.unwrap(), std::path::absolute(library).unwrap());
    }
}
