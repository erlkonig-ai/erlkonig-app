import Lean.Data.Json
import GoalsList
import GoalsRead

open Lean
open GoalsListFaculty
open GoalsReadFaculty

namespace GoalsWriteFaculty

def ATTR_NAME : String := "7fb28c0b48e1924687857310ee230414"
/-- Derived attribute ID for `faculties::schemas::compass::board::mention`. -/
def ATTR_MENTION : String := "d3b5e2ec7766e853c38f2bd4b428021b"
def KIND_PRIORITIZE_ID : String := "6907a81922da6df79966616ea60dec70"
def KIND_DEPRIORITIZE_ID : String := "86c4621538fb0e30cd63bb7a3b847e8b"

/-- Relations collection role ID (`faculties::schemas::relations::DEFAULT_SCOPE_ID`). -/
def RELATIONS_ROLE : String := "a36ab53b3f9b4d52ac6bd473c1f8c4f1"
def KIND_PERSON_ID : String := "d8adde47121f4e7868017463ec860726"
def KIND_GROUP_ID : String := "2cee877c6c996ce66b4572ce8863df04"
def KIND_PERSON_PROFILE_ID : String := "beff639d71f2af70bc01e0dbe99c0304"
def KIND_PERSON_LIFECYCLE_ID : String := "717dced8539a871037affc7893f6ff9f"
def KIND_GROUP_SNAPSHOT_ID : String := "a42e379e89d2f3a52eea7a40771b51bf"
def ATTR_PROFILE_OF : String := "6bb0306aa13b62f7e5490aeb255430e3"
def ATTR_PROFILE_ALIAS : String := "8663728605f1212e3b454d0e7f09fb76"
def ATTR_GROUP_SNAPSHOT_OF : String := "d944552b560826095bceafdaace6df66"
def ATTR_LIFECYCLE_OF : String := "36e4966da6704aa84c44a3e4e8deb70f"
def ATTR_LIFECYCLE_RETIRED : String := "639bd621c86b6b6c39f08d6e97026988"
def BOOL_TRUE_HEX : String := "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
def BOOL_FALSE_HEX : String := "0000000000000000000000000000000000000000000000000000000000000000"

def lowerAsciiChar (c : Char) : Char :=
  if c >= 'A' && c <= 'Z' then Char.ofNat (c.toNat + 32) else c

def toLowerAscii (s : String) : String :=
  charsToString (s.toList.map lowerAsciiChar)

def encodeGenId (idHex32 : String) : String :=
  ZEROS32 ++ toLowerAscii idHex32

theorem decodeGenId_encodeGenId_example :
    decodeGenId (encodeGenId KIND_GOAL_ID) = some KIND_GOAL_ID := by decide

def canonicalStatus (s : String) : Except String String :=
  let v := normalizeStatus s
  if hasNul v then .error s!"status contains a NUL byte: {v}"
  else .ok v

def validateNoNul (label : String) : List String → Except String Unit
  | [] => .ok ()
  | x :: xs =>
    if hasNul x then .error s!"{label} contains a NUL byte: {x}"
    else validateNoNul label xs

def canonicalTags (xs : List String) : Except String (List String) := do
  let trimmed := xs.map trimStr
  validateNoNul "tag" trimmed
  pure (sortDedupStrings trimmed)

theorem validateNoNul_sound (label : String) :
    ∀ (xs : List String), validateNoNul label xs = .ok () → ∀ x, x ∈ xs → hasNul x = false
  | [], _, _, hmem => by cases hmem
  | y :: ys, hok, x, hmem => by
    unfold validateNoNul at hok
    cases hn : hasNul y with
    | true =>
      rw [hn] at hok
      cases hok
    | false =>
      rw [hn] at hok
      cases hmem with
      | head => exact hn
      | tail _ ht => exact validateNoNul_sound label ys hok x ht

/-- Partition canonical requested tags into `(added, held)` against `existing`. -/
def partitionTags (existing : List String) (requested : List String) : List String × List String :=
  let held := requested.filter (fun t => existing.any (· == t))
  let added := requested.filter (fun t => !existing.any (· == t))
  (added, held)

theorem partitionTags_disjoint (existing requested : List String) (t : String) :
    t ∈ (partitionTags existing requested).1 →
    t ∈ (partitionTags existing requested).2 →
    False := by
  unfold partitionTags
  simp only [List.mem_filter]
  intro ⟨_, hnot⟩ ⟨_, hhas⟩
  rw [hhas] at hnot
  cases hnot

theorem partitionTags_complete (existing requested : List String) (t : String) :
    t ∈ requested →
    t ∈ (partitionTags existing requested).1 ∨ t ∈ (partitionTags existing requested).2 := by
  intro hmem
  unfold partitionTags
  cases h : existing.any (· == t) with
  | true =>
    right
    exact List.mem_filter.mpr ⟨hmem, h⟩
  | false =>
    left
    have hnot : (!existing.any (· == t)) = true := by simp [h]
    exact List.mem_filter.mpr ⟨hmem, hnot⟩

