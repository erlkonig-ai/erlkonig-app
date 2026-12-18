import Lean.Data.Json
import TribleSpace

open Lean
open TribleSpace

namespace HabitsFaculty

/-- Habit collection role ID (`faculties::schemas::habit::DEFAULT_SCOPE_ID`). -/
def HABIT_ROLE : String := "1baee6db7a2ae4343e611774e04dee50"

def KIND_HABIT_ID : String := "fbcaa4d17d2bd375fa50188254689b06"
def KIND_DONE_ID : String := "406d754e3673feaaebf39365db28383a"
def KIND_STATE_ID : String := "a55e1014b229cb8a8b2f92fd03236f91"

/-- Derived attribute ID for `faculties::schemas::habit::attrs::label`. -/
def ATTR_HABIT_LABEL : String := "5f6655ce0010d8271647f34319fdb318"
def ATTR_HABIT_NUDGE : String := "1e82bd7e8efea00fd3fab3ecefd0ba33"
def ATTR_HABIT_CONDITION : String := "134ecc925e8547b46af67d6dc29b5f5c"
def ATTR_HABIT_OF : String := "f00faa4b44db1e79e36055410b476c42"
/-- Derived attribute ID for `faculties::schemas::habit::attrs::state`. -/
def ATTR_HABIT_STATE : String := "66049de2a50c6b0baf3b1b5ef29470a2"
/-- Derived attribute ID for `faculties::schemas::habit::attrs::script`. -/
def ATTR_HABIT_SCRIPT : String := "9b053a1dfe1a091635e8d619b03b9fb1"
/-- Derived attribute ID for `faculties::schemas::habit::attrs::persona`. -/
def ATTR_HABIT_PERSONA : String := "591e10861e8a36bf12c04a0a8d767907"

def DEFAULT_COOLDOWN_SECS : Nat := 3600
def DAILY_COOLDOWN_SECS : Nat := 23 * 3600

inductive ConditionProtocol where
  | exitStatus
  | resultV1
  deriving BEq, Repr

structure ParsedCondition where
  cooldownSecs : Nat
  command : String
  protocol : ConditionProtocol
  deriving BEq, Repr

inductive DeclaredState where
  | active
  | paused
  deriving BEq, Repr

def DeclaredState.asStr : DeclaredState → String
  | .active => "active"
  | .paused => "paused"

def DeclaredState.rank : DeclaredState → Nat
  | .active => 0
  | .paused => 1

structure StateAssertion where
  id : String
  habit : String
  state : DeclaredState
  predecessors : List String
  assertedAt : String
  deriving BEq, Repr

inductive Activation where
  | active (heads : List StateAssertion)
  | paused (heads : List StateAssertion)
  | forked (heads : List StateAssertion)
  deriving BEq, Repr

def Activation.headIds : Activation → List String
  | .active hs => hs.map (·.id)
  | .paused hs => hs.map (·.id)
  | .forked hs => hs.map (·.id)

def Activation.declared : Activation → Option DeclaredState
  | .active _ => some .active
  | .paused _ => some .paused
  | .forked _ => none

structure HabitDef where
  id : String
  label : String
  condition : String
  nudge : String
  scriptHandle : Option String
  supersedes : List String
  personas : List String
  deriving BEq, Repr

-- ============================================================================
-- Condition & Duration Grammar + Compile-Time Proofs
-- ============================================================================

def isAsciiDigit (c : Char) : Bool :=
  c >= '0' && c <= '9'

def parseNatDigits (s : String) : Option Nat :=
  let cs := s.toList
  if cs.isEmpty || !cs.all isAsciiDigit then none
  else some (cs.foldl (fun acc c => acc * 10 + (c.toNat - '0'.toNat)) 0)

def parseDuration (text : String) : Except String Nat :=
  let t := trimStr text
  let cs := t.toList
  let digitsCs := cs.takeWhile isAsciiDigit
  let unitCs := cs.dropWhile isAsciiDigit
  if unitCs.isEmpty then
    .error s!"duration \"{t}\" needs a unit (s/m/h/d)"
  else
    match parseNatDigits (charsToString digitsCs) with
    | none => .error s!"bad duration \"{t}\""
    | some val =>
      if val == 0 then
        .error s!"duration \"{t}\" must be positive"
      else
        let unit := trimStr (charsToString unitCs)
        match unit with
        | "s" => .ok val
        | "m" => .ok (val * 60)
        | "h" => .ok (val * 3600)
        | "d" => .ok (val * 86400)
        | other => .error s!"unknown duration unit \"{other}\" (use s/m/h/d)"

/-- Proof: every duration accepted by `parseDuration` is strictly positive. -/
theorem parseDuration_positive (text : String) (secs : Nat) :
    parseDuration text = .ok secs → secs > 0 := by
  unfold parseDuration
  dsimp only
  split
  · intro h; cases h
  · split
    · intro h; cases h
    · rename_i val _
      split
      · intro h; cases h
      · rename_i hne
        have hpos : val > 0 := Nat.pos_of_ne_zero (by simpa using hne)
        split <;> intro h <;> cases h <;> omega

def parseHhmm (text : String) : Except String (Nat × Nat) :=
  match splitAtChar ':' text.toList with
  | none => .error s!"expected HH:MM, got \"{text}\""
  | some (hCs, mCs) =>
    match parseNatDigits (trimStr (charsToString hCs)), parseNatDigits (trimStr (charsToString mCs)) with
    | none, _ => .error s!"bad hour in \"{text}\""
    | _, none => .error s!"bad minute in \"{text}\""
    | some h, some m =>
      if h > 23 || m > 59 then
        .error s!"\"{text}\" is not a valid time of day"
      else
        .ok (h, m)

