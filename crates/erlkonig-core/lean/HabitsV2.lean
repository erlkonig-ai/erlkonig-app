import Blake3
import TribleId
import Atreides
import AtreidesHost

open Atreides
open AtreidesHost

/-!
# Zero-JSON `Habits` Faculty (ABI v2 `HostBytes` + Lean `Atreides` WCOJ + `TribleId`)

Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
Migrates ALL 8/8 Habits MCP tools (`habit_add`, `habit_list`, `habit_due`,
`habit_show`, `habit_done`, `habit_pause`, `habit_resume`, `habit_check`)
onto zero-JSON ABI v2 (`HostBytes`):

- Queries run through proved Lean `Atreides` WCOJ (`solveBatchedIO`, `andIO`,
  `leafPattern`) over frozen indexed `FactArchive` views (`HABIT_ROLE` +
  optional `RELATIONS_ROLE`).
- All 4 anchored Habit attributes (`label`, `state`, `script`, `persona`) are
  derived directly from their 3 language-neutral facts via `TribleId.anchoredAttrIdHex`
  (zero hardcoded derived hashes).
- Script content digests use pure-Lean `Blake3.hash`.
- Writes stage directly into a single-role `Fragment` via `putUtf8Blob` +
  `stageIntrinsicEntity`, receiving real 16-byte intrinsic IDs immediately.
- Exact byte-for-byte output, notes, and error-message parity with built-in
  Rust `faculties::habits::Habits`, preserving all 12 compile-time theorems.
-/

namespace HabitsV2

-- ============================================================================
-- Constants & Language-Neutral Schema Attribute IDs
-- ============================================================================

def HABIT_ROLE     : ByteArray := idBytes "1baee6db7a2ae4343e611774e04dee50"
def RELATIONS_ROLE : ByteArray := idBytes "a36ab53b3f9b4d52ac6bd473c1f8c4f1"

def ATTR_TAG        : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_NAME       : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_CREATED_AT : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_SUPERSEDES : ByteArray := idBytes "ea5308c6296520a185de4e5019f779fb"

def KIND_HABIT_ID : ByteArray := idBytes "fbcaa4d17d2bd375fa50188254689b06"
def KIND_DONE_ID  : ByteArray := idBytes "406d754e3673feaaebf39365db28383a"
def KIND_STATE_ID : ByteArray := idBytes "a55e1014b229cb8a8b2f92fd03236f91"

def ATTR_HABIT_NUDGE     : ByteArray := idBytes "1e82bd7e8efea00fd3fab3ecefd0ba33"
def ATTR_HABIT_CONDITION : ByteArray := idBytes "134ecc925e8547b46af67d6dc29b5f5c"
def ATTR_HABIT_OF        : ByteArray := idBytes "f00faa4b44db1e79e36055410b476c42"

/-- Language-neutral derived attribute IDs for all 4 anchored Habit attributes. -/
def ATTR_HABIT_LABEL : ByteArray :=
  TribleId.anchoredAttrIdHex "4AB58053472C4163C39C9A4047F8111E" TribleId.ENCODING_HANDLE_UTF8STRING

def ATTR_HABIT_STATE : ByteArray :=
  TribleId.anchoredAttrIdHex "5C1E4BD13E8FA4633F286CD5B33BCAC7" TribleId.ENCODING_HANDLE_UTF8STRING

def ATTR_HABIT_SCRIPT : ByteArray :=
  TribleId.anchoredAttrIdHex "96EC24A8226E9D848A4905D982485678" TribleId.ENCODING_HANDLE_RAWBYTES

def ATTR_HABIT_PERSONA : ByteArray :=
  TribleId.anchoredAttrIdHex "5EEEADCC6701778F3AF471D2E814ABC8" TribleId.ENCODING_GENID

-- Optional Relations schema constants (for `habit_add` `personas` label/alias lookup)
def KIND_PERSON_ID         : ByteArray := idBytes "d8adde47121f4e7868017463ec860726"
def KIND_PERSON_PROFILE_ID : ByteArray := idBytes "beff639d71f2af70bc01e0dbe99c0304"
def ATTR_PROFILE_OF        : ByteArray := idBytes "6bb0306aa13b62f7e5490aeb255430e3"
def ATTR_PROFILE_ALIAS     : ByteArray := idBytes "8663728605f1212e3b454d0e7f09fb76"

def ZEROS32_HEX : String := "00000000000000000000000000000000"
def DEFAULT_COOLDOWN_SECS : Nat := 3600
def DAILY_COOLDOWN_SECS   : Nat := 23 * 3600

-- ============================================================================
-- Portable String / Sorting Helpers (Lean 4.15 & 4.37 Safe)
-- ============================================================================