def jsonPair (a b : String) : Json :=
  Json.arr #[Json.str a, Json.str b]

def mkEntitySpec
    (aliasName : Option String)
    (existingId : Option String)
    (facts : List (String × String))
    (textFacts : List (String × String)) : Json :=
  let base : List (String × Json) := []
  let base := match aliasName with
    | some a => base ++ [("alias", Json.str a)]
    | none => base
  let base := match existingId with
    | some i => base ++ [("id", Json.str i)]
    | none => base
  let base := if facts.isEmpty then base
    else base ++ [("facts", Json.arr (facts.map fun p => jsonPair p.1 p.2).toArray)]
  let base := if textFacts.isEmpty then base
    else base ++ [("text_facts", Json.arr (textFacts.map fun p => jsonPair p.1 p.2).toArray)]
  Json.mkObj base

def mkGoalsCommit (entities : List Json) : Json :=
  Json.mkObj [
    ("role", Json.str GOALS_ROLE),
    ("entities", Json.arr entities.toArray)
  ]

def outputId (name : String) : Json := Json.mkObj [("alias", Json.str name)]

def okCommitEnvelope (text : Json) (commits : List Json) (notes : List String := []) : String :=
  let j := Json.mkObj [
    ("erlkonig_result", Json.bool true),
    ("text", text),
    ("notes", Json.arr (notes.map Json.str).toArray),
    ("commits", Json.arr commits.toArray)
  ]
  j.compress

def kindCatalogEntities : List Json :=
  let specs : List (String × String) := [
    (KIND_GOAL_ID, "goal"),
    (KIND_STATUS_ID, "status"),
    (KIND_NOTE_ID, "note"),
    (KIND_PRIORITIZE_ID, "prioritize"),
    (KIND_DEPRIORITIZE_ID, "deprioritize"),
    (KIND_PRIORITY_ID, "priority")
  ]
  specs.map fun (kid, label) =>
    mkEntitySpec none (some kid) [] [(ATTR_NAME, label)]