/-- Find the last occurrence of `"cooldown "` in `s` as `(before, after)`. -/
def rsplitLastCooldown (s : String) : Option (String × String) :=
  let needle := "cooldown ".toList
  let cs := s.toList
  let nLen := needle.length
  let rec go (idx : Nat) (rem : List Char) (best : Option Nat) : Option Nat :=
    match rem with
    | [] => best
    | _ :: rest =>
      let best' := if rem.take nLen == needle then some idx else best
      go (idx + 1) rest best'
  match go 0 cs none with
  | none => none
  | some pos => some (charsToString (cs.take pos), charsToString (cs.drop (pos + nLen)))

def parseCondition (source : String) : Except String ParsedCondition := do
  let s := trimStr source
  let (head, cooldownOverride) ←
    if startsWithStr s "when " || startsWithStr s "when-result-v1 " then
      pure (s, none)
    else
      match rsplitLastCooldown s with
      | some (before, after) =>
        let secs ← parseDuration after
        pure (trimStr before, some secs)
      | none => pure (s, none)
  let (cmd, defCooldown, proto) ←
    match stripPrefixOpt head "every " with
    | some rest =>
      let secs ← parseDuration rest
      pure ("true", secs, ConditionProtocol.exitStatus)
    | none =>
      match stripPrefixOpt head "daily at " with
      | some rest =>
        let (h, m) ← parseHhmm (trimStr rest)
        let hh := padZero 2 h
        let mm := padZero 2 m
        pure (s!"[ \"$(date +%H%M)\" -ge {hh}{mm} ]", DAILY_COOLDOWN_SECS, ConditionProtocol.exitStatus)
      | none =>
        match stripPrefixOpt head "when-result-v1 " with
        | some rest =>
          let c := trimStr rest
          if c.isEmpty then throw "`when-result-v1` needs a command"
          pure (c, DEFAULT_COOLDOWN_SECS, ConditionProtocol.resultV1)
        | none =>
          match stripPrefixOpt head "when " with
          | some rest =>
            let c := trimStr rest
            if c.isEmpty then throw "`when` needs a command"
            pure (c, DEFAULT_COOLDOWN_SECS, ConditionProtocol.exitStatus)
          | none =>
            throw s!"unrecognized condition \"{s}\" — expected `every <duration>`, `daily at <HH:MM>`, `when <command>`, or `when-result-v1 <command>`"
  pure { cooldownSecs := cooldownOverride.getD defCooldown, command := cmd, protocol := proto }

def conditionUsesScript (c : ParsedCondition) : Bool :=
  match stripPrefixOpt c.command "@script" with
  | none => false
  | some suffix =>
    match suffix.toList with
    | [] => true
    | ch :: _ => Char.isWhitespace ch

def checkScriptAgreement (usesScript hasScript : Bool) (subject : String) : Except String Unit :=
  match usesScript, hasScript with
  | true, false =>
    .error s!"{subject} condition names `@script` but carries no script; attach one with `--script <path>`"
  | false, true =>
    .error s!"{subject} carries a script no condition reaches; write the condition as `when @script <args>`"
  | _, _ => .ok ()

/-- Proof: `checkScriptAgreement` succeeds iff `usesScript` and `hasScript` agree. -/
theorem checkScriptAgreement_iff (u h : Bool) (subj : String) :
    checkScriptAgreement u h subj = .ok () ↔ u = h := by
  cases u <;> cases h <;> simp [checkScriptAgreement]

theorem conditionParse_every_24h :
    ((parseCondition "every 24h").map (·.cooldownSecs)).toOption = some 86400 := by decide

theorem conditionParse_daily_with_cooldown :
    ((parseCondition "daily at 09:30 cooldown 15m").map (·.cooldownSecs)).toOption = some 900 := by decide

theorem conditionParse_script_word_boundary :
    ((parseCondition "when @script --due").map conditionUsesScript).toOption = some true ∧
    ((parseCondition "when @scripture --chapter 1").map conditionUsesScript).toOption = some false := by decide

theorem conditionParse_rejects_zero_and_bad_time :
    (parseCondition "every 0h").isOk = false ∧
    (parseCondition "daily at 25:00").isOk = false ∧
    (parseCondition "when   ").isOk = false := by decide

-- ============================================================================
-- Activation DAG & Proofs
-- ============================================================================

def classifyActivation (heads : List StateAssertion) : Activation :=
  match heads with
  | [] => .active []
  | first :: rest =>
    if rest.all (fun h => h.state == first.state) then
      match first.state with
      | .active => .active (first :: rest)
      | .paused => .paused (first :: rest)
    else
      .forked (first :: rest)

