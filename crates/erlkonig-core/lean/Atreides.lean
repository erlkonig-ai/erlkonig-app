/-!
# Atreides WCOJ Query Engine in Pure Lean 4 (Zero JSON)

A faithful, executable, machine-checked Lean 4 implementation of TribleSpace's
Atreides worst-case optimal join (WCOJ) query engine:

- `Constraint α`: `vars`, `estimate` (separating eligibility `isSome` from
  numeric cost), `propose`, `confirm`, `satisfied`, and optional `unionArms`
  for unions whose arms have divergent variable eligibility.
- Combinators: `const`, `fromList` (e.g. `LwwQuery::has`), `eq`, `and`
  (`IntersectionConstraint`), and `or` (`UnionConstraint`, requiring every arm
  to be eligible before proposing a shared variable, and branching over arms
  when no single variable is universally eligible).
- Dynamic per-binding variable ordering (`pickBestVar`) driven purely by
  `estimate`, never selecting an ineligible (`none`) variable.
- **Machine-checked Estimate-Invariance Theorems** (under weakened,
  realizable WCOJ completeness — no global lookahead required on `propose`!):
  1. `and_propose_estimate_invariant`: changing child costs never changes
     the set or multiplicity of candidates surviving `IntersectionConstraint`.
  2. `solve_sound_and_complete`: under `SoundConstraint c R` (complete +
     `Nodup` proposals on eligible variables, exact `satisfied` at leaves,
     progress on satisfiable states), `solve` returns every satisfying
     assignment over `vars` with exact multiplicity `1` (`Nodup`).
  3. `solve_estimate_invariant`: replacing `estimate` with any
     eligibility-preserving estimate function (such as `Constraint.reweight`)
     yields the exact same `Nodup` answers.
  4. `projected_estimate_invariant` (via `List.perm_ext_iff_of_nodup` +
     `List.Perm.filterMap`): any projection `Binding α → Option β` has the
     exact same output multiset / multiplicities across estimate functions.

Zero `Lean.Data.Json` dependency. Portable across Lean 4.15 and Lean 4.37.
-/

namespace Atreides

abbrev VarId := Nat

/-- Total partial assignment from variable IDs to bound values. -/
abbrev Binding (α : Type) := VarId → Option α

def Binding.empty {α : Type} : Binding α := fun _ => none

def Binding.set {α : Type} (b : Binding α) (v : VarId) (x : α) : Binding α :=
  fun w => if w == v then some x else b w

theorem Binding.set_self {α : Type} (b : Binding α) (v : VarId) (x : α) :
    (b.set v x) v = some x := by
  simp [Binding.set]

theorem Binding.set_other {α : Type} (b : Binding α) (v w : VarId) (x : α) (hne : w ≠ v) :
    (b.set v x) w = b w := by
  simp [Binding.set, hne]

/-- Two bindings agree on every variable in `vs`. -/
def Binding.agreeOn {α : Type} (vs : List VarId) (b₁ b₂ : Binding α) : Prop :=
  ∀ v ∈ vs, b₁ v = b₂ v

/-- Decidable check that two bindings agree on all variables in `vs`. -/
def Binding.beqOn {α : Type} [BEq α] (vs : List VarId) (b₁ b₂ : Binding α) : Bool :=
  vs.all fun v => b₁ v == b₂ v

/-- `b₂` extends `b₁`: every variable bound in `b₁` has the same value in `b₂`. -/
def Binding.extends {α : Type} (b₁ b₂ : Binding α) : Prop :=
  ∀ v x, b₁ v = some x → b₂ v = some x

/-- Every variable in `vs` is bound in `b`. -/
def Binding.covers {α : Type} (vs : List VarId) (b : Binding α) : Prop :=
  ∀ v ∈ vs, (b v).isSome = true

/-- No variable outside `vs` is bound in `b`. -/
def Binding.boundedBy {α : Type} (vs : List VarId) (b : Binding α) : Prop :=
  ∀ v, v ∉ vs → b v = none

theorem Binding.extends_refl {α : Type} (b : Binding α) : b.extends b :=
  fun _ _ h => h

theorem Binding.extends_set {α : Type} (b : Binding α) (v : VarId) (x : α) (hunbound : b v = none) :
    b.extends (b.set v x) := by
  intro w y hw
  by_cases h : w = v
  · subst h; rw [hunbound] at hw; cases hw
  · simp [Binding.set, h, hw]

theorem Binding.extends_trans {α : Type} {b₁ b₂ b₃ : Binding α}
    (h12 : b₁.extends b₂) (h23 : b₂.extends b₃) : b₁.extends b₃ :=
  fun v x h => h23 v x (h12 v x h)

theorem Binding.beqOn_eq_true_iff {α : Type} [BEq α] [LawfulBEq α]
    (vs : List VarId) (b₁ b₂ : Binding α) :
    Binding.beqOn vs b₁ b₂ = true ↔ b₁.agreeOn vs b₂ := by
  simp only [Binding.beqOn, Binding.agreeOn, List.all_eq_true, beq_iff_eq]

theorem Binding.eq_of_agreeOn_boundedBy {α : Type}
    (vs : List VarId) {b₁ b₂ : Binding α}
    (hb1 : b₁.boundedBy vs) (hb2 : b₂.boundedBy vs)
    (hagree : b₁.agreeOn vs b₂) : b₁ = b₂ := by
  funext v
  by_cases hv : v ∈ vs
  · exact hagree v hv
  · rw [hb1 v hv, hb2 v hv]

/-- Deduplicate a list structurally (`Nodup` and membership-exact). -/
def dedup {α : Type} [BEq α] : List α → List α
  | [] => []
  | x :: xs => if xs.any (fun y => y == x) then dedup xs else x :: dedup xs

/-- Deduplicate bindings by agreement on `vs`. -/
def dedupByVars {α : Type} [BEq α] (vs : List VarId) : List (Binding α) → List (Binding α)
  | [] => []
  | b :: bs =>
    if bs.any (fun other => Binding.beqOn vs other b) then dedupByVars vs bs
    else b :: dedupByVars vs bs

theorem mem_dedupByVars_of_mem {α : Type} [BEq α] (vs : List VarId)
    (xs : List (Binding α)) (b : Binding α) :
    b ∈ dedupByVars vs xs → b ∈ xs := by
  induction xs with
  | nil => intro h; cases h
  | cons x xs ih =>
    unfold dedupByVars
    split
    · intro h; exact List.mem_cons_of_mem x (ih h)
    · intro h
      cases List.mem_cons.mp h with
      | inl heq => exact heq ▸ List.mem_cons_self ..
      | inr hrest => exact List.mem_cons_of_mem x (ih hrest)

theorem mem_dedupByVars_iff {α : Type} [BEq α] [LawfulBEq α]
    (vs : List VarId) (xs : List (Binding α))
    (hbdd : ∀ b ∈ xs, b.boundedBy vs) (a : Binding α) :
    a ∈ dedupByVars vs xs ↔ a ∈ xs := by
  induction xs with
  | nil => simp [dedupByVars]
  | cons x xs ih =>
    have hxBdd : x.boundedBy vs := hbdd x (List.mem_cons_self ..)
    have hxsBdd : ∀ b ∈ xs, b.boundedBy vs := fun b hb => hbdd b (List.mem_cons_of_mem x hb)
    unfold dedupByVars
    cases h : xs.any (fun other => Binding.beqOn vs other x) with
    | true =>
      simp only [↓reduceIte, ih hxsBdd, List.mem_cons]
      have hxIn : x ∈ xs := by
        have ⟨y, hyMem, hyEq⟩ := List.any_eq_true.mp h
        have hagree := (Binding.beqOn_eq_true_iff vs y x).mp hyEq
        have heq : y = x := Binding.eq_of_agreeOn_boundedBy vs (hxsBdd y hyMem) hxBdd hagree
        exact heq ▸ hyMem
      constructor
      · intro hm; exact Or.inr hm
      · intro hm; cases hm with
        | inl heq => exact heq ▸ hxIn
        | inr hrest => exact hrest
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte, List.mem_cons, ih hxsBdd]

