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
    // Kept alive for the lifetime of `func`.
    _library: Arc<Library>,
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
            return Ok(candidate.clone());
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
            _library: Arc::new(library),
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
        let envelope = serde_json::json!({
            "config": &self.config,
            "request": request,
        });
        let input = serde_json::to_vec(&envelope)?;
        let func = self.func;
        let (status, out) = tokio::task::spawn_blocking(move || {
            let mut out = vec![0u8; OUTPUT_CAPACITY];
            // SAFETY: both buffers are valid for their lengths for the call.
            let status = unsafe { func(input.as_ptr(), input.len(), out.as_mut_ptr(), out.len()) };
            (status, out)
        })
        .await
        .map_err(|e| ClassifierError::Backend(format!("blood join error: {e}")))?;

        if status >= 0 {
            let bytes = &out[..status as usize];
            return Ok(serde_json::from_slice::<ClassificationResult>(bytes)?);
        }
        match status {
            -2 => {
                let end = out.iter().position(|&b| b == 0).unwrap_or(out.len());
                let payload: serde_json::Value = serde_json::from_slice(&out[..end])?;
                let risk = payload
                    .get("risk")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0) as f32;
                Err(ClassifierError::SecurityRefused { risk })
            }
            -1 => Err(ClassifierError::Config),
            -3 => Err(ClassifierError::Format),
            -4 => Err(ClassifierError::Backend(
                "output buffer too small".to_string(),
            )),
            other => Err(ClassifierError::Backend(format!(
                "unexpected FFI status {other}"
            ))),
        }
    }

    fn mode_name(&self) -> &'static str {
        Self::mode_name_for(&self.config.mode)
    }

    fn engine_name(&self) -> &'static str {
        "blood"
    }
}