/-- Proof: a `.forked` activation always contains at least two heads with disagreeing states. -/
theorem classifyActivation_forked_disagrees (heads : List StateAssertion) (hs : List StateAssertion) :
    classifyActivation heads = .forked hs →
    ∃ a b, a ∈ hs ∧ b ∈ hs ∧ a.state ≠ b.state := by
  cases heads with
  | nil => simp [classifyActivation]
  | cons first rest =>
    unfold classifyActivation
    cases hall : rest.all (fun h => h.state == first.state) with
    | true =>
      dsimp only
      rw [hall]
      cases first.state <;> simp
    | false =>
      simp only [hall, Bool.false_eq_true, ↓reduceIte, Activation.forked.injEq]
      intro heq
      subst heq
      have hex : ∃ x ∈ rest, (x.state == first.state) = false := by
        have h1 : ¬ (∀ x ∈ rest, (x.state == first.state) = true) := by
          intro hfor
          have ht : rest.all (fun h => h.state == first.state) = true := List.all_eq_true.mpr hfor
          rw [ht] at hall
          cases hall
        clear hall
        induction rest with
        | nil =>
          exfalso; apply h1; intro _ h; cases h
        | cons y ys ih =>
          cases hy : (y.state == first.state) with
          | false => exact ⟨y, List.mem_cons_self .., hy⟩
          | true =>
            have h2 : ¬ (∀ x ∈ ys, (x.state == first.state) = true) := by
              intro hys
              apply h1
              intro x hx
              cases hx with
              | head => exact hy
              | tail _ hxt => exact hys x hxt
            have ⟨z, hz, hzf⟩ := ih h2
            exact ⟨z, List.mem_cons_of_mem y hz, hzf⟩
      have ⟨b, hb_mem, hb_ne⟩ := hex
      refine ⟨first, b, List.mem_cons_self .., List.mem_cons_of_mem first hb_mem, ?_⟩
      intro heq_s
      rw [heq_s] at hb_ne
      cases hst : b.state <;> rw [hst] at hb_ne
      · exact Bool.noConfusion ((by decide : (DeclaredState.active == DeclaredState.active) = true).symm.trans hb_ne)
      · exact Bool.noConfusion ((by decide : (DeclaredState.paused == DeclaredState.paused) = true).symm.trans hb_ne)

def shouldCommitStateChange (act : Activation) (target : DeclaredState) : Bool :=
  act.declared != some target

/-- Proof: requesting the already-declared state produces a no-op (zero commit). -/
theorem setState_noop_when_already_declared (act : Activation) (target : DeclaredState) :
    act.declared = some target → shouldCommitStateChange act target = false := by
  intro h
  unfold shouldCommitStateChange
  rw [h]
  cases target <;> decide

-- ============================================================================
-- Pure Cadence & Due Evaluation + Compile-Time Proofs
-- ============================================================================

def cooledDown (cooldownSecs : Nat) (nowSecs : Int) (completedAt : List Int) : Bool :=
  completedAt.all fun done => nowSecs - done >= Int.ofNat cooldownSecs

theorem cooledDown_empty (cooldownSecs : Nat) (nowSecs : Int) :
    cooledDown cooldownSecs nowSecs [] = true := by
  rfl

theorem cooledDown_recent_false (cooldownSecs : Nat) (nowSecs done : Int) (rest : List Int)
    (h : nowSecs - done < Int.ofNat cooldownSecs) :
    cooledDown cooldownSecs nowSecs (done :: rest) = false := by
  unfold cooledDown
  simp only [List.all_cons, Bool.and_eq_false_iff]
  left
  exact decide_eq_false (by omega)

inductive PureEvalState where
  | due
  | cooling
  | paused
  | forked (heads : List StateAssertion)
  | unparseable (err : String)
  | hostRequired (err : String)
  deriving BEq, Repr

def PureEvalState.word : PureEvalState → String
  | .due => "DUE"
  | .cooling => "cooling"
  | .paused => "paused"
  | .forked _ => "FORKED"
  | .unparseable _ => "BROKEN"
  | .hostRequired _ => "ERROR"

def PureEvalState.detail : PureEvalState → Option String
  | .forked heads =>
    let detail := String.intercalate ", " (heads.map fun hd => s!"{hd.id}={hd.state.asStr}")
    some s!"state heads disagree: {detail}"
  | .unparseable err => some err
  | .hostRequired err => some err
  | _ => none

def evalPureHabit
    (act : Activation)
    (condition : String)
    (hasScript : Bool)
    (nowSecs : Int)
    (completedAt : List Int) : PureEvalState :=
  match act with
  | .paused _ => .paused
  | .forked heads => .forked heads
  | .active _ =>
    match parseCondition condition with
    | .error err => .unparseable err
    | .ok parsed =>
      match checkScriptAgreement (conditionUsesScript parsed) hasScript "Habit" with
      | .error err => .hostRequired err
      | .ok () =>
        if !cooledDown parsed.cooldownSecs nowSecs completedAt then
          .cooling
        else if parsed.protocol == .exitStatus && parsed.command == "true" then
          .due
        else
          .hostRequired s!"pure Lean evaluation cannot execute shell predicate `{parsed.command}`"

/-- Proof: a paused habit is never evaluated as due. -/
theorem evalPureHabit_paused_never_due
    (heads : List StateAssertion) (cond : String) (hasScript : Bool) (nowSecs : Int) (done : List Int) :
    evalPureHabit (.paused heads) cond hasScript nowSecs done ≠ .due := by
  simp [evalPureHabit]

/-- Proof: an active `every <d>` habit without a script is due iff it is cooled down. -/
theorem evalPureHabit_every_due_iff
    (heads : List StateAssertion) (nowSecs : Int) (done : List Int) :
    evalPureHabit (.active heads) "every 24h" false nowSecs done = .due ↔
    cooledDown 86400 nowSecs done = true := by
  have hp : parseCondition "every 24h" = .ok { cooldownSecs := 86400, command := "true", protocol := .exitStatus } := rfl
  have ha : checkScriptAgreement (conditionUsesScript { cooldownSecs := 86400, command := "true", protocol := .exitStatus }) false "Habit" = .ok () := rfl
  unfold evalPureHabit
  dsimp only
  rw [hp]
  dsimp only
  rw [ha]
  dsimp only
  cases hc : cooledDown 86400 nowSecs done
  · simp
  · have hproto : (ConditionProtocol.exitStatus == ConditionProtocol.exitStatus) = true := by decide
    simp [hproto]