def isAsciiAlnumOrUnderscore (c : Char) : Bool :=
  (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_'

def splitAtChar (c : Char) (cs : List Char) : Option (List Char × List Char) :=
  let rec go (acc : List Char) : List Char → Option (List Char × List Char)
    | [] => none
    | x :: xs =>
      if x == c then some (acc.reverse, xs)
      else go (x :: acc) xs
  go [] cs

/-- Extract `[text](faculty:<hex>)` references from note text, matching `extract_reference_values`. -/
def extractReferenceValues (text : String) : List String :=
  let rec go (fuel : Nat) (cs : List Char) (acc : List String) : List String :=
    match fuel, cs with
    | 0, _ => acc
    | _, [] => acc
    | fuel + 1, ']' :: '(' :: rest =>
      match splitAtChar ')' rest with
      | none => acc
      | some (link, after) =>
        let acc' :=
          match splitAtChar ':' link with
          | none => acc
          | some (facCs, valCs) =>
            let hexCs := valCs.takeWhile isHexChar
            if hexCs.length >= 4 && !facCs.isEmpty && facCs.all isAsciiAlnumOrUnderscore then
              (charsToString facCs ++ ":" ++ charsToString hexCs) :: acc
            else
              acc
        go fuel after acc'
    | fuel + 1, _ :: rest =>
      go fuel rest acc
  let cs := text.toList
  sortDedupStrings (go (cs.length + 1) cs [])

theorem extractReferenceValues_example :
    extractReferenceValues "[wiki](wiki:ABcd1234) [again](wiki:ABcd1234) [git](git:DEADBEEF)" =
      ["git:DEADBEEF", "wiki:ABcd1234"] := by decide

def parseOptStringField (obj : Json) (field : String) : Except String (Option String) :=
  match obj.getObjVal? field with
  | .error _ => pure none
  | .ok .null => pure none
  | .ok (.str s) => pure (some s)
  | .ok _ => throw s!"expected string for `{field}`"

def parseReqStringField (obj : Json) (field : String) : Except String String :=
  match obj.getObjVal? field with
  | .ok (.str s) => pure s
  | _ => throw s!"missing required string field `{field}`"

def parseOptStringArrayField (obj : Json) (field : String) : Except String (List String) :=
  match obj.getObjVal? field with
  | .error _ => pure []
  | .ok .null => pure []
  | .ok (.arr arr) =>
    arr.toList.mapM fun
      | .str s => pure s
      | _ => throw s!"expected string element in `{field}`"
  | .ok _ => throw s!"expected array of strings for `{field}`"

def parseReqStringArrayField (obj : Json) (field : String) : Except String (List String) :=
  match obj.getObjVal? field with
  | .ok (.arr arr) =>
    arr.toList.mapM fun
      | .str s => pure s
      | _ => throw s!"expected string element in `{field}`"
  | _ => throw s!"missing required array field `{field}`"

def checkAllowedKeys (obj : Json) (allowed : List String) : Except String Unit := do
  let entries ← jsonObjToList obj
  for (k, _) in entries do
    if !allowed.any (· == k) then
      throw s!"unknown field `{k}`"

def lookupKey (s : String) : String :=
  toLowerAscii (trimStr s)

def isAsciiAlnum (c : Char) : Bool :=
  (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')

def isWordAlnum (c : Char) : Bool :=
  isAsciiAlnum c || c.toNat >= 128

def isMentionBodyChar (c : Char) : Bool :=
  isAsciiAlnum c || c == '_' || c == '.' || c == '-'

def isMentionTrailChar (c : Char) : Bool :=
  c == '_' || c == '.' || c == '-'

/-- Extract `@label` mention tokens in first-seen order, deduplicated by `lookupKey`,
    matching `faculties::goals::mention_labels`. -/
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
            let label := charsToString trimmedCs
            let key := lookupKey label
            if acc.any (fun seen => lookupKey seen == key) then acc
            else acc ++ [label]
        else acc
      go fuel (some ch) rest acc'
  let cs := text.toList
  go (cs.length + 1) none cs []

theorem mentionLabels_skips_email_and_dedups :
    mentionLabels "ping @Ada. and @ada, not ada@example.org, plus @liora-astra!" =
      ["Ada", "liora-astra"] := by decide

def maximalHeads (ids : List String) (tribles : List Trible) : List String :=
  let superseded := sortDedupStrings <| tribles.filterMap fun t =>
    if ids.any (· == t.e) && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none
  ids.filter fun id => !superseded.any (· == id)

theorem maximalHeads_subset (ids : List String) (tribles : List Trible) (id : String) :
    id ∈ maximalHeads ids tribles → id ∈ ids := by
  unfold maximalHeads
  intro h
  exact (List.mem_filter.mp h).1

def decodeBoolHex (v : String) : Option Bool :=
  if v == BOOL_TRUE_HEX then some true
  else if v == BOOL_FALSE_HEX then some false
  else none

def parseOptionalRelationsBundle (rolesJson : Json) :
    Except String (Option (List Trible × List (String × String))) :=
  match rolesJson.getObjVal? RELATIONS_ROLE with
  | .error _ => pure none
  | .ok relJson => do
    let bundle ← parseRoleBundle relJson
    pure (some bundle)

def personAnchorsOf (tribles : List Trible) : List String :=
  sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_PERSON_ID then some t.e else none

def groupAnchorsOf (tribles : List Trible) : List String :=
  sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_GROUP_ID then some t.e else none

def personProfileHeads (tribles : List Trible) (person : String) : List String :=
  let ids := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_PERSON_PROFILE_ID then some t.e else none
  let complete := ids.filter fun sid =>
    tribles.any (fun t => t.e == sid && t.a == ATTR_PROFILE_OF && decodeGenId t.v == some person) &&
    tribles.any (fun t => t.e == sid && t.a == ATTR_NAME)
  maximalHeads complete tribles

def personLifecycleHeads (tribles : List Trible) (person : String) : List String :=
  let ids := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_PERSON_LIFECYCLE_ID then some t.e else none
  let complete := ids.filter fun sid =>
    tribles.any (fun t => t.e == sid && t.a == ATTR_LIFECYCLE_OF && decodeGenId t.v == some person) &&
    tribles.any (fun t => t.e == sid && t.a == ATTR_LIFECYCLE_RETIRED)
  maximalHeads complete tribles

def groupSnapshotHeads (tribles : List Trible) (groupId : String) : List String :=
  let ids := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_GROUP_SNAPSHOT_ID then some t.e else none
  let complete := ids.filter fun sid =>
    tribles.any (fun t => t.e == sid && t.a == ATTR_GROUP_SNAPSHOT_OF && decodeGenId t.v == some groupId) &&
    tribles.any (fun t => t.e == sid && t.a == ATTR_NAME)
  maximalHeads complete tribles

def profileHeadMatches
    (tribles : List Trible)
    (blobs : List (String × String))
    (headId : String)
    (key : String) : Bool :=
  let handles := tribles.filterMap fun t =>
    if t.e == headId && (t.a == ATTR_NAME || t.a == ATTR_PROFILE_ALIAS) then some t.v else none
  handles.any fun h =>
    match lookupBlob blobs h with
    | some txt => lookupKey txt == key
    | none => false

def groupHeadMatches
    (tribles : List Trible)
    (blobs : List (String × String))
    (headId : String)
    (key : String) : Bool :=
  let handles := tribles.filterMap fun t =>
    if t.e == headId && t.a == ATTR_NAME then some t.v else none
  handles.any fun h =>
    match lookupBlob blobs h with
    | some txt => lookupKey txt == key
    | none => false

def lifecycleHeadRetired (tribles : List Trible) (headId : String) : Option Bool :=
  let vals := tribles.filterMap fun t =>
    if t.e == headId && t.a == ATTR_LIFECYCLE_RETIRED then some t.v else none
  let decoded := vals.filterMap decodeBoolHex
  match decoded with
  | [] => none
  | b :: rest => if rest.all (· == b) then some b else none

def personRetiredVerdict (tribles : List Trible) (person : String) : Option Bool :=
  let heads := personLifecycleHeads tribles person
  if heads.isEmpty then some false
  else
    let verdicts := heads.map (lifecycleHeadRetired tribles)
    if verdicts.all (· == some true) then some true
    else if verdicts.all (· == some false) then some false
    else none

def resolvePersonaId
    (persona : Option String)
    (relOpt : Option (List Trible × List (String × String))) : Except String (Option String) := do
  match persona with
  | none => pure none
  | some raw =>
    let trimmed := trimStr raw
    if trimmed.isEmpty then
      throw "persona must not be empty"
    let norm := toLowerAscii trimmed
    match relOpt with
    | none =>
      if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32 then
        pure (some norm)
      else
        throw s!"persona '{raw}' requires a full 32-character hex id when Relations is not mounted"
    | some (relTribles, relBlobs) =>
      let anchors := personAnchorsOf relTribles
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
        throw s!"unknown persona '{trimmed}'"
      let key := lookupKey trimmed
      let mut settled : List String := []
      let mut forked : List String := []
      let mut retired : List String := []
      for p in anchors do
        if exactId && !idMatches.any (· == p) then
          continue
        let pHeads := personProfileHeads relTribles p
        if pHeads.isEmpty then
          throw s!"person {p} has no profile snapshot"
        let idHit := idMatches.any (· == p)
        let labelHit := !exactId && pHeads.any (fun h => profileHeadMatches relTribles relBlobs h key)
        if !idHit && !labelHit then
          continue
        let ret := personRetiredVerdict relTribles p
        if ret == some true then
          retired := retired ++ [p]
          continue
        if pHeads.length > 1 || ret == none then
          forked := forked ++ [p]
          continue
        settled := settled ++ [p]
      if !forked.isEmpty then
        throw s!"persona '{trimmed}' has forked Relations state"
      match settled with
      | [single] => pure (some single)
      | [] =>
        if !retired.isEmpty then
          throw s!"persona '{trimmed}' is retired"
        else
          throw s!"unknown persona '{trimmed}'"
      | many =>
        throw s!"ambiguous persona '{trimmed}' ({many.length} matches)"

def resolveMentionTargetsForText
    (text : String)
    (relOpt : Option (List Trible × List (String × String))) : List String :=
  match relOpt with
  | none => []
  | some (relTribles, relBlobs) =>
    let labels := mentionLabels text
    if labels.isEmpty then []
    else
      let persons := personAnchorsOf relTribles
      let groups := groupAnchorsOf relTribles
      let hits := labels.flatMap fun label =>
        let key := lookupKey label
        let pHits := persons.filter fun p =>
          let pHeads := personProfileHeads relTribles p
          let matched := pHeads.any (fun h => profileHeadMatches relTribles relBlobs h key)
          if !matched then false
          else
            let lHeads := personLifecycleHeads relTribles p
            let allRetired := !lHeads.isEmpty && lHeads.all (fun h => lifecycleHeadRetired relTribles h == some true)
            !allRetired
        let gHits := groups.filter fun g =>
          let gHeads := groupSnapshotHeads relTribles g
          gHeads.any (fun h => groupHeadMatches relTribles relBlobs h key)
        pHits ++ gHits
      sortDedupStrings hits

def mentionAnnotationEntities (entityRef : String) (targets : List String) : List Json :=
  if targets.isEmpty then []
  else [mkEntitySpec none (some entityRef) (targets.map fun tid => (ATTR_MENTION, encodeGenId tid)) []]

def getNowTaiInterval (env : Json) : Except String String := do
  match env.getObjVal? "now_tai_interval" with
  | .ok (.str s) =>
    if s.length == 64 && s.toList.all isHexChar then pure s.toLower
    else throw s!"invalid now_tai_interval '{s}'"
  | _ => throw "missing host `now_tai_interval` in Lean faculty envelope"

def allGoalIdsOf (tribles : List Trible) : List String :=
  sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_GOAL_ID then some t.e else none

def allNoteIdsOf (tribles : List Trible) : List String :=
  let tagged := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_NOTE_ID then some t.e else none
  tagged.filter fun nid =>
    tribles.any (fun t => t.e == nid && t.a == ATTR_TASK) &&
    tribles.any (fun t => t.e == nid && t.a == ATTR_NOTE)

def resolveNoteId (input : String) (noteIds : List String) : Except String String :=
  let trimmed := (trimStr input).toLower
  if trimmed.length != 32 then
    .error s!"supersedes requires a full 32-char note id: '{trimStr input}'"
  else if !(trimmed.toList.all isHexChar && trimmed != ZEROS32) then
    .error s!"invalid note id '{trimStr input}'"
  else if !noteIds.any (· == trimmed) then
    .error s!"supersedes target is not an existing note: '{trimStr input}'"
  else
    .ok trimmed

def goalTitleOf (tribles : List Trible) (blobs : List (String × String)) (gid : String) : String :=
  let titles := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == gid && t.a == ATTR_TITLE then lookupBlob blobs t.v else none
  titles.head?.getD ""

-- ============================================================================
-- 1. goals_add
-- ============================================================================

def runGoalsAdd (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["title", "status", "parent", "tags", "note", "persona"]

  let title ← parseReqStringField argsJson "title"
  let statusRaw := (← parseOptStringField argsJson "status").getD "todo"
  let status ← canonicalStatus statusRaw
  let parentOpt ← parseOptStringField argsJson "parent"
  let tagsRaw ← parseOptStringArrayField argsJson "tags"
  let tags ← canonicalTags tagsRaw
  let noteOpt ← parseOptStringField argsJson "note"
  let personaOpt ← parseOptStringField argsJson "persona"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let relOpt ← parseOptionalRelationsBundle rolesJson
  let byId ← resolvePersonaId personaOpt relOpt
  let goalIds := allGoalIdsOf tribles

  let parentId ← match parentOpt with
    | none => pure none
    | some p => pure (some (← resolveIdPrefix p goalIds))

  let goalFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_GOAL_ID), (ATTR_CREATED_AT, nowTai)] ++
    (match parentId with | some pid => [(ATTR_PARENT, encodeGenId pid)] | none => [])
  let goalTextFacts : List (String × String) :=
    [(ATTR_TITLE, title)] ++ tags.map (fun t => (ATTR_GOAL_TAG, t))
  let goalEnt := mkEntitySpec (some "goal") none goalFacts goalTextFacts
  let titleMentionEnts := mentionAnnotationEntities "$goal" (resolveMentionTargetsForText title relOpt)

  let statusFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_STATUS_ID),
     (ATTR_STATUS_OF, "$goal"),
     (ATTR_CREATED_AT, nowTai)] ++
    (match byId with | some bid => [(ATTR_BY, encodeGenId bid)] | none => [])
  let statusEnt := mkEntitySpec (some "status_event") none statusFacts [(ATTR_STATUS, status)]

  let added := #[Json.str "Added goal ", outputId "goal", Json.str "\n"]
  let (noteEnts, text) : List Json × Json :=
    match noteOpt with
    | none => ([], Json.arr added)
    | some noteBody =>
      let refs := extractReferenceValues noteBody
      let noteFacts : List (String × String) :=
        [(ATTR_TAG, encodeGenId KIND_NOTE_ID),
         (ATTR_TASK, "$goal"),
         (ATTR_CREATED_AT, nowTai)] ++
        (match byId with | some bid => [(ATTR_BY, encodeGenId bid)] | none => [])
      let noteTextFacts : List (String × String) :=
        [(ATTR_NOTE, noteBody)] ++ refs.map (fun r => (ATTR_REFERENCE, r))
      let noteEnt := mkEntitySpec (some "note") none noteFacts noteTextFacts
      let noteMentionEnts := mentionAnnotationEntities "$note" (resolveMentionTargetsForText noteBody relOpt)
      ([noteEnt] ++ noteMentionEnts, Json.arr (added ++ #[Json.str "Added note ", outputId "note",
        Json.str " to goal ", outputId "goal", Json.str "\n"]))

  let entities := kindCatalogEntities ++ [goalEnt] ++ titleMentionEnts ++ [statusEnt] ++ noteEnts
  pure (text, [mkGoalsCommit entities])

