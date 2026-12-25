//! Micro-benchmark for the DLP input path.
//!
//! Run with `cargo run --locked --release -p miser-dlp --example bench_dlp`.
//! Append `-- --check` to enforce the CI latency budgets.
//!
//! Reports p50/p99 microseconds per KiB of scanned text for benign 4 KiB and
//! 64 KiB prompts with the common built-in detector set enabled.

use std::{process::ExitCode, time::Instant};

use miser_dlp::DlpEngine;
use miser_types::DlpConfig;
use serde_json::{Value, json};

const ITERATIONS: usize = 500;
// (Input KiB, p50 budget in us/KiB, p99 budget in us/KiB). CI uses shared
// runners; the tail gets more headroom, and fixed costs weigh more at 4 KiB.
const BUDGETS: [(usize, f64, f64); 2] = [(4, 12.0, 24.0), (64, 10.0, 20.0)];

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let check = match (args.next().as_deref(), args.next()) {
        (None, None) => false,
        (Some("--check"), None) => true,
        _ => {
            eprintln!("Usage: bench_dlp [--check]");
            return ExitCode::from(2);
        }
    };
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

    let mut status = ExitCode::SUCCESS;
    for (kib, budget_p50, budget_p99) in BUDGETS {
        let paragraph = "The quick brown fox jumps over the lazy dog. ";
        let mut text = paragraph.repeat((kib * 1024).div_ceil(paragraph.len()));
        text.truncate(kib * 1024);
        let bytes = text.len();
        let actual_kib = bytes as f64 / 1024.0;
        let mut body: Value = json!({
            "messages": [{"role": "user", "content": text}]
        });
        // Warm up caches/regex state before timing and ensure the clean fixture
        // does not get redacted, which would change the input between samples.
        for _ in 0..20 {
            let outcome = engine.inspect_request("standard", &mut body).unwrap();
            assert!(outcome.findings.is_empty(), "benchmark prompt was flagged");
        }
        let mut samples = Vec::with_capacity(ITERATIONS);
        for _ in 0..ITERATIONS {
            let started = Instant::now();
            let outcome = engine.inspect_request("standard", &mut body).unwrap();
            std::hint::black_box(outcome);
            samples.push(started.elapsed().as_secs_f64() * 1e6 / actual_kib);
        }
        samples.sort_unstable_by(f64::total_cmp);
        let p50 = samples[(ITERATIONS * 50).div_ceil(100) - 1];
        let p99 = samples[(ITERATIONS * 99).div_ceil(100) - 1];
        println!(
            "input={kib}KiB bytes={bytes} iterations={ITERATIONS} \
             p50={p50:.2}us/KiB p99={p99:.2}us/KiB \
             budget_p50={budget_p50:.1}us/KiB budget_p99={budget_p99:.1}us/KiB"
        );
        if check && (p50 > budget_p50 || p99 > budget_p99) {
            eprintln!("DLP latency budget exceeded for {kib} KiB input");
            status = ExitCode::FAILURE;
        }
    }
    status
}