theorem nodup_dedupByVars {α : Type} [BEq α] [LawfulBEq α]
    (vs : List VarId) (xs : List (Binding α))
    (hbdd : ∀ b ∈ xs, b.boundedBy vs) :
    (dedupByVars vs xs).Nodup := by
  induction xs with
  | nil => simp [dedupByVars]
  | cons x xs ih =>
    have hxsBdd : ∀ b ∈ xs, b.boundedBy vs := fun b hb => hbdd b (List.mem_cons_of_mem x hb)
    unfold dedupByVars
    cases h : xs.any (fun other => Binding.beqOn vs other x) with
    | true => simp [ih hxsBdd]
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte, List.nodup_cons]
      constructor
      · intro hmem
        have hxIn : x ∈ xs := (mem_dedupByVars_iff vs xs hxsBdd x).mp hmem
        have htrue : xs.any (fun other => Binding.beqOn vs other x) = true :=
          List.any_eq_true.mpr ⟨x, hxIn, (Binding.beqOn_eq_true_iff vs x x).mpr (fun _ _ => rfl)⟩
        rw [htrue] at h
        cases h
      · exact ih hxsBdd

theorem mem_dedup_iff {α : Type} [DecidableEq α] (xs : List α) (a : α) :
    a ∈ dedup xs ↔ a ∈ xs := by
  induction xs with
  | nil => simp [dedup]
  | cons x xs ih =>
    unfold dedup
    cases h : xs.any (fun y => y == x) with
    | true =>
      simp only [↓reduceIte, ih, List.mem_cons]
      have hxIn : x ∈ xs := by
        have ⟨y, hyMem, hyEq⟩ := List.any_eq_true.mp h
        have : y = x := by simpa using hyEq
        exact this ▸ hyMem
      constructor
      · intro hm; exact Or.inr hm
      · intro hm; cases hm with
        | inl heq => exact heq ▸ hxIn
        | inr hrest => exact hrest
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte, List.mem_cons, ih]

theorem nodup_dedup {α : Type} [DecidableEq α] (xs : List α) :
    (dedup xs).Nodup := by
  induction xs with
  | nil => simp [dedup]
  | cons x xs ih =>
    unfold dedup
    cases h : xs.any (fun y => y == x) with
    | true => simp [ih]
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte, List.nodup_cons]
      constructor
      · intro hmem
        have hxIn : x ∈ xs := (mem_dedup_iff xs x).mp hmem
        have htrue : xs.any (fun y => y == x) = true :=
          List.any_eq_true.mpr ⟨x, hxIn, by simp⟩
        rw [htrue] at h
        cases h
      · exact ih

-- ============================================================================
-- Core Constraint Interface (mirror of `triblespace_core::query::Constraint`)
-- ============================================================================