-- ============================================================================
-- Habit Graph Queries
-- ============================================================================

def mkHabitCommit (entities : List Json) : Json :=
  mkRoleCommit HABIT_ROLE entities

def canonicalHabitText (raw : String) (field : String) : Except String String :=
  let t := trimStr raw
  if t.isEmpty then .error s!"{field} is empty"
  else if hasNul t then .error s!"{field} contains a NUL byte"
  else .ok t

def canonicalHabitLabel (raw : String) : Except String String :=
  canonicalHabitText raw "Habit label"

def allHabitDefIds (tribles : List Trible) : List String :=
  let tagged := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_HABIT_ID then some t.e else none
  tagged.filter fun hid =>
    tribles.any (fun t => t.e == hid && t.a == ATTR_HABIT_LABEL) &&
    tribles.any (fun t => t.e == hid && t.a == ATTR_HABIT_CONDITION) &&
    tribles.any (fun t => t.e == hid && t.a == ATTR_HABIT_NUDGE)

def supersededHabitDefIds (tribles : List Trible) (knownDefs : List String) : List String :=
  sortDedupStrings <| tribles.filterMap fun t =>
    if knownDefs.any (· == t.e) && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none

def loadHabitDefinitions
    (tribles : List Trible)
    (blobs : List (String × String)) : Except String (List HabitDef) := do
  let defIds := allHabitDefIds tribles
  let mut defs : List HabitDef := []
  for hid in defIds do
    let labelHs := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_LABEL then some t.v else none
    let condHs := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_CONDITION then some t.v else none
    let nudgeHs := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_NUDGE then some t.v else none
    let scriptHs := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_SCRIPT then some t.v else none
    let scriptOpts : List (Option String) :=
      if scriptHs.isEmpty then [none] else scriptHs.map some
    let sups := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none
    let personas := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_PERSONA then decodeGenId t.v else none
    for lh in labelHs do
      let label ← match lookupBlob blobs lh with
        | some s => pure s
        | none => throw s!"missing Habit label blob {lh}"
      for ch in condHs do
        let condition ← match lookupBlob blobs ch with
          | some s => pure s
          | none => throw s!"missing Habit condition blob {ch}"
        for nh in nudgeHs do
          let nudge ← match lookupBlob blobs nh with
            | some s => pure s
            | none => throw s!"missing Habit nudge blob {nh}"
          for sh in scriptOpts do
            defs := defs ++ [{
              id := hid,
              label,
              condition,
              nudge,
              scriptHandle := sh,
              supersedes := sups,
              personas
            }]
  pure defs

def readStateAssertions
    (tribles : List Trible)
    (blobs : List (String × String))
    (habitId : String) : List StateAssertion :=
  let candIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_STATE_ID then some t.e else none
  let raw := candIds.flatMap fun sid =>
    let matchesHabit := tribles.any fun t =>
      t.e == sid && t.a == ATTR_HABIT_OF && decodeGenId t.v == some habitId
    if !matchesHabit then []
    else
      let stateWords := tribles.filterMap fun t =>
        if t.e == sid && t.a == ATTR_HABIT_STATE then
          match lookupBlob blobs t.v with
          | some "active" => some DeclaredState.active
          | some "paused" => some DeclaredState.paused
          | _ => none
        else none
      let times := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == sid && t.a == ATTR_CREATED_AT && (decodeIntervalLower t.v).isSome then some t.v else none
      let preds := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == sid && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none
      stateWords.flatMap fun st =>
        times.map fun atVal =>
          { id := sid, habit := habitId, state := st, predecessors := preds, assertedAt := atVal }
  dedupSorted <| sortBy (fun a b =>
    if a.id != b.id then decide (a.id <= b.id)
    else if a.state.rank != b.state.rank then decide (a.state.rank <= b.state.rank)
    else decide (a.assertedAt <= b.assertedAt)
  ) raw

def habitActivation
    (tribles : List Trible)
    (blobs : List (String × String))
    (habitId : String) : Activation :=
  let assertions := readStateAssertions tribles blobs habitId
  let sup := sortDedupStrings (assertions.flatMap (·.predecessors))
  let heads := assertions.filter fun a => !sup.any (· == a.id)
  classifyActivation heads

/-- All ancestor habit IDs transitively superseded by `habitId` (plus `habitId` itself). -/
def standingHabitFamily (tribles : List Trible) (knownDefs : List String) (habitId : String) : List String :=
  let edges := tribles.filterMap fun t =>
    if knownDefs.any (· == t.e) && t.a == ATTR_SUPERSEDES then
      match decodeGenId t.v with
      | some pred => some (t.e, pred)
      | none => none
    else none
  let rec go (fuel : Nat) (visited : List String) (pending : List String) : List String :=
    match fuel, pending with
    | 0, _ => visited
    | _, [] => visited
    | fuel + 1, node :: rest =>
      if visited.any (· == node) then go fuel visited rest
      else
        let nexts := edges.filterMap fun p => if p.1 == node then some p.2 else none
        go fuel (node :: visited) (nexts ++ rest)
  sortDedupStrings (go (edges.length + knownDefs.length + 16) [] [habitId])

def standingCompletionSeconds
    (tribles : List Trible)
    (knownDefs : List String)
    (habitId : String) : List Int :=
  let family := standingHabitFamily tribles knownDefs habitId
  let doneIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_DONE_ID then some t.e else none
  let secs := doneIds.flatMap fun did =>
    let ofMatches := tribles.any fun t =>
      t.e == did && t.a == ATTR_HABIT_OF &&
      match decodeGenId t.v with
      | some hid => family.any (· == hid)
      | none => false
    if !ofMatches then []
    else
      tribles.filterMap fun t =>
        if t.e == did && t.a == ATTR_CREATED_AT then intervalSeconds t.v else none
  secs

