//! Latency benchmark for the DLP input path.
//!
//! Run with `cargo run --locked --release -p miser-dlp --example bench_dlp`.
//! Append `-- --check` to enforce the CI latency budgets.
//!
//! Measures the standard clean fast path and a paced, concurrent load of
//! contextual scans on mixed-size synthetic documents.

use std::{
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

use miser_dlp::DlpEngine;
use miser_types::DlpConfig;
use serde_json::{Value, json};

const ITERATIONS: usize = 500;
// (Input KiB, p50 budget in us/KiB, p99 budget in us/KiB). CI uses shared
// runners; the tail gets more headroom, and fixed costs weigh more at 4 KiB.
const BUDGETS: [(usize, f64, f64); 2] = [(4, 12.0, 24.0), (64, 10.0, 20.0)];
// (Input KiB, p50 budget in ms, p99 budget in ms) under contextual load.
const CONTEXT_BUDGETS: [(usize, f64, f64); 3] =
    [(64, 5.0, 15.0), (256, 15.0, 45.0), (1024, 40.0, 120.0)];
const CONTEXT_WORKERS: u32 = 2;
const CONTEXT_RPS_PER_WORKER: u32 = 25;
const CONTEXT_SAMPLES_PER_WORKER: usize = 50;
const CONTEXT_PARAGRAPH: &str = "Project name: Harbor Atlas (project name).\n\
    Exhibit: 314 Sandbox Review Lane.\n\
    This draft compares the runtime and memory cost of two indexing strategies. \
    Use the checklist to validate the new schema on a staging dataset before deployment.\n";

fn prompt(kib: usize, paragraph: &str) -> Value {
    let bytes = kib * 1024;
    let mut text = paragraph.repeat(bytes.div_ceil(paragraph.len()));
    text.truncate(bytes);
    json!({"messages": [{"role": "user", "content": text}]})
}

fn percentiles(samples: &mut [f64]) -> (f64, f64) {
    samples.sort_unstable_by(f64::total_cmp);
    let p50 = samples[(samples.len() * 50).div_ceil(100) - 1];
    let p99 = samples[(samples.len() * 99).div_ceil(100) - 1];
    (p50, p99)
}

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
    let mut config: DlpConfig = serde_json::from_value(json!({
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
    let mut contextual = config.policies["standard"].clone();
    contextual.experimental_pii = Some(true);
    contextual.max_context_bytes = Some(1_048_576);
    contextual
        .rules
        .insert("person_name".into(), Default::default());
    contextual
        .rules
        .insert("postal_address".into(), Default::default());
    config.policies.insert("contextual".into(), contextual);
    let engine = DlpEngine::compile(&config).expect("engine compiles");

    let mut status = ExitCode::SUCCESS;
    for (kib, budget_p50, budget_p99) in BUDGETS {
        let bytes = kib * 1024;
        let mut body = prompt(kib, "The quick brown fox jumps over the lazy dog. ");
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
            samples.push(started.elapsed().as_secs_f64() * 1e6 / kib as f64);
        }
        let (p50, p99) = percentiles(&mut samples);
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
    if !contextual_load(&engine, check) {
        status = ExitCode::FAILURE;
    }
    status
}

fn contextual_load(engine: &DlpEngine, check: bool) -> bool {
    let interval = Duration::from_secs(1) / CONTEXT_RPS_PER_WORKER;
    let samples_per_size = CONTEXT_SAMPLES_PER_WORKER * CONTEXT_WORKERS as usize;
    let mut samples = CONTEXT_BUDGETS.map(|_| Vec::with_capacity(samples_per_size));
    let (first_start, last_finish) = thread::scope(|scope| {
        let workers: Vec<_> = (0..CONTEXT_WORKERS)
            .map(|worker| {
                scope.spawn(move || {
                    let mut bodies =
                        CONTEXT_BUDGETS.map(|(kib, ..)| prompt(kib, CONTEXT_PARAGRAPH));
                    let mut timings =
                        CONTEXT_BUDGETS.map(|_| Vec::with_capacity(CONTEXT_SAMPLES_PER_WORKER));
                    for body in &mut bodies {
                        for _ in 0..3 {
                            let outcome = engine.inspect_request("contextual", body).unwrap();
                            assert!(outcome.is_clean(), "benchmark prompt was flagged");
                        }
                    }

                    thread::sleep(interval * worker / CONTEXT_WORKERS);
                    let first_start = Instant::now();
                    let mut next_start = first_start;
                    for index in 0..CONTEXT_SAMPLES_PER_WORKER * bodies.len() {
                        let case = (index + worker as usize) % bodies.len();
                        thread::sleep(next_start.saturating_duration_since(Instant::now()));
                        let started = Instant::now();
                        let outcome = engine
                            .inspect_request("contextual", &mut bodies[case])
                            .unwrap();
                        timings[case].push(started.elapsed().as_secs_f64() * 1e3);
                        assert!(outcome.is_clean(), "benchmark prompt was flagged");
                        // Pace from the actual start: when a scan is slow, do
                        // not queue work or make up missed starts in a burst.
                        next_start = started + interval;
                    }
                    (first_start, Instant::now(), timings)
                })
            })
            .collect();
        let mut window: Option<(Instant, Instant)> = None;
        for worker in workers {
            let (start, finish, timings) = worker.join().expect("contextual benchmark worker");
            window = Some(window.map_or((start, finish), |(first, last)| {
                (first.min(start), last.max(finish))
            }));
            for (size, timings) in samples.iter_mut().zip(timings) {
                size.extend(timings);
            }
        }
        window.expect("at least one contextual benchmark worker")
    });
    let rate = (samples_per_size * samples.len() - 1) as f64
        / last_finish.duration_since(first_start).as_secs_f64();
    println!(
        "contextual concurrency={CONTEXT_WORKERS} max_rps={} observed_rps={rate:.1}",
        CONTEXT_WORKERS * CONTEXT_RPS_PER_WORKER
    );

    let mut passed = true;
    for ((kib, budget_p50, budget_p99), mut timings) in CONTEXT_BUDGETS.into_iter().zip(samples) {
        let (p50, p99) = percentiles(&mut timings);
        println!(
            "contextual input={kib}KiB iterations={samples_per_size} \
             p50={p50:.2}ms p99={p99:.2}ms \
             budget_p50={budget_p50:.1}ms budget_p99={budget_p99:.1}ms"
        );
        if check && (p50 > budget_p50 || p99 > budget_p99) {
            eprintln!("Contextual DLP latency budget exceeded for {kib} KiB input");
            passed = false;
        }
    }
    passed
}
