import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Full 4/4 Zero-JSON `Message` Faculty (ABI v2 `HostBytes` + Cross-Collection Lean Atreides WCOJ)

Migrates all 4 `Message` MCP tools (`message_send`, `message_list`,
`message_ack`, `message_ack_all`) directly onto ABI v2 (`HostBytes`):
- Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
- Cross-collection multi-role `Atreides` WCOJ join (`andIO` joining
  `MESSAGE_ROLE` frozen `local::group_snapshot` with `RELATIONS_ROLE`
  `group::member` inside one `solveBatchedIO` call).
- Frozen group snapshot delivery (`GROUP_SNAPSHOT_BASIS_WITNESSED`), settled
  Relations identity equivalence (with contradiction & mixed-fork safety),
  idempotent `(message, reader)` read acknowledgements, and single-commit
  `message_ack_all`.
- Eight kernel-checked domain theorems (zero `sorry`).
-/

namespace MessagesV2

-- ============================================================================
-- Roles, Kinds, and Schema Attribute IDs (16 bytes each)
-- ============================================================================

def MESSAGE_ROLE   : ByteArray := idBytes "d04664ce96355fff819ac0f2642a81a8"
def RELATIONS_ROLE : ByteArray := idBytes "a36ab53b3f9b4d52ac6bd473c1f8c4f1"

-- Message kinds & group snapshot basis
def KIND_MESSAGE_ID                : ByteArray := idBytes "a3556a66b00276797fce8a2742ab850f"
def KIND_READ_ID                   : ByteArray := idBytes "b663c15bb6f2bf591ea870386dd48537"
def GROUP_SNAPSHOT_BASIS_WITNESSED : ByteArray := idBytes "28cb0de44836c9fa412eab697f17502a"

-- Message local attributes
def ATTR_MSG_FROM                 : ByteArray := idBytes "42c4db210f7eafaf38f179adcb4a9d5b"
def ATTR_MSG_TO                   : ByteArray := idBytes "95d58d3e68a43979f8aa51415541414c"
def ATTR_MSG_BODY                 : ByteArray := idBytes "23075866b369b5f393d43b30649469f6"
def ATTR_MSG_GROUP_SNAPSHOT       : ByteArray := idBytes "3e30bbf68b2930146a296bd9346dafde"
def ATTR_MSG_GROUP_SNAPSHOT_BASIS : ByteArray := idBytes "9ddb67beba6ed435d1c007cd8e1ace1b"
def ATTR_MSG_ABOUT_MESSAGE        : ByteArray := idBytes "2213b191326e9b99605fa094e516e50e"
def ATTR_MSG_READER               : ByteArray := idBytes "99e92f483731fa6d59115a8d6d187a37"
def ATTR_MSG_READ_AT              : ByteArray := idBytes "cfef2e96bc66ff3be0a39c34e70a5032"

-- Metadata attributes (matching `triblespace_core::metadata`)
def ATTR_META_TAG        : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_META_NAME       : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_META_CREATED_AT : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_META_SUPERSEDES : ByteArray := idBytes "ea5308c6296520a185de4e5019f779fb"

-- Relations kinds & attributes
def KIND_PERSON_ID        : ByteArray := idBytes "d8adde47121f4e7868017463ec860726"
def KIND_GROUP            : ByteArray := idBytes "2cee877c6c996ce66b4572ce8863df04"
def KIND_PERSON_PROFILE   : ByteArray := idBytes "beff639d71f2af70bc01e0dbe99c0304"
def KIND_PERSON_LIFECYCLE : ByteArray := idBytes "717dced8539a871037affc7893f6ff9f"
def KIND_GROUP_SNAPSHOT   : ByteArray := idBytes "a42e379e89d2f3a52eea7a40771b51bf"
def KIND_IDENTITY_VERDICT : ByteArray := idBytes "4bead16c2fdbbdeb7ba37b464594e1ce"

def ATTR_PROFILE_OF        : ByteArray := idBytes "6bb0306aa13b62f7e5490aeb255430e3"
def ATTR_PROFILE_ALIAS     : ByteArray := idBytes "8663728605f1212e3b454d0e7f09fb76"
def ATTR_LIFECYCLE_OF      : ByteArray := idBytes "36e4966da6704aa84c44a3e4e8deb70f"
def ATTR_LIFECYCLE_RETIRED : ByteArray := idBytes "639bd621c86b6b6c39f08d6e97026988"
def ATTR_GROUP_MEMBER      : ByteArray := idBytes "ef5b6f8429fa30d503ba8b8f3abd5fd9"
def ATTR_GROUP_SNAPSHOT_OF : ByteArray := idBytes "d944552b560826095bceafdaace6df66"
def ATTR_IDENTITY_LOW      : ByteArray := idBytes "31b34a0c3b2129da19ecef84961e92ec"
def ATTR_IDENTITY_HIGH     : ByteArray := idBytes "86b8ef9da613c443c27a1a9519222cbe"
def ATTR_IDENTITY_SAME     : ByteArray := idBytes "efbe40002918177dcbaaec2d20d223fd"

-- ============================================================================
-- Pure Domain Types, Helpers, and Kernel-Checked Theorems (Zero `sorry`)
-- ============================================================================

inductive MessageStatus where
  | unread
  | read
  | sent
  | readByRecipient
  deriving BEq, Repr

structure Envelope where
  id : String
  fromId : String
  toId : String
  bodyHandle : ByteArray
  createdAtRaw : ByteArray
  createdAtNs : Int
  deliveredThrough : Option String

inductive SelectorOutcome where
  | missing
  | unique (id : String)
  | ambiguous (ids : List String)
  | forked (forkedIds : List String) (settledIds : List String)
  | invalid (reason : String)

inductive Recipient where
  | person (id : String)
  | group (anchor : String) (snapshot : String) (basis : ByteArray)

inductive HeadState where
  | missing
  | unique (id : String)
  | forked (ids : List String)