@[export erlkonig_goals_add]
def goalsAddEntry (envelopeStr : String) : String :=
  match runGoalsAdd envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 2. goals_move
-- ============================================================================

def runGoalsMove (envelopeStr : String) : Except String (String × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["id", "status", "persona"]

  let idInput ← parseReqStringField argsJson "id"
  let statusRaw ← parseReqStringField argsJson "status"
  let status ← canonicalStatus statusRaw
  let personaOpt ← parseOptStringField argsJson "persona"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let relOpt ← parseOptionalRelationsBundle rolesJson
  let byId ← resolvePersonaId personaOpt relOpt
  let goalIds := allGoalIdsOf tribles
  let goalId ← resolveIdPrefix idInput goalIds

  let statusFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_STATUS_ID),
     (ATTR_STATUS_OF, encodeGenId goalId),
     (ATTR_CREATED_AT, nowTai)] ++
    (match byId with | some bid => [(ATTR_BY, encodeGenId bid)] | none => [])
  let statusEnt := mkEntitySpec (some "status_event") none statusFacts [(ATTR_STATUS, status)]
  let entities := kindCatalogEntities ++ [statusEnt]
  pure (s!"Moved goal {goalId} to {status}\n", [mkGoalsCommit entities])

@[export erlkonig_goals_move]
def goalsMoveEntry (envelopeStr : String) : String :=
  match runGoalsMove envelopeStr with
  | .ok (text, commits) => okCommitEnvelope (Json.str text) commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 3. goals_tag