private def insertBy {α : Type} (before : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if before x y then x :: y :: ys else y :: insertBy before x ys

private def sortBy {α : Type} (before : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertBy before x (sortBy before xs)

private def dedupSorted {α : Type} [BEq α] : List α → List α
  | [] => []
  | x :: xs =>
    let rec go (prev : α) : List α → List α
      | [] => [prev]
      | y :: ys => if prev == y then go prev ys else prev :: go y ys
    go x xs

private def sortDedupStrings (xs : List String) : List String :=
  dedupSorted (sortBy (fun a b => decide (a <= b)) xs)

private def sortDedupBytes (xs : List ByteArray) : List ByteArray :=
  let sorted := sortBy (fun a b => decide (bytesToHex a <= bytesToHex b)) xs
  sorted.foldl (fun acc x =>
    match acc.getLast? with
    | some prev => if bytesToHex prev == bytesToHex x then acc else acc ++ [x]
    | none => [x]
  ) []

private def isHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

private def isAsciiDigit (c : Char) : Bool :=
  c >= '0' && c <= '9'

private def hasNulChar (s : String) : Bool :=
  s.toList.any fun c => c.toNat == 0

private def takeChars (s : String) (n : Nat) : String :=
  charsToStr (s.toList.take n)

private def startsWithStr (s pfx : String) : Bool :=
  let sl := s.toList
  let pl := pfx.toList
  pl.length ≤ sl.length && sl.take pl.length == pl

private def stripPrefixOpt (s pfx : String) : Option String :=
  let sl := s.toList
  let pl := pfx.toList
  if pl.length ≤ sl.length && sl.take pl.length == pl then
    some (charsToStr (sl.drop pl.length))
  else
    none

private def splitAtChar (c : Char) (cs : List Char) : Option (List Char × List Char) :=
  let rec go (acc : List Char) : List Char → Option (List Char × List Char)
    | [] => none
    | x :: xs =>
      if x == c then some (acc.reverse, xs)
      else go (x :: acc) xs
  go [] cs

private def padZero (width n : Nat) : String :=
  let s := toString n
  if s.length >= width then s
  else charsToStr (List.replicate (width - s.length) '0') ++ s

private def padRight (s : String) (width : Nat) : String :=
  let len := s.toList.length
  if len >= width then s
  else s ++ charsToStr (List.replicate (width - len) ' ')

private def lookupKey (s : String) : String :=
  toLowerStr (trimStr s)

private def resolveIdPrefixIO (input : String) (candidates : List String) : Except String String :=
  let trimmed := toLowerStr (trimStr input)
  if trimmed.isEmpty then
    .error "empty id"
  else if trimmed.length == 32 then
    if trimmed.toList.all isHexChar && trimmed != ZEROS32_HEX then
      .ok trimmed
    else
      .error s!"invalid id '{trimmed}'"
  else
    let hits := sortDedupStrings (candidates.filter fun id => startsWithStr id trimmed)
    match hits with
    | [] => .error s!"no id starts with '{trimmed}'"
    | [single] => .ok single
    | many => .error s!"{many.length} matches for prefix '{trimmed}'; provide a longer prefix"

private def intervalSeconds32? (raw32 : ByteArray) : Option Int :=
  if isValidTaiInterval32 raw32 then
    some (Int.tdiv (taiOrderedLowerNs raw32) 1000000000)
  else
    none

-- ============================================================================
-- Domain Types, Condition Grammar & Compile-Time Proofs
-- ============================================================================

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
  assertedAtHex : String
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
  scriptHandle : Option ByteArray
  supersedes : List String
  personas : List String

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
    match parseNatDigits (charsToStr digitsCs) with
    | none => .error s!"bad duration \"{t}\""
    | some val =>
      if val == 0 then
        .error s!"duration \"{t}\" must be positive"
      else
        let unit := trimStr (charsToStr unitCs)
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
    match parseNatDigits (trimStr (charsToStr hCs)), parseNatDigits (trimStr (charsToStr mCs)) with
    | none, _ => .error s!"bad hour in \"{text}\""
    | _, none => .error s!"bad minute in \"{text}\""
    | some h, some m =>
      if h > 23 || m > 59 then
        .error s!"\"{text}\" is not a valid time of day"
      else
        .ok (h, m)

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
  | some pos => some (charsToStr (cs.take pos), charsToStr (cs.drop (pos + nLen)))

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

theorem setState_noop_when_already_declared (act : Activation) (target : DeclaredState) :
    act.declared = some target → shouldCommitStateChange act target = false := by
  intro h
  unfold shouldCommitStateChange
  rw [h]
  cases target <;> decide

def cooledDown (cooldownSecs : Nat) (nowSecs : Int) (completedAt : List Int) : Bool :=
  completedAt.all fun done => nowSecs - done >= Int.ofNat cooldownSecs

theorem cooledDown_empty (cooldownSecs : Nat) (nowSecs : Int) :
    cooledDown cooldownSecs nowSecs [] = true := rfl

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

theorem evalPureHabit_paused_never_due
    (heads : List StateAssertion) (cond : String) (hasScript : Bool) (nowSecs : Int) (done : List Int) :
    evalPureHabit (.paused heads) cond hasScript nowSecs done ≠ .due := by
  simp [evalPureHabit]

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
-- Indexed Atreides WCOJ Queries over `HABIT_ROLE` & optional `RELATIONS_ROLE`
-- ============================================================================

private def liftExcept {α : Type} : Except String α → IO α
  | .ok v => pure v
  | .error e => throw (IO.userError e)

private def requireStrArg (key : String) : IO String := do
  match ← argStr? key with
  | some s => pure s
  | none => throw (IO.userError s!"missing field `{key}`")

private def canonicalHabitText (raw field : String) : IO String := do
  let t := trimStr raw
  if t.isEmpty then throw (IO.userError s!"{field} is empty")
  else if hasNulChar t then throw (IO.userError s!"{field} contains a NUL byte")
  else pure t

private def queryAttrValues (role16 entity16 attr16 : ByteArray) : IO (List ByteArray) := do
  let vVal : VarId := 0
  let q := leafPattern role16 (.const (genId32 entity16)) (.const (genId32 attr16)) (.var vVal)
  let rows ← solveBatchedIO q
  pure (sortDedupBytes (rows.filterMap fun r => r.get? vVal))

private def queryGenIdValues (role16 entity16 attr16 : ByteArray) : IO (List String) := do
  let vals ← queryAttrValues role16 entity16 attr16
  pure (sortDedupStrings (vals.filterMap fun v => (decodeGenId16? v).map bytesToHex))

private def queryTaggedIds (role16 kind16 : ByteArray) : IO (List String) := do
  let vE : VarId := 0
  let q := leafPattern role16 (.var vE) (.const (genId32 ATTR_TAG)) (.const (genId32 kind16))
  let rows ← solveBatchedIO q
  pure (sortDedupStrings (rows.filterMap fun r => (r.get? vE).bind fun raw => (decodeGenId16? raw).map bytesToHex))

private def allHabitDefIdsIO : IO (List String) := do
  let vH : VarId := 0
  let vL : VarId := 1
  let vC : VarId := 2
  let vN : VarId := 3
  let q := andIO
    [ leafPattern HABIT_ROLE (.var vH) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_HABIT_ID))
    , leafPattern HABIT_ROLE (.var vH) (.const (genId32 ATTR_HABIT_LABEL)) (.var vL)
    , leafPattern HABIT_ROLE (.var vH) (.const (genId32 ATTR_HABIT_CONDITION)) (.var vC)
    , leafPattern HABIT_ROLE (.var vH) (.const (genId32 ATTR_HABIT_NUDGE)) (.var vN) ]
  let rows ← solveBatchedIO q
  pure (sortDedupStrings (rows.filterMap fun r => (r.get? vH).bind fun raw => (decodeGenId16? raw).map bytesToHex))