def insertBy (le : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if le x y then x :: y :: ys else y :: insertBy le x ys

def sortBy (le : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertBy le x (sortBy le xs)

def dedupSorted [BEq α] : List α → List α
  | [] => []
  | [x] => [x]
  | x :: y :: xs =>
    if x == y then dedupSorted (y :: xs) else x :: dedupSorted (y :: xs)

def sortDedupStrings (xs : List String) : List String :=
  dedupSorted (sortBy (fun a b => decide (a ≤ b)) xs)

def lookupKey (s : String) : String :=
  toLowerStr (trimStr s)

def isHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

def isAllHex (s : String) : Bool :=
  !s.isEmpty && s.toList.all isHexChar

def formatAge (nowNs pastNs : Int) : String :=
  let diff := nowNs - pastNs
  let nonNeg : Int := if diff < 0 then 0 else diff
  let seconds : Nat := (Int.ediv nonNeg 1000000000).toNat
  if seconds < 60 then s!"{seconds}s"
  else if seconds < 3600 then s!"{seconds / 60}m"
  else if seconds < 86400 then s!"{seconds / 3600}h"
  else s!"{seconds / 86400}d"

def truncateSingleLineLoop (maxBytes : Nat) (acc : String) : List Char → String
  | [] => acc
  | c :: cs =>
    if acc.toUTF8.size >= maxBytes then
      acc ++ "..."
    else
      let c' := if c == '\n' || c == '\r' then ' ' else c
      truncateSingleLineLoop maxBytes (acc.push c') cs

def truncateSingleLine (text : String) (maxBytes : Nat) : String :=
  truncateSingleLineLoop maxBytes "" text.toList

def renderListBodyText (text : String) : String :=
  let step (acc : String) (c : Char) : String :=
    if c == '\r' then acc
    else if c == '\n' then acc ++ "\\n"
    else acc.push c
  text.toList.foldl step ""

def filterInboxNotSent (sentIds : List String) : List Envelope → List Envelope
  | [] => []
  | e :: es =>
    if sentIds.any (· == e.id) then filterInboxNotSent sentIds es
    else e :: filterInboxNotSent sentIds es

def classifyStatus (incoming alreadyRead recipientRead : Bool) (deliveredThrough : Option String) :
    MessageStatus :=
  if incoming then
    if alreadyRead then .read else .unread
  else if deliveredThrough.isNone && recipientRead then
    .readByRecipient
  else
    .sent

def settledIdentityFromComps (comps : List (String × List String)) (person : String) : List String :=
  match comps.find? (fun p => p.1 == person) with
  | some (_, members) =>
    if members.any (· == person) then members else person :: members
  | none => [person]

def envelopeCoreRows
    (fromVal toVal bodyVal createdAtVal : ByteArray)
    (snapOpt basisOpt : Option ByteArray) : List (ByteArray × ByteArray) :=
  let base := [
    (ATTR_META_TAG, genId32 KIND_MESSAGE_ID),
    (ATTR_MSG_FROM, fromVal),
    (ATTR_MSG_TO, toVal),
    (ATTR_MSG_BODY, bodyVal),
    (ATTR_META_CREATED_AT, createdAtVal)
  ]
  match snapOpt, basisOpt with
  | some s, some b =>
    base ++ [(ATTR_MSG_GROUP_SNAPSHOT, s), (ATTR_MSG_GROUP_SNAPSHOT_BASIS, b)]
  | some s, none =>
    base ++ [(ATTR_MSG_GROUP_SNAPSHOT, s)]
  | none, some b =>
    base ++ [(ATTR_MSG_GROUP_SNAPSHOT_BASIS, b)]
  | none, none => base

def readCoreRows (msgVal readerVal : ByteArray) : List (ByteArray × ByteArray) :=
  [
    (ATTR_META_TAG, genId32 KIND_READ_ID),
    (ATTR_MSG_ABOUT_MESSAGE, msgVal),
    (ATTR_MSG_READER, readerVal)
  ]

-- ============================================================================
-- Eight Compile-Time Domain Theorems (Zero `sorry`)
-- ============================================================================

theorem formatAge_boundaries :
    formatAge 10000000000 10000000000 = "0s" ∧
    formatAge 59000000000 0 = "59s" ∧
    formatAge 60000000000 0 = "1m" ∧
    formatAge 3599000000000 0 = "59m" ∧
    formatAge 3600000000000 0 = "1h" ∧
    formatAge 86399000000000 0 = "23h" ∧
    formatAge 86400000000000 0 = "1d" := by
  decide

theorem truncateSingleLine_short :
    truncateSingleLine "hello\nworld" 120 = "hello world" ∧
    truncateSingleLine "abcdef" 4 = "abcd..." := by
  decide

theorem inbox_disjoint_from_outbox (sentIds : List String) :
    ∀ (xs : List Envelope) (e : Envelope),
      e ∈ filterInboxNotSent sentIds xs → sentIds.any (· == e.id) = false
  | [], _, h => by cases h
  | x :: xs, e, h => by
    unfold filterInboxNotSent at h
    cases hs : sentIds.any (· == x.id) with
    | true =>
      rw [hs] at h
      exact inbox_disjoint_from_outbox sentIds xs e h
    | false =>
      rw [hs] at h
      cases h with
      | head => exact hs
      | tail _ htail => exact inbox_disjoint_from_outbox sentIds xs e htail

theorem classifyStatus_incoming_read_vs_unread (alreadyRead recipientRead : Bool) (snap : Option String) :
    classifyStatus true alreadyRead recipientRead snap =
      if alreadyRead then .read else .unread := by
  cases alreadyRead <;> rfl

theorem classifyStatus_group_outbox_never_readByRecipient (alreadyRead recipientRead : Bool) (snap : String) :
    classifyStatus false alreadyRead recipientRead (some snap) = .sent := by
  rfl

theorem settledComponent_reflexive (comps : List (String × List String)) (person : String) :
    person ∈ settledIdentityFromComps comps person := by
  unfold settledIdentityFromComps
  cases hfind : comps.find? (fun p => p.1 == person) with
  | none => exact List.Mem.head _
  | some pair =>
    dsimp only
    cases hany : pair.2.any (· == person) with
    | false => exact List.Mem.head _
    | true =>
      have h := List.any_eq_true.mp hany
      rcases h with ⟨x, hmem, heq⟩
      have hx : x = person := eq_of_beq heq
      rw [← hx]
      exact hmem

theorem readCoreRows_exact_shape (msgVal readerVal : ByteArray) :
    (readCoreRows msgVal readerVal).length = 3 := rfl

theorem envelopeCoreRows_group_adds_two (f t b c s bs : ByteArray) :
    (envelopeCoreRows f t b c none none).length = 5 ∧
    (envelopeCoreRows f t b c (some s) (some bs)).length = 7 := by
  exact ⟨rfl, rfl⟩

-- ============================================================================
-- HostBytes Integer Arg Helper (OP_ARG_GET tag 4 = i64 LE)
-- ============================================================================

private def argInt? (key : String) : IO (Option Int) := do
  let resp ← hostOp OP_ARG_GET key.toUTF8
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 4 && resp.size >= 9 then
    let u := readU64LE resp 1
    let two63 : Nat := Nat.pow 2 63
    let two64 : Nat := Nat.pow 2 64
    let v : Int :=
      if u < two63 then (u : Int)
      else (u : Int) - (two64 : Int)
    pure (some v)
  else
    throw (IO.userError s!"argument '{key}' must be an integer")

-- ============================================================================
-- Native Atreides WCOJ Queries over `RELATIONS_ROLE` & `MESSAGE_ROLE`
-- ============================================================================

private def queryTaggedIds (role16 kind16 : ByteArray) : IO (List String) := do
  let vE : VarId := 0
  let q := leafPattern role16 (.var vE) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind16))
  let rows ← solveBatchedIO q
  let ids := rows.filterMap fun row =>
    match row.get? vE with
    | some raw => (decodeGenId16? raw).map bytesToHex
    | none => none
  pure (sortDedupStrings ids)

private def querySupersedesEdges (role16 : ByteArray) : IO (List (String × String)) := do
  let vE : VarId := 0
  let vO : VarId := 1
  let q := leafPattern role16 (.var vE) (.const (genId32 ATTR_META_SUPERSEDES)) (.var vO)
  let rows ← solveBatchedIO q
  pure <| rows.filterMap fun row =>
    match row.get? vE, row.get? vO with
    | some e32, some o32 =>
      match decodeGenId16? e32, decodeGenId16? o32 with
      | some newer, some older => some (bytesToHex newer, bytesToHex older)
      | _, _ => none
    | _, _ => none

private def queryTrackSnapshots (role16 kind16 ofAttr16 : ByteArray) (targetHex : String) : IO (List String) := do
  let vS : VarId := 0
  let q := andIO [
    leafPattern role16 (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind16)),
    leafPattern role16 (.var vS) (.const (genId32 ofAttr16)) (.const (genId32 (idBytes targetHex)))
  ]
  let rows ← solveBatchedIO q
  let ids := rows.filterMap fun row =>
    match row.get? vS with
    | some raw => (decodeGenId16? raw).map bytesToHex
    | none => none
  pure (sortDedupStrings ids)