-- ============================================================================

def runGoalsTag (envelopeStr : String) : Except String (String × List Json) := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["id", "tags"]

  let idInput ← parseReqStringField argsJson "id"
  let tagsRaw ← parseReqStringArrayField argsJson "tags"
  let tags ← canonicalTags tagsRaw
  if tags.isEmpty then
    throw "at least one tag is required"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson
  let goalIds := allGoalIdsOf tribles
  let goalId ← resolveIdPrefix idInput goalIds

  if !goalIds.any (· == goalId) then
    throw s!"no goal {goalId} in this view; tags are added to existing goals only"

  let existingTags := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == goalId && t.a == ATTR_GOAL_TAG then lookupBlob blobs t.v else none

  let (added, held) := partitionTags existingTags tags
  let mut text := ""
  if !added.isEmpty then
    text := text ++ s!"Tagged goal {goalId}: {String.intercalate ", " added}\n"
  if !held.isEmpty then
    text := text ++ s!"Goal {goalId} already has: {String.intercalate ", " held}\n"

  let commits :=
    if added.isEmpty then []
    else
      let tagEnt := mkEntitySpec none (some goalId) [] (added.map fun t => (ATTR_GOAL_TAG, t))
      [mkGoalsCommit (kindCatalogEntities ++ [tagEnt])]
  pure (text, commits)