def selectHabit
    (defs : List HabitDef)
    (superseded : List String)
    (selector : String)
    (allowHistory : Bool) : Except String HabitDef := do
  let sel := trimStr selector
  let selLow := toLowerAscii sel
  let labelled := defs.filter fun h => toLowerAscii h.label == selLow
  let live := labelled.filter fun h => !superseded.any (· == h.id)
  let liveIds := sortDedupStrings (live.map (·.id))
  match liveIds with
  | [singleId] =>
    match live.find? (fun h => h.id == singleId) with
    | some h => pure h
    | none => throw s!"no Habit definition {singleId}"
  | _ :: _ :: _ =>
    throw s!"label \"{sel}\" names {liveIds.length} live Habits; address one by id: {String.intercalate ", " liveIds}"
  | [] =>
    if allowHistory then
      let allLblIds := sortDedupStrings (labelled.map (·.id))
      match allLblIds with
      | [singleId] =>
        match labelled.find? (fun h => h.id == singleId) with
        | some h => pure h
        | none => throw s!"no Habit definition {singleId}"
      | _ :: _ :: _ =>
        throw s!"label \"{sel}\" names {allLblIds.length} superseded Habit revisions and no live one; address one by id: {String.intercalate ", " allLblIds}"
      | [] =>
        let allIds := sortDedupStrings (defs.map (·.id))
        let id ← match resolveIdPrefix sel allIds with
          | .ok i => pure i
          | .error e => throw s!"no Habit labelled \"{sel}\", and {e}"
        match defs.find? (fun h => h.id == id) with
        | some h => pure h
        | none => throw s!"no Habit definition {id}"
    else
      let allIds := sortDedupStrings (defs.map (·.id))
      let id ← match resolveIdPrefix sel allIds with
        | .ok i => pure i
        | .error e => throw s!"no Habit labelled \"{sel}\", and {e}"
      if superseded.any (· == id) then
        throw s!"Habit {id} is superseded history and cannot be mutated"
      match defs.find? (fun h => h.id == id) with
      | some h => pure h
      | none => throw s!"no Habit definition {id}"

def personaTargetsStr (personas : List String) : String :=
  if personas.isEmpty then "everyone"
  else String.intercalate ", " personas

/-- Resolve Habit persona selector (includes retired persons, matching `habits/operations.rs:172`). -/
def resolveHabitPersona
    (raw : String)
    (relOpt : Option (List Trible × List (String × String))) : Except String String := do
  let trimmed := trimStr raw
  if trimmed.isEmpty then
    throw "empty persona selector"
  let norm := toLowerAscii trimmed
  if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32 then
    pure norm
  else
    match relOpt with
    | none =>
      throw s!"persona '{raw}' requires a full 32-character hex id when Relations is not mounted"
    | some (relTribles, relBlobs) =>
      let anchors := personAnchorsOf relTribles
      let allHex := norm.toList.all isHexChar
      let idMatches :=
        if allHex && norm.length < 32 then anchors.filter (fun a => startsWithStr a norm)
        else []
      let key := lookupKey trimmed
      let mut settled : List String := []
      let mut forked : List String := []
      for p in anchors do
        let pHeads := personProfileHeads relTribles p
        if pHeads.isEmpty then
          throw s!"person {p} has no profile snapshot"
        let idHit := idMatches.any (· == p)
        let labelHit := pHeads.any (fun h => profileHeadMatches relTribles relBlobs h key)
        if !idHit && !labelHit then
          continue
        if pHeads.length > 1 then
          forked := forked ++ [p]
        else
          settled := settled ++ [p]
      if !forked.isEmpty then
        throw s!"persona '{trimmed}' has forked Relations state"
      match settled with
      | [single] => pure single
      | [] => throw s!"unknown persona '{trimmed}'"
      | many => throw s!"ambiguous persona '{trimmed}' ({many.length} matches)"

-- ============================================================================
-- 1. habit_add
-- ============================================================================

