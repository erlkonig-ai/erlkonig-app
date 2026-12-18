import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Full 10/10 Zero-JSON `Goals` Faculty (ABI v2 `HostBytes` + Lean Atreides WCOJ + `TribleId`)

Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
Migrates ALL 10/10 Goals MCP tools (`goals_list`, `goals_resolve`,
`goals_priorities`, `goals_show`, `goals_add`, `goals_move`, `goals_tag`,
`goals_note`, `goals_prioritize`, `goals_deprioritize`) onto zero-JSON ABI v2
(`HostBytes`):

- Reads run through proved Lean `Atreides` WCOJ (`solveBatchedIO`, `andIO`,
  `leafPattern`, `leafLww`) over frozen `FactArchive` + maintained `LwwQuery`
  (honouring Astra `46f74600` lagging register visibility).
- Blobs are read lazily on demand strictly from fact-projected handles (`OP_GET_BLOB`).
- All 6 anchored Compass attributes (`tag`, `status_of`, `status`, `mention`,
  `priority_of`, `over`) are derived directly via `TribleId.anchoredAttrIdHex`.
- Optional `Relations` persona and `@mention` resolution runs over `RELATIONS_ROLE`
  when routed and authorized (`isRolePresent`).
- Writes stage directly into one `Fragment` via `putUtf8Blob`,
  `stageIntrinsicEntity`, and `stageRootedFacts` (zero `$alias`).
- Byte-for-byte output and intrinsic-ID parity with built-in Rust `Goals`.
-/

namespace GoalsV2

-- ============================================================================
-- Role & Schema Attribute Constants (All Anchored Attrs Derived via TribleId)
-- ============================================================================

def GOALS_ROLE        : ByteArray := idBytes "b9566cf892c55ccb0e58411e1b18cd7f"
def RELATIONS_ROLE    : ByteArray := idBytes "a36ab53b3f9b4d52ac6bd473c1f8c4f1"

def ATTR_META_TAG     : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_META_NAME    : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_META_CREATED : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_SUPERSEDES   : ByteArray := idBytes "ea5308c6296520a185de4e5019f779fb"

def KIND_GOAL_ID       : ByteArray := idBytes "83476541420f46402a6a9911f46fba3b"
def KIND_STATUS_ID     : ByteArray := idBytes "89602b3277495f4e214d4a417c8cf260"
def KIND_NOTE_ID       : ByteArray := idBytes "d4e49a6f02a14e66b62076ae4c01715f"
def KIND_PRIORITIZE_ID : ByteArray := idBytes "6907a81922da6df79966616ea60dec70"
def KIND_DEPRIORITIZE_ID : ByteArray := idBytes "86c4621538fb0e30cd63bb7a3b847e8b"
def KIND_PRIORITY_ID   : ByteArray := idBytes "8ff1aef220e2451f1f5fc90c5306f57d"

-- Pinned (`unsafe as`) Compass attributes
def ATTR_TITLE     : ByteArray := idBytes "ee18cec15c18438a2fab670e2e46e00c"
def ATTR_PARENT    : ByteArray := idBytes "9d2b6ebda67e9bb6be6215959d182041"
def ATTR_TASK      : ByteArray := idBytes "c1eaaa039da7f486e4a54cc87d42e72c"
def ATTR_BY        : ByteArray := idBytes "34718cdc13d0e3d8750db58105390ab3"
def ATTR_NOTE      : ByteArray := idBytes "47351df00b3dda96cb305157cd53d781"
def ATTR_REFERENCE : ByteArray := idBytes "fd59b704d0f1d06af14102adcb5f6ff0"

-- Anchored Compass attributes — derived natively in pure Lean via `TribleId`!
def ATTR_GOAL_TAG : ByteArray :=
  TribleId.anchoredAttrIdHex "5FF4941DCC3F6C35E9B3FD57216F69ED" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_STATUS_OF : ByteArray :=
  TribleId.anchoredAttrIdHex "9EB26577A63788E805B2C2F7792EF307" TribleId.ENCODING_GENID
def ATTR_STATUS : ByteArray :=
  TribleId.anchoredAttrIdHex "61C44E0F8A73443ED592A713151E99A4" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_MENTION : ByteArray :=
  TribleId.anchoredAttrIdHex "8D328575788173EDF8D4CA9373B5BB6F" TribleId.ENCODING_GENID
def ATTR_PRIORITY_OF : ByteArray :=
  TribleId.anchoredAttrIdHex "EE948F80ADFC868B199CB08CD5CABB8E" TribleId.ENCODING_GENID
def ATTR_OVER : ByteArray :=
  TribleId.anchoredAttrIdHex "BB7B76202D661BC6B637F220DAA4CD55" TribleId.ENCODING_GENID

-- Relations schema constants (for optional persona & @mention resolution)
def KIND_PERSON_ID           : ByteArray := idBytes "d8adde47121f4e7868017463ec860726"
def KIND_GROUP_ID            : ByteArray := idBytes "2cee877c6c996ce66b4572ce8863df04"
def KIND_PERSON_PROFILE_ID   : ByteArray := idBytes "beff639d71f2af70bc01e0dbe99c0304"
def KIND_PERSON_LIFECYCLE_ID : ByteArray := idBytes "717dced8539a871037affc7893f6ff9f"
def KIND_GROUP_SNAPSHOT_ID   : ByteArray := idBytes "a42e379e89d2f3a52eea7a40771b51bf"
def ATTR_PROFILE_OF          : ByteArray := idBytes "6bb0306aa13b62f7e5490aeb255430e3"
def ATTR_PROFILE_ALIAS       : ByteArray := idBytes "8663728605f1212e3b454d0e7f09fb76"
def ATTR_GROUP_SNAPSHOT_OF   : ByteArray := idBytes "d944552b560826095bceafdaace6df66"
def ATTR_LIFECYCLE_OF        : ByteArray := idBytes "36e4966da6704aa84c44a3e4e8deb70f"
def ATTR_LIFECYCLE_RETIRED   : ByteArray := idBytes "639bd621c86b6b6c39f08d6e97026988"

def ZEROS32_HEX : String := "00000000000000000000000000000000"
def TAI_ZERO_HEX : String := "80000000000000000000000000000000"
def defaultStatuses : List String := ["todo", "doing", "blocked", "done"]

-- ============================================================================
-- Pure Helpers & Machine-Checked Domain Invariants (Zero `sorry`)
-- ============================================================================

def isHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

def isAsciiAlnum (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'z') || ('A' ≤ c && c ≤ 'Z')

def isAsciiAlnumOrUnderscore (c : Char) : Bool :=
  isAsciiAlnum c || c == '_'

def isWordAlnum (c : Char) : Bool :=
  isAsciiAlnum c || c.val.toNat ≥ 128

def isMentionBodyChar (c : Char) : Bool :=
  isAsciiAlnum c || c == '_' || c == '.' || c == '-'

def isMentionTrailChar (c : Char) : Bool :=
  c == '_' || c == '.' || c == '-'

def hasNul (s : String) : Bool :=
  s.toList.any (fun c => c.val.toNat == 0)

def toUpperStr (s : String) : String :=
  charsToStr (s.toList.map fun c =>
    if 'a' ≤ c && c ≤ 'z' then Char.ofNat (c.toNat - 32) else c)

def startsWithStr (s pfx : String) : Bool :=
  let sc := s.toList
  let pc := pfx.toList
  pc.length ≤ sc.length && sc.take pc.length == pc

def lookupKey (s : String) : String :=
  toLowerStr (trimStr s)

private def sortBy {α : Type} (le : α → α → Bool) (xs : List α) : List α :=
  let rec insert (x : α) : List α → List α
    | [] => [x]
    | y :: ys => if le x y then x :: y :: ys else y :: insert x ys
  xs.foldl (fun acc x => insert x acc) []

private def dedupSorted {α : Type} [BEq α] : List α → List α
  | [] => []
  | [x] => [x]
  | x :: y :: rest => if x == y then dedupSorted (y :: rest) else x :: dedupSorted (y :: rest)

def sortDedupStrings (xs : List String) : List String :=
  dedupSorted (sortBy (fun a b => decide (a ≤ b)) xs)

def splitAtChar (sep : Char) (cs : List Char) : Option (List Char × List Char) :=
  let rec go (xs acc : List Char) : Option (List Char × List Char) :=
    match xs with
    | [] => none
    | c :: rest =>
      if c == sep then some (acc.reverse, rest)
      else go rest (c :: acc)
  go cs []

def rustLines (s : String) : List String :=
  let rec go (cs cur : List Char) (acc : List String) : List String :=
    match cs with
    | [] =>
      if cur.isEmpty then acc.reverse
      else (charsToStr cur.reverse :: acc).reverse
    | '\r' :: '\n' :: rest => go rest [] (charsToStr cur.reverse :: acc)
    | '\n' :: rest => go rest [] (charsToStr cur.reverse :: acc)
    | c :: rest => go rest (c :: cur) acc
  go s.toList [] []