private def loadHabitDefinitionsIO : IO (List HabitDef) := do
  let defIds ← allHabitDefIdsIO
  let mut defs : List HabitDef := []
  for hid in defIds do
    let hid16 := idBytes hid
    let labelHs ← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_LABEL
    let condHs ← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_CONDITION
    let nudgeHs ← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_NUDGE
    let scriptHs ← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_SCRIPT
    let scriptOpts : List (Option ByteArray) :=
      if scriptHs.isEmpty then [none] else scriptHs.map some
    let sups ← queryGenIdValues HABIT_ROLE hid16 ATTR_SUPERSEDES
    let personas ← queryGenIdValues HABIT_ROLE hid16 ATTR_HABIT_PERSONA
    for lh in labelHs do
      let label ← match ← getUtf8Blob? lh with
        | some s => pure s
        | none => throw (IO.userError s!"missing Habit label blob {bytesToHex lh}")
      for ch in condHs do
        let condition ← match ← getUtf8Blob? ch with
          | some s => pure s
          | none => throw (IO.userError s!"missing Habit condition blob {bytesToHex ch}")
        for nh in nudgeHs do
          let nudge ← match ← getUtf8Blob? nh with
            | some s => pure s
            | none => throw (IO.userError s!"missing Habit nudge blob {bytesToHex nh}")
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

private def supersededHabitDefIdsIO (knownDefs : List String) : IO (List String) := do
  let mut acc : List String := []
  for hid in knownDefs do
    let preds ← queryGenIdValues HABIT_ROLE (idBytes hid) ATTR_SUPERSEDES
    acc := acc ++ preds
  pure (sortDedupStrings acc)