def runHabitAdd (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["label", "when", "nudge", "script", "script_file_id", "script_path", "supersedes", "personas"]

  let labelRaw ← parseReqStringField argsJson "label"
  let whenRaw ← parseReqStringField argsJson "when"
  let nudgeRaw ← parseReqStringField argsJson "nudge"
  let scriptOpt ← parseOptStringField argsJson "script"
  let scriptFileOpt ← parseOptStringField argsJson "script_file_id"
  let scriptPathOpt ← parseOptStringField argsJson "script_path"
  let supRaw ← parseOptStringArrayField argsJson "supersedes"
  let personasRaw ← parseOptStringArrayField argsJson "personas"

  if scriptFileOpt.isSome || scriptPathOpt.isSome then
    throw "pure Lean habit_add supports literal `script` text only (host `script_path`/`script_file_id` require host I/O)"

  let label ← canonicalHabitLabel labelRaw
  let condition ← canonicalHabitText whenRaw "Habit condition"
  let parsedCond ← parseCondition condition
  let nudge ← canonicalHabitText nudgeRaw "Habit nudge"
  match scriptOpt with
  | some s =>
    if s.isEmpty then throw "Habit script is empty"
  | none => pure ()
  checkScriptAgreement (conditionUsesScript parsedCond) scriptOpt.isSome s!"Habit \"{label}\""

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? HABIT_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson
  let relOpt ← parseOptionalRelationsBundle rolesJson

  let mut targetsAcc : List String := []
  for p in personasRaw do
    let pid ← resolveHabitPersona p relOpt
    targetsAcc := targetsAcc ++ [pid]
  let targets := sortDedupStrings targetsAcc

  let defs ← loadHabitDefinitions tribles blobs
  let defIds := sortDedupStrings (defs.map (·.id))
  let supSet := supersededHabitDefIds tribles defIds

  let mut retiringAcc : List String := []
  for s in supRaw do
    let rid ← match resolveIdPrefix s defIds with
      | .ok i => pure i
      | .error e => throw s!"invalid superseded Habit id \"{s}\": {e}"
    retiringAcc := retiringAcc ++ [rid]
  let retiring := sortDedupStrings retiringAcc

  let sharing := sortDedupStrings <| (defs.filter fun h =>
    !supSet.any (· == h.id) &&
    toLowerAscii h.label == toLowerAscii label &&
    !retiring.any (· == h.id)
  ).map (·.id)

  -- Check exact already-present match (ignoring script when none; exact match on all intrinsic fields).
  let existingMatch := defs.find? fun h =>
    h.label == label &&
    h.condition == condition &&
    h.nudge == nudge &&
    h.supersedes == retiring &&
    h.personas == targets &&
    (match scriptOpt, h.scriptHandle with
     | none, none => true
     | some sc, some sh => lookupBlob blobs sh == some sc
     | _, _ => false)

  match existingMatch with
  | some existing =>
    let text := s!"Habit already present [{existing.id}]\n  personas: {personaTargetsStr targets}\n"
    pure (Json.str text, [])
  | none =>
    let habitFacts : List (String × String) :=
      [(ATTR_TAG, encodeGenId KIND_HABIT_ID)] ++
      targets.map (fun pid => (ATTR_HABIT_PERSONA, encodeGenId pid)) ++
      retiring.map (fun sid => (ATTR_SUPERSEDES, encodeGenId sid))
    let habitTextFacts : List (String × String) :=
      [(ATTR_HABIT_LABEL, label),
       (ATTR_HABIT_CONDITION, condition),
       (ATTR_HABIT_NUDGE, nudge)] ++
      (match scriptOpt with | some sc => [(ATTR_HABIT_SCRIPT, sc)] | none => [])
    let habitEnt := mkEntitySpec (some "habit") none habitFacts habitTextFacts

    let carriedStr := match scriptOpt with
      | none => ""
      | some sc =>
        let dig := blake3Hex sc.toUTF8
        s!" · script {takeStr dig 8} ({sc.utf8ByteSize} bytes, carried in the pile)"
    let mut parts : Array Json := #[
      Json.str s!"added {label} [",
      outputId "habit",
      Json.str s!"] · cooldown {parsedCond.cooldownSecs}s{carriedStr}\n",
      Json.str s!"  personas: {personaTargetsStr targets}\n"
    ]
    for rid in retiring do
      parts := parts.push (Json.str s!"  supersedes [{rid}]\n")
    if !sharing.isEmpty then
      let ids := String.intercalate ", " sharing
      parts := parts.push (Json.str s!"  note: {sharing.length} other live Habit(s) share this label and remain live: {ids}\n")
      parts := parts.push (Json.str "        add `--supersedes <id>` if this revision replaces one.\n")
    pure (Json.arr parts, [mkHabitCommit [habitEnt]])

@[export erlkonig_habit_add]
def habitAddEntry (envelopeStr : String) : String :=
  match runHabitAdd envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 2. habit_list & 2b. habit_due
-- ============================================================================

def renderHabitListOrDue (envelopeStr : String) (onlyDue : Bool) : Except String String := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  let evalConds ←
    if onlyDue then
      checkAllowedKeys argsJson []
      pure true
    else
      checkAllowedKeys argsJson ["evaluate_conditions"]
      match argsJson.getObjVal? "evaluate_conditions" with
      | .error _ => pure false
      | .ok .null => pure false
      | .ok (.bool b) => pure b
      | .ok _ => throw "expected boolean for `evaluate_conditions`"

  let nowSecs := (intervalSeconds nowTai).getD 0
  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? HABIT_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let defs ← loadHabitDefinitions tribles blobs
  let knownIds := allHabitDefIds tribles
  let supSet := supersededHabitDefIds tribles knownIds
  let supCount := (knownIds.filter fun id => supSet.any (· == id)).length

  let liveDefs := defs.filter fun h => !supSet.any (· == h.id)
  let ordered := sortBy (fun a b =>
    if a.label != b.label then decide (a.label <= b.label)
    else if a.id != b.id then decide (a.id <= b.id)
    else if a.condition != b.condition then decide (a.condition <= b.condition)
    else decide (a.nudge <= b.nudge)
  ) liveDefs

  let mut out := ""
  let mut diagnostics : List String := []
  let mut shown : Nat := 0
  let mut announced : List String := []

  for h in ordered do
    let act := habitActivation tribles blobs h.id
    let doneSecs := standingCompletionSeconds tribles knownIds h.id
    if onlyDue then
      let ev := evalPureHabit act h.condition h.scriptHandle.isSome nowSecs doneSecs
      match ev with
      | .due =>
        if !announced.any (· == h.id) then
          announced := h.id :: announced
          shown := shown + 1
          out := out ++ s!"{h.label}: {h.nudge}\n"
      | .paused | .cooling => pure ()
      | other =>
        match other.detail with
        | some d =>
          diagnostics := diagnostics ++ [s!"{h.label} [{h.id}] {toLowerAscii other.word}: {d}"]
        | none => pure ()
    else
      shown := shown + 1
      let lastDoneOpt : Option Int := doneSecs.foldl (fun acc x =>
        match acc with
        | none => some x
        | some b => if x > b then some x else some b
      ) none
      let lastStr := match lastDoneOpt with
        | none => "never"
        | some done =>
          let diff := if nowSecs >= done then (nowSecs - done).toNat else 0
          s!"{diff / 3600}h ago"
      let carried := match h.scriptHandle with
        | some sh => s!"  script:{takeStr sh 8}"
        | none => ""
      if evalConds then
        let ev := evalPureHabit act h.condition h.scriptHandle.isSome nowSecs doneSecs
        out := out ++ s!"{padRight h.label 22} {padRight ev.word 9} done {padRight lastStr 12} {h.condition}{carried} [{h.id}]\n"
        match ev.detail with
        | some d =>
          out := out ++ s!"{padRight "" 22}   {d}\n"
          diagnostics := diagnostics ++ [s!"{h.label} [{h.id}] {toLowerAscii ev.word}: {d}"]
        | none => pure ()
      else
        let word := match act with
          | .active _ => "unevaluated"
          | .paused _ => "paused"
          | .forked _ => "FORKED"
        out := out ++ s!"{padRight h.label 22} {padRight word 9} done {padRight lastStr 12} {h.condition}{carried} [{h.id}]\n"
        match act with
        | .forked heads =>
          let detail := String.intercalate ", " (heads.map fun hd => s!"{hd.id}={hd.state.asStr}")
          out := out ++ s!"{padRight "" 22}   state heads disagree: {detail}\n"
        | _ => pure ()

  if shown == 0 then
    out := if onlyDue then "nothing due\n" else "no habits yet\n"
  if !onlyDue && supCount > 0 then
    out := out ++ s!"({supCount} superseded revision(s) not shown)\n"
  if !diagnostics.isEmpty then
    let diagBlock := String.intercalate "\n" diagnostics
    throw s!"{out}{diagBlock}\n{diagnostics.length} standing intention(s) could not be evaluated"
  pure out