def repeatTwoSpaces : Nat → String
  | 0 => ""
  | n + 1 => "  " ++ repeatTwoSpaces n

def reachesFrom (edges : List (String × String)) (starts : List String) (target : String) : Bool :=
  let rec go (fuel : Nat) (queue visited : List String) : Bool :=
    match fuel, queue with
    | 0, _ => false
    | _, [] => false
    | fuel + 1, cur :: rest =>
      let nexts := edges.filterMap fun p => if p.1 == cur then some p.2 else none
      if nexts.any (· == target) then true
      else
        let fresh := nexts.filter fun n => !visited.any (· == n) && !rest.any (· == n)
        go fuel (rest ++ fresh) (cur :: visited)
  go (edges.length + starts.length + 2) starts []

def maximalHeads (candidates : List String) (supEdges : List (String × String)) : List String :=
  let superseded := supEdges.filterMap fun (src, dst) =>
    if candidates.any (· == src) && candidates.any (· == dst) then some dst else none
  candidates.filter fun c => !superseded.any (· == c)

def validateNoNul (label : String) : List String → Except String Unit
  | [] => .ok ()
  | x :: xs =>
    if hasNul x then .error s!"{label} contains a NUL byte: {x}"
    else validateNoNul label xs

def canonicalStatus (s : String) : Except String String :=
  let v := toLowerStr (trimStr s)
  if hasNul v then .error s!"status contains a NUL byte: {v}"
  else .ok v

def canonicalTags (xs : List String) : Except String (List String) := do
  let trimmed := xs.map trimStr
  validateNoNul "tag" trimmed
  pure (sortDedupStrings trimmed)

def partitionTags (existing requested : List String) : List String × List String :=
  let held := requested.filter (fun t => existing.any (· == t))
  let added := requested.filter (fun t => !existing.any (· == t))
  (added, held)

def checkNotSelfPriority (higher lower : String) : Except String Unit :=
  if higher == lower then .error "cannot prioritize a goal over itself"
  else .ok ()

def statusEventRows (goalId16 statusH32 created32 : ByteArray) (byId16 : Option ByteArray) :
    List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_STATUS_ID)
  , (ATTR_STATUS_OF, genId32 goalId16)
  , (ATTR_STATUS, statusH32)
  , (ATTR_META_CREATED, created32) ] ++
  match byId16 with
  | some bid => [(ATTR_BY, genId32 bid)]
  | none => []

def noteEntityRows (goalId16 bodyH32 created32 : ByteArray) (byId16 : Option ByteArray)
    (tagHandles refHandles supId16s : List ByteArray) : List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_NOTE_ID)
  , (ATTR_TASK, genId32 goalId16)
  , (ATTR_NOTE, bodyH32)
  , (ATTR_META_CREATED, created32) ] ++
  (match byId16 with | some bid => [(ATTR_BY, genId32 bid)] | none => []) ++
  tagHandles.map (fun h => (ATTR_GOAL_TAG, h)) ++
  refHandles.map (fun h => (ATTR_REFERENCE, h)) ++
  supId16s.map (fun sid => (ATTR_SUPERSEDES, genId32 sid))

def extractInlineReferences (text : String) : List (String × String) :=
  let rec go (fuel : Nat) (cs : List Char) (acc : List (String × String)) : List (String × String) :=
    match fuel, cs with
    | 0, _ => acc
    | _, [] => acc
    | fuel + 1, ']' :: '(' :: rest =>
      match splitAtChar ')' rest with
      | none => acc
      | some (link, after) =>
        let acc1 :=
          match splitAtChar ':' link with
          | some (facCs, valCs) =>
            let hexCs := valCs.takeWhile isHexChar
            if hexCs.length ≥ 4 && !facCs.isEmpty && facCs.all isAsciiAlnumOrUnderscore then
              (charsToStr facCs, charsToStr hexCs) :: acc
            else acc
          | none => acc
        go fuel after acc1
    | fuel + 1, _ :: tail => go fuel tail acc
  let cs := text.toList
  dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1) else decide (a.2 ≤ b.2)
  ) (go (cs.length + 1) cs [])

def extractReferenceValues (text : String) : List String :=
  sortDedupStrings <| (extractInlineReferences text).map fun (fac, hx) => fac ++ ":" ++ hx

def mentionLabels (text : String) : List String :=
  let rec go (fuel : Nat) (prev : Option Char) (cs : List Char) (acc : List String) : List String :=
    match fuel, cs with
    | 0, _ => acc
    | _, [] => acc
    | fuel + 1, ch :: rest =>
      let prevAlnum := match prev with | some p => isWordAlnum p | none => false
      let acc' :=
        if ch == '@' && !prevAlnum then
          let rawCs := rest.takeWhile isMentionBodyChar
          let trimmedCs := (rawCs.reverse.dropWhile isMentionTrailChar).reverse
          if trimmedCs.isEmpty then acc
          else
            let label := charsToStr trimmedCs
            let key := lookupKey label
            if acc.any (fun seen => lookupKey seen == key) then acc
            else acc ++ [label]
        else acc
      go fuel (some ch) rest acc'
  let cs := text.toList
  go (cs.length + 1) none cs []

structure GoalRow where
  id : String
  status : String
  title : String
  tags : List String
  sortKey : String
  noteCount : Nat
  parents : List String
  deriving BEq, Repr

structure FilterSpec where
  statusFilter : List String
  tagFilter : List String
  showDone : Bool
  deriving Repr

def matchesFilter (spec : FilterSpec) (row : GoalRow) : Bool :=
  let statusOk :=
    if spec.statusFilter.isEmpty then
      spec.showDone || row.status != "done"
    else
      spec.statusFilter.any (fun s => s == row.status)
  let tagOk :=
    if spec.tagFilter.isEmpty then true
    else spec.tagFilter.any (fun t => row.tags.any (fun rt => rt == t))
  statusOk && tagOk

def filterRows (spec : FilterSpec) : List GoalRow → List GoalRow
  | [] => []
  | r :: rs => if matchesFilter spec r then r :: filterRows spec rs else filterRows spec rs

-- Compile-time proofs (zero `sorry`)
theorem defaultStatuses_order :
    defaultStatuses = ["todo", "doing", "blocked", "done"] := rfl

theorem filterRows_sound (spec : FilterSpec) :
    ∀ (xs : List GoalRow) (r : GoalRow),
      r ∈ filterRows spec xs → matchesFilter spec r = true
  | [], _, h => by cases h
  | x :: xs, r, h => by
    unfold filterRows at h
    cases hm : matchesFilter spec x with
    | false =>
      rw [hm] at h
      exact filterRows_sound spec xs r h
    | true =>
      rw [hm] at h
      cases h with
      | head => exact hm
      | tail _ htail => exact filterRows_sound spec xs r htail

theorem validateNoNul_sound (label : String) :
    ∀ (xs : List String), validateNoNul label xs = .ok () → ∀ x, x ∈ xs → hasNul x = false
  | [], _, _, hmem => by cases hmem
  | y :: ys, hok, x, hmem => by
    unfold validateNoNul at hok
    cases hn : hasNul y with
    | true => rw [hn] at hok; cases hok
    | false =>
      rw [hn] at hok
      cases hmem with
      | head => exact hn
      | tail _ ht => exact validateNoNul_sound label ys hok x ht

theorem partitionTags_disjoint (existing requested : List String) (t : String) :
    t ∈ (partitionTags existing requested).1 →
    t ∈ (partitionTags existing requested).2 →
    False := by
  unfold partitionTags
  simp only [List.mem_filter]
  intro ⟨_, hnot⟩ ⟨_, hhas⟩
  rw [hhas] at hnot
  cases hnot

theorem checkNotSelfPriority_refuses_self (g : String) :
    checkNotSelfPriority g g = .error "cannot prioritize a goal over itself" := by
  simp [checkNotSelfPriority]

theorem statusEventRows_none_len (g s c : ByteArray) :
    (statusEventRows g s c none).length = 4 := rfl

theorem noteEntityRows_none_len (g b c : ByteArray) (ts rs ss : List ByteArray) :
    (noteEntityRows g b c none ts rs ss).length = 4 + ts.length + rs.length + ss.length := by
  simp [noteEntityRows]
  omega

theorem mentionLabels_skips_email_and_dedups :
    mentionLabels "ping @Ada. and @ada, not ada@example.org, plus @liora-astra!" =
      ["Ada", "liora-astra"] := by decide

-- ============================================================================
-- Native Atreides WCOJ Queries over Frozen `FactArchive` + `LwwQuery`
-- ============================================================================