@[export erlkonig_goals_tag]
def goalsTagEntry (envelopeStr : String) : String :=
  match runGoalsTag envelopeStr with
  | .ok (text, commits) => okCommitEnvelope (Json.str text) commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 4. goals_note
-- ============================================================================

def runGoalsNote (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["id", "note", "tags", "references", "supersedes", "persona"]

  let idInput ← parseReqStringField argsJson "id"
  let noteBody ← parseReqStringField argsJson "note"
  let tagsRaw ← parseOptStringArrayField argsJson "tags"
  let tags ← canonicalTags tagsRaw
  let refsRaw ← parseOptStringArrayField argsJson "references"
  for r in refsRaw do
    if (trimStr r).isEmpty then
      throw s!"reference must not be empty: \"{r}\""
  let refs := sortDedupStrings (refsRaw ++ extractReferenceValues noteBody)
  let supRaw ← parseOptStringArrayField argsJson "supersedes"
  let personaOpt ← parseOptStringField argsJson "persona"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let relOpt ← parseOptionalRelationsBundle rolesJson
  let byId ← resolvePersonaId personaOpt relOpt
  let goalIds := allGoalIdsOf tribles
  let noteIds := allNoteIdsOf tribles

  let goalId ← resolveIdPrefix idInput goalIds
  let supIds ← supRaw.mapM (fun s => resolveNoteId s noteIds)
  let supIds := sortDedupStrings supIds

  let noteFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_NOTE_ID),
     (ATTR_TASK, encodeGenId goalId),
     (ATTR_CREATED_AT, nowTai)] ++
    (match byId with | some bid => [(ATTR_BY, encodeGenId bid)] | none => []) ++
    supIds.map (fun sid => (ATTR_SUPERSEDES, encodeGenId sid))
  let noteTextFacts : List (String × String) :=
    [(ATTR_NOTE, noteBody)] ++
    tags.map (fun t => (ATTR_GOAL_TAG, t)) ++
    refs.map (fun r => (ATTR_REFERENCE, r))
  let noteEnt := mkEntitySpec (some "note") none noteFacts noteTextFacts
  let noteMentionEnts := mentionAnnotationEntities "$note" (resolveMentionTargetsForText noteBody relOpt)
  let entities := kindCatalogEntities ++ [noteEnt] ++ noteMentionEnts
  pure (Json.arr #[Json.str "Added note ", outputId "note", Json.str s!" to goal {goalId}\n"], [mkGoalsCommit entities])

@[export erlkonig_goals_note]
def goalsNoteEntry (envelopeStr : String) : String :=
  match runGoalsNote envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 5. goals_prioritize & 6. goals_deprioritize
-- ============================================================================

/-- Extract current priority snapshots per goal and over-edges from `tribles`. -/
def currentPriorityState (tribles : List Trible) :
    List (String × List String) × List (String × String) × List (String × String) :=
  let snapIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_PRIORITY_ID then some t.e else none
  let snapGoalPairs := snapIds.flatMap fun sid =>
    let times := tribles.filterMap fun t =>
      if t.e == sid && t.a == ATTR_CREATED_AT then some t.v else none
    if times.isEmpty then []
    else
      let gs := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == sid && t.a == ATTR_PRIORITY_OF then decodeGenId t.v else none
      let maxLo := (times.filterMap decodeIntervalLower).foldl (fun acc lo =>
        match acc with
        | none => some lo
        | some b => if decide (b < lo) then some lo else some b
      ) none
      gs.map fun g => (sid, g, maxLo)
  let overEdges := snapIds.flatMap fun sid =>
    let lows := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == sid && t.a == ATTR_OVER then decodeGenId t.v else none
    lows.map fun l => (sid, l)
  let goalsWithSnaps := sortDedupStrings (snapGoalPairs.map fun p => p.2.1)
  let currentPerGoal : List (String × List String) := goalsWithSnaps.map fun g =>
    let cands := snapGoalPairs.filter fun p => p.2.1 == g
    let best := cands.foldl (fun acc c =>
      match acc with
      | none => some c
      | some b =>
        let bk := (b.2.2, b.1)
        let ck := (c.2.2, c.1)
        if pairMax bk ck == ck && bk != ck then some c else some b
    ) none
    match best with
    | none => (g, [])
    | some b => (g, [b.1])
  let snapToGoal : List (String × String) := snapGoalPairs.map fun p => (p.1, p.2.1)
  (currentPerGoal, overEdges, snapToGoal)

def lookupCurrentSnaps (currentPerGoal : List (String × List String)) (g : String) : List String :=
  match currentPerGoal.find? (fun p => p.1 == g) with
  | some p => p.2
  | none => []

/-- Compute goal-level priority edges (explicit + child-before-parent) after `higherId` gets a new snapshot over `lowers`. -/
def priorityEdgesAfter
    (tribles : List Trible)
    (higherId : String)
    (lowers : List String) : List (String × String) :=
  let (cur0, over0, s2g0) := currentPriorityState tribles
  let (cur1, s2g1, ranked) := lowers.foldl (fun (acc : List (String × List String) × List (String × String) × List String) l =>
    let (c, s2g, r) := acc
    let existing := lookupCurrentSnaps c l
    if !existing.isEmpty then
      (c, s2g, r ++ existing)
    else
      let bot := s!"__hyp_bot_{l}"
      let c' := (l, [bot]) :: c.filter (fun p => p.1 != l)
      (c', (bot, l) :: s2g, bot :: r)
  ) (cur0, s2g0, [])
  let newSnap := s!"__hyp_new_{higherId}"
  let cur2 := (higherId, [newSnap]) :: cur1.filter (fun p => p.1 != higherId)
  let s2g2 := (newSnap, higherId) :: s2g1
  let over2 := (sortDedupStrings ranked).map (fun r => (newSnap, r)) ++ over0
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
  let childEdges := tribles.filterMap fun t =>
    if t.a == ATTR_PARENT then
      match decodeGenId t.v with
      | some pid => if t.e != pid then some (t.e, pid) else none
      | none => none
    else none
  dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 <= b.1) else decide (a.2 <= b.2)
  ) (explicitEdges ++ childEdges)