@[export erlkonig_habit_list]
def habitListEntry (envelopeStr : String) : String :=
  match renderHabitListOrDue envelopeStr false with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

@[export erlkonig_habit_due]
def habitDueEntry (envelopeStr : String) : String :=
  match renderHabitListOrDue envelopeStr true with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

-- ============================================================================
-- 3. habit_show
-- ============================================================================

def renderHabitReading (blobs : List (String × String)) (h : HabitDef) (isSup : Bool) : String :=
  let defWord := if isSup then "superseded" else "live"
  let scriptLine := match h.scriptHandle with
    | none => "script:      none\n"
    | some sh =>
      let byteLen := match lookupBlob blobs sh with
        | some txt => txt.utf8ByteSize
        | none => 0
      s!"script:      {sh} ({byteLen} bytes, carried in the pile)\n"
  let supLine :=
    if h.supersedes.isEmpty then "supersedes:  none\n"
    else s!"supersedes:  {String.intercalate ", " h.supersedes}\n"
  s!"label:       {h.label}\n" ++
  s!"id:          {h.id}\n" ++
  s!"personas:    {personaTargetsStr h.personas}\n" ++
  s!"definition:  {defWord}\n" ++
  s!"condition:   {h.condition}\n" ++
  s!"nudge:\n{h.nudge}\n" ++
  scriptLine ++
  supLine

def runHabitShow (envelopeStr : String) : Except String String := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["habit"]
  let sel ← parseReqStringField argsJson "habit"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? HABIT_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let defs ← loadHabitDefinitions tribles blobs
  let knownIds := allHabitDefIds tribles
  let supSet := supersededHabitDefIds tribles knownIds

  let chosen ← selectHabit defs supSet sel true
  let isSup := supSet.any (· == chosen.id)
  let readings := defs.filter fun h => h.id == chosen.id
  match readings with
  | [] => throw s!"no Habit definition {chosen.id}"
  | first :: alts =>
    let mut out := renderHabitReading blobs first isSup
    let total := alts.length + 1
    let mut idx := 2
    for alt in alts do
      out := out ++ s!"\nreading {idx} of {total} (several values for one attribute; each is read)\n"
      out := out ++ renderHabitReading blobs alt isSup
      idx := idx + 1
    pure out

@[export erlkonig_habit_show]
def habitShowEntry (envelopeStr : String) : String :=
  match runHabitShow envelopeStr with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

-- ============================================================================
-- 4. habit_done
-- ============================================================================

def runHabitDone (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["habit"]
  let sel ← parseReqStringField argsJson "habit"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? HABIT_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let defs ← loadHabitDefinitions tribles blobs
  let knownIds := allHabitDefIds tribles
  let supSet := supersededHabitDefIds tribles knownIds

  let habit ← selectHabit defs supSet sel false
  let doneEnt := mkEntitySpec (some "event") none [
    (ATTR_TAG, encodeGenId KIND_DONE_ID),
    (ATTR_HABIT_OF, encodeGenId habit.id),
    (ATTR_CREATED_AT, nowTai)
  ] []
  let parts := Json.arr #[
    Json.str s!"done {habit.label} [",
    outputId "event",
    Json.str "]\n"
  ]
  pure (parts, [mkHabitCommit [doneEnt]])

@[export erlkonig_habit_done]
def habitDoneEntry (envelopeStr : String) : String :=
  match runHabitDone envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 5. habit_pause & 6. habit_resume
-- ============================================================================