private def lowerHexOfInterval? (raw32 : ByteArray) : Option String :=
  if isValidTaiInterval32 raw32 then some (bytesToHex (sliceBytes raw32 0 16))
  else none

private def maxOptPair (a b : Option String × String) : Option String × String :=
  match a.1, b.1 with
  | none, some _ => b
  | some _, none => a
  | some ta, some tb =>
    if ta != tb then (if ta < tb then b else a)
    else if a.2 ≤ b.2 then b else a
  | none, none => if a.2 ≤ b.2 then b else a

private def queryIdsByTag (role16 kind16 : ByteArray) : IO (List String) := do
  let vE : VarId := 0
  let q := leafPattern role16 (.var vE) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind16))
  let rows ← solveBatchedIO q
  let ids := rows.filterMap fun row =>
    match row.get? vE with
    | some raw => (decodeGenId16? raw).map bytesToHex
    | none => none
  pure (sortDedupStrings ids)

private def queryGenIdValues (role16 entity16 attr16 : ByteArray) : IO (List String) := do
  let vO : VarId := 0
  let q := leafPattern role16 (.const (genId32 entity16)) (.const (genId32 attr16)) (.var vO)
  let rows ← solveBatchedIO q
  let ids := rows.filterMap fun row =>
    match row.get? vO with
    | some raw => (decodeGenId16? raw).map bytesToHex
    | none => none
  pure (sortDedupStrings ids)

private def queryUtf8Values (role16 entity16 attr16 : ByteArray) : IO (List String) := do
  let vH : VarId := 0
  let q := leafPattern role16 (.const (genId32 entity16)) (.const (genId32 attr16)) (.var vH)
  let rows ← solveBatchedIO q
  let mut out : List String := []
  for row in rows do
    match row.get? vH with
    | some h32 =>
      match ← getUtf8Blob? h32 with
      | some s => out := s :: out
      | none => pure ()
    | none => pure ()
  pure (sortDedupStrings out)

private def queryRaw32Values (role16 entity16 attr16 : ByteArray) : IO (List ByteArray) := do
  let vV : VarId := 0
  let q := leafPattern role16 (.const (genId32 entity16)) (.const (genId32 attr16)) (.var vV)
  let rows ← solveBatchedIO q
  pure (rows.filterMap fun row => row.get? vV)

private def queryPairsGenId (role16 attr16 : ByteArray) : IO (List (String × String)) := do
  let vE : VarId := 0
  let vO : VarId := 1
  let q := leafPattern role16 (.var vE) (.const (genId32 attr16)) (.var vO)
  let rows ← solveBatchedIO q
  let pairs := rows.filterMap fun row =>
    match row.get? vE, row.get? vO with
    | some e32, some o32 =>
      match decodeGenId16? e32, decodeGenId16? o32 with
      | some e16, some o16 => some (bytesToHex e16, bytesToHex o16)
      | _, _ => none
    | _, _ => none
  pure <| dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1) else decide (a.2 ≤ b.2)
  ) pairs

private def resolveIdPrefix (rawPrefix : String) (ids : List String) : IO String := do
  let norm := toLowerStr (trimStr rawPrefix)
  if norm.isEmpty then
    throw (IO.userError "id prefix must not be empty")
  if !norm.toList.all isHexChar then
    throw (IO.userError s!"invalid id prefix '{trimStr rawPrefix}'")
  let found := ids.filter (fun id => startsWithStr id norm)
  match found with
  | [single] => pure single
  | [] => throw (IO.userError s!"no goal matches '{trimStr rawPrefix}'")
  | many => throw (IO.userError s!"prefix '{trimStr rawPrefix}' matches {many.length} goals")

private def resolveNoteId (rawInput : String) (noteIds : List String) : IO String := do
  let trimmed := toLowerStr (trimStr rawInput)
  if trimmed.length != 32 then
    throw (IO.userError s!"supersedes requires a full 32-char note id: '{trimStr rawInput}'")
  if !(trimmed.toList.all isHexChar && trimmed != ZEROS32_HEX) then
    throw (IO.userError s!"invalid note id '{trimStr rawInput}'")
  if !noteIds.any (· == trimmed) then
    throw (IO.userError s!"supersedes target is not an existing note: '{trimStr rawInput}'")
  pure trimmed

/-- Resolve the current status of `goalIdHex` strictly via maintained `LwwQuery`
    (Astra `46f74600`: facts ahead of the status register never surface unseen winners). -/
private def resolveGoalStatusLww (goalIdHex : String) : IO (Option (String × Option String)) := do
  let goal16 := idBytes goalIdHex
  let vEv : VarId := 0
  let vSt : VarId := 1
  let vAt : VarId := 2
  let q := andIO
    [ leafLww GOALS_ROLE ATTR_STATUS_OF ATTR_META_CREATED vEv
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_STATUS_ID))
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_STATUS_OF)) (.const (genId32 goal16))
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_STATUS)) (.var vSt)
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_META_CREATED)) (.var vAt) ]
  let rows ← solveBatchedIO q
  if rows.isEmpty then
    pure none
  else
    let mut best : Option (Option String × ByteArray) := none
    for row in rows do
      match row.get? vSt, row.get? vAt with
      | some stH, some atRaw =>
        let loOpt := lowerHexOfInterval? atRaw
        let stHex := bytesToHex stH
        best := match best with
          | none => some (loOpt, stH)
          | some (bLo, bH) =>
            let bHex := bytesToHex bH
            let pick := maxOptPair (bLo, bHex) (loOpt, stHex)
            if pick == (loOpt, stHex) && pick != (bLo, bHex) then some (loOpt, stH)
            else some (bLo, bH)
      | _, _ => pure ()
    match best with
    | none => pure none
    | some (loOpt, h32) =>
      let word := (← getUtf8Blob? h32).getD (bytesToHex h32)
      pure (some (word, loOpt))

-- ============================================================================
-- Priority Snapshot State, Cycle Detection, and Topological Tiers (WCOJ)
-- ============================================================================

structure PrioritySnapshotState where
  currentPerGoal : List (String × List String)
  overEdges      : List (String × String)
  snapGoalPairs  : List (String × String × Option String)
  parentEdges    : List (String × String)

private def loadPriorityState (goalIds : List String) : IO PrioritySnapshotState := do
  let snapIds ← queryIdsByTag GOALS_ROLE KIND_PRIORITY_ID
  let mut snapGoalPairs : List (String × String × Option String) := []
  let mut overEdges : List (String × String) := []
  for sid in snapIds do
    let sid16 := idBytes sid
    let times ← queryRaw32Values GOALS_ROLE sid16 ATTR_META_CREATED
    if !times.isEmpty then
      let gs ← queryGenIdValues GOALS_ROLE sid16 ATTR_PRIORITY_OF
      let maxLo := (times.filterMap lowerHexOfInterval?).foldl (fun acc lo =>
        match acc with
        | none => some lo
        | some b => if b < lo then some lo else some b
      ) none
      for g in gs do
        snapGoalPairs := snapGoalPairs ++ [(sid, g, maxLo)]
    let lows ← queryGenIdValues GOALS_ROLE sid16 ATTR_OVER
    for l in lows do
      overEdges := overEdges ++ [(sid, l)]
  let goalsWithSnaps := sortDedupStrings (snapGoalPairs.map fun p => p.2.1)
  let currentPerGoal : List (String × List String) := goalsWithSnaps.map fun g =>
    let cands := snapGoalPairs.filter fun p => p.2.1 == g
    let best := cands.foldl (fun acc c =>
      match acc with
      | none => some c
      | some b =>
        let bk := (b.2.2, b.1)
        let ck := (c.2.2, c.1)
        if maxOptPair bk ck == ck && bk != ck then some c else some b
    ) none
    match best with
    | none => (g, [])
    | some b => (g, [b.1])
  let rawParents ← queryPairsGenId GOALS_ROLE ATTR_PARENT
  let parentEdges := rawParents.filter fun (child, parent) =>
    goalIds.any (· == child) && goalIds.any (· == parent)
  pure { currentPerGoal, overEdges, snapGoalPairs, parentEdges }

private def lookupCurrentSnaps (cur : List (String × List String)) (g : String) : List String :=
  match cur.find? (fun p => p.1 == g) with
  | some p => p.2
  | none => []