private def computeHeads (snaps : List String) (supEdges : List (String × String)) : HeadState :=
  if snaps.isEmpty then .missing
  else
    let superseded := sortDedupStrings <| supEdges.filterMap fun (newer, older) =>
      if snaps.any (· == newer) && snaps.any (· == older) then some older else none
    let heads := snaps.filter fun s => !superseded.any (· == s)
    match heads with
    | [] => .missing
    | [one] => .unique one
    | many => .forked many

private def querySingleHandle (role16 : ByteArray) (entityHex : String) (attr16 : ByteArray) : IO (Option ByteArray) := do
  let vH : VarId := 0
  let q := leafPattern role16 (.const (genId32 (idBytes entityHex))) (.const (genId32 attr16)) (.var vH)
  let rows ← solveBatchedIO q
  let mut best : Option ByteArray := none
  for row in rows do
    match row.get? vH with
    | some h =>
      if h.size == 32 then
        match best with
        | none => best := some h
        | some cur => if bytesToHex h < bytesToHex cur then best := some h
    | none => pure ()
  pure best

private def queryAllHandles (role16 : ByteArray) (entityHex : String) (attr16 : ByteArray) : IO (List ByteArray) := do
  let vH : VarId := 0
  let q := leafPattern role16 (.const (genId32 (idBytes entityHex))) (.const (genId32 attr16)) (.var vH)
  let rows ← solveBatchedIO q
  pure <| rows.filterMap fun row =>
    match row.get? vH with
    | some h => if h.size == 32 then some h else none
    | none => none

private def loadBlobUtf8 (h : ByteArray) : IO String := do
  let bytes ← hostOp OP_GET_BLOB h
  match String.fromUTF8? bytes with
  | some s => pure s
  | none => throw (IO.userError s!"blob blake3:{bytesToHex h} is not valid UTF-8")

private inductive ObservedText where
  | text (s : String)
  | unavailable (h : ByteArray)
  | undecodable (h : ByteArray)

private def observeText (h : ByteArray) : IO ObservedText := do
  try
    let bytes ← hostOp OP_GET_BLOB h
    match String.fromUTF8? bytes with
    | some s => pure (.text s)
    | none => pure (.undecodable h)
  catch _ =>
    pure (.unavailable h)

private def profileMatchesKey (snapHex key : String) : IO Bool := do
  match ← querySingleHandle RELATIONS_ROLE snapHex ATTR_META_NAME with
  | some nameH =>
    let nameStr ← loadBlobUtf8 nameH
    if lookupKey nameStr == key then return true
  | none => pure ()
  let aliasHs ← queryAllHandles RELATIONS_ROLE snapHex ATTR_PROFILE_ALIAS
  for ah in aliasHs do
    let aStr ← loadBlobUtf8 ah
    if lookupKey aStr == key then return true
  pure false