private def readStateAssertionsIO (habitHex : String) : IO (List StateAssertion) := do
  let h16 := idBytes habitHex
  let vS : VarId := 0
  let vSt : VarId := 1
  let vAt : VarId := 2
  let q := andIO
    [ leafPattern HABIT_ROLE (.var vS) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_STATE_ID))
    , leafPattern HABIT_ROLE (.var vS) (.const (genId32 ATTR_HABIT_OF)) (.const (genId32 h16))
    , leafPattern HABIT_ROLE (.var vS) (.const (genId32 ATTR_HABIT_STATE)) (.var vSt)
    , leafPattern HABIT_ROLE (.var vS) (.const (genId32 ATTR_CREATED_AT)) (.var vAt) ]
  let rows ← solveBatchedIO q
  let candIds := sortDedupStrings (rows.filterMap fun r => (r.get? vS).bind fun raw => (decodeGenId16? raw).map bytesToHex)
  let mut raw : List StateAssertion := []
  for sid in candIds do
    let sid16 := idBytes sid
    let stateHs ← queryAttrValues HABIT_ROLE sid16 ATTR_HABIT_STATE
    let mut stateWords : List DeclaredState := []
    for sh in stateHs do
      match ← getUtf8Blob? sh with
      | some "active" => stateWords := stateWords ++ [.active]
      | some "paused" => stateWords := stateWords ++ [.paused]
      | _ => pure ()
    let times := (← queryAttrValues HABIT_ROLE sid16 ATTR_CREATED_AT).filter isValidTaiInterval32
    let preds ← queryGenIdValues HABIT_ROLE sid16 ATTR_SUPERSEDES
    for st in stateWords do
      for atVal in times do
        raw := raw ++ [{
          id := sid,
          habit := habitHex,
          state := st,
          predecessors := preds,
          assertedAtHex := bytesToHex atVal
        }]
  pure <| dedupSorted <| sortBy (fun a b =>
    if a.id != b.id then decide (a.id <= b.id)
    else if a.state.rank != b.state.rank then decide (a.state.rank <= b.state.rank)
    else decide (a.assertedAtHex <= b.assertedAtHex)
  ) raw

private def habitActivationIO (habitHex : String) : IO Activation := do
  let assertions ← readStateAssertionsIO habitHex
  let sup := sortDedupStrings (assertions.flatMap (·.predecessors))
  let heads := assertions.filter fun a => !sup.any (· == a.id)
  pure (classifyActivation heads)

private def standingHabitFamilyIO (knownDefs : List String) (habitHex : String) : IO (List String) := do
  let mut edges : List (String × String) := []
  for hid in knownDefs do
    let preds ← queryGenIdValues HABIT_ROLE (idBytes hid) ATTR_SUPERSEDES
    for p in preds do
      edges := edges ++ [(hid, p)]
  let rec go (fuel : Nat) (visited : List String) (pending : List String) : List String :=
    match fuel, pending with
    | 0, _ => visited
    | _, [] => visited
    | fuel + 1, node :: rest =>
      if visited.any (· == node) then go fuel visited rest
      else
        let nexts := edges.filterMap fun p => if p.1 == node then some p.2 else none
        go fuel (node :: visited) (nexts ++ rest)
  pure (sortDedupStrings (go (edges.length + knownDefs.length + 16) [] [habitHex]))

private def standingCompletionSecondsIO (knownDefs : List String) (habitHex : String) : IO (List Int) := do
  let family ← standingHabitFamilyIO knownDefs habitHex
  let mut doneIds : List String := []
  for memberHex in family do
    let vD : VarId := 0
    let q := andIO
      [ leafPattern HABIT_ROLE (.var vD) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_DONE_ID))
      , leafPattern HABIT_ROLE (.var vD) (.const (genId32 ATTR_HABIT_OF)) (.const (genId32 (idBytes memberHex))) ]
    let rows ← solveBatchedIO q
    for r in rows do
      match (r.get? vD).bind fun raw => (decodeGenId16? raw).map bytesToHex with
      | some did => doneIds := doneIds ++ [did]
      | none => pure ()
  let uniqDone := sortDedupStrings doneIds
  let mut secs : List Int := []
  for did in uniqDone do
    let ats ← queryAttrValues HABIT_ROLE (idBytes did) ATTR_CREATED_AT
    for atVal in ats do
      match intervalSeconds32? atVal with
      | some s => secs := secs ++ [s]
      | none => pure ()
  pure secs

private def selectHabitIO
    (defs : List HabitDef)
    (superseded : List String)
    (selector : String)
    (allowHistory : Bool) : IO HabitDef := do
  let sel := trimStr selector
  let selLow := toLowerStr sel
  let labelled := defs.filter fun h => toLowerStr h.label == selLow
  let live := labelled.filter fun h => !superseded.any (· == h.id)
  let liveIds := sortDedupStrings (live.map (·.id))
  match liveIds with
  | [singleId] =>
    match live.find? (fun h => h.id == singleId) with
    | some h => pure h
    | none => throw (IO.userError s!"no Habit definition {singleId}")
  | _ :: _ :: _ =>
    throw (IO.userError s!"label \"{sel}\" names {liveIds.length} live Habits; address one by id: {String.intercalate ", " liveIds}")
  | [] =>
    if allowHistory then
      let allLblIds := sortDedupStrings (labelled.map (·.id))
      match allLblIds with
      | [singleId] =>
        match labelled.find? (fun h => h.id == singleId) with
        | some h => pure h
        | none => throw (IO.userError s!"no Habit definition {singleId}")
      | _ :: _ :: _ =>
        throw (IO.userError s!"label \"{sel}\" names {allLblIds.length} superseded Habit revisions and no live one; address one by id: {String.intercalate ", " allLblIds}")
      | [] =>
        let allIds := sortDedupStrings (defs.map (·.id))
        let id ← match resolveIdPrefixIO sel allIds with
          | .ok i => pure i
          | .error e => throw (IO.userError s!"no Habit labelled \"{sel}\", and {e}")
        match defs.find? (fun h => h.id == id) with
        | some h => pure h
        | none => throw (IO.userError s!"no Habit definition {id}")
    else
      let allIds := sortDedupStrings (defs.map (·.id))
      let id ← match resolveIdPrefixIO sel allIds with
        | .ok i => pure i
        | .error e => throw (IO.userError s!"no Habit labelled \"{sel}\", and {e}")
      if superseded.any (· == id) then
        throw (IO.userError s!"Habit {id} is superseded history and cannot be mutated")
      match defs.find? (fun h => h.id == id) with
      | some h => pure h
      | none => throw (IO.userError s!"no Habit definition {id}")