private def computeExplicitAndAllPriorityEdges (st : PrioritySnapshotState) :
    List (String × String) × List (String × String) × List String :=
  let goalsOf (sid : String) : List String :=
    sortDedupStrings <| st.snapGoalPairs.filterMap fun p => if p.1 == sid then some p.2.1 else none
  let explicitEdges := dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1) else decide (a.2 ≤ b.2)
  ) <| st.currentPerGoal.flatMap fun (g, snaps) =>
    snaps.flatMap fun snap =>
      let lowers := st.overEdges.filterMap fun p => if p.1 == snap then some p.2 else none
      lowers.flatMap fun lowerSnap =>
        (goalsOf lowerSnap).filterMap fun lg =>
          if lg == g then none
          else
            let lcur := lookupCurrentSnaps st.currentPerGoal lg
            let holds :=
              if lcur.isEmpty then true
              else if lcur.any (· == lowerSnap) then true
              else !reachesFrom st.overEdges lcur snap
            if holds then some (g, lg) else none
  let allEdges := dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1) else decide (a.2 ≤ b.2)
  ) (explicitEdges ++ st.parentEdges)
  let uniqueSnaps := sortDedupStrings (st.snapGoalPairs.map fun p => p.1)
  let selfCycleNotes := uniqueSnaps.filterMap fun sid =>
    if reachesFrom st.overEdges [sid] sid then
      some s!"priority snapshot {sid} ranks over itself through a cycle no intrinsic writer builds; its links are read as written"
    else none
  let multiGoalNotes := uniqueSnaps.filterMap fun sid =>
    let gs := goalsOf sid
    if gs.length > 1 then
      some s!"priority snapshot {sid} is a priority of {gs.length} goals ({String.intercalate ", " gs}); it is read for each"
    else none
  (explicitEdges, allEdges, selfCycleNotes ++ multiGoalNotes)

private def priorityEdgesAfter
    (st : PrioritySnapshotState)
    (allParentPairs : List (String × String))
    (higherId : String)
    (lowers : List String) : List (String × String) :=
  let s2g0 := st.snapGoalPairs.map fun p => (p.1, p.2.1)
  let (cur1, s2g1, ranked) := lowers.foldl
    (fun (acc : List (String × List String) × List (String × String) × List String) l =>
      let (c, s2g, r) := acc
      let existing := lookupCurrentSnaps c l
      if !existing.isEmpty then (c, s2g, r ++ existing)
      else
        let bot := s!"__hyp_bot_{l}"
        let c' := (l, [bot]) :: c.filter (fun p => p.1 != l)
        (c', (bot, l) :: s2g, bot :: r)
    ) (st.currentPerGoal, s2g0, [])
  let newSnap := s!"__hyp_new_{higherId}"
  let cur2 := (higherId, [newSnap]) :: cur1.filter (fun p => p.1 != higherId)
  let s2g2 := (newSnap, higherId) :: s2g1
  let over2 := (sortDedupStrings ranked).map (fun r => (newSnap, r)) ++ st.overEdges
  let goalsOf (sid : String) : List String :=
    sortDedupStrings <| s2g2.filterMap fun p => if p.1 == sid then some p.2 else none
  let explicitEdges := cur2.flatMap fun (g, snaps) =>
    snaps.flatMap fun snap =>
      let ls := over2.filterMap fun p => if p.1 == snap then some p.2 else none
      ls.flatMap fun lowerSnap =>
        (goalsOf lowerSnap).filterMap fun lg =>
          if lg == g then none
          else
            let lcur := lookupCurrentSnaps cur2 lg
            let holds :=
              if lcur.isEmpty then true
              else if lcur.any (· == lowerSnap) then true
              else !reachesFrom over2 lcur snap
            if holds then some (g, lg) else none
  let childEdges := allParentPairs.filter fun (c, p) => c != p
  dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1) else decide (a.2 ≤ b.2)
  ) (explicitEdges ++ childEdges)

private def computePriorityTiers
    (goalIds : List String)
    (edges : List (String × String)) : List (String × Nat) × List String :=
  let validEdges := edges.filter fun (h, l) =>
    goalIds.any (· == h) && goalIds.any (· == l)
  let rec loop (fuel : Nat) (rank : Nat) (remaining : List String) (acc : List (String × Nat)) :
      List (String × Nat) × List String :=
    match fuel with
    | 0 => (acc ++ remaining.map (fun g => (g, rank)), remaining)
    | fuel + 1 =>
      if remaining.isEmpty then (acc, [])
      else
        let frontier := remaining.filter fun g =>
          !validEdges.any fun (h, l) => l == g && remaining.any (· == h)
        if frontier.isEmpty then
          (acc ++ remaining.map (fun g => (g, rank)), remaining)
        else
          let nextRem := remaining.filter fun g => !frontier.any (· == g)
          loop fuel (rank + 1) nextRem (acc ++ frontier.map (fun g => (g, rank)))
  loop (goalIds.length + 1) 0 (sortDedupStrings goalIds) []

private def lookupRank (ranks : List (String × Nat)) (id : String) : Nat :=
  match ranks.find? (fun p => p.1 == id) with
  | some p => p.2
  | none => 1000000000

private def orderColumnRows (rows : List GoalRow) (ranks : List (String × Nat)) : List (GoalRow × Nat) :=
  let colIds := rows.map (·.id)
  let findRow (id : String) : Option GoalRow := rows.find? (fun r => r.id == id)
  let firstVisibleParent (r : GoalRow) : Option String :=
    r.parents.find? (fun p => colIds.any (· == p))
  let beforeId (a b : String) : Bool :=
    let ra := lookupRank ranks a
    let rb := lookupRank ranks b
    if ra != rb then decide (ra < rb)
    else
      let ka := (findRow a).map (·.sortKey) |>.getD TAI_ZERO_HEX
      let kb := (findRow b).map (·.sortKey) |>.getD TAI_ZERO_HEX
      if ka != kb then decide (kb < ka)
      else decide (a ≤ b)
  let roots := sortBy beforeId <| rows.filterMap fun r =>
    if (firstVisibleParent r).isNone then some r.id else none
  let childrenOf (pid : String) : List String :=
    sortBy beforeId <| rows.filterMap fun r =>
      if firstVisibleParent r == some pid then some r.id else none
  let rec walk (fuel : Nat) (id : String) (depth : Nat) (visited : List String) :
      List (GoalRow × Nat) × List String :=
    match fuel with
    | 0 => ([], visited)
    | fuel + 1 =>
      if visited.any (· == id) then ([], visited)
      else
        match findRow id with
        | none => ([], visited)
        | some row =>
          let vis1 := id :: visited
          let kids := childrenOf id
          let (kidOut, vis2) := kids.foldl (fun (accOut, accVis) kid =>
            let (kOut, kVis) := walk fuel kid (depth + 1) accVis
            (accOut ++ kOut, kVis)
          ) ([], vis1)
          ((row, depth) :: kidOut, vis2)
  let fuel := rows.length + 2
  let (ordered1, vis1) := roots.foldl (fun (accOut, accVis) root =>
    let (rOut, rVis) := walk fuel root 0 accVis
    (accOut ++ rOut, rVis)
  ) ([], [])
  let remaining := sortDedupStrings colIds
  let (ordered2, _) := remaining.foldl (fun (accOut, accVis) id =>
    if accVis.any (· == id) then (accOut, accVis)
    else
      let (rOut, rVis) := walk fuel id 0 accVis
      (accOut ++ rOut, rVis)
  ) (ordered1, vis1)
  ordered2

private def formatRow (row : GoalRow) (depth : Nat) : String :=
  let indent := repeatTwoSpaces depth
  let tagSuffix :=
    if row.tags.isEmpty then ""
    else " " ++ String.intercalate " " (row.tags.map fun t => "#" ++ t)
  let noteSuffix :=
    if row.noteCount == 0 then ""
    else if row.noteCount == 1 then " (1 note)"
    else s!" ({row.noteCount} notes)"
  s!"{indent}- [{row.id}] {row.title}{tagSuffix}{noteSuffix}\n"

-- ============================================================================
-- Optional Relations Persona & @mention Resolution (WCOJ over RELATIONS_ROLE)
-- ============================================================================

private def relationsProfileHeads (personHex : String) (supEdges : List (String × String)) : IO (List String) := do
  let p16 := idBytes personHex
  let vS : VarId := 0
  let vN : VarId := 1
  let q := andIO
    [ leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_PERSON_PROFILE_ID))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_PROFILE_OF)) (.const (genId32 p16))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_META_NAME)) (.var vN) ]
  let rows ← solveBatchedIO q
  let ids := sortDedupStrings <| rows.filterMap fun r => (r.get? vS).bind (fun b => (decodeGenId16? b).map bytesToHex)
  pure (maximalHeads ids supEdges)

private def relationsLifecycleHeads (personHex : String) (supEdges : List (String × String)) : IO (List String) := do
  let p16 := idBytes personHex
  let vS : VarId := 0
  let vR : VarId := 1
  let q := andIO
    [ leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_PERSON_LIFECYCLE_ID))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_LIFECYCLE_OF)) (.const (genId32 p16))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_LIFECYCLE_RETIRED)) (.var vR) ]
  let rows ← solveBatchedIO q
  let ids := sortDedupStrings <| rows.filterMap fun r => (r.get? vS).bind (fun b => (decodeGenId16? b).map bytesToHex)
  pure (maximalHeads ids supEdges)