private def lifecycleHeadRetired (headHex : String) : IO (Option Bool) := do
  let vR : VarId := 0
  let q := leafPattern RELATIONS_ROLE (.const (genId32 (idBytes headHex))) (.const (genId32 ATTR_LIFECYCLE_RETIRED)) (.var vR)
  let rows ← solveBatchedIO q
  let mut vals : List Bool := []
  for row in rows do
    match row.get? vR with
    | some raw =>
      match decodeBool32? raw with
      | some b => if !vals.any (· == b) then vals := vals ++ [b]
      | none => pure ()
    | none => pure ()
  match vals with
  | [b] => pure (some b)
  | _ => pure none

private def retiredVerdict (personHex : String) (supEdges : List (String × String)) : IO (Option Bool) := do
  let snaps ← queryTrackSnapshots RELATIONS_ROLE KIND_PERSON_LIFECYCLE ATTR_LIFECYCLE_OF personHex
  match computeHeads snaps supEdges with
  | .missing => pure (some false)
  | .unique h =>
    match ← lifecycleHeadRetired h with
    | some b => pure (some b)
    | none => throw (IO.userError s!"person {personHex} lifecycle snapshot {h} missing retired flag")
  | .forked heads =>
    let mut seen : List Bool := []
    for h in heads do
      match ← lifecycleHeadRetired h with
      | some b => if !seen.any (· == b) then seen := seen ++ [b]
      | none => return none
    match seen with
    | [b] => pure (some b)
    | _ => pure none

private def idCandidates (normalized : String) (anchors : List String) : Bool × List String :=
  if isAllHex normalized then
    if normalized.length == 32 then
      (true, anchors.filter (· == normalized))
    else if normalized.length < 32 then
      (false, anchors.filter (fun a => a.startsWith normalized))
    else
      (false, [])
  else
    (false, [])

private def selectorOutcomeOf (settled forked : List String) : SelectorOutcome :=
  let s := sortDedupStrings settled
  let f := sortDedupStrings forked
  if !f.isEmpty then .forked f s
  else
    match s with
    | [] => .missing
    | [one] => .unique one
    | many => .ambiguous many

private def requireUniqueSelector (kind input : String) : SelectorOutcome → IO String
  | .unique id => pure id
  | .missing => throw (IO.userError s!"no {kind} matches '{input}'")
  | .ambiguous ids =>
    throw (IO.userError s!"multiple {kind}s match '{input}': {String.intercalate ", " ids}")
  | .forked forkedIds settledIds =>
    let base := s!"cannot resolve {kind} '{input}': unreconciled {kind} state on {String.intercalate ", " forkedIds}"
    let msg :=
      if settledIds.isEmpty then base
      else base ++ s!" (also matched, but not selectable while the fork stands: {String.intercalate ", " settledIds})"
    throw (IO.userError msg)
  | .invalid reason =>
    throw (IO.userError s!"invalid {kind} selector '{input}': {reason}")

private def resolvePerson (input : String) (supEdges : List (String × String)) : IO SelectorOutcome := do
  let trimmed := trimStr input
  if trimmed.isEmpty then return .invalid "empty selector"
  let anchors ← queryTaggedIds RELATIONS_ROLE KIND_PERSON_ID
  let normalized := toLowerStr trimmed
  let (exactId, idMatches) := idCandidates normalized anchors
  if exactId && idMatches.isEmpty then return .missing
  let key := lookupKey trimmed
  let mut settled : List String := []
  let mut forked : List String := []
  for person in anchors do
    if exactId && !idMatches.any (· == person) then continue
    let profSnaps ← queryTrackSnapshots RELATIONS_ROLE KIND_PERSON_PROFILE ATTR_PROFILE_OF person
    let profState := computeHeads profSnaps supEdges
    match profState with
    | .missing => throw (IO.userError s!"person {person} has no profile snapshot")
    | _ => pure ()
    let inId := idMatches.any (· == person)
    let mut labelMatches := inId
    if !labelMatches && !exactId then
      match profState with
      | .unique h =>
        labelMatches ← profileMatchesKey h key
      | .forked hs =>
        for h in hs do
          if ← profileMatchesKey h key then
            labelMatches := true
            break
      | .missing => pure ()
    if !inId && (exactId || !labelMatches) then continue
    let retState ← retiredVerdict person supEdges
    if retState == some true then continue
    let profForked := match profState with | .forked _ => true | _ => false
    if profForked || retState.isNone then
      forked := forked ++ [person]
    else
      settled := settled ++ [person]
  pure (selectorOutcomeOf settled forked)

private def resolveGroup (input : String) (supEdges : List (String × String)) : IO (SelectorOutcome × List (String × String)) := do
  let trimmed := trimStr input
  if trimmed.isEmpty then return (.invalid "empty selector", [])
  let anchors ← queryTaggedIds RELATIONS_ROLE KIND_GROUP
  let normalized := toLowerStr trimmed
  let (exactId, idMatches) := idCandidates normalized anchors
  if exactId && idMatches.isEmpty then return (.missing, [])
  let key := lookupKey trimmed
  let mut settled : List String := []
  let mut forked : List String := []
  let mut uniqueSnapMap : List (String × String) := []
  for gid in anchors do
    if exactId && !idMatches.any (· == gid) then continue
    let snaps ← queryTrackSnapshots RELATIONS_ROLE KIND_GROUP_SNAPSHOT ATTR_GROUP_SNAPSHOT_OF gid
    let state := computeHeads snaps supEdges
    match state with
    | .missing => throw (IO.userError s!"group {gid} has no snapshot")
    | _ => pure ()
    let inId := idMatches.any (· == gid)
    let mut labelMatches := inId
    if !labelMatches && !exactId then
      match state with
      | .unique h =>
        match ← querySingleHandle RELATIONS_ROLE h ATTR_META_NAME with
        | some nh => if lookupKey (← loadBlobUtf8 nh) == key then labelMatches := true
        | none => pure ()
      | .forked hs =>
        for h in hs do
          match ← querySingleHandle RELATIONS_ROLE h ATTR_META_NAME with
          | some nh =>
            if lookupKey (← loadBlobUtf8 nh) == key then
              labelMatches := true
              break
          | none => pure ()
      | .missing => pure ()
    if !inId && (exactId || !labelMatches) then continue
    match state with
    | .unique snapId =>
      settled := settled ++ [gid]
      uniqueSnapMap := uniqueSnapMap ++ [(gid, snapId)]
    | .forked _ =>
      forked := forked ++ [gid]
    | .missing => pure ()
  pure (selectorOutcomeOf settled forked, uniqueSnapMap)

