//! Micro-benchmark for the DLP input path.
//!
//! Run with:
//!   cargo run --release -p miser-dlp --example bench_dlp
//!
//! Reports p50/p99 microseconds per KiB for benign 4 KiB and 64 KiB prompts
//! with the common built-in detector set enabled. The `RegexSet` prefilter
//! means clean fields avoid per-rule `find_iter` scans.

use std::time::Instant;

use miser_dlp::DlpEngine;
use miser_types::DlpConfig;
use serde_json::{Value, json};

fn main() {
    let config: DlpConfig = serde_json::from_value(json!({
        "mode": "enforce",
        "default_policy": "standard",
        "max_scan_bytes": 2_097_152,
        "policies": {
            "standard": {
                "direction": "input",
                "on_match": "redact",
                "rules": {
                    "email": {"action": "redact"},
                    "ssn": {"action": "block"},
                    "api_key": {"action": "block"},
                    "credit_card": {"action": "redact", "validate": "luhn"},
                    "phone": {"action": "tag"},
                    "entropy_secret": {"action": "block"}
                }
            }
        }
    }))
    .expect("benchmark config parses");
    let engine = DlpEngine::compile(&config).expect("engine compiles");

    for kib in [4usize, 64] {
        let paragraph = "The quick brown fox jumps over the lazy dog. ";
        let text = paragraph.repeat(kib * 1024 / paragraph.len() + 1);
        let mut body: Value = json!({
            "messages": [{"role": "user", "content": text}]
        });
        // Warm up caches/regex state before timing.
        for _ in 0..20 {
            let _ = engine.inspect_request("standard", &mut body).unwrap();
        }
        let iterations = 500;
        let mut samples = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let started = Instant::now();
            let outcome = engine.inspect_request("standard", &mut body).unwrap();
            std::hint::black_box(outcome);
            samples.push(started.elapsed().as_secs_f64() * 1e6 / kib as f64);
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = samples[samples.len() / 2];
        let p99 = samples[samples.len() * 99 / 100];
        println!(
            "input={kib}KiB iterations={iterations} p50={p50:.1}us/KiB p99={p99:.1}us/KiB"
        );
    }
}