set_option genSizeOf false in
structure Constraint (α : Type) where
  vars : List VarId
  /-- `none` means `v` is NOT eligible to be proposed under `b` (e.g. `eq 0 1`
      before either side is bound, or a union where some arm cannot enumerate `v`).
      `some cost` means `v` IS eligible with heuristic cost `cost`. -/
  estimate : VarId → Binding α → Option Nat
  propose : VarId → Binding α → List α
  confirm : VarId → Binding α → α → Bool
  satisfied : Binding α → Bool := fun _ => true
  /-- Deferred union split, evaluated ONLY when `pickBestVar` finds no
      universally eligible variable (avoiding exponential upfront expansion
      when a shared variable is already eligible, e.g. Astra's `Branches.lean`). -/
  splitUnion : Unit → List (Constraint α) := fun () => []
  /-- Structural upper bound on union-split nesting depth (computed directly
      from child depths without evaluating `splitUnion`). -/
  unionDepth : Nat := 0

/-- Replace numeric costs while strictly preserving eligibility (`none` stays
    `none`, `some _` becomes `some (cost v b)`). -/
def Constraint.reweight {α : Type} (c : Constraint α)
    (cost : VarId → Binding α → Nat) : Constraint α :=
  { c with estimate := fun v b => (c.estimate v b).map (fun _ => cost v b) }

/-- Replace `estimate` with an explicit function (caller proves eligibility
    preservation `sameEligibility`). -/
def Constraint.withEstimate {α : Type} (c : Constraint α)
    (est' : VarId → Binding α → Option Nat) : Constraint α :=
  { c with estimate := est' }

def sameEligibility {α : Type} (e₁ e₂ : VarId → Binding α → Option Nat) : Prop :=
  ∀ v b, (e₁ v b).isSome = (e₂ v b).isSome

theorem reweight_sameEligibility {α : Type} (c : Constraint α)
    (cost : VarId → Binding α → Nat) :
    sameEligibility c.estimate (c.reweight cost).estimate := by
  intro v b
  simp only [Constraint.reweight]
  cases c.estimate v b <;> rfl

/-- Pick the **eligible** variable in `unbound` with the smallest `estimate`
    under `b`. Returns `none` iff NO variable in `unbound` is eligible. -/
def pickBestVar {α : Type} (c : Constraint α) (b : Binding α)
    (unbound : List VarId) : Option VarId :=
  let best := unbound.foldl (fun (acc : Option (VarId × Nat)) (w : VarId) =>
    match c.estimate w b with
    | none => acc
    | some nw =>
      match acc with
      | none => some (w, nw)
      | some (_, nb) => if nw < nb then some (w, nw) else acc
  ) none
  best.map (·.1)

theorem pickBestVar_spec {α : Type} (c : Constraint α) (b : Binding α)
    (vs : List VarId) (chosen : VarId) :
    pickBestVar c b vs = some chosen →
    chosen ∈ vs ∧ (c.estimate chosen b).isSome = true := by
  unfold pickBestVar
  intro h
  suffices ∀ (xs : List VarId) (acc : Option (VarId × Nat)),
      (∀ p, acc = some p → p.1 ∈ vs ∧ (c.estimate p.1 b).isSome = true) →
      (∀ w ∈ xs, w ∈ vs) →
      ∀ r, (xs.foldl (fun (acc : Option (VarId × Nat)) (w : VarId) =>
        match c.estimate w b with
        | none => acc
        | some nw =>
          match acc with
          | none => some (w, nw)
          | some (_, nb) => if nw < nb then some (w, nw) else acc) acc) = some r →
        r.1 ∈ vs ∧ (c.estimate r.1 b).isSome = true by
    cases hfold : vs.foldl (fun (acc : Option (VarId × Nat)) (w : VarId) =>
      match c.estimate w b with
      | none => acc
      | some nw =>
        match acc with
        | none => some (w, nw)
        | some (_, nb) => if nw < nb then some (w, nw) else acc) none with
    | none => rw [hfold] at h; cases h
    | some r =>
      rw [hfold] at h
      change some r.1 = some chosen at h
      injection h with heq
      subst chosen
      exact this vs none (fun _ hp => by cases hp) (fun _ hw => hw) r hfold
  intro xs
  induction xs with
  | nil => intro acc hacc _ r hr; exact hacc r hr
  | cons x xs ih =>
    intro acc hacc hxs r hr
    simp only [List.foldl_cons] at hr
    apply ih _ _ (fun w hw => hxs w (List.mem_cons_of_mem x hw)) r hr
    intro p hp
    cases hest : c.estimate x b with
    | none => rw [hest] at hp; exact hacc p hp
    | some nx =>
      rw [hest] at hp
      cases acc with
      | none =>
        simp only [Option.some.injEq] at hp
        subst hp
        exact ⟨hxs x (List.mem_cons_self ..), by simp [hest]⟩
      | some q =>
        dsimp only at hp
        split at hp
        · simp only [Option.some.injEq] at hp
          subst hp
          exact ⟨hxs x (List.mem_cons_self ..), by simp [hest]⟩
        · exact hacc p hp

theorem pickBestVar_isSome_of_exists {α : Type} (c : Constraint α) (b : Binding α)
    (vs : List VarId) (hex : ∃ v ∈ vs, (c.estimate v b).isSome = true) :
    ∃ chosen, pickBestVar c b vs = some chosen := by
  unfold pickBestVar
  suffices ∀ (xs : List VarId) (acc : Option (VarId × Nat)),
      (acc.isSome = true ∨ ∃ v ∈ xs, (c.estimate v b).isSome = true) →
      (xs.foldl (fun (acc : Option (VarId × Nat)) (w : VarId) =>
        match c.estimate w b with
        | none => acc
        | some nw =>
          match acc with
          | none => some (w, nw)
          | some (_, nb) => if nw < nb then some (w, nw) else acc) acc).isSome = true by
    have hs := this vs none (Or.inr hex)
    cases hres : vs.foldl (fun (acc : Option (VarId × Nat)) (w : VarId) =>
      match c.estimate w b with
      | none => acc
      | some nw =>
        match acc with
        | none => some (w, nw)
        | some (_, nb) => if nw < nb then some (w, nw) else acc) none with
    | none => rw [hres] at hs; cases hs
    | some p => exact ⟨p.1, by simp⟩
  intro xs
  induction xs with
  | nil =>
    intro acc h
    cases h with
    | inl ha => exact ha
    | inr hne => have ⟨_, hm, _⟩ := hne; cases hm
  | cons y ys ih =>
    intro acc h
    simp only [List.foldl_cons]
    apply ih
    cases hy : c.estimate y b with
    | none =>
      cases h with
      | inl ha => exact Or.inl ha
      | inr hne =>
        have ⟨v1, hm1, he1⟩ := hne
        cases hm1 with
        | head => rw [hy] at he1; cases he1
        | tail _ hys => exact Or.inr ⟨v1, hys, he1⟩
    | some ny =>
      left
      cases acc with
      | none => rfl
      | some _ => dsimp only; split <;> rfl

/-- Remove the first occurrence of `target` from a list of variables. -/
def eraseVar (target : VarId) : List VarId → List VarId
  | [] => []
  | v :: vs => if v == target then vs else v :: eraseVar target vs

theorem eraseVar_length_lt (target : VarId) :
    ∀ (vs : List VarId), target ∈ vs → (eraseVar target vs).length < vs.length
  | [], h => by cases h
  | v :: vs, h => by
    unfold eraseVar
    by_cases htv : v = target
    · subst htv; simp
    · have hne : (v == target) = false := by simp [htv]
      rw [hne]
      simp only [Bool.false_eq_true, ↓reduceIte, List.length_cons]
      have hmem : target ∈ vs := by
        cases h with
        | head => exact absurd rfl htv
        | tail _ ht => exact ht
      have hlt := eraseVar_length_lt target vs hmem
      omega

theorem mem_eraseVar_iff (target : VarId) :
    ∀ (vs : List VarId), vs.Nodup → ∀ w, w ∈ eraseVar target vs ↔ (w ∈ vs ∧ w ≠ target)
  | [], _, w => by simp [eraseVar]
  | v :: vs, hnd, w => by
    have ⟨hvnot, hvsnd⟩ := List.nodup_cons.mp hnd
    unfold eraseVar
    by_cases hvt : v = target
    · subst hvt
      simp only [beq_self_eq_true, ↓reduceIte, List.mem_cons]
      constructor
      · intro hw
        refine ⟨Or.inr hw, ?_⟩
        intro hweq
        subst hweq
        exact hvnot hw
      · intro ⟨hw, hne⟩
        cases hw with
        | inl h => exact absurd h hne
        | inr h => exact h
    · have hbeq : (v == target) = false := by simp [hvt]
      rw [hbeq]
      simp only [Bool.false_eq_true, ↓reduceIte, List.mem_cons]
      rw [mem_eraseVar_iff target vs hvsnd w]
      constructor
      · intro h
        cases h with
        | inl heq => subst heq; exact ⟨Or.inl rfl, hvt⟩
        | inr hrest => exact ⟨Or.inr hrest.1, hrest.2⟩
      · intro ⟨hw, hne⟩
        cases hw with
        | inl heq => exact Or.inl heq
        | inr hmem => exact Or.inr ⟨hmem, hne⟩

theorem eraseVar_mem_subset (target : VarId) :
    ∀ (vs : List VarId) (w : VarId), w ∈ eraseVar target vs → w ∈ vs
  | [], _, h => by cases h
  | a :: as, w, h => by
    unfold eraseVar at h
    by_cases hac : a = target
    · subst hac
      simp only [beq_self_eq_true, ↓reduceIte] at h
      exact List.mem_cons_of_mem a h
    · have hb' : (a == target) = false := by simp [hac]
      rw [hb'] at h
      simp only [Bool.false_eq_true, ↓reduceIte, List.mem_cons] at h
      cases h with
      | inl heq => exact heq ▸ List.mem_cons_self ..
      | inr hrest => exact List.mem_cons_of_mem a (eraseVar_mem_subset target as w hrest)

theorem nodup_eraseVar (target : VarId) :
    ∀ (vs : List VarId), vs.Nodup → (eraseVar target vs).Nodup
  | [], _ => List.nodup_nil
  | v :: vs, hnd => by
    have ⟨hvnot, hvsnd⟩ := List.nodup_cons.mp hnd
    unfold eraseVar
    by_cases hvt : v = target
    · subst hvt; simp [hvsnd]
    · have hbeq : (v == target) = false := by simp [hvt]
      rw [hbeq]
      simp only [Bool.false_eq_true, ↓reduceIte, List.nodup_cons]
      constructor
      · intro hmem
        have ⟨h1, _⟩ := (mem_eraseVar_iff target vs hvsnd v).mp hmem
        exact hvnot h1
      · exact nodup_eraseVar target vs hvsnd

-- ============================================================================
-- Atreides WCOJ Backtracking Search Loop
-- ============================================================================

/-- Core Atreides join loop:
    - When `rem = []`: emit `[b]` iff `c.satisfied b = true`.
    - When `pickBestVar c b rem = some chosen`: expand `chosen` via `c.propose`.
    - When `pickBestVar c b rem = none` (no single variable is universally
      eligible across a union's arms, e.g. `or [const 0 7 ∧ eq 0 1, const 1 8 ∧ eq 0 1]`):
      lazily invoke `c.splitUnion ()`, solve each arm, and deduplicate by `allVars`! -/
def solveAux {α : Type} [BEq α] (c : Constraint α) :
    (fuel : Nat) → (allVars : List VarId) → List VarId → Binding α → List (Binding α)
  | 0, _, _, _ => []
  | _ + 1, _, [], b => if c.satisfied b then [b] else []
  | fuel + 1, allVars, v :: vs, b =>
    match pickBestVar c b (v :: vs) with
    | some chosen =>
      let rest := eraseVar chosen (v :: vs)
      let cands := c.propose chosen b
      cands.flatMap fun x =>
        solveAux c fuel allVars rest (b.set chosen x)
    | none =>
      let arms := c.splitUnion ()
      if arms.isEmpty then []
      else
        let raw := arms.flatMap fun arm =>
          solveAux arm fuel allVars (v :: vs) b
        dedupByVars allVars raw

def solve {α : Type} [BEq α] (c : Constraint α) (vars : List VarId) : List (Binding α) :=
  solveAux c (vars.length + 1 + c.unionDepth) vars vars Binding.empty

-- ============================================================================
-- Standard Combinators: Constant, Set/LwwQuery, Equality, Intersection, Union
-- ============================================================================

def Constraint.const {α : Type} [DecidableEq α] (v : VarId) (val : α) : Constraint α :=
  { vars := [v]
  , estimate := fun w _ => if w == v then some 1 else none
  , propose := fun w _ => if w == v then [val] else []
  , confirm := fun w _ x => if w == v then decide (x = val) else true
  , satisfied := fun b => b v == some val }

/-- Membership in a finite set of values (models `SetConstraint` and `LwwQuery::has`). -/
def Constraint.fromList {α : Type} [DecidableEq α] (v : VarId) (vals : List α) : Constraint α :=
  let u := dedup vals
  { vars := [v]
  , estimate := fun w _ => if w == v then some u.length else none
  , propose := fun w _ => if w == v then u else []
  , confirm := fun w _ x => if w == v then u.any (fun y => decide (y = x)) else true
  , satisfied := fun b => match b v with | some x => u.any (fun y => decide (y = x)) | none => false }

/-- Equality between two variables (`EqualityConstraint`). -/
def Constraint.eq {α : Type} [DecidableEq α] (v₁ v₂ : VarId) : Constraint α :=
  { vars := dedup [v₁, v₂]
  , estimate := fun w b =>
      if w == v₁ then
        match b v₂ with | some _ => some 1 | none => none
      else if w == v₂ then
        match b v₁ with | some _ => some 1 | none => none
      else none
  , propose := fun w b =>
      if w == v₁ then
        match b v₂ with | some y => [y] | none => []
      else if w == v₂ then
        match b v₁ with | some y => [y] | none => []
      else []
  , confirm := fun w b x =>
      if w == v₁ then
        match b v₂ with | some y => decide (x = y) | none => true
      else if w == v₂ then
        match b v₁ with | some y => decide (x = y) | none => true
      else true
  , satisfied := fun b =>
      match b v₁, b v₂ with
      | some x, some y => decide (x = y)
      | _, _ => false }

/-- Pick the child constraint in `cs` with the smallest `estimate` for `(v, b)`. -/
def pickTightestChild {α : Type} (v : VarId) (b : Binding α)
    (cs : List (Constraint α)) : Option (Constraint α) :=
  let best := cs.foldl (fun (acc : Option (Constraint α × Nat)) (c : Constraint α) =>
    match c.estimate v b with
    | none => acc
    | some n =>
      match acc with
      | none => some (c, n)
      | some (_, bestN) => if n < bestN then some (c, n) else acc
  ) none
  best.map (·.1)

theorem pickTightestChild_mem {α : Type} (v : VarId) (b : Binding α)
    (cs : List (Constraint α)) (cStar : Constraint α) :
    pickTightestChild v b cs = some cStar →
    cStar ∈ cs ∧ (cStar.estimate v b).isSome = true := by
  unfold pickTightestChild
  intro h
  suffices ∀ (xs : List (Constraint α)) (acc : Option (Constraint α × Nat)),
      (∀ p, acc = some p → p.1 ∈ cs ∧ (p.1.estimate v b).isSome = true) →
      (∀ c ∈ xs, c ∈ cs) →
      ∀ r, (xs.foldl (fun (acc : Option (Constraint α × Nat)) (c : Constraint α) =>
        match c.estimate v b with
        | none => acc
        | some n =>
          match acc with
          | none => some (c, n)
          | some (_, bestN) => if n < bestN then some (c, n) else acc) acc) = some r →
        r.1 ∈ cs ∧ (r.1.estimate v b).isSome = true by
    cases hfold : cs.foldl (fun (acc : Option (Constraint α × Nat)) (c : Constraint α) =>
      match c.estimate v b with
      | none => acc
      | some n =>
        match acc with
        | none => some (c, n)
        | some (_, bestN) => if n < bestN then some (c, n) else acc) none with
    | none => rw [hfold] at h; cases h
    | some r =>
      rw [hfold] at h
      change some r.1 = some cStar at h
      injection h with heq
      subst cStar
      exact this cs none (fun _ hp => by cases hp) (fun _ hc => hc) r hfold
  intro xs
  induction xs with
  | nil => intro acc hacc _ r hr; exact hacc r hr
  | cons x xs ih =>
    intro acc hacc hxs r hr
    simp only [List.foldl_cons] at hr
    apply ih _ _ (fun c hc => hxs c (List.mem_cons_of_mem x hc)) r hr
    intro p hp
    cases hest : x.estimate v b with
    | none => rw [hest] at hp; exact hacc p hp
    | some nx =>
      rw [hest] at hp
      cases acc with
      | none =>
        simp only [Option.some.injEq] at hp
        subst hp
        exact ⟨hxs x (List.mem_cons_self ..), by simp [hest]⟩
      | some q =>
        dsimp only at hp
        split at hp
        · simp only [Option.some.injEq] at hp
          subst hp
          exact ⟨hxs x (List.mem_cons_self ..), by simp [hest]⟩
        · exact hacc p hp

/-- Split a list of constraints at the first element with `unionDepth > 0`
    (purely structural — never forces `splitUnion`). -/
def splitFirstUnion {α : Type} :
    List (Constraint α) → Option (List (Constraint α) × Constraint α × List (Constraint α))
  | [] => none
  | c :: rest =>
    if c.unionDepth > 0 then some ([], c, rest)
    else
      match splitFirstUnion rest with
      | none => none
      | some (pre, u, post) => some (c :: pre, u, post)

/-- Build an intersection with **deferred** union distribution: construction is
    `O(|cs|)` and never forces child `splitUnion` thunks. `splitUnion ()` only
    expands one blocked union child on demand, with fuel strictly decreasing at
    each split. -/
def andWithFuel {α : Type} : Nat → List (Constraint α) → Constraint α
  | fuel, cs =>
    let totalDepth := cs.foldl (fun acc c => acc + c.unionDepth) 0
    { vars := dedup (cs.flatMap (·.vars))
    , estimate := fun v b =>
        cs.foldl (fun (acc : Option Nat) (c : Constraint α) =>
          match acc, c.estimate v b with
          | none, e => e
          | some a, none => some a
          | some a, some n => some (min a n)
        ) none
    , propose := fun v b =>
        match pickTightestChild v b cs with
        | none => []
        | some proposer =>
          (proposer.propose v b).filter fun x =>
            cs.all fun c => c.confirm v b x
    , confirm := fun v b x =>
        cs.all fun c => c.confirm v b x
    , satisfied := fun b =>
        cs.all fun c => c.satisfied b
    , splitUnion := fun () =>
        match fuel with
        | 0 => []
        | fuel' + 1 =>
          match splitFirstUnion cs with
          | none => []
          | some (pre, u, post) =>
            (u.splitUnion ()).map fun arm => andWithFuel fuel' (pre ++ arm :: post)
    , unionDepth := min fuel totalDepth }

theorem andWithFuel_propose {α : Type} (fuel : Nat) (cs : List (Constraint α)) (v : VarId) (b : Binding α) :
    (andWithFuel fuel cs).propose v b =
      match pickTightestChild v b cs with
      | none => []
      | some proposer =>
        (proposer.propose v b).filter fun x =>
          cs.all fun c => c.confirm v b x := by
  unfold andWithFuel
  rfl

/-- Atreides `IntersectionConstraint`: logical AND of constraints.
    Construction is `O(|cs|)` (zero eager union branching); preserves all sibling
    constraints on demand if a nested `or` blocks variable selection. -/
def Constraint.and {α : Type} (cs : List (Constraint α)) : Constraint α :=
  let totalUnionDepth := cs.foldl (fun acc c => acc + c.unionDepth) 0
  andWithFuel totalUnionDepth cs

/-- Logical OR of constraints (`UnionConstraint`).
    Sound eligibility rule (matching Astra's `c7f7becb` catch & `triblespace-core`):
    `or` may propose `v` ONLY when **EVERY** arm can estimate `v` (`all isSome`).
    Otherwise `estimate` returns `none`, so `solveAux` either defers `v` to a
    universally eligible variable or lazily branches via `splitUnion ()`! -/
def Constraint.or {α : Type} [DecidableEq α] (cs : List (Constraint α)) : Constraint α :=
  { vars := dedup (cs.flatMap (·.vars))
  , estimate := fun v b =>
      if cs.isEmpty then none
      else
        cs.foldl (fun (acc : Option Nat) (c : Constraint α) =>
          match acc, c.estimate v b with
          | some a, some n => some (a + n)
          | _, _ => none
        ) (some 0)
  , propose := fun v b =>
      dedup (cs.flatMap fun c => c.propose v b)
  , confirm := fun v b x =>
      cs.any fun c => c.confirm v b x
  , satisfied := fun b =>
      cs.any fun c => c.satisfied b
  , splitUnion := fun () => cs
  , unionDepth := if cs.isEmpty then 0 else 1 + cs.foldl (fun acc c => max acc c.unionDepth) 0 }

-- ============================================================================
-- Realizable WCOJ Soundness & Exact Estimate-Invariance Proofs (with Blocked-OR!)
-- ============================================================================

/-- What it means for a constraint `c` to be **sound and complete** for a
    relation `R : Binding α → Prop` over query variables `allVars` — WITHOUT
    requiring global lookahead in `propose` AND covering deferred blocked-OR
    splitting (`splitUnion`) inside the theorem (zero `hnoUnion` restriction)!
    - `vars_nodup`: `allVars` has no duplicate variable IDs.
    - `propose_nodup`: proposals contain no duplicates.
    - `satisfied_iff`: at complete bindings, `c.satisfied b = true ↔ R b`.
    - `propose_complete`: for any **eligible** unbound variable `v` (`isSome`),
      every value `x` that has a full extension satisfying `R` MUST be proposed
      (dead-end extra proposals are allowed — `satisfied` filters them out!).
    - `arms_sound`: every deferred split arm `a ∈ c.splitUnion ()` strictly
      decreases `unionDepth` and is itself sound for a sub-relation `armRel a ⊆ R`.
    - `progress`: whenever `b` has a satisfying extension `full` and `rem ≠ []`,
      either some `v ∈ rem` is eligible (`isSome`) OR some split arm `a` covers `full`. -/
inductive SoundConstraint {α : Type} : Constraint α → List VarId → (Binding α → Prop) → Prop where
  | mk (c : Constraint α) (allVars : List VarId) (R : Binding α → Prop)
      (vars_nodup : allVars.Nodup)
      (propose_nodup : ∀ v b, (c.propose v b).Nodup)
      (satisfied_iff : ∀ b, b.covers allVars → (c.satisfied b = true ↔ R b))
      (propose_complete :
        ∀ v b x, v ∈ allVars → b v = none → (c.estimate v b).isSome = true →
          (∃ full, (b.set v x).extends full ∧ full.covers allVars ∧ R full) →
          x ∈ c.propose v b)
      (armRel : Constraint α → Binding α → Prop)
      (arms_depth : ∀ a ∈ c.splitUnion (), a.unionDepth < c.unionDepth)
      (arms_sound : ∀ a ∈ c.splitUnion (), SoundConstraint a allVars (armRel a))
      (arms_imp : ∀ a ∈ c.splitUnion (), ∀ b, b.covers allVars → armRel a b → R b)
      (progress :
        ∀ rem b, rem.Nodup →
          (∀ v ∈ rem, v ∈ allVars ∧ b v = none) →
          (∀ v ∈ allVars, v ∉ rem → (b v).isSome = true) →
          ∀ full, b.extends full → full.covers allVars → R full →
          rem ≠ [] →
          (∃ v ∈ rem, (c.estimate v b).isSome = true) ∨
          (∃ a ∈ c.splitUnion (), armRel a full))
      : SoundConstraint c allVars R

/-- Helper for `IntersectionConstraint`: when each child's `propose` matches
    its `confirm` on eligible variables, `Constraint.and` proposes the exact
    intersection of all children's `confirm` predicates regardless of which
    child `pickTightestChild` chose! -/
structure ExactChild {α : Type} (c : Constraint α) : Prop where
  propose_nodup : ∀ v b, (c.propose v b).Nodup
  propose_iff_confirm :
    ∀ v b x, (c.estimate v b).isSome = true → (x ∈ c.propose v b ↔ c.confirm v b x = true)

theorem and_propose_mem_iff {α : Type} (cs : List (Constraint α))
    (hchildren : ∀ c ∈ cs, ExactChild c)
    (v : VarId) (b : Binding α)
    (hhas : ∃ c ∈ cs, (c.estimate v b).isSome = true) (x : α) :
    x ∈ (Constraint.and cs).propose v b ↔ ∀ c ∈ cs, c.confirm v b x = true := by
  have hpick : ∃ cStar, pickTightestChild v b cs = some cStar := by
    have ⟨c0, hc0, hest0⟩ := hhas
    unfold pickTightestChild
    suffices ∀ (xs : List (Constraint α)) (acc : Option (Constraint α × Nat)),
        (acc.isSome = true ∨ ∃ c ∈ xs, (c.estimate v b).isSome = true) →
        (xs.foldl (fun (acc : Option (Constraint α × Nat)) (c : Constraint α) =>
          match c.estimate v b with
          | none => acc
          | some n =>
            match acc with
            | none => some (c, n)
            | some (_, bestN) => if n < bestN then some (c, n) else acc) acc).isSome = true by
      have hs := this cs none (Or.inr ⟨c0, hc0, hest0⟩)
      cases hres : cs.foldl (fun (acc : Option (Constraint α × Nat)) (c : Constraint α) =>
        match c.estimate v b with
        | none => acc
        | some n =>
          match acc with
          | none => some (c, n)
          | some (_, bestN) => if n < bestN then some (c, n) else acc) none with
      | none => rw [hres] at hs; cases hs
      | some p => exact ⟨p.1, by simp⟩
    intro xs
    induction xs with
    | nil =>
      intro acc h
      cases h with
      | inl ha => exact ha
      | inr hex => have ⟨_, hm, _⟩ := hex; cases hm
    | cons y ys ih =>
      intro acc h
      simp only [List.foldl_cons]
      apply ih
      cases hy : y.estimate v b with
      | none =>
        cases h with
        | inl ha => exact Or.inl ha
        | inr hex =>
          have ⟨c1, hm1, he1⟩ := hex
          cases hm1 with
          | head => rw [hy] at he1; cases he1
          | tail _ hys => exact Or.inr ⟨c1, hys, he1⟩
      | some ny =>
        left
        cases acc with
        | none => rfl
        | some _ => dsimp only; split <;> rfl
  have ⟨cStar, hStar⟩ := hpick
  have ⟨hStarMem, hStarEst⟩ := pickTightestChild_mem v b cs cStar hStar
  have hExStar := hchildren cStar hStarMem
  simp only [Constraint.and, andWithFuel_propose, hStar, List.mem_filter, List.all_eq_true]
  constructor
  · intro ⟨_, hall⟩; exact hall
  · intro hall
    refine ⟨(hExStar.propose_iff_confirm v b x hStarEst).mpr (hall cStar hStarMem), hall⟩

theorem and_propose_nodup {α : Type} (cs : List (Constraint α))
    (hchildren : ∀ c ∈ cs, ExactChild c) (v : VarId) (b : Binding α) :
    ((Constraint.and cs).propose v b).Nodup := by
  simp only [Constraint.and, andWithFuel_propose]
  cases hp : pickTightestChild v b cs with
  | none => exact List.nodup_nil
  | some cStar =>
    have ⟨hMem, _⟩ := pickTightestChild_mem v b cs cStar hp
    exact ((hchildren cStar hMem).propose_nodup v b).filter _

/-- Equal membership suffices for permutation before projection. Lean 4.15
    does not yet expose this direction of List.perm_ext_iff_of_nodup. -/
private theorem permOfNodupMem {α : Type} {xs ys : List α}
    (hx : xs.Nodup) (hy : ys.Nodup) (same : ∀ a, a ∈ xs ↔ a ∈ ys) : xs.Perm ys := by
  induction xs generalizing ys with
  | nil =>
    have h : ys = [] := List.eq_nil_iff_forall_not_mem.mpr fun a ha =>
      by have h := (same a).mpr ha; cases h
    subst ys
    exact .nil
  | cons a xs ih =>
    obtain ⟨l, r, rfl⟩ := List.mem_iff_append.mp ((same a).mp (List.mem_cons_self ..))
    have move : (l ++ a :: r).Perm (a :: (l ++ r)) := List.perm_middle
    obtain ⟨ha, hx'⟩ := List.nodup_cons.mp hx
    obtain ⟨hb, hy'⟩ := List.nodup_cons.mp (move.nodup hy)
    refine (List.Perm.cons a (ih hx' hy' ?_)).trans move.symm
    intro b
    by_cases h : b = a
    · subst b
      simp [ha, hb]
    · simpa only [List.mem_cons, h, false_or] using ((same b).trans move.mem_iff)

/-- **Theorem 1 (Proposer Estimate-Invariance):**
    Replacing child costs in an `IntersectionConstraint` produces the exact
    same surviving candidate set and multiplicity (`Nodup` on both sides). -/
theorem and_propose_estimate_invariant {α : Type} [DecidableEq α]
    (cs₁ cs₂ : List (Constraint α))
    (h1 : ∀ c ∈ cs₁, ExactChild c)
    (h2 : ∀ c ∈ cs₂, ExactChild c)
    (v : VarId) (b : Binding α)
    (hhas1 : ∃ c ∈ cs₁, (c.estimate v b).isSome = true)
    (hhas2 : ∃ c ∈ cs₂, (c.estimate v b).isSome = true)
    (hsameConfirm : ∀ x, (∀ c ∈ cs₁, c.confirm v b x = true) ↔ (∀ c ∈ cs₂, c.confirm v b x = true)) :
    (∀ x, x ∈ (Constraint.and cs₁).propose v b ↔ x ∈ (Constraint.and cs₂).propose v b) ∧
    (∀ x, ((Constraint.and cs₁).propose v b).count x = ((Constraint.and cs₂).propose v b).count x) := by
  have hiff : ∀ x, x ∈ (Constraint.and cs₁).propose v b ↔ x ∈ (Constraint.and cs₂).propose v b := by
    intro x
    rw [and_propose_mem_iff cs₁ h1 v b hhas1 x, and_propose_mem_iff cs₂ h2 v b hhas2 x]
    exact hsameConfirm x
  refine ⟨hiff, ?_⟩
  intro x
  have hnd1 := and_propose_nodup cs₁ h1 v b
  have hnd2 := and_propose_nodup cs₂ h2 v b
  exact (permOfNodupMem hnd1 hnd2 hiff).count_eq x

/-- Every binding emitted by `solveAux` stays bounded by `allVars` (unconditionally,
    even through arbitrary `splitUnion` branches). -/
theorem solveAux_boundedBy {α : Type} [BEq α] :
    ∀ (fuel : Nat) (c : Constraint α) (allVars rem : List VarId) (b : Binding α),
      (∀ v ∈ rem, v ∈ allVars) →
      b.boundedBy allVars →
      ∀ target, target ∈ solveAux c fuel allVars rem b → target.boundedBy allVars := by
  intro fuel
  induction fuel with
  | zero => intro _ _ _ _ _ _ _ h; cases h
  | succ fuel ih =>
    intro c allVars rem b hrem hbdd target ht
    cases rem with
    | nil =>
      simp only [solveAux] at ht
      split at ht
      · simp only [List.mem_singleton] at ht; subst ht; exact hbdd
      · cases ht
    | cons v0 vs =>
      simp only [solveAux] at ht
      cases hpick : pickBestVar c b (v0 :: vs) with
      | some chosen =>
        rw [hpick] at ht
        simp only [List.mem_flatMap] at ht
        have ⟨x, _, htIn⟩ := ht
        have ⟨hchMem, _⟩ := pickBestVar_spec c b (v0 :: vs) chosen hpick
        have hchInAll : chosen ∈ allVars := hrem chosen hchMem
        have hrem' : ∀ w ∈ eraseVar chosen (v0 :: vs), w ∈ allVars :=
          fun w hw => hrem w (eraseVar_mem_subset chosen (v0 :: vs) w hw)
        have hbdd' : (b.set chosen x).boundedBy allVars := by
          intro w hwNot
          have hwc : w ≠ chosen := fun heq => hwNot (heq ▸ hchInAll)
          rw [Binding.set_other b chosen w x hwc]
          exact hbdd w hwNot
        exact ih c allVars (eraseVar chosen (v0 :: vs)) (b.set chosen x) hrem' hbdd' target htIn
      | none =>
        rw [hpick] at ht
        dsimp only at ht
        split at ht
        · cases ht
        · have htRaw := mem_dedupByVars_of_mem allVars _ target ht
          simp only [List.mem_flatMap] at htRaw
          have ⟨arm, _, htArm⟩ := htRaw
          exact ih arm allVars (v0 :: vs) b hrem hbdd target htArm

/-- Any variable already bound outside `rem` keeps its value across `solveAux`
    (including through arbitrary `splitUnion` branches). -/
theorem solveAux_preserves_bound {α : Type} [BEq α] :
    ∀ (fuel : Nat) (c : Constraint α) (allVars rem : List VarId) (b : Binding α)
      (v : VarId) (x : α),
      v ∉ rem → b v = some x →
      ∀ target, target ∈ solveAux c fuel allVars rem b → target v = some x := by
  intro fuel
  induction fuel with
  | zero => intro _ _ _ _ _ _ _ _ _ h; cases h
  | succ fuel ih =>
    intro c allVars rem b v x hnot hbv target ht
    cases rem with
    | nil =>
      simp only [solveAux] at ht
      split at ht
      · simp only [List.mem_singleton] at ht; subst ht; exact hbv
      · cases ht
    | cons v0 vs =>
      simp only [solveAux] at ht
      cases hpick : pickBestVar c b (v0 :: vs) with
      | some chosen =>
        rw [hpick] at ht
        simp only [List.mem_flatMap] at ht
        have ⟨y, _, htIn⟩ := ht
        have ⟨hchMem, _⟩ := pickBestVar_spec c b (v0 :: vs) chosen hpick
        have hne : v ≠ chosen := fun heq => hnot (heq ▸ hchMem)
        have hnot' : v ∉ eraseVar chosen (v0 :: vs) :=
          fun hm => hnot (eraseVar_mem_subset chosen (v0 :: vs) v hm)
        exact ih c allVars (eraseVar chosen (v0 :: vs)) (b.set chosen y) v x hnot'
          (by rw [Binding.set_other b chosen v y hne, hbv]) target htIn
      | none =>
        rw [hpick] at ht
        dsimp only at ht
        split at ht
        · cases ht
        · have htRaw := mem_dedupByVars_of_mem allVars _ target ht
          simp only [List.mem_flatMap] at htRaw
          have ⟨arm, _, htArm⟩ := htRaw
          exact ih arm allVars (v0 :: vs) b v x hnot hbv target htArm

/-- Soundness of `solveAux` (needs ZERO lookahead on `propose` AND covers
    deferred `splitUnion` branches inside the theorem!). -/
theorem solveAux_sound {α : Type} [BEq α] :
    ∀ (fuel : Nat) (c : Constraint α) (allVars : List VarId) (R : Binding α → Prop),
      SoundConstraint c allVars R →
      ∀ (rem : List VarId) (b : Binding α),
        rem.Nodup →
        (∀ v ∈ rem, v ∈ allVars ∧ b v = none) →
        (∀ v ∈ allVars, v ∉ rem → (b v).isSome = true) →
        b.boundedBy allVars →
        ∀ target, target ∈ solveAux c fuel allVars rem b →
          b.extends target ∧ target.covers allVars ∧ target.boundedBy allVars ∧ R target := by
  intro fuel
  induction fuel with
  | zero => intro _ _ _ _ _ _ _ _ _ _ _ h; cases h
  | succ fuel ih =>
    intro c allVars R hsnd rem b hnd hrem hcov hbdd target ht
    cases hsnd with
    | mk _ _ _ _ _ hsatIff _ armRel harmsDepth harmsSound harmsImp _ =>
      cases rem with
      | nil =>
        have hb_cov : b.covers allVars := fun v hv => hcov v hv (by simp)
        simp only [solveAux] at ht
        cases hsb : c.satisfied b with
        | false => rw [hsb] at ht; cases ht
        | true =>
          rw [hsb] at ht
          simp only [↓reduceIte, List.mem_singleton] at ht
          subst ht
          exact ⟨Binding.extends_refl _, hb_cov, hbdd, (hsatIff _ hb_cov).mp hsb⟩
      | cons v0 vs =>
        simp only [solveAux] at ht
        cases hpick : pickBestVar c b (v0 :: vs) with
        | none =>
          rw [hpick] at ht
          dsimp only at ht
          split at ht
          · cases ht
          · have htRaw := mem_dedupByVars_of_mem allVars _ target ht
            simp only [List.mem_flatMap] at htRaw
            have ⟨arm, harmMem, htArm⟩ := htRaw
            have harmSnd := harmsSound arm harmMem
            have harmImp := harmsImp arm harmMem
            have ⟨hext, htcov, htbdd, htRa⟩ :=
              ih arm allVars (armRel arm) harmSnd (v0 :: vs) b hnd hrem hcov hbdd target htArm
            exact ⟨hext, htcov, htbdd, harmImp target htcov htRa⟩
        | some chosen =>
          rw [hpick] at ht
          simp only [List.mem_flatMap] at ht
          have ⟨x, _, htIn⟩ := ht
          have ⟨hchMem, _⟩ := pickBestVar_spec c b (v0 :: vs) chosen hpick
          have ⟨hchInC, hchUnb⟩ := hrem chosen hchMem
          let rest := eraseVar chosen (v0 :: vs)
          have hrestNd : rest.Nodup := nodup_eraseVar chosen (v0 :: vs) hnd
          have hrem' : ∀ w ∈ rest, w ∈ allVars ∧ (b.set chosen x) w = none := by
            intro w hw
            have ⟨hwMem, hwNe⟩ := (mem_eraseVar_iff chosen (v0 :: vs) hnd w).mp hw
            have ⟨hwInC, hwUnb⟩ := hrem w hwMem
            exact ⟨hwInC, by rw [Binding.set_other b chosen w x hwNe, hwUnb]⟩
          have hcov' : ∀ w ∈ allVars, w ∉ rest → ((b.set chosen x) w).isSome = true := by
            intro w hwInC hwNotRest
            by_cases hwc : w = chosen
            · subst hwc; simp [Binding.set_self]
            · have hwNotAll : w ∉ v0 :: vs := by
                intro hmem
                exact hwNotRest ((mem_eraseVar_iff chosen (v0 :: vs) hnd w).mpr ⟨hmem, hwc⟩)
              rw [Binding.set_other b chosen w x hwc]
              exact hcov w hwInC hwNotAll
          have hbdd' : (b.set chosen x).boundedBy allVars := by
            intro w hwNot
            have hwc : w ≠ chosen := fun heq => hwNot (heq ▸ hchInC)
            rw [Binding.set_other b chosen w x hwc]
            exact hbdd w hwNot
          have hsndAgain : SoundConstraint c allVars R :=
            SoundConstraint.mk c allVars R ‹_› ‹_› hsatIff ‹_› armRel harmsDepth harmsSound harmsImp ‹_›
          have ⟨hext', htcov, htbdd, htR⟩ :=
            ih c allVars R hsndAgain rest (b.set chosen x) hrestNd hrem' hcov' hbdd' target htIn
          exact ⟨Binding.extends_trans (Binding.extends_set b chosen x hchUnb) hext', htcov, htbdd, htR⟩

/-- Completeness of `solveAux` (under weakened `SoundConstraint`, covering
    BOTH eligible variable expansion AND deferred blocked-OR `splitUnion`!). -/
theorem solveAux_complete {α : Type} [BEq α] [LawfulBEq α] :
    ∀ (fuel : Nat) (c : Constraint α) (allVars : List VarId) (R : Binding α → Prop),
      SoundConstraint c allVars R →
      ∀ (rem : List VarId) (b : Binding α),
        rem.length + c.unionDepth < fuel →
        rem.Nodup →
        (∀ v ∈ rem, v ∈ allVars ∧ b v = none) →
        (∀ v ∈ allVars, v ∉ rem → (b v).isSome = true) →
        b.boundedBy allVars →
        ∀ target,
          b.extends target → target.covers allVars → target.boundedBy allVars → R target →
          target ∈ solveAux c fuel allVars rem b := by
  intro fuel
  induction fuel with
  | zero => intro _ _ _ _ _ _ hlen; omega
  | succ fuel ih =>
    intro c allVars R hsnd rem b hlen hnd hrem hcov hbdd target hext htcov htbdd htR
    cases hsnd with
    | mk _ _ _ _ _ hsatIff hpropComp armRel harmsDepth harmsSound harmsImp hprog =>
      cases rem with
      | nil =>
        have hb_cov : b.covers allVars := fun v hv => hcov v hv (by simp)
        have hEq : target = b := by
          funext v
          by_cases hv : v ∈ allVars
          · have hsome := hb_cov v hv
            cases hbv : b v with
            | none => rw [hbv] at hsome; cases hsome
            | some x => exact hext v x hbv
          · rw [htbdd v hv, hbdd v hv]
        subst hEq
        have hsb : c.satisfied target = true := (hsatIff target hb_cov).mpr htR
        simp [solveAux, hsb]
      | cons v0 vs =>
        simp only [solveAux]
        cases hpick : pickBestVar c b (v0 :: vs) with
        | some chosen =>
          have ⟨hchMem, hchElig⟩ := pickBestVar_spec c b (v0 :: vs) chosen hpick
          have ⟨hchInC, hchUnb⟩ := hrem chosen hchMem
          have hchSome : (target chosen).isSome = true := htcov chosen hchInC
          cases htch : target chosen with
          | none => rw [htch] at hchSome; cases hchSome
          | some x =>
            have hext' : (b.set chosen x).extends target := by
              intro w y hw
              by_cases hwc : w = chosen
              · subst hwc
                rw [Binding.set_self] at hw
                injection hw with hxy
                subst hxy
                exact htch
              · rw [Binding.set_other b chosen w x hwc] at hw
                exact hext w y hw
            have hxProp : x ∈ c.propose chosen b :=
              hpropComp chosen b x hchInC hchUnb hchElig ⟨target, hext', htcov, htR⟩
            let rest := eraseVar chosen (v0 :: vs)
            have hrestLen : rest.length + c.unionDepth < fuel := by
              have hlt := eraseVar_length_lt chosen (v0 :: vs) hchMem
              dsimp only [rest]
              simp only [List.length_cons] at hlen hlt
              omega
            have hrestNd : rest.Nodup := nodup_eraseVar chosen (v0 :: vs) hnd
            have hrem' : ∀ w ∈ rest, w ∈ allVars ∧ (b.set chosen x) w = none := by
              intro w hw
              have ⟨hwMem, hwNe⟩ := (mem_eraseVar_iff chosen (v0 :: vs) hnd w).mp hw
              have ⟨hwInC, hwUnb⟩ := hrem w hwMem
              exact ⟨hwInC, by rw [Binding.set_other b chosen w x hwNe, hwUnb]⟩
            have hcov' : ∀ w ∈ allVars, w ∉ rest → ((b.set chosen x) w).isSome = true := by
              intro w hwInC hwNotRest
              by_cases hwc : w = chosen
              · subst hwc; simp [Binding.set_self]
              · have hwNotAll : w ∉ v0 :: vs := by
                  intro hmem
                  exact hwNotRest ((mem_eraseVar_iff chosen (v0 :: vs) hnd w).mpr ⟨hmem, hwc⟩)
                rw [Binding.set_other b chosen w x hwc]
                exact hcov w hwInC hwNotAll
            have hbdd' : (b.set chosen x).boundedBy allVars := by
              intro w hwNot
              have hwc : w ≠ chosen := fun heq => hwNot (heq ▸ hchInC)
              rw [Binding.set_other b chosen w x hwc]
              exact hbdd w hwNot
            have hsndAgain : SoundConstraint c allVars R :=
              SoundConstraint.mk c allVars R ‹_› ‹_› hsatIff hpropComp armRel harmsDepth harmsSound harmsImp hprog
            simp only [List.mem_flatMap]
            exact ⟨x, hxProp, ih c allVars R hsndAgain rest (b.set chosen x) hrestLen hrestNd hrem' hcov' hbdd' target hext' htcov htbdd htR⟩
        | none =>
          have hstep := hprog (v0 :: vs) b hnd hrem hcov target hext htcov htR (by simp)
          cases hstep with
          | inl helig =>
            have ⟨chosen, hsome⟩ := pickBestVar_isSome_of_exists c b (v0 :: vs) helig
            rw [hpick] at hsome; cases hsome
          | inr harmEx =>
            have ⟨arm, harmMem, harmR⟩ := harmEx
            have harmDepthLt := harmsDepth arm harmMem
            have harmSnd := harmsSound arm harmMem
            have hnotEmpty : (c.splitUnion ()).isEmpty = false := by
              cases hsp : c.splitUnion () with
              | nil => rw [hsp] at harmMem; cases harmMem
              | cons _ _ => rfl
            dsimp only
            rw [hnotEmpty]
            simp only [Bool.false_eq_true, ↓reduceIte]
            have hrawBdd : ∀ t ∈ (c.splitUnion ()).flatMap (fun a => solveAux a fuel allVars (v0 :: vs) b),
                t.boundedBy allVars := by
              intro t ht
              simp only [List.mem_flatMap] at ht
              have ⟨a, _, htA⟩ := ht
              exact solveAux_boundedBy fuel a allVars (v0 :: vs) b (fun v hv => (hrem v hv).1) hbdd t htA
            rw [mem_dedupByVars_iff allVars _ hrawBdd target]
            simp only [List.mem_flatMap]
            refine ⟨arm, harmMem, ?_⟩
            exact ih arm allVars (armRel arm) harmSnd (v0 :: vs) b (by omega) hnd hrem hcov hbdd target hext htcov htbdd harmR

/-- Every binding returned by `solveAux` is unique (`Nodup`), including across
    arbitrary deferred `splitUnion` branches! -/
theorem solveAux_nodup {α : Type} [BEq α] [LawfulBEq α] :
    ∀ (fuel : Nat) (c : Constraint α) (allVars : List VarId) (R : Binding α → Prop),
      SoundConstraint c allVars R →
      ∀ (rem : List VarId) (b : Binding α),
        rem.Nodup →
        (∀ v ∈ rem, v ∈ allVars ∧ b v = none) →
        b.boundedBy allVars →
        (solveAux c fuel allVars rem b).Nodup := by
  intro fuel
  induction fuel with
  | zero => intro _ _ _ _ _ _ _ _ _; exact List.nodup_nil
  | succ fuel ih =>
    intro c allVars R hsnd rem b hnd hrem hbdd
    cases hsnd with
    | mk _ _ _ _ hndProp _ _ _ _ _ _ _ =>
      cases rem with
      | nil =>
        simp only [solveAux]
        split <;> simp
      | cons v0 vs =>
        simp only [solveAux]
        cases hpick : pickBestVar c b (v0 :: vs) with
        | none =>
          dsimp only
          split
          · exact List.nodup_nil
          · apply nodup_dedupByVars allVars
            intro t ht
            simp only [List.mem_flatMap] at ht
            have ⟨a, _, htA⟩ := ht
            exact solveAux_boundedBy fuel a allVars (v0 :: vs) b (fun v hv => (hrem v hv).1) hbdd t htA
        | some chosen =>
          have ⟨hchMem, _⟩ := pickBestVar_spec c b (v0 :: vs) chosen hpick
          have ⟨hchInAll, _⟩ := hrem chosen hchMem
          let rest := eraseVar chosen (v0 :: vs)
          have hrestNd : rest.Nodup := nodup_eraseVar chosen (v0 :: vs) hnd
          have hsndAgain : SoundConstraint c allVars R :=
            SoundConstraint.mk c allVars R ‹_› hndProp ‹_› ‹_› ‹_› ‹_› ‹_› ‹_› ‹_›
          have hsub : ∀ x, (solveAux c fuel allVars rest (b.set chosen x)).Nodup := by
            intro x
            apply ih c allVars R hsndAgain rest (b.set chosen x) hrestNd
            · intro w hw
              have ⟨hwMem, hwNe⟩ := (mem_eraseVar_iff chosen (v0 :: vs) hnd w).mp hw
              have ⟨hwInAll, hwUnb⟩ := hrem w hwMem
              exact ⟨hwInAll, by rw [Binding.set_other b chosen w x hwNe, hwUnb]⟩
            · intro w hwNot
              have hwc : w ≠ chosen := fun heq => hwNot (heq ▸ hchInAll)
              rw [Binding.set_other b chosen w x hwc]
              exact hbdd w hwNot
          have hchNotRest : chosen ∉ rest := by
            intro hmem
            exact (mem_eraseVar_iff chosen (v0 :: vs) hnd chosen).mp hmem |>.2 rfl
          have hflat : ∀ (xs : List α), xs.Nodup →
              (xs.flatMap fun x => solveAux c fuel allVars rest (b.set chosen x)).Nodup := by
            intro xs hxs
            induction xs with
            | nil => exact List.nodup_nil
            | cons x xs ihx =>
              have ⟨hxnot, hxsnd⟩ := List.nodup_cons.mp hxs
              simp only [List.flatMap_cons]
              apply List.pairwise_append.mpr
              refine ⟨hsub x, ihx hxsnd, ?_⟩
              intro t₁ ht₁ t₂ ht₂ heq
              subst heq
              have h1 := solveAux_preserves_bound fuel c allVars rest (b.set chosen x) chosen x hchNotRest (Binding.set_self b chosen x) t₁ ht₁
              simp only [List.mem_flatMap] at ht₂
              have ⟨y, hyIn, ht₂y⟩ := ht₂
              have h2 := solveAux_preserves_bound fuel c allVars rest (b.set chosen y) chosen y hchNotRest (Binding.set_self b chosen y) t₁ ht₂y
              rw [h1] at h2
              injection h2 with hxy
              subst hxy
              exact hxnot hyIn
          exact hflat (c.propose chosen b) (hndProp chosen b)

/-- **Theorem 2 (Realizable WCOJ Soundness, Completeness & Multiplicity = 1 — WITH Blocked-OR!):**
    Under `SoundConstraint c vars R` (no global lookahead AND no `hnoUnion`
    restriction!), `solve c vars` is `Nodup` and returns the exact relation `R`. -/
theorem solve_sound_and_complete {α : Type} [BEq α] [LawfulBEq α]
    (c : Constraint α) (vars : List VarId) (R : Binding α → Prop)
    (hsnd : SoundConstraint c vars R) :
    (solve c vars).Nodup ∧
    ∀ target, target ∈ solve c vars ↔
      (target.covers vars ∧ target.boundedBy vars ∧ R target) := by
  have hvarsNd : vars.Nodup := by cases hsnd; assumption
  have hnd : (solve c vars).Nodup :=
    solveAux_nodup (vars.length + 1 + c.unionDepth) c vars R hsnd vars Binding.empty
      hvarsNd (fun v hv => ⟨hv, rfl⟩) (fun _ _ => rfl)
  refine ⟨hnd, ?_⟩
  intro target
  constructor
  · intro hmem
    have ⟨_, htcov, htbdd, htR⟩ :=
      solveAux_sound (vars.length + 1 + c.unionDepth) c vars R hsnd vars Binding.empty
        hvarsNd (fun v hv => ⟨hv, rfl⟩) (fun v hv hnot => absurd hv hnot)
        (fun _ _ => rfl) target hmem
    exact ⟨htcov, htbdd, htR⟩
  · intro ⟨htcov, htbdd, htR⟩
    exact solveAux_complete (vars.length + 1 + c.unionDepth) c vars R hsnd vars Binding.empty
      (by omega) hvarsNd (fun v hv => ⟨hv, rfl⟩)
      (fun v hv hnot => absurd hv hnot) (fun _ _ => rfl)
      target (fun _ _ h => nomatch h) htcov htbdd htR

/-- **Theorem 3 (Eligibility-Preserving Estimate-Invariance — WITH Blocked-OR!):**
    Replacing `c.estimate` with ANY two eligibility-preserving estimates `est₁`
    and `est₂` (e.g. via `Constraint.reweight`) yields `Nodup` binding lists
    with identical membership — hence exact permutations — with ZERO `hnoUnion`
    restriction! -/
theorem solve_estimate_invariant {α : Type} [BEq α] [LawfulBEq α]
    (c : Constraint α) (vars : List VarId) (R : Binding α → Prop)
    (est₁ est₂ : VarId → Binding α → Option Nat)
    (hsnd : SoundConstraint c vars R)
    (he1 : sameEligibility c.estimate est₁)
    (he2 : sameEligibility c.estimate est₂) :
    let s₁ := solve (c.withEstimate est₁) vars
    let s₂ := solve (c.withEstimate est₂) vars
    s₁.Nodup ∧ s₂.Nodup ∧ (∀ target, target ∈ s₁ ↔ target ∈ s₂) := by
  have mkSnd : ∀ est, sameEligibility c.estimate est → SoundConstraint (c.withEstimate est) vars R := by
    intro est he
    cases hsnd with
    | mk _ _ _ hnd hpn hsat hpc armRel harmsDepth harmsSound harmsImp hprog =>
      exact SoundConstraint.mk (c.withEstimate est) vars R hnd hpn hsat
        (fun v b x hv hbu hel hfull =>
          hpc v b x hv hbu (by dsimp only [Constraint.withEstimate] at hel; rw [he v b]; exact hel) hfull)
        armRel harmsDepth harmsSound harmsImp
        (fun rem b hremNd hrem hcov full hext hfcov hfR hne => by
          cases hprog rem b hremNd hrem hcov full hext hfcov hfR hne with
          | inl hel =>
            have ⟨v, hvMem, hvEl⟩ := hel
            exact Or.inl ⟨v, hvMem, by dsimp only [Constraint.withEstimate]; rw [← he v b]; exact hvEl⟩
          | inr harm => exact Or.inr harm)
  have h1 := solve_sound_and_complete (c.withEstimate est₁) vars R (mkSnd est₁ he1)
  have h2 := solve_sound_and_complete (c.withEstimate est₂) vars R (mkSnd est₂ he2)
  dsimp only [Constraint.withEstimate] at h1 h2 ⊢
  refine ⟨h1.1, h2.1, ?_⟩
  intro target
  rw [h1.2 target, h2.2 target]

/-- **Theorem 4 (Astra's Projected Multiplicity Invariance — WITH Blocked-OR!):**
    For ANY projection `p : Binding α → Option β` (including projections that
    discard variables and create duplicate output rows!), reweighting estimates
    with `cost₁` vs `cost₂` produces a **permutation** of the exact same
    projected multiset — even in the presence of blocked ORs! -/
theorem projected_estimate_invariant {α β : Type} [BEq α] [LawfulBEq α]
    (c : Constraint α) (vars : List VarId) (R : Binding α → Prop)
    (cost₁ cost₂ : VarId → Binding α → Nat)
    (hsnd : SoundConstraint c vars R)
    (p : Binding α → Option β) :
    ((solve (c.reweight cost₁) vars).filterMap p).Perm
      ((solve (c.reweight cost₂) vars).filterMap p) := by
  have ⟨h1, h2, hm⟩ :=
    solve_estimate_invariant c vars R
      (c.reweight cost₁).estimate (c.reweight cost₂).estimate
      hsnd
      (reweight_sameEligibility c cost₁)
      (reweight_sameEligibility c cost₂)
  exact List.Perm.filterMap p (permOfNodupMem h1 h2 hm)

end Atreides