private def relationsGroupHeads (groupHex : String) (supEdges : List (String × String)) : IO (List String) := do
  let g16 := idBytes groupHex
  let vS : VarId := 0
  let vN : VarId := 1
  let q := andIO
    [ leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_GROUP_SNAPSHOT_ID))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_GROUP_SNAPSHOT_OF)) (.const (genId32 g16))
    , leafPattern RELATIONS_ROLE (.var vS) (.const (genId32 ATTR_META_NAME)) (.var vN) ]
  let rows ← solveBatchedIO q
  let ids := sortDedupStrings <| rows.filterMap fun r => (r.get? vS).bind (fun b => (decodeGenId16? b).map bytesToHex)
  pure (maximalHeads ids supEdges)

private def lifecycleHeadRetired (headHex : String) : IO (Option Bool) := do
  let vals ← queryRaw32Values RELATIONS_ROLE (idBytes headHex) ATTR_LIFECYCLE_RETIRED
  let decoded := vals.filterMap decodeBool32?
  match decoded with
  | [] => pure none
  | b :: rest => if rest.all (· == b) then pure (some b) else pure none

private def personRetiredVerdict (personHex : String) (supEdges : List (String × String)) : IO (Option Bool) := do
  let heads ← relationsLifecycleHeads personHex supEdges
  if heads.isEmpty then pure (some false)
  else
    let mut verdicts : List (Option Bool) := []
    for h in heads do
      verdicts := verdicts ++ [← lifecycleHeadRetired h]
    if verdicts.all (· == some true) then pure (some true)
    else if verdicts.all (· == some false) then pure (some false)
    else pure none

private def profileHeadMatchesKey (headHex key : String) : IO Bool := do
  let h16 := idBytes headHex
  let names ← queryUtf8Values RELATIONS_ROLE h16 ATTR_META_NAME
  let aliases ← queryUtf8Values RELATIONS_ROLE h16 ATTR_PROFILE_ALIAS
  pure ((names ++ aliases).any (fun s => lookupKey s == key))

private def groupHeadMatchesKey (headHex key : String) : IO Bool := do
  let names ← queryUtf8Values RELATIONS_ROLE (idBytes headHex) ATTR_META_NAME
  pure (names.any (fun s => lookupKey s == key))

private def resolvePersonaId (personaOpt : Option String) : IO (Option ByteArray) := do
  match personaOpt with
  | none => pure none
  | some raw =>
    let trimmed := trimStr raw
    if trimmed.isEmpty then
      throw (IO.userError "persona must not be empty")
    let norm := toLowerStr trimmed
    let hasRel ← isRolePresent RELATIONS_ROLE
    if !hasRel then
      if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32_HEX then
        pure (some (idBytes norm))
      else
        throw (IO.userError s!"persona '{raw}' requires a full 32-character hex id when Relations is not mounted")
    else
      let anchors ← queryIdsByTag RELATIONS_ROLE KIND_PERSON_ID
      let supEdges ← queryPairsGenId RELATIONS_ROLE ATTR_SUPERSEDES
      let allHex := norm.toList.all isHexChar
      let exactId := allHex && norm.length == 32
      let idMatches :=
        if !allHex then []
        else if norm.length == 32 then
          if anchors.any (· == norm) then [norm] else []
        else if norm.length < 32 then
          anchors.filter (fun a => startsWithStr a norm)
        else []
      if exactId && idMatches.isEmpty then
        throw (IO.userError s!"unknown persona '{trimmed}'")
      let key := lookupKey trimmed
      let mut settled : List String := []
      let mut forked : List String := []
      let mut retired : List String := []
      for p in anchors do
        if exactId && !idMatches.any (· == p) then
          continue
        let pHeads ← relationsProfileHeads p supEdges
        if pHeads.isEmpty then
          throw (IO.userError s!"person {p} has no profile snapshot")
        let idHit := idMatches.any (· == p)
        let mut labelHit := false
        if !exactId then
          for h in pHeads do
            if ← profileHeadMatchesKey h key then
              labelHit := true
        if !idHit && !labelHit then
          continue
        let ret ← personRetiredVerdict p supEdges
        if ret == some true then
          retired := retired ++ [p]
          continue
        if pHeads.length > 1 || ret == none then
          forked := forked ++ [p]
          continue
        settled := settled ++ [p]
      if !forked.isEmpty then
        throw (IO.userError s!"persona '{trimmed}' has forked Relations state")
      match settled with
      | [single] => pure (some (idBytes single))
      | [] =>
        if !retired.isEmpty then
          throw (IO.userError s!"persona '{trimmed}' is retired")
        else
          throw (IO.userError s!"unknown persona '{trimmed}'")
      | many =>
        throw (IO.userError s!"ambiguous persona '{trimmed}' ({many.length} matches)")

private def resolveMentionTargetsForText (text : String) : IO (List ByteArray) := do
  let labels := mentionLabels text
  if labels.isEmpty then
    return []
  if !(← isRolePresent RELATIONS_ROLE) then
    return []
  let persons ← queryIdsByTag RELATIONS_ROLE KIND_PERSON_ID
  let groups ← queryIdsByTag RELATIONS_ROLE KIND_GROUP_ID
  let supEdges ← queryPairsGenId RELATIONS_ROLE ATTR_SUPERSEDES
  let mut hits : List String := []
  for label in labels do
    let key := lookupKey label
    for p in persons do
      let pHeads ← relationsProfileHeads p supEdges
      let mut matched := false
      for h in pHeads do
        if ← profileHeadMatchesKey h key then matched := true
      if matched then
        let lHeads ← relationsLifecycleHeads p supEdges
        let mut allRet := !lHeads.isEmpty
        for lh in lHeads do
          if (← lifecycleHeadRetired lh) != some true then allRet := false
        if !allRet then
          hits := hits ++ [p]
    for g in groups do
      let gHeads ← relationsGroupHeads g supEdges
      let mut matched := false
      for h in gHeads do
        if ← groupHeadMatchesKey h key then matched := true
      if matched then
        hits := hits ++ [g]
  pure ((sortDedupStrings hits).map idBytes)

-- ============================================================================
-- Staging Helpers (Kind Catalog, Mentions, Priority Snapshots)
-- ============================================================================

private def stageKindCatalog : IO Unit := do
  let specs : List (ByteArray × String) :=
    [ (KIND_GOAL_ID, "goal")
    , (KIND_STATUS_ID, "status")
    , (KIND_NOTE_ID, "note")
    , (KIND_PRIORITIZE_ID, "prioritize")
    , (KIND_DEPRIORITIZE_ID, "deprioritize")
    , (KIND_PRIORITY_ID, "priority") ]
  for (kid, label) in specs do
    let h ← putUtf8Blob label
    stageRootedFacts GOALS_ROLE kid [(ATTR_META_NAME, h)]

private def stageMentions (entity16 : ByteArray) (targets : List ByteArray) : IO Unit := do
  if !targets.isEmpty then
    stageRootedFacts GOALS_ROLE entity16 (targets.map fun tid => (ATTR_MENTION, genId32 tid))

private def authorPrioritySnapshots
    (currentPerGoal : List (String × List String))
    (higherHex : String)
    (lowersHex : List String)
    (now32 : ByteArray)
    (byId : Option ByteArray) : IO Unit := do
  stageKindCatalog
  let mut overIds : List String := []
  for lHex in lowersHex do
    let existing := lookupCurrentSnaps currentPerGoal lHex
    if !existing.isEmpty then
      overIds := overIds ++ existing
    else
      let botId ← stageIntrinsicEntity GOALS_ROLE
        [ (ATTR_META_TAG, genId32 KIND_PRIORITY_ID)
        , (ATTR_PRIORITY_OF, genId32 (idBytes lHex))
        , (ATTR_META_CREATED, now32) ]
      match byId with
      | some bid => stageRootedFacts GOALS_ROLE botId [(ATTR_BY, genId32 bid)]
      | none => pure ()
      overIds := overIds ++ [bytesToHex botId]
  let snapRows : List (ByteArray × ByteArray) :=
    [ (ATTR_META_TAG, genId32 KIND_PRIORITY_ID)
    , (ATTR_PRIORITY_OF, genId32 (idBytes higherHex))
    , (ATTR_META_CREATED, now32) ] ++
    (sortDedupStrings overIds).map (fun ov => (ATTR_OVER, genId32 (idBytes ov)))
  let snapId ← stageIntrinsicEntity GOALS_ROLE snapRows
  match byId with
  | some bid => stageRootedFacts GOALS_ROLE snapId [(ATTR_BY, genId32 bid)]
  | none => pure ()

