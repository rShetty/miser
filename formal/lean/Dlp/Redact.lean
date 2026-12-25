import Dlp.Policy

/-!
Formal model of Miser's span redaction algorithm.

The pre-verification Rust implementation sorted redact spans and skipped any
span whose start was before the running cursor. That leaves the tail of a
later overlapping secret unredacted. The counterexample `old_skip_leaks_coverage`
and the union-coverage theorem `merged_pair_covers` below are the formal
statements behind the Rust fix that merges overlapping spans before emitting
placeholders.
-/
namespace Dlp

structure Span where
  start : Nat
  stop : Nat
  rule : String
  deriving DecidableEq, Repr

def Span.covers (s : Span) (i : Nat) : Prop :=
  s.start ≤ i ∧ i < s.stop

def covers (spans : List Span) (i : Nat) : Prop :=
  ∃ s ∈ spans, s.covers i

/-- Old algorithm: after accepting `(0,5)`, the cursor is 5, so `(3,8)` is
dropped because its start is before the cursor. The tail at index 6 is
therefore leaked. -/
def oldExampleSpans : List Span :=
  [⟨0, 5, "email"⟩, ⟨3, 8, "domain_tail"⟩]

def oldAcceptedSpans : List Span :=
  [⟨0, 5, "email"⟩]

theorem old_skip_leaks_coverage :
    ∃ i, covers oldExampleSpans i ∧ ¬ covers oldAcceptedSpans i := by
  refine ⟨6, ?_, ?_⟩
  · refine ⟨⟨3, 8, "domain_tail"⟩, ?_, ?_⟩
    · simp [oldExampleSpans]
    · simp [Span.covers]
  · intro h
    rcases h with ⟨s, hs, hcov⟩
    simp [oldAcceptedSpans] at hs
    subst hs
    simp [Span.covers] at hcov

/-- Zero-length regex matches cover no index. Treating them as redaction spans
would insert placeholders without removing anything, so the Rust scanner skips
them before building spans. -/
theorem empty_span_covers_nothing (s : Span) (h : s.start = s.stop) (i : Nat) :
    ¬ s.covers i := by
  intro hcov
  unfold Span.covers at hcov
  omega

/-- Merging two sorted overlapping spans covers exactly their union. -/
def mergePair (s t : Span) : Span :=
  { start := s.start, stop := Nat.max s.stop t.stop, rule := s.rule }

theorem merged_pair_covers (s t : Span)
    (horder : s.start ≤ t.start) (hoverlap : t.start < s.stop) (i : Nat) :
    (mergePair s t).covers i ↔ s.covers i ∨ t.covers i := by
  constructor
  · intro h
    unfold Span.covers at h
    unfold mergePair at h
    by_cases hleft : i < s.stop
    · exact Or.inl ⟨h.1, hleft⟩
    · right
      refine ⟨?_, ?_⟩
      · omega
      · have hmax : i < Nat.max s.stop t.stop := h.2
        by_cases hle : s.stop ≤ t.stop
        · simpa [Nat.max_eq_right hle] using hmax
        · have hge : t.stop ≤ s.stop := Nat.le_of_lt (Nat.lt_of_not_ge hle)
          have hmax' : i < s.stop := by
            simpa [Nat.max_eq_left hge] using hmax
          exact absurd hmax' hleft
  · intro h
    rcases h with h | h
    · exact ⟨h.1, Nat.lt_of_lt_of_le h.2 (Nat.le_max_left _ _)⟩
    · exact ⟨Nat.le_trans horder h.1, Nat.lt_of_lt_of_le h.2 (Nat.le_max_right _ _)⟩

/-- The merged span remains sorted before the remaining spans. -/
theorem mergePair_start (s t : Span) : (mergePair s t).start = s.start := rfl

/-- Exhaustive bounded check that the merge-based redaction covers every
index covered by any input span for all span pairs with endpoints up to 5.
This complements the general `merged_pair_covers` theorem for the concrete
universe used by the counterexample. -/
def boundedSpans : List Span :=
  (List.range 6).flatMap fun a =>
    (List.range 6).flatMap fun b =>
      if a < b then [⟨a, b, "r"⟩] else []

def coversBool (spans : List Span) (i : Nat) : Bool :=
  spans.any fun s => decide (s.start ≤ i) && decide (i < s.stop)

def checkPairCoverage (s t : Span) : Bool :=
  let merged := mergePair s t
  (List.range 6).all fun i =>
    coversBool [s, t] i == coversBool [merged] i

theorem bounded_pair_merge_covers :
    boundedSpans.all (fun s =>
      boundedSpans.all (fun t =>
        if s.start ≤ t.start ∧ t.start < s.stop then checkPairCoverage s t else true)) = true := by
  decide

end Dlp
