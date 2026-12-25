# Lean 4 formal model: DLP policy and redaction

This directory contains a Lean 4 model of Miser's DLP evaluation semantics and
the redaction span algorithm. It has no Mathlib dependency. On pull requests and
pushes to `main` that change DLP or Lean files, the **Lean DLP proofs** check runs
`lake build --wfail` using the pinned `lean-toolchain` in this directory. The
check verifies the Lean model, not the Rust implementation. The Verify
workflow's TLA+ job checks the separate authorization-ordering model.

## Model

- `Dlp/Policy.lean`
  - `Action` (`allow`, `tag`, `redact`, `block`) with precedence join
    `choose` (block > redact > tag > allow); proves commutativity,
    associativity and idempotence.
  - `Mode` (`off`, `monitor`, `enforce`), `Match` with allowlist flag, and
    `Outcome { action, findings, changed, blocked }`.
  - Proves: `off` is a true no-op; `monitor` never blocks or mutates; an
    active `block` rule dominates regardless of rule order; if all matches
    are allowlisted the outcome is clean in every mode.
  - Models full-span vs substring allowlist matching
    (`substring_is_not_full_match`, `exact_match_is_full_match`).
- `Dlp/Redact.lean`
  - Models span coverage; proves the old "skip any span starting before the
    cursor" algorithm leaks an uncovered tail when two redact matches overlap
    (`old_skip_leaks_coverage`).
  - Proves merging two sorted overlapping spans covers exactly their union
    (`merged_pair_covers`), zero-length spans cover nothing
    (`empty_span_covers_nothing`), and an exhaustive bounded check of
    merge coverage for all span pairs with endpoints up to 5
    (`bounded_pair_merge_covers`).

## Issues found and resolved

1. **Overlapping redact spans leaked tails.** `process_field` sorted redact
   spans and skipped any span whose start was before the running cursor.
   For `(0,5,"email")` and `(3,8,"domain_tail")`, the second match was dropped
   and bytes 5..8 remained in output. Lean proves the leak
   (`old_skip_leaks_coverage`) and the union property
   (`merged_pair_covers`). Rust now merges overlapping spans before emitting
   placeholders; regression test:
   `overlapping_redact_spans_cover_the_union`.
2. **Allowlist matched substrings instead of full spans.** `Regex::is_match`
   on the matched text accepted a pattern matching only part of the rule match
   (for example `notsupport@example.com` against allowlist
   `support@example\.com`). Lean models the distinction
   (`substring_is_not_full_match`). Rust now requires `find` start=0 and
   end=len; regression test:
   `allowlist_requires_a_full_match_not_a_substring`.
3. **Zero-length regex matches inserted placeholders.** Patterns such as `""`
   or `a*` produced empty matches that were treated as redaction spans. Lean
   proves `empty_span_covers_nothing`; Rust skips zero-length matches before
   building hits; regression test: `zero_length_regex_matches_are_ignored`.

## Run locally

```sh
# with elan/lean installed
cd formal/lean && lake build
```

The pinned toolchain is `leanprover/lean4:v4.37.1` (`lean-toolchain`).