-- ============================================================================
-- Shared Read Helpers
-- ============================================================================

private def parseFilterSpec : IO FilterSpec := do
  checkAllowedArgs ["all", "tags", "statuses"]
  let showDone := (← argBool? "all").getD false
  let rawStatuses ← argStrList "statuses"
  let tags ← argStrList "tags"
  let mut statuses : List String := []
  for s in rawStatuses do
    let norm := toLowerStr (trimStr s)
    if hasNul norm then
      throw (IO.userError s!"status contains NUL bytes: {norm}")
    statuses := statuses ++ [norm]
  pure { statusFilter := statuses, tagFilter := tags, showDone := showDone }

private def queryTitleHead (goalHex : String) : IO String := do
  let titles ← queryUtf8Values GOALS_ROLE (idBytes goalHex) ATTR_TITLE
  pure (titles.headD "")

private def queryAllNoteIdsComplete : IO (List String) := do
  let vN : VarId := 0
  let vT : VarId := 1
  let vB : VarId := 2
  let q := andIO
    [ leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_NOTE_ID))
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_TASK)) (.var vT)
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_NOTE)) (.var vB) ]
  let rows ← solveBatchedIO q
  pure <| sortDedupStrings <| rows.filterMap fun r => (r.get? vN).bind (fun b => (decodeGenId16? b).map bytesToHex)

-- ============================================================================
-- Exported Zero-JSON `HostBytes` MCP Tool Entrypoints (ALL 10/10 Goals Tools)
-- ============================================================================

@[export erlkonig_goals_v2_list]
def goalsV2List (_input : ByteArray) : IO ByteArray := do
  let spec ← parseFilterSpec
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let priState ← loadPriorityState goalIds
  let (_, allEdges, baseNotes) := computeExplicitAndAllPriorityEdges priState
  let (ranks, cyclic) := computePriorityTiers goalIds allEdges
  let cycleNotes :=
    if cyclic.isEmpty then []
    else [s!"goals {String.intercalate ", " cyclic} are on or below a priority cycle; they share the last priority tier"]
  for n in baseNotes ++ cycleNotes do
    emitHostNote n

  -- Pre-query note-to-goal edges once via batched WCOJ
  let notePairs ← queryPairsGenId GOALS_ROLE ATTR_TASK
  let taggedNotes ← queryIdsByTag GOALS_ROLE KIND_NOTE_ID

  let mut allRows : List GoalRow := []
  for gid in goalIds do
    let gid16 := idBytes gid
    let (status, statusAt) := match ← resolveGoalStatusLww gid with
      | some (w, lo) => (w, lo)
      | none => ("todo", none)
    let title ← queryTitleHead gid
    let tags ← queryUtf8Values GOALS_ROLE gid16 ATTR_GOAL_TAG
    let parents ← queryGenIdValues GOALS_ROLE gid16 ATTR_PARENT
    let createdVals ← queryRaw32Values GOALS_ROLE gid16 ATTR_META_CREATED
    let createdAt := (createdVals.filterMap lowerHexOfInterval?).foldl (fun acc lo =>
      match acc with
      | none => some lo
      | some b => if b < lo then some lo else some b
    ) none
    let sortKey := match statusAt with
      | some lo => lo
      | none => createdAt.getD TAI_ZERO_HEX
    let noteCount := (taggedNotes.filter fun nid =>
      notePairs.any fun p => p.1 == nid && p.2 == gid
    ).length
    allRows := allRows ++ [{ id := gid, status, title, tags, sortKey, noteCount, parents }]

  let visibleRows := filterRows spec allRows
  let presentStatuses := sortDedupStrings (visibleRows.map (·.status))
  let orderedDefaults := defaultStatuses.filter fun s => presentStatuses.any (· == s)
  let extraStatuses := presentStatuses.filter fun s => !defaultStatuses.any (· == s)
  let orderedStatuses := orderedDefaults ++ extraStatuses
  if orderedStatuses.isEmpty then
    pure "No goals yet.\n".toUTF8
  else
    let body := orderedStatuses.foldl (fun acc st =>
      let colRows := visibleRows.filter (fun r => r.status == st)
      let ordered := orderColumnRows colRows ranks
      let header := s!"\n== {toUpperStr st} ({colRows.length}) ==\n"
      let lines := ordered.foldl (fun s (row, depth) => s ++ formatRow row depth) ""
      acc ++ header ++ lines
    ) ""
    pure (body ++ "\n").toUTF8