def isParentAncestor (tribles : List Trible) (fromGoal toGoal : String) : Bool :=
  if fromGoal == toGoal then true
  else
    let parentEdges := tribles.filterMap fun t =>
      if t.a == ATTR_PARENT then
        match decodeGenId t.v with
        | some pid => some (t.e, pid)
        | none => none
      else none
    reachesFrom parentEdges [fromGoal] toGoal

def checkNotSelfPriority (higher lower : String) : Except String Unit :=
  if higher == lower then .error "cannot prioritize a goal over itself"
  else .ok ()

theorem checkNotSelfPriority_refuses_self (g : String) :
    checkNotSelfPriority g g = .error "cannot prioritize a goal over itself" := by
  simp [checkNotSelfPriority]

def authorPriorityEntities
    (currentPerGoal : List (String × List String))
    (higherId : String)
    (lowers : List String)
    (nowTai : String)
    (byId : Option String) : List Json :=
  let (botEnts, overSpecs) := lowers.foldl (fun (acc : List Json × List String) l =>
    let (ents, specs) := acc
    let existing := lookupCurrentSnaps currentPerGoal l
    if !existing.isEmpty then
      (ents, specs ++ existing.map encodeGenId)
    else
      let aliasName := s!"bot_{l}"
      let botFacts := [
        (ATTR_TAG, encodeGenId KIND_PRIORITY_ID),
        (ATTR_PRIORITY_OF, encodeGenId l),
        (ATTR_CREATED_AT, nowTai)
      ]
      let botEnt := mkEntitySpec (some aliasName) none botFacts []
      let byEnts := match byId with
        | some bid => [mkEntitySpec none (some s!"${aliasName}") [(ATTR_BY, encodeGenId bid)] []]
        | none => []
      (ents ++ [botEnt] ++ byEnts, specs ++ [s!"${aliasName}"])
  ) ([], [])
  let snapFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_PRIORITY_ID),
     (ATTR_PRIORITY_OF, encodeGenId higherId),
     (ATTR_CREATED_AT, nowTai)] ++
    (sortDedupStrings overSpecs).map (fun ov => (ATTR_OVER, ov))
  let snapEnt := mkEntitySpec (some "snap") none snapFacts []
  let snapByEnts := match byId with
    | some bid => [mkEntitySpec none (some "$snap") [(ATTR_BY, encodeGenId bid)] []]
    | none => []
  kindCatalogEntities ++ botEnts ++ [snapEnt] ++ snapByEnts

