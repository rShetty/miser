//! Blood classifier backend.
//!
//! Loads `libmiser_blood_classifier` (built from `experiments/blood-classifier`)
//! and calls its `miser_blood_classify` FFI export with the JSON envelope
//! `{config, request}`. The same config/result types are used as the Rust
//! classifier, so the two engines are interchangeable at runtime.

use std::collections::{HashMap, hash_map::Entry};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use libloading::Library;
use miser_types::{ChatCompletionRequest, ClassificationResult, ClassifierConfig, ClassifierMode};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::{ClassifierBackend, ClassifierError, JevMeter};

const EXPORT_NAME: &[u8] = b"miser_blood_classify\0";
const OUTPUT_CAPACITY: usize = 256 * 1024;
const LIBRARY_ENV: &str = "MISER_BLOOD_CLASSIFIER_LIB";
const PIN_KEY: &str = "blood_lib_sha256";
static NATIVE_CALLS: Semaphore = Semaphore::const_new(4);

type ClassifyFn = unsafe extern "C" fn(*const u8, usize, *mut u8, usize) -> i64;

pub struct BloodClassifier {
    config: ClassifierConfig,
    func: ClassifyFn,
}

struct LoadedBlood {
    _library: Library,
    func: Result<ClassifyFn, String>,
    verified_pin: Option<String>,
}