@[export erlkonig_goals_v2_resolve]
def goalsV2Resolve (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["prefix"]
  let pfx ← match ← argStr? "prefix" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `prefix`")
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let resolved ← resolveIdPrefix pfx goalIds
  pure (resolved ++ "\n").toUTF8

@[export erlkonig_goals_v2_priorities]
def goalsV2Priorities (_input : ByteArray) : IO ByteArray := do
  let spec ← parseFilterSpec
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let priState ← loadPriorityState goalIds
  let (explicitEdges, allEdges, baseNotes) := computeExplicitAndAllPriorityEdges priState
  let (ranks, cyclic) := computePriorityTiers goalIds allEdges
  let cycleNotes :=
    if cyclic.isEmpty then []
    else [s!"goals {String.intercalate ", " cyclic} are on or below a priority cycle; they share the last priority tier"]
  for n in baseNotes ++ cycleNotes do
    emitHostNote n

  let mut titlesMap : List (String × String) := []
  let mut allRows : List GoalRow := []
  for gid in goalIds do
    let gid16 := idBytes gid
    let status := match ← resolveGoalStatusLww gid with
      | some (w, _) => w
      | none => "todo"
    let title ← queryTitleHead gid
    titlesMap := titlesMap ++ [(gid, title)]
    let tags ← queryUtf8Values GOALS_ROLE gid16 ATTR_GOAL_TAG
    allRows := allRows ++ [{ id := gid, status, title, tags, sortKey := TAI_ZERO_HEX, noteCount := 0, parents := [] }]

  let titleOf (id : String) : String :=
    match titlesMap.find? (fun p => p.1 == id) with
    | some p => p.2
    | none => ""

  let selectedRows := filterRows spec allRows
  let selectedIds := selectedRows.map (·.id)
  let isSelected (id : String) : Bool := selectedIds.any (· == id)

  let ordered := sortBy (fun a b =>
    let ra := lookupRank ranks a.id
    let rb := lookupRank ranks b.id
    if ra != rb then decide (ra < rb) else decide (a.id ≤ b.id)
  ) selectedRows

  let intro :=
    "Priority layers use the full board, including filtered goals; ID order is display only.\n" ++
    "Within acyclic layers, goals are incomparable; different layers can also be incomparable.\n"

  let (layersText, _) := ordered.foldl (fun (acc, curLayer) row =>
    let r := lookupRank ranks row.id
    let acc1 := if curLayer != some r then acc ++ s!"\n== LAYER {r + 1} ==\n" else acc
    (acc1 ++ s!"- [{row.id}] {row.title} ({row.status})\n", some r)
  ) (intro, (none : Option Nat))

  let layersText :=
    if selectedRows.isEmpty then layersText ++ "\nNo matching goals.\n"
    else layersText

  let headerRel := "\nDirect relations (higher > lower; * = outside selection):\n"
  let relLines := allEdges.filterMap fun (higher, lower) =>
    if !isSelected higher && !isSelected lower then none
    else
      let isExplicit := explicitEdges.any fun e => e.1 == higher && e.2 == lower
      let isStructural := priState.parentEdges.any fun e => e.1 == higher && e.2 == lower
      let kind :=
        if isExplicit && isStructural then "explicit + child-before-parent"
        else if isExplicit then "explicit"
        else "child-before-parent"
      let hiLabel := if isSelected higher then " " ++ titleOf higher else "*"
      let loLabel := if isSelected lower then " " ++ titleOf lower else "*"
      some s!"- [{higher}]{hiLabel} > [{lower}]{loLabel} ({kind})\n"

  let relBody :=
    if relLines.isEmpty then "(none touching selected goals)\n"
    else String.join relLines
  pure (layersText ++ headerRel ++ relBody).toUTF8

@[export erlkonig_goals_v2_show]
def goalsV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id"]
  let idArg ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let taskId ← resolveIdPrefix idArg goalIds
  let task16 := idBytes taskId

  let mut out := s!"Goal {taskId}\n"
  let titles ← queryUtf8Values GOALS_ROLE task16 ATTR_TITLE
  for t in titles do
    out := out ++ s!"Title: {t}\n"

  let createdVals ← queryRaw32Values GOALS_ROLE task16 ATTR_META_CREATED
  let createdBest := (createdVals.filterMap fun raw =>
    (lowerHexOfInterval? raw).map fun lo => (lo, raw)
  ).foldl (fun acc cur =>
    match acc with
    | none => some cur
    | some b => if b.1 < cur.1 then some cur else some b
  ) none
  match createdBest with
  | some (_, rawV) =>
    match formatTaiInterval32? rawV with
    | some ts => out := out ++ s!"Created: {ts}\n"
    | none => pure ()
  | none => pure ()

  match ← resolveGoalStatusLww taskId with
  | some (st, some loHex) =>
    let ts := formatTaiNanos (taiOrderedLowerNs (idBytes loHex))
    out := out ++ s!"Status: {st} (since {ts})\n"
  | some (st, none) =>
    out := out ++ s!"Status: {st}\n"
  | none => pure ()

  let tags ← queryUtf8Values GOALS_ROLE task16 ATTR_GOAL_TAG
  if !tags.isEmpty then
    out := out ++ s!"Tags: {String.intercalate ", " tags}\n"

  let parents ← queryGenIdValues GOALS_ROLE task16 ATTR_PARENT
  for pid in parents do
    let pTitle ← queryTitleHead pid
    if pTitle.isEmpty then
      out := out ++ s!"Parent: {pid}\n"
    else
      out := out ++ s!"Parent: {pTitle} ({pid})\n"

  -- Status history via WCOJ
  let vEv : VarId := 0
  let vSt : VarId := 1
  let vAt : VarId := 2
  let qHist := andIO
    [ leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_STATUS_ID))
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_STATUS_OF)) (.const (genId32 task16))
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_STATUS)) (.var vSt)
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_META_CREATED)) (.var vAt) ]
  let histRows ← solveBatchedIO qHist
  let mut histEntries : List (String × String × String × String × List String) := []
  for row in histRows do
    match row.get? vEv, row.get? vSt, row.get? vAt with
    | some ev32, some stH, some atRaw =>
      match decodeGenId16? ev32, lowerHexOfInterval? atRaw, formatTaiInterval32? atRaw with
      | some ev16, some loHex, some ts =>
        let evHex := bytesToHex ev16
        let stWord := (← getUtf8Blob? stH).getD (bytesToHex stH)
        let actors ← queryGenIdValues GOALS_ROLE ev16 ATTR_BY
        histEntries := histEntries ++ [(loHex, evHex, stWord, ts, actors)]
      | _, _, _ => pure ()
    | _, _, _ => pure ()
  let histSorted := dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1)
    else if a.2.1 != b.2.1 then decide (a.2.1 ≤ b.2.1)
    else decide (a.2.2.1 ≤ b.2.2.1)
  ) histEntries
  if !histSorted.isEmpty then
    out := out ++ "\nStatus history:\n"
    for (_, _, stWord, ts, actors) in histSorted do
      if actors.isEmpty then
        out := out ++ s!"- {ts} {stWord}\n"
      else
        out := out ++ s!"- {ts} {stWord} by {String.intercalate ", " actors}\n"

  -- Notes via WCOJ
  let vN : VarId := 0
  let vB : VarId := 1
  let vNAt : VarId := 2
  let qNotes := andIO
    [ leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_NOTE_ID))
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_TASK)) (.const (genId32 task16))
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_NOTE)) (.var vB)
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_META_CREATED)) (.var vNAt) ]
  let noteRows ← solveBatchedIO qNotes
  let mut noteEntries : List (String × String × String × String × List String × List String × List String × List String) := []
  for row in noteRows do
    match row.get? vN, row.get? vB, row.get? vNAt with
    | some n32, some bH, some atRaw =>
      match decodeGenId16? n32, lowerHexOfInterval? atRaw, formatTaiInterval32? atRaw with
      | some n16, some loHex, some ts =>
        let nidHex := bytesToHex n16
        let body := (← getUtf8Blob? bH).getD ""
        let actors ← queryGenIdValues GOALS_ROLE n16 ATTR_BY
        let nTags ← queryUtf8Values GOALS_ROLE n16 ATTR_GOAL_TAG
        let nRefs ← queryUtf8Values GOALS_ROLE n16 ATTR_REFERENCE
        let nSup ← queryGenIdValues GOALS_ROLE n16 ATTR_SUPERSEDES
        noteEntries := noteEntries ++ [(loHex, nidHex, body, ts, actors, nTags, nRefs, nSup)]
      | _, _, _ => pure ()
    | _, _, _ => pure ()
  let notesSorted := dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 ≤ b.1)
    else if a.2.1 != b.2.1 then decide (a.2.1 ≤ b.2.1)
    else decide (a.2.2.1 ≤ b.2.2.1)
  ) noteEntries
  if !notesSorted.isEmpty then
    out := out ++ "\nNotes:\n"
    let mut inlineRefs : List (String × String) := []
    for (_, nid, body, ts, actors, nTags, nRefs, nSup) in notesSorted do
      if actors.isEmpty then
        out := out ++ s!"- [{nid}] {ts}\n"
      else
        out := out ++ s!"- [{nid}] {ts} by {String.intercalate ", " actors}\n"
      if body.isEmpty then
        out := out ++ "  (empty)\n"
      else
        for line in rustLines body do
          out := out ++ s!"  {line}\n"
      if !nTags.isEmpty then
        let tagStr := String.intercalate " " (nTags.map fun t => "#" ++ t)
        out := out ++ s!"  tags: {tagStr}\n"
      if !nRefs.isEmpty then
        out := out ++ s!"  refs: {String.intercalate ", " nRefs}\n"
      if !nSup.isEmpty then
        out := out ++ s!"  supersedes: {String.intercalate ", " nSup}\n"
      inlineRefs := inlineRefs ++ extractInlineReferences body
    let allInline := dedupSorted <| sortBy (fun a b =>
      if a.1 != b.1 then decide (a.1 ≤ b.1) else decide (a.2 ≤ b.2)
    ) inlineRefs
    if !allInline.isEmpty then
      out := out ++ "\nReferences:\n"
      for (fac, hx) in allInline do
        out := out ++ s!"  ⇢ {fac}:{hx}\n"

  pure out.toUTF8