private def selectorCandidates : SelectorOutcome → List String
  | .unique id => [id]
  | .ambiguous ids => ids
  | .forked f s => sortDedupStrings (f ++ s)
  | _ => []

private def resolveRecipient (input : String) (supEdges : List (String × String)) : IO Recipient := do
  let person ← resolvePerson input supEdges
  let (group, groupSnapMap) ← resolveGroup input supEdges
  let forkedPeople := match person with | .forked f _ => f | _ => []
  let forkedGroups := match group with | .forked f _ => f | _ => []
  if !forkedPeople.isEmpty || !forkedGroups.isEmpty then
    let mut blockers : List String := []
    if !forkedPeople.isEmpty then
      blockers := blockers ++ [s!"person {String.intercalate ", " forkedPeople} (reconcile with `relations reconcile`)"]
    if !forkedGroups.isEmpty then
      blockers := blockers ++ [s!"group {String.intercalate ", " forkedGroups} (reconcile with `relations group reconcile`)"]
    throw (IO.userError s!"cannot resolve recipient '{input}': unreconciled state on {String.intercalate "; " blockers}")
  match group with
  | .unique gid =>
    match person with
    | .unique pid =>
      let ids := sortDedupStrings [pid, gid]
      throw (IO.userError s!"multiple recipients match '{input}': {String.intercalate ", " ids}")
    | .ambiguous pids =>
      let ids := sortDedupStrings (gid :: pids)
      throw (IO.userError s!"multiple recipients match '{input}': {String.intercalate ", " ids}")
    | _ =>
      match groupSnapMap.find? (fun p => p.1 == gid) with
      | some (_, snapId) => pure (.group gid snapId GROUP_SNAPSHOT_BASIS_WITNESSED)
      | none => throw (IO.userError s!"group {gid} has no snapshot")
  | .ambiguous _ =>
    let ids := sortDedupStrings (selectorCandidates group ++ selectorCandidates person)
    throw (IO.userError s!"multiple recipients match '{input}': {String.intercalate ", " ids}")
  | _ =>
    match person with
    | .unique pid => pure (.person pid)
    | .ambiguous pids =>
      throw (IO.userError s!"multiple recipients match '{input}': {String.intercalate ", " pids}")
    | .missing =>
      match group with
      | .invalid reason => throw (IO.userError s!"invalid recipient selector '{input}': {reason}")
      | _ => throw (IO.userError s!"no person or group matches '{input}'")
    | .invalid reason =>
      throw (IO.userError s!"invalid recipient selector '{input}': {reason}")
    | .forked _ _ =>
      throw (IO.userError s!"cannot resolve recipient '{input}': unreconciled state")

-- ============================================================================
-- Settled Identity Equivalence Components (`relations::IdentityComponents`)
-- ============================================================================

private def findRootAux (fuel : Nat) (parents : List (String × String)) (x : String) : String :=
  match fuel with
  | 0 => x
  | fuel' + 1 =>
    match parents.find? (fun p => p.1 == x) with
    | some (_, p) => if p == x then x else findRootAux fuel' parents p
    | none => x

private def unionRoots (parents : List (String × String)) (a b : String) : List (String × String) :=
  let fuel := parents.length + 1
  let ra := findRootAux fuel parents a
  let rb := findRootAux fuel parents b
  if ra == rb then parents
  else
    let (lo, hi) := if ra < rb then (ra, rb) else (rb, ra)
    parents.map fun (k, v) => if v == hi then (k, lo) else (k, v)