// Blood registers thread-exit cleanup in the loaded image. Unloading it
// while a host thread can still run that cleanup crashes the host (Blood #2472).
// Static storage does not drop its contents: keep one handle per configured path.
static BLOOD_LIBRARIES: LazyLock<Mutex<HashMap<PathBuf, LoadedBlood>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn resolve_library(
    explicit: Option<&str>,
    env: Option<&OsStr>,
) -> Result<PathBuf, ClassifierError> {
    let path = explicit
        .map(OsStr::new)
        .or(env)
        .map(Path::new)
        .ok_or_else(|| {
            ClassifierError::Backend(format!(
                "set classifier.blood_lib or {LIBRARY_ENV} to an absolute Blood library file"
            ))
        })?;
    if !path.is_absolute() {
        return Err(ClassifierError::Backend(format!(
            "Blood library path must be absolute: {}",
            path.display()
        )));
    }
    let canonical = path.canonicalize().map_err(|e| {
        ClassifierError::Backend(format!("resolve Blood library {}: {e}", path.display()))
    })?;
    let metadata = canonical.metadata().map_err(|e| {
        ClassifierError::Backend(format!(
            "inspect Blood library {}: {e}",
            canonical.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(ClassifierError::Backend(format!(
            "Blood library must be a regular file: {}",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn parse_pin(value: serde_json::Value) -> Result<String, ClassifierError> {
    match value {
        serde_json::Value::String(pin)
            if pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Ok(pin.to_ascii_lowercase())
        }
        _ => Err(ClassifierError::Backend(format!(
            "classifier.{PIN_KEY} must be a 64-digit hexadecimal SHA-256 digest"
        ))),
    }
}

fn verify_pin(path: &Path, pin: &str) -> Result<(), ClassifierError> {
    let mut hasher = Sha256::new();
    std::fs::File::open(path)
        .and_then(|mut file| std::io::copy(&mut file, &mut hasher))
        .map_err(|e| {
            ClassifierError::Backend(format!("hash Blood library {}: {e}", path.display()))
        })?;
    if format!("{:x}", hasher.finalize()) != pin {
        return Err(ClassifierError::Backend(format!(
            "Blood library SHA-256 mismatch: {}",
            path.display()
        )));
    }
    Ok(())
}

fn load_library(path: PathBuf, pin: Option<String>) -> Result<ClassifyFn, ClassifierError> {
    let mut libraries = BLOOD_LIBRARIES.lock().expect("Blood library registry");
    let loaded = match libraries.entry(path) {
        Entry::Occupied(entry) => {
            let loaded = entry.into_mut();
            // Hashing the current file would not authenticate the resident image.
            if pin.is_some() && pin != loaded.verified_pin {
                return Err(ClassifierError::Backend(
                    "resident Blood library was not loaded with the requested pin; restart to change its pin".into(),
                ));
            }
            loaded
        }
        Entry::Vacant(entry) => {
            let path = entry.key();
            if let Some(pin) = &pin {
                verify_pin(path, pin)?;
            }
            // The operator must keep the file and its parent directories trusted
            // and stable during verification and native loading.
            // SAFETY: loading runs initializers. The operator supplies the Blood
            // classifier; its entry point has the documented C ABI.
            let library = unsafe { Library::new(path) }
                .map_err(|e| ClassifierError::Backend(format!("load {}: {e}", path.display())))?;
            let func = unsafe { library.get::<ClassifyFn>(EXPORT_NAME) }
                .map(|symbol| *symbol)
                .map_err(|e| format!("symbol lookup: {e}"));
            // Initializers already ran, so retain the image even if lookup failed.
            entry.insert(LoadedBlood {
                _library: library,
                func,
                verified_pin: pin,
            })
        }
    };
    loaded
        .func
        .as_ref()
        .copied()
        .map_err(|error| ClassifierError::Backend(error.clone()))
}

impl BloodClassifier {
    pub fn new(mut config: ClassifierConfig) -> Result<Self, ClassifierError> {
        let env = if config.blood_lib.is_none() {
            std::env::var_os(LIBRARY_ENV)
        } else {
            None
        };
        let path = resolve_library(config.blood_lib.as_deref(), env.as_deref())?;
        let pin = config.extra.remove(PIN_KEY).map(parse_pin).transpose()?;
        let func = load_library(path, pin)?;
        Ok(Self {
            config: ffi_config(config),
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

fn ffi_config(mut config: ClassifierConfig) -> ClassifierConfig {
    use ClassifierMode::{CloudLlm, Hybrid, Jev, LocalLlm};

    config.blood_lib = None;
    config.extra.clear();
    let local = matches!(config.mode, LocalLlm | Hybrid);
    let cloud = matches!(config.mode, CloudLlm | Hybrid);
    // The Jev cascade can run even in heuristic mode. Screening alone does
    // not initiate a native call; it is used by Jev and by the cascade.
    let jev = matches!(config.mode, Jev) || config.cascade.enabled;
    for (endpoint, selected) in [
        (&mut config.local_llm, local),
        (&mut config.cloud_llm, cloud),
        (&mut config.jev, jev),
    ] {
        if selected && endpoint.enabled {
            endpoint.extra.clear();
        } else {
            *endpoint = Default::default();
        }
    }
    config
}

async fn run_native<T, F>(
    permits: &'static Semaphore,
    prepare: impl FnOnce() -> Result<F, ClassifierError>,
) -> Result<T, ClassifierError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let permit = permits.acquire().await.map_err(|e| {
        ClassifierError::Backend(format!("Blood native call admission failed: {e}"))
    })?;
    let call = prepare()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        call()
    })
    .await
    .map_err(|e| ClassifierError::Backend(format!("Blood native call join failed: {e}")))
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
        run_native(&NATIVE_CALLS, || {
            let input = serde_json::to_vec(&Envelope {
                config: &self.config,
                request,
            })?;
            let func = self.func;
            Ok(move || {
                with_output_buffer(|out| {
                    // SAFETY: the library stays loaded for the process lifetime,
                    // and both buffers are valid for the duration of the call.
                    unsafe { func(input.as_ptr(), input.len(), out.as_mut_ptr(), out.len()) }
                })
            })
        })
        .await?
    }

    async fn classify_metered(
        &self,
        request: &ChatCompletionRequest,
        _meter: &mut dyn JevMeter,
    ) -> Result<ClassificationResult, ClassifierError> {
        if self.config.jev.enabled
            && (self.config.mode == ClassifierMode::Jev || self.config.cascade.enabled)
        {
            return Err(ClassifierError::Backend(
                "gateway Jev metering requires classifier.engine = 'rust'".into(),
            ));
        }
        self.classify(request).await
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
        len @ 1.. => {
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
    fn only_the_selected_absolute_file_is_resolved() {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("miser-blood-{}-{id}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let fixture = dir.join("fixture");
        std::fs::write(&fixture, b"abc").unwrap();
        let env = Some(fixture.as_os_str());
        let resolved = resolve_library(None, env).unwrap();
        let canonical = fixture.canonicalize().unwrap();
        let absent = resolve_library(None, None);
        let relative = resolve_library(Some("fixture"), env);
        let empty = resolve_library(Some(""), env);
        let directory = resolve_library(dir.to_str(), env);
        let missing = resolve_library(dir.join("missing").to_str(), env);
        let pin = parse_pin(serde_json::json!(
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        ))
        .unwrap();
        let verified = verify_pin(&resolved, &pin);
        let mismatch = verify_pin(&resolved, &"0".repeat(64));
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(resolved, canonical);
        assert!(matches!(absent, Err(ClassifierError::Backend(s)) if s.contains(LIBRARY_ENV)));
        for error in [relative, empty] {
            assert!(matches!(error, Err(ClassifierError::Backend(s)) if s.contains("absolute")));
        }
        assert!(
            matches!(directory, Err(ClassifierError::Backend(s)) if s.contains("regular file"))
        );
        assert!(matches!(missing, Err(ClassifierError::Backend(s)) if s.contains("resolve")));
        verified.unwrap();
        assert!(matches!(mismatch, Err(ClassifierError::Backend(s)) if s.contains("mismatch")));
        assert!(parse_pin(serde_json::json!("not a pin")).is_err());
    }

    #[test]
    fn ffi_keeps_credentials_only_for_reachable_enabled_endpoints() {
        let config: ClassifierConfig = serde_json::from_value(serde_json::json!({
            "mode": "heuristic",
            "local_llm": { "enabled": true, "api_key": "local" },
            "cloud_llm": { "enabled": true, "api_key": "cloud" },
            "jev": { "enabled": true, "api_key": "verify" },
            "security": { "enabled": true }
        }))
        .unwrap();
        let offline = ffi_config(config.clone());
        assert!(offline.local_llm.api_key.is_none());
        assert!(offline.cloud_llm.api_key.is_none());
        assert!(offline.jev.api_key.is_none());

        let mut config = config;
        config.mode = ClassifierMode::LocalLlm;
        config.cascade.enabled = true;
        let routed = ffi_config(config);
        assert_eq!(routed.local_llm.api_key.as_deref(), Some("local"));
        assert_eq!(routed.jev.api_key.as_deref(), Some("verify"));
        assert!(routed.cloud_llm.api_key.is_none());
    }

    #[test]
    fn pin_requires_both_exact_length_and_hex_digits() {
        // Verify #260: `&&` -> `||` in parse_pin survived because the only
        // invalid pin tested was wrong in both ways at once. Each condition
        // must independently reject.
        let non_hex_64 = "g".repeat(64);
        assert!(
            parse_pin(serde_json::json!(non_hex_64)).is_err(),
            "64 chars but not hex must be rejected"
        );
        assert!(
            parse_pin(serde_json::json!("abcd")).is_err(),
            "hex but not 64 chars must be rejected"
        );
        assert!(parse_pin(serde_json::json!(42)).is_err());
        // Uppercase hex is accepted and normalised to lowercase.
        assert_eq!(
            parse_pin(serde_json::json!("A".repeat(64))).unwrap(),
            "a".repeat(64)
        );
    }

    /// Compile a minimal Blood ABI stub so load/classify paths run against
    /// a real shared library without the Blood toolchain.
    fn stub_library(name: &str) -> PathBuf {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "miser-blood-stub-{name}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub.rs");
        std::fs::write(
            &source,
            r##"
#[no_mangle]
pub extern "C" fn miser_blood_classify(
    _input: *const u8,
    _input_len: usize,
    out: *mut u8,
    out_len: usize,
) -> i64 {
    let body = br#"{"tier":"simple","confidence":0.9,"reasons":[],"classifier":"heuristic","latency_ms":0}"#;
    if out_len < body.len() {
        return -4;
    }
    unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), out, body.len()) };
    body.len() as i64
}
"##,
        )
        .unwrap();
        let library = dir.join("libstub.so");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = std::process::Command::new(rustc)
            .args(["--edition=2021", "--crate-type", "cdylib", "-o"])
            .arg(&library)
            .arg(&source)
            .status()
            .expect("run rustc for Blood stub");
        assert!(status.success(), "stub library must compile");
        library.canonicalize().unwrap()
    }

    #[test]
    fn resident_library_pin_rules() {
        // Verify #260: `pin.is_some() && pin != verified_pin` -> `||`
        // survived. With `||`, reloading a resident library *without* a
        // pin would error (None != Some(verified)); it must succeed. A
        // *different* pin must still be refused, and the same pin allowed.
        let library = stub_library("pin");
        let pin = format!("{:x}", Sha256::digest(std::fs::read(&library).unwrap()));
        load_library(library.clone(), Some(pin.clone())).expect("first load with the correct pin");
        load_library(library.clone(), None).expect("resident reload without a pin is allowed");
        load_library(library.clone(), Some(pin))
            .expect("resident reload with the same pin is allowed");
        let err = load_library(library, Some("0".repeat(64)))
            .expect_err("resident reload with a different pin is refused");
        assert!(
            matches!(err, ClassifierError::Backend(ref message) if message.contains("restart")),
            "got {err:?}"
        );
    }

    #[derive(Default)]
    struct RecordingMeter {
        events: Vec<String>,
    }

    impl JevMeter for RecordingMeter {
        fn skip(&mut self, kind: &'static str, reason: &'static str) {
            self.events.push(format!("skip:{kind}:{reason}"));
        }
        fn reserve(&mut self, kind: &'static str, _input_tokens: u64) -> bool {
            self.events.push(format!("reserve:{kind}"));
            true
        }
        fn finish(
            &mut self,
            outcome: &'static str,
            _status: Option<reqwest::StatusCode>,
            _body: Option<&serde_json::Value>,
        ) {
            self.events.push(format!("finish:{outcome}"));
        }
        fn cancel(&mut self) {
            self.events.push("cancel".into());
        }
    }

    #[tokio::test]
    async fn blood_metered_classify_rejects_jev_mode_only() {
        // Verify #260: `mode == Jev` -> `!=` survived. In Jev mode with the
        // endpoint enabled, metered classification must refuse (gateway
        // metering needs the Rust engine); the mutant would classify
        // natively instead. Outside Jev mode it must classify.
        let library = stub_library("metered");
        let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "Explain DNS"}]
        }))
        .unwrap();
        let config = |mode: &str, cascade: bool| -> ClassifierConfig {
            serde_json::from_value(serde_json::json!({
                "mode": mode,
                "blood_lib": library.to_str().unwrap(),
                "jev": {"enabled": true, "model": "jev-latest",
                        "base_url": "http://127.0.0.1:9", "api_key": "test-key"},
                "cascade": {"enabled": cascade}
            }))
            .unwrap()
        };

        let jev = BloodClassifier::new(config("jev", false)).unwrap();
        let mut meter = RecordingMeter::default();
        let err = jev
            .classify_metered(&request, &mut meter)
            .await
            .expect_err("Jev mode must refuse unmetered native Jev calls");
        assert!(
            matches!(err, ClassifierError::Backend(ref message) if message.contains("metering")),
            "got {err:?}"
        );

        let heuristic = BloodClassifier::new(config("heuristic", false)).unwrap();
        let mut meter = RecordingMeter::default();
        let result = heuristic
            .classify_metered(&request, &mut meter)
            .await
            .expect("heuristic mode classifies natively");
        assert_eq!(result.tier, miser_types::ComplexityTier::Simple);
        assert_eq!(result.confidence, 0.9);
    }

    #[tokio::test]
    async fn cancelling_the_waiter_does_not_release_a_running_native_call() {
        static PERMITS: Semaphore = Semaphore::const_new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(run_native(&PERMITS, || {
            Ok(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.blocking_recv();
            })
        }));
        started_rx.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let admitted_while_running = PERMITS.try_acquire().is_ok();
        release_tx.send(()).unwrap();
        assert!(!admitted_while_running);
        run_native(&PERMITS, || Ok(|| ())).await.unwrap();
    }
}
