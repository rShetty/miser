# blood-miser-classifier

## Full classifier port + swappable engine

The Blood classifier now ports the **whole** classifier decision path, not
just the heuristic core. It is built as a cdylib (`miser_blood_classify`
FFI symbol) and loaded by `miser-classifier`'s `BloodClassifier` backend:

- request envelope parsing (multimodal text parts, tool names/history,
  response_format)
- `@route:` overrides and the regex heuristic (90 patterns)
- `local_llm` / `cloud_llm` OpenAI-compatible modes and `jev` evaluation mode
- hybrid mode, the verification cascade, the security screen (tag/escalate/refuse),
  and classifier cost accounting
- identical JSON config/result contract to the Rust classifier

To switch from the default Rust engine, configure a trusted native library:

```toml
[classifier]
engine = "blood"
blood_lib = "/absolute/path/to/libmiser_blood_classifier.dylib"
```

If `blood_lib` is omitted, set `MISER_BLOOD_CLASSIFIER_LIB` to the absolute
path. Miser no longer searches the repository or working directory. See the
[operations runbook](../../docs/OPERATIONS.md#availability-limits) for optional
integrity pinning, call limits, and when to restart.

From the repository root, build with the Blood version pinned in CI, then run
parity and the benchmark. Use Rust 1.86 or later.

```sh
export PATH="$HOME/.blood/bin:$PATH"
export BLOOD_TOOLCHAIN=0.0.22
(cd experiments/blood-classifier && blood pkg fetch)
sh experiments/blood-classifier/build.sh
case "$(uname -s)" in
  Darwin) native_library=libmiser_blood_classifier.dylib ;;
  MINGW*|MSYS*|CYGWIN*) native_library=miser_blood_classifier.dll ;;
  *) native_library=libmiser_blood_classifier.so ;;
esac
export MISER_BLOOD_CLASSIFIER_LIB="$PWD/experiments/blood-classifier/$native_library"
cargo test --locked -p miser-classifier --test blood_parity
cargo run --locked --release -p miser-classifier --example bench_engines -- 20
```

Current numbers on the 61-case curated corpus (macOS arm64, release):

| Engine | Per classification | Tier mismatches |
|---|---:|---:|
| Rust | ~3.5 µs | — |
| Blood (cdylib, recompiles patterns per call) | ~8.9 ms | 0/61 |

The Blood per-call figure is dominated by compiling its 90 regexes on every
FFI call (Blood exposes no process-global cache in this pre-alpha). The
in-process batch benchmark (`blood run -- __bench__`) still shows ~5.6 µs
per classification once compiled, which is the number that would matter if
a cache or a batch export were added. All 19 Blood tests pass (heuristic,
envelope, override, LLM/Jev stub modes, security escalation and refusal).

---

Weekend experiment: port of the heuristic core of `miser-classifier`
([rShetty/miser](https://github.com/rShetty/miser)) to
[Blood](https://blood-lang.org) (anomalyco/blood), the pre-alpha systems
language from the OpenCode team. Built 25 Dec 2026 with Blood **0.0.22**
on Linux x86-64.

## What was ported

The deterministic heuristic classifier, faithfully:

- Five regex tier tables (Trivial/Simple/Standard/Hard/Reasoning),
  patterns copied verbatim from the Rust source — 60 patterns, plus the
  explanatory / action-agentic / light-agentic / short-definitional /
  multi-step sets (90 patterns total).
- Weighted scoring (5/3/4/6/7 per match, Simple seeded at 1), context
  bonuses (tools-present +4, deep-conversation +3, structured-output +2,
  explanatory +5, operational-lookup +10, coding-task +10, agentic-task
  +15, agentic-tools +12, tool-history +20, multi-step +8), with the
  same guards (context bonuses withheld when Reasoning already matched).
- Short-definitional ceiling (score forced to Trivial 100, others 0),
  including the third-person-modal rule (`yes or no: can a primary key
  be null?` vs `can you add retries?`).
- Task detection (Chat/Coding/Reasoning/Agentic) with word-anchored
  keyword checks.
- Tie-breaking elects the **last** maximum (higher tier), matching
  Rust's `max_by_key`.
- Confidence `min(0.55 + score/30, 0.95)`, 0.5 at score ≤ 1.
- `@route:` override parsing and `strip_code_fence`.

**Not ported:** Jev/LLM HTTP modes, cascade verification, security
screen, request-envelope handling. `ChatCompletionRequest` is replaced
by a small `Context` struct of the booleans/counts the heuristic reads.

Adaptations: `has_word` is ASCII-approximate (Rust is Unicode-aware);
lowercasing is ASCII (`std.text.ascii_lower_str`); patterns compile at
`Classifier.new()` into `Vec<regex.Matcher>` — Blood has no RegexSet,
so each pattern is its own matcher and match-counting loops over them.
A pattern that fails to compile is silently skipped in `compile_all`
(Rust `expect`s) — all 90 compiled, verified by matching tiers/scores.

## Standalone Blood checks

CI uses the same Linux library for parity and scheduled mutation shards.
To run just the Blood package, use these commands from `experiments/blood-classifier/`:

```sh
curl -fsSLO https://github.com/anomalyco/blood/raw/HEAD/tools/install/install.sh && sh install.sh
export PATH="$HOME/.blood/bin:$PATH"
blood check
blood test
blood run -- "Design a distributed payment gateway with failover"
# hard confidence=0.95 scores=[0,1,0,18,0]
blood build blood_miser_classifier.main -o ./classifier
./classifier __bench__
```

## Results (25 Dec 2026, this VM)

- `blood check`: ok. First check ~5s; incremental re-check after a
  one-line edit **0.6s**.
- `blood test`: **13/13 passed** (tier assignment, definitional
  ceiling, binary-framing guard, escalation floor, tool-history,
  override, code fence, confidence bounds). Second run reported
  `cached=4` — unchanged tests skipped, as advertised. One honest
  failure along the way: a property test constructing a `Classifier`
  per generated case blew the test VM's 64MB byte cap (90 regex
  compiles per case in the VM); rewritten as a plain loop test.
- Correctness vs Rust: same tier on all 10 benchmark prompts.
- Benchmark, same 10-prompt corpus, heuristic only:
  - **Rust** (release, real crate): 10,000 classifications in
    **35.7ms** (~3.6µs each); construction 15.7ms (RegexSets are
    process-cached after first build).
  - **Blood** (native binary): 100,000 classifications in **0.594s**
    wall including startup + compiling all 90 patterns; slope between
    the 10k (0.092s) and 100k runs ≈ **5.6µs per classification**.
  - So Blood is ~1.5× slower per classification here — respectable for
    pre-alpha, and the comparison is unfair in one direction: Rust's
    RegexSet matches all patterns in one DFA pass, Blood loops 90
    separate matchers. A Blood RegexSet-equivalent would close much of
    the gap. Binary size 902KB.

## Blood vs Rust observations

1. **The check loop is the real claim.** Incremental `blood check`
   after an edit was 0.6s and `blood test` skipped cached tests —
   on a 390-line program, not 3.6M lines, but the mechanism works as
   advertised. Full build was ~8.6s, slower than the check loop by
   an order of magnitude, echoing the HN split claim.
2. **Ownership without lifetimes mostly held.** No lifetime annotations
   anywhere. The checker did bite on string views: `text.trim()` and
   slices are views, and storing them needed explicit owned copies
   (`"${rest.trim()}"` interpolation as the clone idiom). Error
   messages named the fix precisely.
3. **Effects are visible in signatures.** `main` declares
   `needs { std.sys.Stdio, std.sys.Env }`; the classifier itself needs
   nothing — purity is checkable at a glance. This is the typed-effects
   answer to the mock-server pain in miser's mutation tests.
4. **Regex is a package, not std**, added with `blood pkg add regex`
   (capability-gated deps). API is DFA/PikeVM matchers with
   `compile(pattern, CompileOptions{})`; `(?i)`, `\b`, alternation and
   bounded repeats from the Rust tables all worked unchanged.
5. **Sharp edges:** test name colliding with a function name is a
   duplicate-definition error; `args[0]` is the first user argument
   (no argv[0]); no `panic`; `[i64; 5]` has no `Show` impl.

## Caveats

Blood is early pre-alpha: no backward compatibility before 1.0,
ownership checker has known gaps, crypto/TLS unaudited. Do not use in
production. This port is an experiment, not a replacement.

## Next experiments

1. DLP span-scanner prototype in Blood (Presidio-style patterns) —
   benchmark against the gateway hot path.
2. Effects experiment: model the Jev endpoint as a `needs` service
   with a fake `provide`d in tests — the mock-HTTP hang from the
   mutation saga, designed away.
3. Wasm build of the classifier; compare size vs the Rust build.
4. Property tests with a shared precompiled classifier (find the
   intended pattern for expensive fixtures under the VM byte cap).