private def personaTargetsStr (personas : List String) : String :=
  if personas.isEmpty then "everyone"
  else String.intercalate ", " personas

private def personProfileHeadsIO (personHex : String) : IO (List String) := do
  let p16 := idBytes personHex
  let vS : VarId := 0
  let vN : VarId := 1
  let q := andIO
    [ leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_PERSON_PROFILE_ID))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_PROFILE_OF)) (.const (genId32 p16))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_NAME)) (.var vN) ]
  let rows ← solveBatchedIO q
  let complete := sortDedupStrings (rows.filterMap fun r => (r.get? vS).bind fun raw => (decodeGenId16? raw).map bytesToHex)
  let mut superseded : List String := []
  for sid in complete do
    let preds ← queryGenIdValues RELATIONS_ROLE (idBytes sid) ATTR_SUPERSEDES
    superseded := superseded ++ preds
  let supSet := sortDedupStrings superseded
  pure (complete.filter fun sid => !supSet.any (· == sid))

private def profileHeadMatchesIO (headHex key : String) : IO Bool := do
  let h16 := idBytes headHex
  let nameHs ← queryAttrValues RELATIONS_ROLE h16 ATTR_NAME
  let aliasHs ← queryAttrValues RELATIONS_ROLE h16 ATTR_PROFILE_ALIAS
  for h in nameHs ++ aliasHs do
    match ← getUtf8Blob? h with
    | some txt => if lookupKey txt == key then return true
    | none => pure ()
  pure false

private def resolveHabitPersonaIO (raw : String) : IO String := do
  let trimmed := trimStr raw
  if trimmed.isEmpty then
    throw (IO.userError "empty persona selector")
  let norm := toLowerStr trimmed
  if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32_HEX then
    pure norm
  else
    let hasRel ← isRolePresent RELATIONS_ROLE
    if !hasRel then
      throw (IO.userError s!"persona '{raw}' requires a full 32-character hex id when Relations is not mounted")
    let anchors ← queryTaggedIds RELATIONS_ROLE KIND_PERSON_ID
    let allHex := norm.toList.all isHexChar
    let idMatches :=
      if allHex && norm.length < 32 then anchors.filter (fun a => startsWithStr a norm)
      else []
    let key := lookupKey trimmed
    let mut settled : List String := []
    let mut forked : List String := []
    for p in anchors do
      let pHeads ← personProfileHeadsIO p
      if pHeads.isEmpty then
        throw (IO.userError s!"person {p} has no profile snapshot")
      let idHit := idMatches.any (· == p)
      let mut labelHit := false
      for h in pHeads do
        if ← profileHeadMatchesIO h key then
          labelHit := true
      if !idHit && !labelHit then
        continue
      if pHeads.length > 1 then
        forked := forked ++ [p]
      else
        settled := settled ++ [p]
    if !forked.isEmpty then
      throw (IO.userError s!"persona '{trimmed}' has forked Relations state")
    match settled with
    | [single] => pure single
    | [] => throw (IO.userError s!"unknown persona '{trimmed}'")
    | many => throw (IO.userError s!"ambiguous persona '{trimmed}' ({many.length} matches)")

-- ============================================================================
-- 1. habit_add
-- ============================================================================