def runHabitSetState (target : DeclaredState) (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["habit"]
  let sel ← parseReqStringField argsJson "habit"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? HABIT_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let defs ← loadHabitDefinitions tribles blobs
  let knownIds := allHabitDefIds tribles
  let supSet := supersededHabitDefIds tribles knownIds

  let habit ← selectHabit defs supSet sel false
  let act := habitActivation tribles blobs habit.id
  if !shouldCommitStateChange act target then
    pure (Json.str s!"{habit.label} already {target.asStr}\n", [])
  else
    let preds := sortDedupStrings act.headIds
    let stateFacts : List (String × String) :=
      [(ATTR_TAG, encodeGenId KIND_STATE_ID),
       (ATTR_HABIT_OF, encodeGenId habit.id),
       (ATTR_CREATED_AT, nowTai)] ++
      preds.map (fun pid => (ATTR_SUPERSEDES, encodeGenId pid))
    let stateEnt := mkEntitySpec (some "event") none stateFacts [(ATTR_HABIT_STATE, target.asStr)]
    let parts := Json.arr #[
      Json.str s!"{target.asStr} {habit.label} [",
      outputId "event",
      Json.str "]\n"
    ]
    pure (parts, [mkHabitCommit [stateEnt]])

@[export erlkonig_habit_pause]
def habitPauseEntry (envelopeStr : String) : String :=
  match runHabitSetState .paused envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

@[export erlkonig_habit_resume]
def habitResumeEntry (envelopeStr : String) : String :=
  match runHabitSetState .active envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 7. habit_check
-- ============================================================================

def runHabitCheck (envelopeStr : String) : Except String (String × List String) := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson []

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? HABIT_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let known := allHabitDefIds tribles
  let supSet := supersededHabitDefIds tribles known
  let liveCount := (known.filter fun id => !supSet.any (· == id)).length
  let scriptedCount := (known.filter fun id =>
    tribles.any (fun t => t.e == id && t.a == ATTR_HABIT_SCRIPT)).length
  let doneIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_DONE_ID then some t.e else none
  let completeDoneCount := (doneIds.filter fun did =>
    tribles.any (fun t => t.e == did && t.a == ATTR_HABIT_OF) &&
    tribles.any (fun t => t.e == did && t.a == ATTR_CREATED_AT)).length
  let stateIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_STATE_ID then some t.e else none
  let completeStateCount := (stateIds.filter fun sid =>
    tribles.any (fun t => t.e == sid && t.a == ATTR_HABIT_OF) &&
    tribles.any (fun t => t.e == sid && t.a == ATTR_CREATED_AT) &&
    tribles.any (fun t => t.e == sid && t.a == ATTR_HABIT_STATE &&
      match lookupBlob blobs t.v with
      | some "active" | some "paused" => true
      | _ => false)).length

  let mut notes : List String := []
  let taggedHabits := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_HABIT_ID then some t.e else none
  let unreadDefs := (taggedHabits.filter fun id => !known.any (· == id)).length
  if unreadDefs > 0 then
    notes := notes ++ [s!"{unreadDefs} Habit-tagged entit(ies) carry no complete text label, condition and nudge, so no reader takes them for definitions"]

  -- Multi-valued attribute audit on known definitions
  for hid in known do
    let lCount := (sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_LABEL then some t.v else none).length
    let cCount := (sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_CONDITION then some t.v else none).length
    let nCount := (sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_NUDGE then some t.v else none).length
    let sCount := (sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == hid && t.a == ATTR_HABIT_SCRIPT then some t.v else none).length
    for (cnt, fld) in [(lCount, "labels"), (cCount, "conditions"), (nCount, "nudges"), (sCount, "scripts")] do
      if cnt > 1 then
        notes := notes ++ [s!"definition {hid} has {cnt} {fld}; each combination is read as its own reading, and the intention is due when any reading is"]

  -- Waiting completions (for unknown, non-superseded habit ids) & untimed completions
  let reachable (hid : String) : Bool := known.any (· == hid) || supSet.any (· == hid)
  let mut waitingDone : List (String × String) := []
  let mut untimedDone : List String := []
  for did in doneIds do
    let ofs := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == did && t.a == ATTR_HABIT_OF then decodeGenId t.v else none
    let ats := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == did && t.a == ATTR_CREATED_AT then some t.v else none
    if !ofs.isEmpty && !ats.isEmpty then
      for hid in ofs do
        if !reachable hid then
          waitingDone := waitingDone ++ [(hid, did)]
      for atVal in ats do
        if (intervalSeconds atVal).isNone then
          untimedDone := untimedDone ++ [did]
  let waitingHabitIds := sortDedupStrings (waitingDone.map (·.1))
  for hid in waitingHabitIds do
    let cnt := (sortDedupStrings <| waitingDone.filterMap fun p => if p.1 == hid then some p.2 else none).length
    notes := notes ++ [s!"{cnt} completion(s) name {hid}, no known definition yet; they count once it arrives"]
  for did in sortDedupStrings untimedDone do
    notes := notes ++ [s!"completion {did} has a time that does not decode as an interval; readers skip it"]

  let colPrefix := match roleJson.getObjValAs? String "collection" with
    | .ok c => s!"Habit collection {c} "
    | .error _ => "Habit collection "
  let line := s!"{colPrefix}(scope 1BAEE6DB7A2AE4343E611774E04DEE50): {known.length} definitions ({liveCount} live, {scriptedCount} carrying their own script), {completeDoneCount} completions, {completeStateCount} state assertions read\n"
  pure (line, notes)

@[export erlkonig_habit_check]
def habitCheckEntry (envelopeStr : String) : String :=
  match runHabitCheck envelopeStr with
  | .ok (text, notes) => okEnvelope text notes
  | .error msg => errEnvelope msg

end HabitsFaculty