private def loadIdentityComponents (supEdges : List (String × String)) : IO (List (String × List String)) := do
  let people ← queryTaggedIds RELATIONS_ROLE KIND_PERSON_ID
  let vId : VarId := 0
  let vLo : VarId := 1
  let vHi : VarId := 2
  let vSame : VarId := 3
  let q := andIO [
    leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_IDENTITY_VERDICT)),
    leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_IDENTITY_LOW)) (.var vLo),
    leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_IDENTITY_HIGH)) (.var vHi),
    leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_IDENTITY_SAME)) (.var vSame)
  ]
  let rows ← solveBatchedIO q
  let mut verdictInfo : List (String × String × String × Bool) := []
  let mut pairs : List (String × String) := []
  for row in rows do
    match row.get? vId, row.get? vLo, row.get? vHi, row.get? vSame with
    | some id32, some lo32, some hi32, some same32 =>
      match decodeGenId16? id32, decodeGenId16? lo32, decodeGenId16? hi32, decodeBool32? same32 with
      | some vid, some lo, some hi, some same =>
        let loHex := bytesToHex lo
        let hiHex := bytesToHex hi
        if loHex < hiHex && people.any (· == loHex) && people.any (· == hiHex) then
          verdictInfo := verdictInfo ++ [(bytesToHex vid, loHex, hiHex, same)]
          if !pairs.any (fun p => p.1 == loHex && p.2 == hiHex) then
            pairs := pairs ++ [(loHex, hiHex)]
      | _, _, _, _ => pure ()
    | _, _, _, _ => pure ()
  let mut samePairs : List (String × String) := []
  let mut distinctPairs : List (String × String) := []
  let mut mixedForked : List (String × String) := []
  for (lo, hi) in pairs do
    let snaps := sortDedupStrings <| verdictInfo.filterMap fun (vid, l, h, _) =>
      if l == lo && h == hi then some vid else none
    match computeHeads snaps supEdges with
    | .unique hid =>
      match verdictInfo.find? (fun v => v.1 == hid) with
      | some (_, _, _, true) => samePairs := samePairs ++ [(lo, hi)]
      | some (_, _, _, false) => distinctPairs := distinctPairs ++ [(lo, hi)]
      | none => pure ()
    | .forked hids =>
      let mut hasTrue := false
      let mut hasFalse := false
      for hid in hids do
        match verdictInfo.find? (fun v => v.1 == hid) with
        | some (_, _, _, true) => hasTrue := true
        | some (_, _, _, false) => hasFalse := true
        | none => pure ()
      if hasTrue && !hasFalse then samePairs := samePairs ++ [(lo, hi)]
      else if hasFalse && !hasTrue then distinctPairs := distinctPairs ++ [(lo, hi)]
      else if hasTrue && hasFalse then mixedForked := mixedForked ++ [(lo, hi)]
    | .missing => pure ()
  let mut parents : List (String × String) := people.map fun p => (p, p)
  for (lo, hi) in samePairs do
    parents := unionRoots parents lo hi
  let fuel := parents.length + 1
  let mut badRoots : List String := []
  for (lo, hi) in distinctPairs do
    let rl := findRootAux fuel parents lo
    let rh := findRootAux fuel parents hi
    if rl == rh && !badRoots.any (· == rl) then badRoots := badRoots ++ [rl]
  for (lo, hi) in mixedForked do
    let rl := findRootAux fuel parents lo
    let rh := findRootAux fuel parents hi
    if rl == rh && !badRoots.any (· == rl) then badRoots := badRoots ++ [rl]
  let mut comps : List (String × List String) := []
  for p in people do
    let r := findRootAux fuel parents p
    if badRoots.any (· == r) then
      comps := comps ++ [(p, [p])]
    else
      let members := sortDedupStrings <| people.filter fun q => findRootAux fuel parents q == r
      comps := comps ++ [(p, members)]
  pure comps

-- ============================================================================
-- Cross-Collection Atreides WCOJ Envelope & Read Queries
-- ============================================================================

private def queryDeliverySnapshot (msgHex : String) : IO (Option String) := do
  let vS : VarId := 0
  let q := leafPattern MESSAGE_ROLE (.const (genId32 (idBytes msgHex))) (.const (genId32 ATTR_MSG_GROUP_SNAPSHOT)) (.var vS)
  let rows ← solveBatchedIO q
  for row in rows do
    match row.get? vS with
    | some raw =>
      match decodeGenId16? raw with
      | some id16 => return some (bytesToHex id16)
      | none => pure ()
    | none => pure ()
  pure none

private def queryOutbox (mine : List String) : IO (List Envelope) := do
  let vId : VarId := 0
  let vTo : VarId := 1
  let vBody : VarId := 2
  let vCreated : VarId := 3
  let mut out : List Envelope := []
  for me in mine do
    let meVal := genId32 (idBytes me)
    let q := andIO [
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_MESSAGE_ID)),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_FROM)) (.const meVal),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_TO)) (.var vTo),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_BODY)) (.var vBody),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_META_CREATED_AT)) (.var vCreated)
    ]
    let rows ← solveBatchedIO q
    for row in rows do
      match row.get? vId, row.get? vTo, row.get? vBody, row.get? vCreated with
      | some id32, some to32, some bodyH, some createdRaw =>
        match decodeGenId16? id32, decodeGenId16? to32 with
        | some id16, some to16 =>
          if bodyH.size == 32 && isValidTaiInterval32 createdRaw then
            let idHex := bytesToHex id16
            let snap ← queryDeliverySnapshot idHex
            out := out ++ [{
              id := idHex
              fromId := me
              toId := bytesToHex to16
              bodyHandle := bodyH
              createdAtRaw := createdRaw
              createdAtNs := taiOrderedLowerNs createdRaw
              deliveredThrough := snap
            }]
        | _, _ => pure ()
      | _, _, _, _ => pure ()
  pure out

/-- Cross-collection multi-role Atreides WCOJ join:
    `MESSAGE_ROLE` (`?id @ group_snapshot: ?snap`) ⋈ `RELATIONS_ROLE` (`?snap @ group::member: me`)! -/
private def queryInbox (mine : List String) : IO (List Envelope) := do
  let outboxEnvs ← queryOutbox mine
  let sentIds := sortDedupStrings (outboxEnvs.map (·.id))
  let mut raw : List Envelope := []
  for me in mine do
    let meVal := genId32 (idBytes me)
    -- Arm 1: direct delivery (`local::to == me`)
    let vId : VarId := 0
    let vFrom : VarId := 1
    let vBody : VarId := 2
    let vCreated : VarId := 3
    let qDirect := andIO [
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_MESSAGE_ID)),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_FROM)) (.var vFrom),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_TO)) (.const meVal),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_BODY)) (.var vBody),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_META_CREATED_AT)) (.var vCreated)
    ]
    let dRows ← solveBatchedIO qDirect
    for row in dRows do
      match row.get? vId, row.get? vFrom, row.get? vBody, row.get? vCreated with
      | some id32, some from32, some bodyH, some createdRaw =>
        match decodeGenId16? id32, decodeGenId16? from32 with
        | some id16, some from16 =>
          if bodyH.size == 32 && isValidTaiInterval32 createdRaw then
            raw := raw ++ [{
              id := bytesToHex id16
              fromId := bytesToHex from16
              toId := me
              bodyHandle := bodyH
              createdAtRaw := createdRaw
              createdAtNs := taiOrderedLowerNs createdRaw
              deliveredThrough := none
            }]
        | _, _ => pure ()
      | _, _, _, _ => pure ()

    -- Arm 2: TRUE cross-collection Atreides WCOJ join on shared `?snap` (var 5)!
    let vTo : VarId := 2
    let vBodyG : VarId := 3
    let vCreatedG : VarId := 4
    let vSnap : VarId := 5
    let qGroup := andIO [
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_MESSAGE_ID)),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_FROM)) (.var vFrom),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_TO)) (.var vTo),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_BODY)) (.var vBodyG),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_META_CREATED_AT)) (.var vCreatedG),
      leafPattern MESSAGE_ROLE (.var vId) (.const (genId32 ATTR_MSG_GROUP_SNAPSHOT)) (.var vSnap),
      leafPattern RELATIONS_ROLE (.var vSnap) (.const (genId32 ATTR_GROUP_MEMBER)) (.const meVal)
    ]
    let gRows ← solveBatchedIO qGroup
    for row in gRows do
      match row.get? vId, row.get? vFrom, row.get? vTo, row.get? vBodyG, row.get? vCreatedG, row.get? vSnap with
      | some id32, some from32, some to32, some bodyH, some createdRaw, some snap32 =>
        match decodeGenId16? id32, decodeGenId16? from32, decodeGenId16? to32, decodeGenId16? snap32 with
        | some id16, some from16, some to16, some snap16 =>
          if bodyH.size == 32 && isValidTaiInterval32 createdRaw then
            raw := raw ++ [{
              id := bytesToHex id16
              fromId := bytesToHex from16
              toId := bytesToHex to16
              bodyHandle := bodyH
              createdAtRaw := createdRaw
              createdAtNs := taiOrderedLowerNs createdRaw
              deliveredThrough := some (bytesToHex snap16)
            }]
        | _, _, _, _ => pure ()
      | _, _, _, _, _, _ => pure ()
  pure (filterInboxNotSent sentIds raw)