def displayTitleOrQ (s : String) : String :=
  if s.isEmpty then "?" else s

def runGoalsPrioritize (envelopeStr : String) : Except String (String × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["higher", "over", "persona"]

  let higherIn ← parseReqStringField argsJson "higher"
  let overIn ← parseReqStringField argsJson "over"
  let personaOpt ← parseOptStringField argsJson "persona"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson
  let relOpt ← parseOptionalRelationsBundle rolesJson
  let byId ← resolvePersonaId personaOpt relOpt
  let goalIds := allGoalIdsOf tribles

  let higherId ← resolveIdPrefix higherIn goalIds
  let lowerId ← resolveIdPrefix overIn goalIds
  checkNotSelfPriority higherId lowerId

  let (explicitEdges, _, _) := computeExplicitAndAllPriorityEdges goalIds tribles
  let existingLowers := explicitEdges.filterMap fun p =>
    if p.1 == higherId && p.2 != higherId then some p.2 else none
  let plannedLowers := sortDedupStrings (lowerId :: existingLowers)

  let afterEdges := priorityEdgesAfter tribles higherId plannedLowers
  let onCycle := afterEdges.any fun p =>
    p.1 == higherId && reachesFrom afterEdges [p.2] higherId
  if onCycle then
    if isParentAncestor tribles higherId lowerId || isParentAncestor tribles lowerId higherId then
      throw "children are implicitly prioritized over their parents"
    else
      throw "would create a priority cycle"

  let (currentPerGoal, _, _) := currentPriorityState tribles
  let entities := authorPriorityEntities currentPerGoal higherId plannedLowers nowTai byId
  let hTitle := displayTitleOrQ (goalTitleOf tribles blobs higherId)
  let lTitle := displayTitleOrQ (goalTitleOf tribles blobs lowerId)
  pure (s!"{hTitle} > {lTitle}\n", [mkGoalsCommit entities])

@[export erlkonig_goals_prioritize]
def goalsPrioritizeEntry (envelopeStr : String) : String :=
  match runGoalsPrioritize envelopeStr with
  | .ok (text, commits) => okCommitEnvelope (Json.str text) commits
  | .error msg => errEnvelope msg

def runGoalsDeprioritize (envelopeStr : String) : Except String (String × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["higher", "over", "persona"]

  let higherIn ← parseReqStringField argsJson "higher"
  let overIn ← parseReqStringField argsJson "over"
  let personaOpt ← parseOptStringField argsJson "persona"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson
  let relOpt ← parseOptionalRelationsBundle rolesJson
  let byId ← resolvePersonaId personaOpt relOpt
  let goalIds := allGoalIdsOf tribles

  let higherId ← resolveIdPrefix higherIn goalIds
  let lowerId ← resolveIdPrefix overIn goalIds

  let (explicitEdges, _, _) := computeExplicitAndAllPriorityEdges goalIds tribles
  if !explicitEdges.any (fun p => p.1 == higherId && p.2 == lowerId) then
    throw "no active priority relationship between these goals"

  let plannedLowers := sortDedupStrings <| explicitEdges.filterMap fun p =>
    if p.1 == higherId && p.2 != higherId && p.2 != lowerId then some p.2 else none

  let (currentPerGoal, _, _) := currentPriorityState tribles
  let entities := authorPriorityEntities currentPerGoal higherId plannedLowers nowTai byId
  let hTitle := displayTitleOrQ (goalTitleOf tribles blobs higherId)
  let lTitle := displayTitleOrQ (goalTitleOf tribles blobs lowerId)
  pure (s!"Removed: {hTitle} > {lTitle}\n", [mkGoalsCommit entities])

@[export erlkonig_goals_deprioritize]
def goalsDeprioritizeEntry (envelopeStr : String) : String :=
  match runGoalsDeprioritize envelopeStr with
  | .ok (text, commits) => okCommitEnvelope (Json.str text) commits
  | .error msg => errEnvelope msg

end GoalsWriteFaculty
