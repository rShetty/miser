/-!
Formal model of Miser DLP policy evaluation.

This mirrors `crates/miser-dlp/src/lib.rs` at the semantic level:
allowlist filtering, mode handling, action precedence, and the derived
`changed` / `blocked` outcome flags. The theorems below are the properties
the Rust implementation and its tests are checked against.
-/
namespace Dlp

inductive Action where
  | allow
  | tag
  | redact
  | block
  deriving DecidableEq, Repr, BEq

def Action.rank : Action → Nat
  | .allow => 0
  | .tag => 1
  | .redact => 2
  | .block => 3

/-- Precedence join: `block > redact > tag > allow`. -/
def Action.choose (a b : Action) : Action :=
  if a.rank ≤ b.rank then b else a

@[simp] theorem choose_allow_left (a : Action) : Action.choose .allow a = a := by
  cases a <;> decide

@[simp] theorem choose_block_left (a : Action) : Action.choose .block a = .block := by
  cases a <;> decide

@[simp] theorem choose_block_right (a : Action) : Action.choose a .block = .block := by
  cases a <;> decide

theorem choose_comm (a b : Action) : Action.choose a b = Action.choose b a := by
  cases a <;> cases b <;> decide

theorem choose_assoc (a b c : Action) :
    Action.choose (Action.choose a b) c = Action.choose a (Action.choose b c) := by
  cases a <;> cases b <;> cases c <;> decide

theorem choose_idem (a : Action) : Action.choose a a = a := by
  cases a <;> decide

inductive Mode where
  | off
  | monitor
  | enforce
  deriving DecidableEq, Repr, BEq

/-- One policy rule match. `allowlisted` matches are removed before counting,
verdict calculation, and redaction. -/
structure Match where
  action : Action
  allowlisted : Bool
  deriving DecidableEq, Repr

/-- The observable result of scanning one field or body. -/
structure Outcome where
  action : Action
  findings : Nat
  changed : Bool
  blocked : Bool
  deriving DecidableEq, Repr

def effectiveAction (mode : Mode) (ruleAction : Action) : Action :=
  match mode with
  | .monitor => .tag
  | .enforce => ruleAction
  | .off => .allow

def activeMatches (mode : Mode) (ms : List Match) : List Match :=
  if mode = .off then [] else ms.filter (fun m => !m.allowlisted)

def overall (mode : Mode) (ms : List Match) : Action :=
  ((activeMatches mode ms).map (fun m => effectiveAction mode m.action)).foldr
    Action.choose .allow

def evaluate (mode : Mode) (ms : List Match) : Outcome :=
  let active := activeMatches mode ms
  let action := overall mode ms
  { action := action
    findings := active.length
    changed := mode = .enforce && action = .redact
    blocked := mode = .enforce && action = .block }

/-- Off mode is a true no-op: no findings, no mutation, no block. -/
theorem off_is_clean (ms : List Match) :
    evaluate .off ms = { action := .allow, findings := 0, changed := false, blocked := false } := by
  simp [evaluate, overall, activeMatches]

/-- Monitor mode never blocks or mutates traffic. -/
theorem monitor_never_blocks (ms : List Match) : (evaluate .monitor ms).blocked = false := by
  simp [evaluate]

theorem monitor_never_changes (ms : List Match) : (evaluate .monitor ms).changed = false := by
  simp [evaluate]

private theorem foldr_choose_block (l : List Action) (init : Action)
    (h : Action.block ∈ l) : l.foldr Action.choose init = .block := by
  induction l with
  | nil => simp at h
  | cons x xs ih =>
      simp only [List.mem_cons] at h
      cases h with
      | inl hx =>
          subst hx
          simp [List.foldr]
      | inr hxs =>
          have ih' := ih hxs
          change Action.choose x (xs.foldr Action.choose init) = .block
          rw [ih']
          exact choose_block_right x

/-- Under enforce, any active block rule dominates every lower-precedence rule
regardless of rule order. -/
theorem enforce_block_dominates (ms : List Match)
    (h : ∃ m ∈ ms, m.allowlisted = false ∧ m.action = .block) :
    (evaluate .enforce ms).blocked = true := by
  obtain ⟨m, hm, hnot, hact⟩ := h
  have hblock :
      Action.block ∈ (activeMatches .enforce ms).map
        (fun m => effectiveAction .enforce m.action) := by
    rw [List.mem_map]
    refine ⟨m, ?_, ?_⟩
    · simp [activeMatches, hm, hnot]
    · simp [effectiveAction, hact]
  have hfold := foldr_choose_block _ .allow hblock
  simp [evaluate, overall, hfold]

/-- Allowlisted matches are a policy decision, not a finding. If every match
is allowlisted, the outcome is clean in every mode. -/
theorem allowlisted_only_clean (mode : Mode) (ms : List Match)
    (h : ∀ m ∈ ms, m.allowlisted = true) :
    (evaluate mode ms).findings = 0 ∧
      (evaluate mode ms).action = .allow ∧
      (evaluate mode ms).changed = false ∧
      (evaluate mode ms).blocked = false := by
  have hnil : activeMatches mode ms = [] := by
    unfold activeMatches
    split
    · rfl
    · apply List.filter_eq_nil_iff.mpr
      intro m hm
      simp [h m hm]
  cases mode <;> simp [evaluate, overall, hnil]

/-- Allowlist matching is a full-span match, not a substring match. The
Rust implementation uses `Regex::find` with start=0 and end=len; this model
records both notions so the counterexample below is checkable. -/
structure MatchSpan where
  start : Nat
  stop : Nat
  len : Nat

def isFullMatch (s : MatchSpan) : Bool :=
  (s.start == 0) && (s.stop == s.len) && (s.start <= s.stop)

def isAnyMatch (s : MatchSpan) : Bool :=
  (s.start <= s.stop) && (s.stop <= s.len)

/-- A substring match that starts after index 0 must not allowlist the whole
rule match; this is the case the pre-verification `Regex::is_match` code
incorrectly allowed. -/
theorem substring_is_not_full_match :
    isAnyMatch { start := 3, stop := 20, len := 20 } = true ∧
      isFullMatch { start := 3, stop := 20, len := 20 } = false := by
  decide

/-- Exact matches (including anchored patterns) are still allowlisted. -/
theorem exact_match_is_full_match :
    isFullMatch { start := 0, stop := 17, len := 17 } = true := by
  decide

end Dlp