private def isReadBy (msgHex : String) (readers : List String) : IO Bool := do
  let vM : VarId := 0
  let msgVal := genId32 (idBytes msgHex)
  for r in readers do
    let q := andIO [
      leafPattern MESSAGE_ROLE (.var vM) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_READ_ID)),
      leafPattern MESSAGE_ROLE (.var vM) (.const (genId32 ATTR_MSG_ABOUT_MESSAGE)) (.const msgVal),
      leafPattern MESSAGE_ROLE (.var vM) (.const (genId32 ATTR_MSG_READER)) (.const (genId32 (idBytes r)))
    ]
    let rows ← solveBatchedIO q
    if !rows.isEmpty then return true
  pure false

private def personLabel (personHex : String) (supEdges : List (String × String)) : IO String := do
  let snaps ← queryTrackSnapshots RELATIONS_ROLE KIND_PERSON_PROFILE ATTR_PROFILE_OF personHex
  match computeHeads snaps supEdges with
  | .missing => pure s!"{personHex} [profile unavailable]"
  | .unique hid =>
    match ← querySingleHandle RELATIONS_ROLE hid ATTR_META_NAME with
    | none => pure s!"{personHex} [label unavailable]"
    | some nh =>
      match ← observeText nh with
      | .text s => pure s
      | .unavailable _ => pure s!"{personHex} [label unavailable]"
      | .undecodable _ => pure s!"{personHex} [label undecodable]"
  | .forked heads =>
    throw (IO.userError s!"person {personHex} has forked profile snapshots: {String.intercalate ", " heads}")

private def recipientLabel (toHex : String) (deliveredThrough : Option String)
    (supEdges : List (String × String)) : IO String := do
  match deliveredThrough with
  | none => personLabel toHex supEdges
  | some snapHex =>
    match ← querySingleHandle RELATIONS_ROLE snapHex ATTR_META_NAME with
    | none => throw (IO.userError s!"Relations entity {snapHex} has no decodable group projection")
    | some nh =>
      match ← observeText nh with
      | .text s => pure s
      | .unavailable _ => pure s!"{snapHex} [group name unavailable]"
      | .undecodable _ => pure s!"{snapHex} [group name undecodable]"

private def resolvePrefixFrom (prefixIn : String) (candidates : List String) : IO String := do
  let norm := toLowerStr (trimStr prefixIn)
  if norm.isEmpty || norm.length > 32 || !isAllHex norm then
    throw (IO.userError s!"invalid id prefix '{prefixIn}'")
  let unique := sortDedupStrings candidates
  let matches_ := unique.filter fun c => c.startsWith norm
  match matches_ with
  | [] => throw (IO.userError s!"no message matches prefix '{prefixIn}'")
  | [one] => pure one
  | many => throw (IO.userError s!"ambiguous prefix '{prefixIn}': {String.intercalate ", " many}")

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) MCP Tools (ALL 4/4 Message Tools!)
-- ============================================================================

@[export erlkonig_message_v2_send]
def messageV2Send (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["from", "to", "text"]
  let fromIn ← match ← argStr? "from" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "from must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `from`")
  let toIn ← match ← argStr? "to" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "to must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `to`")
  let textIn ← match ← argStr? "text" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "text must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `text`")

  let supEdges ← querySupersedesEdges RELATIONS_ROLE
  let fromHex ← requireUniqueSelector "active person" fromIn (← resolvePerson fromIn supEdges)
  let recipient ← resolveRecipient toIn supEdges
  let (toHex, snapOpt, basisOpt) := match recipient with
    | .person pid => (pid, none, none)
    | .group anchor snap basis =>
      (anchor, some (genId32 (idBytes snap)), some (genId32 basis))

  let bodyH ← putUtf8Blob textIn
  let now32 ← nowTaiInterval
  let rows := envelopeCoreRows
    (genId32 (idBytes fromHex))
    (genId32 (idBytes toHex))
    bodyH
    now32
    snapOpt
    basisOpt
  let msgId16 ← stageIntrinsicEntity MESSAGE_ROLE rows
  let line := s!"[{bytesToHex msgId16}] {fromHex} -> {toHex}: {truncateSingleLine textIn 120}\n"
  pure line.toUTF8