@[export erlkonig_goals_v2_add]
def goalsV2Add (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["title", "status", "parent", "tags", "note", "persona"]
  let title ← match ← argStr? "title" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `title`")
  let statusRaw := (← argStr? "status").getD "todo"
  let status ← match canonicalStatus statusRaw with
    | .ok s => pure s
    | .error e => throw (IO.userError e)
  let parentOpt ← argStr? "parent"
  let tagsRaw ← argStrList "tags"
  let tags ← match canonicalTags tagsRaw with
    | .ok ts => pure ts
    | .error e => throw (IO.userError e)
  let noteOpt ← argStr? "note"
  let personaOpt ← argStr? "persona"

  let byId ← resolvePersonaId personaOpt
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let parentId ← match parentOpt with
    | none => pure none
    | some p => pure (some (idBytes (← resolveIdPrefix p goalIds)))

  let now32 ← nowTaiInterval
  stageKindCatalog
  let titleH ← putUtf8Blob title
  let mut tagHandles : List ByteArray := []
  for t in tags do
    tagHandles := tagHandles ++ [← putUtf8Blob t]
  let goalRows : List (ByteArray × ByteArray) :=
    [ (ATTR_META_TAG, genId32 KIND_GOAL_ID)
    , (ATTR_TITLE, titleH)
    , (ATTR_META_CREATED, now32) ] ++
    (match parentId with | some pid => [(ATTR_PARENT, genId32 pid)] | none => []) ++
    tagHandles.map (fun h => (ATTR_GOAL_TAG, h))
  let goalId16 ← stageIntrinsicEntity GOALS_ROLE goalRows
  let titleMentions ← resolveMentionTargetsForText title
  stageMentions goalId16 titleMentions

  let statusH ← putUtf8Blob status
  let _ ← stageIntrinsicEntity GOALS_ROLE (statusEventRows goalId16 statusH now32 byId)

  let goalHex := bytesToHex goalId16
  match noteOpt with
  | none =>
    pure (s!"Added goal {goalHex}\n").toUTF8
  | some noteBody =>
    let refs := extractReferenceValues noteBody
    let bodyH ← putUtf8Blob noteBody
    let mut refHandles : List ByteArray := []
    for r in refs do
      refHandles := refHandles ++ [← putUtf8Blob r]
    let noteId16 ← stageIntrinsicEntity GOALS_ROLE (noteEntityRows goalId16 bodyH now32 byId [] refHandles [])
    let noteMentions ← resolveMentionTargetsForText noteBody
    stageMentions noteId16 noteMentions
    pure (s!"Added goal {goalHex}\nAdded note {bytesToHex noteId16} to goal {goalHex}\n").toUTF8

@[export erlkonig_goals_v2_move]
def goalsV2Move (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "status", "persona"]
  let idInput ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let statusRaw ← match ← argStr? "status" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `status`")
  let status ← match canonicalStatus statusRaw with
    | .ok s => pure s
    | .error e => throw (IO.userError e)
  let personaOpt ← argStr? "persona"

  let byId ← resolvePersonaId personaOpt
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let goalHex ← resolveIdPrefix idInput goalIds
  let now32 ← nowTaiInterval
  stageKindCatalog
  let statusH ← putUtf8Blob status
  let _ ← stageIntrinsicEntity GOALS_ROLE (statusEventRows (idBytes goalHex) statusH now32 byId)
  pure (s!"Moved goal {goalHex} to {status}\n").toUTF8

@[export erlkonig_goals_v2_tag]
def goalsV2Tag (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "tags"]
  let idInput ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let tagsRaw ← argStrList "tags"
  let tags ← match canonicalTags tagsRaw with
    | .ok ts => pure ts
    | .error e => throw (IO.userError e)
  if tags.isEmpty then
    throw (IO.userError "at least one tag is required")
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let goalHex ← resolveIdPrefix idInput goalIds
  let goal16 := idBytes goalHex
  let existingTags ← queryUtf8Values GOALS_ROLE goal16 ATTR_GOAL_TAG
  let (added, held) := partitionTags existingTags tags
  if !added.isEmpty then
    stageKindCatalog
    let mut rows : List (ByteArray × ByteArray) := []
    for t in added do
      rows := rows ++ [(ATTR_GOAL_TAG, ← putUtf8Blob t)]
    stageRootedFacts GOALS_ROLE goal16 rows
  let mut out := ""
  if !added.isEmpty then
    out := out ++ s!"Tagged goal {goalHex}: {String.intercalate ", " added}\n"
  if !held.isEmpty then
    out := out ++ s!"Goal {goalHex} already has: {String.intercalate ", " held}\n"
  pure out.toUTF8

@[export erlkonig_goals_v2_note]
def goalsV2Note (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "note", "tags", "references", "supersedes", "persona"]
  let idInput ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let noteBody ← match ← argStr? "note" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `note`")
  let tagsRaw ← argStrList "tags"
  let tags ← match canonicalTags tagsRaw with
    | .ok ts => pure ts
    | .error e => throw (IO.userError e)
  let refsRaw ← argStrList "references"
  for r in refsRaw do
    if (trimStr r).isEmpty then
      throw (IO.userError s!"reference must not be empty: \"{r}\"")
  let refs := sortDedupStrings (refsRaw ++ extractReferenceValues noteBody)
  let supRaw ← argStrList "supersedes"
  let personaOpt ← argStr? "persona"

  let byId ← resolvePersonaId personaOpt
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let noteIds ← queryAllNoteIdsComplete
  let goalHex ← resolveIdPrefix idInput goalIds
  let mut supIds : List String := []
  for s in supRaw do
    supIds := supIds ++ [← resolveNoteId s noteIds]
  let supIdsSorted := sortDedupStrings supIds

  let now32 ← nowTaiInterval
  stageKindCatalog
  let bodyH ← putUtf8Blob noteBody
  let mut tagHandles : List ByteArray := []
  for t in tags do
    tagHandles := tagHandles ++ [← putUtf8Blob t]
  let mut refHandles : List ByteArray := []
  for r in refs do
    refHandles := refHandles ++ [← putUtf8Blob r]
  let noteId16 ← stageIntrinsicEntity GOALS_ROLE
    (noteEntityRows (idBytes goalHex) bodyH now32 byId tagHandles refHandles (supIdsSorted.map idBytes))
  let noteMentions ← resolveMentionTargetsForText noteBody
  stageMentions noteId16 noteMentions
  pure (s!"Added note {bytesToHex noteId16} to goal {goalHex}\n").toUTF8

@[export erlkonig_goals_v2_prioritize]
def goalsV2Prioritize (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["higher", "over", "persona"]
  let higherIn ← match ← argStr? "higher" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `higher`")
  let overIn ← match ← argStr? "over" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `over`")
  let personaOpt ← argStr? "persona"

  let byId ← resolvePersonaId personaOpt
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let higherId ← resolveIdPrefix higherIn goalIds
  let lowerId ← resolveIdPrefix overIn goalIds
  match checkNotSelfPriority higherId lowerId with
  | .ok () => pure ()
  | .error e => throw (IO.userError e)

  let priState ← loadPriorityState goalIds
  let (explicitEdges, _, _) := computeExplicitAndAllPriorityEdges priState
  let existingLowers := explicitEdges.filterMap fun p =>
    if p.1 == higherId && p.2 != higherId then some p.2 else none
  let plannedLowers := sortDedupStrings (lowerId :: existingLowers)

  let allParentPairs ← queryPairsGenId GOALS_ROLE ATTR_PARENT
  let afterEdges := priorityEdgesAfter priState allParentPairs higherId plannedLowers
  let onCycle := afterEdges.any fun p =>
    p.1 == higherId && reachesFrom afterEdges [p.2] higherId
  if onCycle then
    let isAnc (a b : String) := a == b || reachesFrom allParentPairs [a] b
    if isAnc higherId lowerId || isAnc lowerId higherId then
      throw (IO.userError "children are implicitly prioritized over their parents")
    else
      throw (IO.userError "would create a priority cycle")

  let now32 ← nowTaiInterval
  authorPrioritySnapshots priState.currentPerGoal higherId plannedLowers now32 byId
  let hTitle ← queryTitleHead higherId
  let lTitle ← queryTitleHead lowerId
  let hDisp := if hTitle.isEmpty then "?" else hTitle
  let lDisp := if lTitle.isEmpty then "?" else lTitle
  pure (s!"{hDisp} > {lDisp}\n").toUTF8

@[export erlkonig_goals_v2_deprioritize]
def goalsV2Deprioritize (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["higher", "over", "persona"]
  let higherIn ← match ← argStr? "higher" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `higher`")
  let overIn ← match ← argStr? "over" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `over`")
  let personaOpt ← argStr? "persona"

  let byId ← resolvePersonaId personaOpt
  let goalIds ← queryIdsByTag GOALS_ROLE KIND_GOAL_ID
  let higherId ← resolveIdPrefix higherIn goalIds
  let lowerId ← resolveIdPrefix overIn goalIds

  let priState ← loadPriorityState goalIds
  let (explicitEdges, _, _) := computeExplicitAndAllPriorityEdges priState
  if !explicitEdges.any (fun p => p.1 == higherId && p.2 == lowerId) then
    throw (IO.userError "no active priority relationship between these goals")

  let plannedLowers := sortDedupStrings <| explicitEdges.filterMap fun p =>
    if p.1 == higherId && p.2 != higherId && p.2 != lowerId then some p.2 else none

  let now32 ← nowTaiInterval
  authorPrioritySnapshots priState.currentPerGoal higherId plannedLowers now32 byId
  let hTitle ← queryTitleHead higherId
  let lTitle ← queryTitleHead lowerId
  let hDisp := if hTitle.isEmpty then "?" else hTitle
  let lDisp := if lTitle.isEmpty then "?" else lTitle
  pure (s!"Removed: {hDisp} > {lDisp}\n").toUTF8

-- ============================================================================
-- ABI v2 Security & Rollback Probes (kept for `lean_goals_v2_abi` test suite)
-- ============================================================================

@[export erlkonig_goals_v2_blob_probe]
def goalsV2BlobProbe (_input : ByteArray) : IO ByteArray := do
  let hexHandle ← match ← argStr? "handle" with
    | some s => pure (trimStr s)
    | none => throw (IO.userError "missing required argument 'handle'")
  let cs := hexHandle.toList
  let mut h32 := newBuffer 32
  for i in [0:32] do
    let hi := hexNibble (cs.getD (2 * i) '0')
    let lo := hexNibble (cs.getD (2 * i + 1) '0')
    h32 := h32.push (UInt8.ofNat (hi * 16 + lo))
  hostOp OP_GET_BLOB h32

@[export erlkonig_goals_v2_rollback_probe]
def goalsV2RollbackProbe (_input : ByteArray) : IO ByteArray := do
  let now32 ← nowTaiInterval
  let title := "should never be committed"
  let titleH ← putUtf8Blob title
  let staged ← hostOp OP_GET_BLOB titleH
  unless String.fromUTF8? staged == some title do
    throw (IO.userError "staged title did not round-trip")
  let _ ← stageIntrinsicEntity GOALS_ROLE
    [ (ATTR_META_TAG, genId32 KIND_GOAL_ID)
    , (ATTR_TITLE, titleH)
    , (ATTR_META_CREATED, now32) ]
  throw (IO.userError "intentional failure after staging")

end GoalsV2