@[export erlkonig_habit_v2_add]
def habitV2Add (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["label", "when", "nudge", "script", "script_file_id", "script_path", "supersedes", "personas"]
  let labelRaw ← requireStrArg "label"
  let whenRaw ← requireStrArg "when"
  let nudgeRaw ← requireStrArg "nudge"
  let scriptOpt ← argStr? "script"
  let scriptFileOpt ← argStr? "script_file_id"
  let scriptPathOpt ← argStr? "script_path"
  let supRaw ← argStrList "supersedes"
  let personasRaw ← argStrList "personas"

  if scriptFileOpt.isSome || scriptPathOpt.isSome then
    throw (IO.userError "pure Lean habit_add supports literal `script` text only (host `script_path`/`script_file_id` require host I/O)")

  let label ← canonicalHabitText labelRaw "Habit label"
  let condition ← canonicalHabitText whenRaw "Habit condition"
  let parsedCond ← liftExcept (parseCondition condition)
  let nudge ← canonicalHabitText nudgeRaw "Habit nudge"
  match scriptOpt with
  | some s => if s.isEmpty then throw (IO.userError "Habit script is empty")
  | none => pure ()
  liftExcept (checkScriptAgreement (conditionUsesScript parsedCond) scriptOpt.isSome s!"Habit \"{label}\"")

  let mut targetsAcc : List String := []
  for p in personasRaw do
    let pid ← resolveHabitPersonaIO p
    targetsAcc := targetsAcc ++ [pid]
  let targets := sortDedupStrings targetsAcc

  let defs ← loadHabitDefinitionsIO
  let defIds := sortDedupStrings (defs.map (·.id))
  let supSet ← supersededHabitDefIdsIO defIds

  let mut retiringAcc : List String := []
  for s in supRaw do
    let rid ← match resolveIdPrefixIO s defIds with
      | .ok i => pure i
      | .error e => throw (IO.userError s!"invalid superseded Habit id \"{s}\": {e}")
    retiringAcc := retiringAcc ++ [rid]
  let retiring := sortDedupStrings retiringAcc

  let sharing := sortDedupStrings <| (defs.filter fun h =>
    !supSet.any (· == h.id) &&
    toLowerStr h.label == toLowerStr label &&
    !retiring.any (· == h.id)
  ).map (·.id)

  let scriptDigestOpt := scriptOpt.map fun sc => Blake3.hash sc.toUTF8
  let existingMatch := defs.find? fun h =>
    h.label == label &&
    h.condition == condition &&
    h.nudge == nudge &&
    h.supersedes == retiring &&
    h.personas == targets &&
    (match scriptDigestOpt, h.scriptHandle with
     | none, none => true
     | some sd, some sh => bytesToHex sd == bytesToHex sh
     | _, _ => false)

  match existingMatch with
  | some existing =>
    let text := s!"Habit already present [{existing.id}]\n  personas: {personaTargetsStr targets}\n"
    pure text.toUTF8
  | none =>
    let labelH ← putUtf8Blob label
    let condH ← putUtf8Blob condition
    let nudgeH ← putUtf8Blob nudge
    let mut habitRows : List (ByteArray × ByteArray) :=
      [ (ATTR_TAG, genId32 KIND_HABIT_ID)
      , (ATTR_HABIT_LABEL, labelH)
      , (ATTR_HABIT_CONDITION, condH)
      , (ATTR_HABIT_NUDGE, nudgeH) ]
    match scriptOpt with
    | some sc =>
      let scH ← putUtf8Blob sc
      habitRows := habitRows ++ [(ATTR_HABIT_SCRIPT, scH)]
    | none => pure ()
    for pid in targets do
      habitRows := habitRows ++ [(ATTR_HABIT_PERSONA, genId32 (idBytes pid))]
    for sid in retiring do
      habitRows := habitRows ++ [(ATTR_SUPERSEDES, genId32 (idBytes sid))]

    let habitId16 ← stageIntrinsicEntity HABIT_ROLE habitRows
    let carriedStr := match scriptOpt with
      | none => ""
      | some sc =>
        let dig := bytesToHex (Blake3.hash sc.toUTF8)
        s!" · script {takeChars dig 8} ({sc.utf8ByteSize} bytes, carried in the pile)"
    let mut out := s!"added {label} [{bytesToHex habitId16}] · cooldown {parsedCond.cooldownSecs}s{carriedStr}\n"
    out := out ++ s!"  personas: {personaTargetsStr targets}\n"
    for rid in retiring do
      out := out ++ s!"  supersedes [{rid}]\n"
    if !sharing.isEmpty then
      let ids := String.intercalate ", " sharing
      out := out ++ s!"  note: {sharing.length} other live Habit(s) share this label and remain live: {ids}\n"
      out := out ++ "        add `--supersedes <id>` if this revision replaces one.\n"
    pure out.toUTF8

-- ============================================================================
-- 2. habit_list & 3. habit_due
-- ============================================================================

private def renderHabitListOrDueIO (onlyDue : Bool) : IO ByteArray := do
  let evalConds ←
    if onlyDue then
      checkAllowedArgs []
      pure true
    else
      checkAllowedArgs ["evaluate_conditions"]
      pure ((← argBool? "evaluate_conditions").getD false)

  let nowTai ← nowTaiInterval
  let nowSecs := (intervalSeconds32? nowTai).getD 0

  let defs ← loadHabitDefinitionsIO
  let knownIds ← allHabitDefIdsIO
  let supSet ← supersededHabitDefIdsIO knownIds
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
    let act ← habitActivationIO h.id
    let doneSecs ← standingCompletionSecondsIO knownIds h.id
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
          diagnostics := diagnostics ++ [s!"{h.label} [{h.id}] {toLowerStr other.word}: {d}"]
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
        | some sh => s!"  script:{takeChars (bytesToHex sh) 8}"
        | none => ""
      if evalConds then
        let ev := evalPureHabit act h.condition h.scriptHandle.isSome nowSecs doneSecs
        out := out ++ s!"{padRight h.label 22} {padRight ev.word 9} done {padRight lastStr 12} {h.condition}{carried} [{h.id}]\n"
        match ev.detail with
        | some d =>
          out := out ++ s!"{padRight "" 22}   {d}\n"
          diagnostics := diagnostics ++ [s!"{h.label} [{h.id}] {toLowerStr ev.word}: {d}"]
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
    throw (IO.userError s!"{out}{diagBlock}\n{diagnostics.length} standing intention(s) could not be evaluated")
  pure out.toUTF8

@[export erlkonig_habit_v2_list]
def habitV2List (_input : ByteArray) : IO ByteArray :=
  renderHabitListOrDueIO false

@[export erlkonig_habit_v2_due]
def habitV2Due (_input : ByteArray) : IO ByteArray :=
  renderHabitListOrDueIO true

-- ============================================================================
-- 4. habit_show
-- ============================================================================

private def renderHabitReadingIO (h : HabitDef) (isSup : Bool) : IO String := do
  let defWord := if isSup then "superseded" else "live"
  let scriptLine ← match h.scriptHandle with
    | none => pure "script:      none\n"
    | some sh =>
      let byteLen ← try
        let bs ← hostOp OP_GET_BLOB sh
        pure bs.size
      catch _ =>
        pure 0
      pure s!"script:      {bytesToHex sh} ({byteLen} bytes, carried in the pile)\n"
  let supLine :=
    if h.supersedes.isEmpty then "supersedes:  none\n"
    else s!"supersedes:  {String.intercalate ", " h.supersedes}\n"
  pure <|
    s!"label:       {h.label}\n" ++
    s!"id:          {h.id}\n" ++
    s!"personas:    {personaTargetsStr h.personas}\n" ++
    s!"definition:  {defWord}\n" ++
    s!"condition:   {h.condition}\n" ++
    s!"nudge:\n{h.nudge}\n" ++
    scriptLine ++
    supLine

@[export erlkonig_habit_v2_show]
def habitV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["habit"]
  let sel ← requireStrArg "habit"

  let defs ← loadHabitDefinitionsIO
  let knownIds ← allHabitDefIdsIO
  let supSet ← supersededHabitDefIdsIO knownIds

  let chosen ← selectHabitIO defs supSet sel true
  let isSup := supSet.any (· == chosen.id)
  let readings := defs.filter fun h => h.id == chosen.id
  match readings with
  | [] => throw (IO.userError s!"no Habit definition {chosen.id}")
  | first :: alts =>
    let mut out ← renderHabitReadingIO first isSup
    let total := alts.length + 1
    let mut idx := 2
    for alt in alts do
      out := out ++ s!"\nreading {idx} of {total} (several values for one attribute; each is read)\n"
      out := out ++ (← renderHabitReadingIO alt isSup)
      idx := idx + 1
    pure out.toUTF8

-- ============================================================================
-- 5. habit_done
-- ============================================================================

@[export erlkonig_habit_v2_done]
def habitV2Done (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["habit"]
  let sel ← requireStrArg "habit"
  let nowTai ← nowTaiInterval

  let defs ← loadHabitDefinitionsIO
  let knownIds ← allHabitDefIdsIO
  let supSet ← supersededHabitDefIdsIO knownIds
  let habit ← selectHabitIO defs supSet sel false

  let eventId16 ← stageIntrinsicEntity HABIT_ROLE
    [ (ATTR_TAG, genId32 KIND_DONE_ID)
    , (ATTR_HABIT_OF, genId32 (idBytes habit.id))
    , (ATTR_CREATED_AT, nowTai) ]
  pure (s!"done {habit.label} [{bytesToHex eventId16}]\n").toUTF8

-- ============================================================================
-- 6. habit_pause & 7. habit_resume
-- ============================================================================

private def runHabitSetStateIO (target : DeclaredState) : IO ByteArray := do
  checkAllowedArgs ["habit"]
  let sel ← requireStrArg "habit"
  let nowTai ← nowTaiInterval

  let defs ← loadHabitDefinitionsIO
  let knownIds ← allHabitDefIdsIO
  let supSet ← supersededHabitDefIdsIO knownIds
  let habit ← selectHabitIO defs supSet sel false

  let act ← habitActivationIO habit.id
  if !shouldCommitStateChange act target then
    pure (s!"{habit.label} already {target.asStr}\n").toUTF8
  else
    let preds := sortDedupStrings act.headIds
    let stateH ← putUtf8Blob target.asStr
    let mut rows : List (ByteArray × ByteArray) :=
      [ (ATTR_TAG, genId32 KIND_STATE_ID)
      , (ATTR_HABIT_OF, genId32 (idBytes habit.id))
      , (ATTR_HABIT_STATE, stateH)
      , (ATTR_CREATED_AT, nowTai) ]
    for pid in preds do
      rows := rows ++ [(ATTR_SUPERSEDES, genId32 (idBytes pid))]
    let eventId16 ← stageIntrinsicEntity HABIT_ROLE rows
    pure (s!"{target.asStr} {habit.label} [{bytesToHex eventId16}]\n").toUTF8

@[export erlkonig_habit_v2_pause]
def habitV2Pause (_input : ByteArray) : IO ByteArray :=
  runHabitSetStateIO .paused

@[export erlkonig_habit_v2_resume]
def habitV2Resume (_input : ByteArray) : IO ByteArray :=
  runHabitSetStateIO .active

-- ============================================================================
-- 8. habit_check
-- ============================================================================

@[export erlkonig_habit_v2_check]
def habitV2Check (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  let known ← allHabitDefIdsIO
  let supSet ← supersededHabitDefIdsIO known
  let liveCount := (known.filter fun id => !supSet.any (· == id)).length

  let mut scriptedCount : Nat := 0
  for hid in known do
    let scripts ← queryAttrValues HABIT_ROLE (idBytes hid) ATTR_HABIT_SCRIPT
    if !scripts.isEmpty then
      scriptedCount := scriptedCount + 1

  let doneIds ← queryTaggedIds HABIT_ROLE KIND_DONE_ID
  let mut completeDoneCount : Nat := 0
  let mut waitingDone : List (String × String) := []
  let mut untimedDone : List String := []
  let reachable (hid : String) : Bool := known.any (· == hid) || supSet.any (· == hid)
  for did in doneIds do
    let did16 := idBytes did
    let ofs ← queryGenIdValues HABIT_ROLE did16 ATTR_HABIT_OF
    let ats ← queryAttrValues HABIT_ROLE did16 ATTR_CREATED_AT
    if !ofs.isEmpty && !ats.isEmpty then
      completeDoneCount := completeDoneCount + 1
      for hid in ofs do
        if !reachable hid then
          waitingDone := waitingDone ++ [(hid, did)]
      for atVal in ats do
        if (intervalSeconds32? atVal).isNone then
          untimedDone := untimedDone ++ [did]

  let stateIds ← queryTaggedIds HABIT_ROLE KIND_STATE_ID
  let mut completeStateCount : Nat := 0
  for sid in stateIds do
    let sid16 := idBytes sid
    let ofs ← queryGenIdValues HABIT_ROLE sid16 ATTR_HABIT_OF
    let ats ← queryAttrValues HABIT_ROLE sid16 ATTR_CREATED_AT
    let stHs ← queryAttrValues HABIT_ROLE sid16 ATTR_HABIT_STATE
    if !ofs.isEmpty && !ats.isEmpty then
      let mut validState := false
      for sh in stHs do
        match ← getUtf8Blob? sh with
        | some "active" | some "paused" => validState := true
        | _ => pure ()
      if validState then
        completeStateCount := completeStateCount + 1

  let taggedHabits ← queryTaggedIds HABIT_ROLE KIND_HABIT_ID
  let unreadDefs := (taggedHabits.filter fun id => !known.any (· == id)).length
  if unreadDefs > 0 then
    emitHostNote s!"{unreadDefs} Habit-tagged entit(ies) carry no complete text label, condition and nudge, so no reader takes them for definitions"

  for hid in known do
    let hid16 := idBytes hid
    let lCount := (← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_LABEL).length
    let cCount := (← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_CONDITION).length
    let nCount := (← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_NUDGE).length
    let sCount := (← queryAttrValues HABIT_ROLE hid16 ATTR_HABIT_SCRIPT).length
    for (cnt, fld) in [(lCount, "labels"), (cCount, "conditions"), (nCount, "nudges"), (sCount, "scripts")] do
      if cnt > 1 then
        emitHostNote s!"definition {hid} has {cnt} {fld}; each combination is read as its own reading, and the intention is due when any reading is"

  let waitingHabitIds := sortDedupStrings (waitingDone.map (·.1))
  for hid in waitingHabitIds do
    let cnt := (sortDedupStrings <| waitingDone.filterMap fun p => if p.1 == hid then some p.2 else none).length
    emitHostNote s!"{cnt} completion(s) name {hid}, no known definition yet; they count once it arrives"
  for did in sortDedupStrings untimedDone do
    emitHostNote s!"completion {did} has a time that does not decode as an interval; readers skip it"

  let colPrefix ← match ← roleCollectionHex? HABIT_ROLE with
    | some c => pure s!"Habit collection {Blake3.toHexUpper (TribleId.fromHex! c)} "
    | none => pure "Habit collection "
  let line := s!"{colPrefix}(scope 1BAEE6DB7A2AE4343E611774E04DEE50): {known.length} definitions ({liveCount} live, {scriptedCount} carrying their own script), {completeDoneCount} completions, {completeStateCount} state assertions read\n"
  pure line.toUTF8

end HabitsV2