@[export erlkonig_message_v2_list]
def messageV2List (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["reader", "unread", "limit"]
  let readerIn ← match ← argStr? "reader" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "reader must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `reader`")
  let unreadOnly := (← argBool? "unread").getD false
  let limit : Nat ← match ← argInt? "limit" with
    | none => pure 20
    | some n =>
      if n < 0 then throw (IO.userError "limit must be non-negative")
      else pure n.toNat

  let supEdges ← querySupersedesEdges RELATIONS_ROLE
  let readerHex ← requireUniqueSelector "active person" readerIn (← resolvePerson readerIn supEdges)
  let comps ← loadIdentityComponents supEdges
  let mine := settledIdentityFromComps comps readerHex

  let inEnvs ← queryInbox mine
  let outEnvs ← queryOutbox mine
  let tagged : List (Bool × Envelope) :=
    (inEnvs.map fun e => (true, e)) ++ (outEnvs.map fun e => (false, e))
  let sorted := sortBy (fun a b =>
    if a.2.createdAtNs != b.2.createdAtNs then decide (a.2.createdAtNs > b.2.createdAtNs)
    else decide (a.2.id ≤ b.2.id)
  ) tagged
  let mut deduped : List (Bool × Envelope) := []
  let mut seenIds : List String := []
  for item in sorted do
    if !seenIds.any (· == item.2.id) then
      seenIds := seenIds ++ [item.2.id]
      deduped := deduped ++ [item]

  let now32 ← nowTaiInterval
  let nowNs := taiOrderedLowerNs now32
  let mut lines : List String := []
  for (incoming, env) in deduped do
    if lines.length >= limit then break
    let readFlag ← isReadBy env.id mine
    if unreadOnly && !(incoming && !readFlag) then continue
    let fromLbl ← personLabel env.fromId supEdges
    let toLbl ← recipientLabel env.toId env.deliveredThrough supEdges
    let recipientRead ←
      if !incoming && env.deliveredThrough.isNone then
        isReadBy env.id (settledIdentityFromComps comps env.toId)
      else pure false
    let statusStr := match classifyStatus incoming readFlag recipientRead env.deliveredThrough with
      | .unread => "unread"
      | .read => "read"
      | .sent => "sent"
      | .readByRecipient => s!"read-by:{toLbl}"
    let bodyStr ← match ← observeText env.bodyHandle with
      | .text t => pure (renderListBodyText t)
      | .unavailable h => pure s!"[text not here yet: blake3:{bytesToHex h}]"
      | .undecodable h => pure s!"[text is not UTF-8: blake3:{bytesToHex h}]"
    let ageStr := formatAge nowNs env.createdAtNs
    lines := lines ++ [s!"[{env.id}] {ageStr} {fromLbl} -> {toLbl} ({statusStr}) {bodyStr}"]

  if lines.isEmpty then
    pure "No messages.\n".toUTF8
  else
    pure ((String.intercalate "\n" lines) ++ "\n").toUTF8

@[export erlkonig_message_v2_ack]
def messageV2Ack (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "by"]
  let idIn ← match ← argStr? "id" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "id must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `id`")
  let byIn ← match ← argStr? "by" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "by must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `by`")

  let supEdges ← querySupersedesEdges RELATIONS_ROLE
  let readerHex ← requireUniqueSelector "active person" byIn (← resolvePerson byIn supEdges)
  let comps ← loadIdentityComponents supEdges
  let mine := settledIdentityFromComps comps readerHex
  let delivered ← queryInbox mine
  let msgHex ← resolvePrefixFrom idIn (delivered.map (·.id))
  if !delivered.any (fun e => e.id == msgHex) then
    throw (IO.userError s!"message {msgHex} is not in {readerHex}'s inbox")
  let alreadyRead ← isReadBy msgHex mine
  if alreadyRead then
    pure (s!"Message {msgHex} was already read by {readerHex}.\n").toUTF8
  else
    let now32 ← nowTaiInterval
    let readId16 ← stageIntrinsicEntity MESSAGE_ROLE (readCoreRows
      (genId32 (idBytes msgHex))
      (genId32 (idBytes readerHex)))
    stageRootedFacts MESSAGE_ROLE readId16 [(ATTR_MSG_READ_AT, now32)]
    pure (s!"Marked {msgHex} as read by {readerHex}.\n").toUTF8

@[export erlkonig_message_v2_ack_all]
def messageV2AckAll (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["by", "from"]
  let byIn ← match ← argStr? "by" with
    | some s => if (trimStr s).isEmpty then throw (IO.userError "by must not be empty") else pure s
    | none => throw (IO.userError "missing required string field `by`")
  let fromOpt ← argStr? "from"
  match fromOpt with
  | some s => if (trimStr s).isEmpty then throw (IO.userError "from must not be empty")
  | none => pure ()

  let supEdges ← querySupersedesEdges RELATIONS_ROLE
  let readerHex ← requireUniqueSelector "active person" byIn (← resolvePerson byIn supEdges)
  let fromHexOpt : Option String ← match fromOpt with
    | some s => pure (some (← requireUniqueSelector "active person" s (← resolvePerson s supEdges)))
    | none => pure none
  let comps ← loadIdentityComponents supEdges
  let mine := settledIdentityFromComps comps readerHex
  let sendersOpt := fromHexOpt.map (settledIdentityFromComps comps)
  let delivered ← queryInbox mine
  let matchingIds := sortDedupStrings <| delivered.filterMap fun env =>
    match sendersOpt with
    | none => some env.id
    | some ss => if ss.any (· == env.fromId) then some env.id else none

  let now32 ← nowTaiInterval
  let mut ackedCount : Nat := 0
  for msgHex in matchingIds do
    if !(← isReadBy msgHex mine) then
      let readId16 ← stageIntrinsicEntity MESSAGE_ROLE (readCoreRows
        (genId32 (idBytes msgHex))
        (genId32 (idBytes readerHex)))
      stageRootedFacts MESSAGE_ROLE readId16 [(ATTR_MSG_READ_AT, now32)]
      ackedCount := ackedCount + 1

  if ackedCount == 0 then
    pure (s!"No unread messages for {readerHex}.\n").toUTF8
  else
    pure (s!"Marked {ackedCount} message(s) as read by {readerHex}.\n").toUTF8

end MessagesV2
