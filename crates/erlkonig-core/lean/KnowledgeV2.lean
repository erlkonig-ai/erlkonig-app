import Atreides
import AtreidesHost
import TribleId
import KnowledgeCore

open Atreides
open AtreidesHost
open KnowledgeCore

/-!
# 14/14 Pure-Pile Zero-JSON `Knowledge` & `KnowledgeHealth` MCP Tools (ABI v2 `HostBytes`)

Migrates ALL 6/6 `KnowledgeHealth` MCP tools plus 8 core pure-pile `Knowledge`
MCP tools directly onto ABI v2 (`HostBytes` + Lean `Atreides` WCOJ, zero edits
to any Rust runtime file or existing Lean module):
- `KnowledgeHealth` (6/6 — complete faculty):
  `knowledge_health`, `knowledge_tag_counts`, `knowledge_quality`,
  `knowledge_hubs`, `knowledge_risk`, `knowledge_orphans`
- `Knowledge` (8 pure-pile DAG, tag, diff, and link-audit tools):
  `knowledge_show`, `knowledge_list`, `knowledge_history`, `knowledge_diff`,
  `knowledge_tag_list`, `knowledge_tag_mint`, `knowledge_links`, `knowledge_check`

Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
-/

namespace KnowledgeV2

-- ============================================================================
-- Low-Level Helpers & Atreides Queries over `KNOWLEDGE_ROLE`
-- ============================================================================

private def hexFromGenId? (raw32 : ByteArray) : Option String :=
  (decodeGenId16? raw32).map bytesToHex

private def toUpperStr (s : String) : String :=
  charsToStr (s.toList.map fun c =>
    if 'a' ≤ c && c ≤ 'z' then Char.ofNat (c.toNat - 32) else c)

private def listGet? : List α → Nat → Option α
  | [], _ => none
  | x :: _, 0 => some x
  | _ :: xs, n + 1 => listGet? xs n

private def requireKnowledgeRole : IO Unit := do
  if !(← isRolePresent KNOWLEDGE_ROLE) then
    throw (IO.userError "workspace collection role \"knowledge\" is unconfigured")

private def argInt? (key : String) : IO (Option Int) := do
  let resp ← hostOp OP_ARG_GET key.toUTF8
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 4 && resp.size >= 9 then
    let raw := readU64LE resp 1
    let signBit : Nat := Nat.pow 2 63
    if raw >= signBit then
      pure (some ((raw : Int) - ((Nat.pow 2 64 : Nat) : Int)))
    else
      pure (some (raw : Int))
  else
    throw (IO.userError s!"argument '{key}' must be an integer")

private def requireStrArg (key : String) : IO String := do
  match ← argStr? key with
  | some s => pure s
  | none => throw (IO.userError s!"missing required string field `{key}`")

private def readTextStrict (handle32 : ByteArray) : IO String := do
  match ← getUtf8Blob? handle32 with
  | some s => pure s
  | none => throw (IO.userError s!"read Knowledge text payload {bytesToHex handle32}")

private def queryEntityAttrVals (role16 : ByteArray) (entityHex : String) (attr16 : ByteArray) :
    IO (List ByteArray) := do
  let vV : VarId := 0
  let c := leafPattern role16 (.const (genId32 (idBytes entityHex))) (.const (genId32 attr16)) (.var vV)
  let rows ← solveBatchedIO c
  let mut out : List ByteArray := []
  for r in rows do
    if let some v32 := r.get? vV then
      out := v32 :: out
  pure out

private def queryEntityAttrIds (role16 : ByteArray) (entityHex : String) (attr16 : ByteArray) :
    IO (List String) := do
  let vals ← queryEntityAttrVals role16 entityHex attr16
  pure (sortDedupStrings (vals.filterMap hexFromGenId?))

private def queryAttrPairs (role16 attr16 : ByteArray) : IO (List (String × ByteArray)) := do
  let vE : VarId := 0
  let vV : VarId := 1
  let c := leafPattern role16 (.var vE) (.const (genId32 attr16)) (.var vV)
  let rows ← solveBatchedIO c
  let mut out : List (String × ByteArray) := []
  for r in rows do
    match r.get? vE, r.get? vV with
    | some e32, some v32 =>
      if let some eHex := hexFromGenId? e32 then
        out := (eHex, v32) :: out
    | _, _ => pure ()
  pure out

private def querySubjectsOf (role16 attr16 : ByteArray) (obj32 : ByteArray) : IO (List String) := do
  let vE : VarId := 0
  let c := leafPattern role16 (.var vE) (.const (genId32 attr16)) (.const obj32)
  let rows ← solveBatchedIO c
  let mut out : List String := []
  for r in rows do
    if let some e32 := r.get? vE then
      if let some h := hexFromGenId? e32 then
        out := h :: out
  pure (sortDedupStrings out)

-- ============================================================================
-- Revision DAG & Frontier Queries (Matching `faculties/src/knowledge.rs`)
-- ============================================================================

private def queryRevisionIds : IO (List String) := do
  let vId : VarId := 0
  let vT : VarId := 1
  let vC : VarId := 2
  let vA : VarId := 3
  let cNative := andIO
    [ leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_REVISION))
    , leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_WIKI_TITLE)) (.var vT)
    , leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_WIKI_CONTENT)) (.var vC)
    , leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_WIKI_AUTHOR)) (.var vA) ]
  let cLegacy := andIO
    [ leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_VERSION_ID))
    , leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_WIKI_TITLE)) (.var vT)
    , leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_WIKI_CONTENT)) (.var vC) ]
  let rNat ← solveBatchedIO cNative
  let rLeg ← solveBatchedIO cLegacy
  let mut ids : List String := []
  for r in rNat do
    match r.get? vId, r.get? vA with
    | some id32, some a32 =>
      if (decodeGenId16? a32).isSome then
        if let some h := hexFromGenId? id32 then ids := h :: ids
    | _, _ => pure ()
  for r in rLeg do
    if let some id32 := r.get? vId then
      if let some h := hexFromGenId? id32 then ids := h :: ids
  pure (sortDedupStrings ids)

private def isRevisionId (idHex : String) : IO Bool := do
  let vT : VarId := 0
  let vC : VarId := 1
  let vA : VarId := 2
  let cNative := andIO
    [ leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_REVISION))
    , leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_WIKI_TITLE)) (.var vT)
    , leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_WIKI_CONTENT)) (.var vC)
    , leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_WIKI_AUTHOR)) (.var vA) ]
  let rNat ← solveBatchedIO cNative
  if rNat.any (fun r => match r.get? vA with | some a32 => (decodeGenId16? a32).isSome | none => false) then
    return true
  let cLegacy := andIO
    [ leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_VERSION_ID))
    , leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_WIKI_TITLE)) (.var vT)
    , leafPattern KNOWLEDGE_ROLE (.const (genId32 (idBytes idHex))) (.const (genId32 ATTR_WIKI_CONTENT)) (.var vC) ]
  let rLeg ← solveBatchedIO cLegacy
  pure (!rLeg.isEmpty)

private def isSuperseded (idHex : String) : IO Bool := do
  let vS : VarId := 0
  let c := leafPattern KNOWLEDGE_ROLE (.var vS) (.const (genId32 ATTR_META_SUPERSEDES)) (.const (genId32 (idBytes idHex)))
  let rows ← solveBatchedIO c
  pure (!rows.isEmpty)

private def queryAuthorships (revHex : String) : IO (List AuthorshipRecord) := do
  let vId : VarId := 0
  let c := andIO
    [ leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_AUTHORSHIP))
    , leafPattern KNOWLEDGE_ROLE (.var vId) (.const (genId32 ATTR_WIKI_REVISION)) (.const (genId32 (idBytes revHex))) ]
  let rows ← solveBatchedIO c
  let mut ids : List String := []
  for r in rows do
    if let some id32 := r.get? vId then
      if let some h := hexFromGenId? id32 then ids := h :: ids
  let mut out : List AuthorshipRecord := []
  for aid in sortDedupStrings ids do
    let authors ← queryEntityAttrIds KNOWLEDGE_ROLE aid ATTR_WIKI_AUTHOR
    let timesRaw ← queryEntityAttrVals KNOWLEDGE_ROLE aid ATTR_META_CREATED_AT
    let times := sortDedupBytes (timesRaw.filter isValidTaiInterval32)
    let authOpts : List (Option String) := if authors.isEmpty then [none] else authors.map some
    let timeOpts : List (Option ByteArray) := if times.isEmpty then [none] else times.map some
    for a in authOpts do
      for t in timeOpts do
        out := out ++ [{ id := aid, author := a, authoredAt := t }]
  pure out

private def queryRevisionRecords (revHex : String) : IO (List RevisionRecord) := do
  let titles := sortDedupBytes (← queryEntityAttrVals KNOWLEDGE_ROLE revHex ATTR_WIKI_TITLE)
  let contents := sortDedupBytes (← queryEntityAttrVals KNOWLEDGE_ROLE revHex ATTR_WIKI_CONTENT)
  if titles.isEmpty || contents.isEmpty then
    return []
  let allTags ← queryEntityAttrIds KNOWLEDGE_ROLE revHex ATTR_META_TAG
  let kindRevHex := bytesToHex KIND_REVISION
  let kindVerHex := bytesToHex KIND_VERSION_ID
  let isNative := allTags.any (· == kindRevHex)
  let isLegacy := allTags.any (· == kindVerHex)
  let userTags := allTags.filter fun t => t != kindRevHex && t != kindVerHex
  let supersedes ← queryEntityAttrIds KNOWLEDGE_ROLE revHex ATTR_META_SUPERSEDES
  let authorships ← queryAuthorships revHex
  let legacyTimes := sortDedupBytes ((← queryEntityAttrVals KNOWLEDGE_ROLE revHex ATTR_META_CREATED_AT).filter isValidTaiInterval32)
  let authors ← queryEntityAttrIds KNOWLEDGE_ROLE revHex ATTR_WIKI_AUTHOR
  let mut out : List RevisionRecord := []
  if isNative then
    for th in titles do
      for ch in contents do
        for a in authors do
          out := out ++ [{
            id := revHex
            title := th
            content := ch
            tags := userTags
            supersedes := supersedes
            author := some a
            native := true
            legacyCreatedAt := []
            authorships := authorships
          }]
  if isLegacy then
    let authOpts : List (Option String) := if authors.isEmpty then [none] else authors.map some
    for th in titles do
      for ch in contents do
        for a in authOpts do
          out := out ++ [{
            id := revHex
            title := th
            content := ch
            tags := userTags
            supersedes := supersedes
            author := a
            native := false
            legacyCreatedAt := legacyTimes
            authorships := authorships
          }]
  pure out

private def revisionAuthoredAt? (r : RevisionRecord) : Option ByteArray :=
  if r.native then
    let times := r.authorships.filterMap (·.authoredAt)
    match sortDedupBytes times with
    | t :: _ => some t
    | [] => none
  else
    match r.legacyCreatedAt.reverse with
    | t :: _ => some t
    | [] => none

private def queryEntryMembers (seedHex : String) : IO (Option (List String)) := do
  if !(← isRevisionId seedHex) then
    return none
  let mut members : List String := [seedHex]
  let mut pending : List String := [seedHex]
  while !pending.isEmpty do
    match pending with
    | [] => break
    | cur :: rest =>
      pending := rest
      let preds ← queryEntityAttrIds KNOWLEDGE_ROLE cur ATTR_META_SUPERSEDES
      let succs ← querySubjectsOf KNOWLEDGE_ROLE ATTR_META_SUPERSEDES (genId32 (idBytes cur))
      for adj in sortDedupStrings (preds ++ succs) do
        if !members.any (· == adj) then
          if ← isRevisionId adj then
            members := adj :: members
            pending := adj :: pending
  pure (some (sortDedupStrings members))

private def queryEntry (seedHex : String) : IO (Option EntryRecord) := do
  match ← queryEntryMembers seedHex with
  | none => pure none
  | some members =>
    let mut roots : List String := []
    let mut frontier : List RevisionRecord := []
    for m in members do
      let preds ← queryEntityAttrIds KNOWLEDGE_ROLE m ATTR_META_SUPERSEDES
      if !preds.any (fun p => members.any (· == p)) then
        roots := roots ++ [m]
      if !(← isSuperseded m) then
        let recs ← queryRevisionRecords m
        frontier := frontier ++ recs
    pure (some { roots := roots, members := members, frontier := frontier })

private def queryAllEntries : IO (List EntryRecord) := do
  let mut remaining ← queryRevisionIds
  let mut out : List EntryRecord := []
  while !remaining.isEmpty do
    match remaining with
    | [] => break
    | seed :: _ =>
      match ← queryEntry seed with
      | some e =>
        remaining := remaining.filter fun id => !e.members.any (· == id)
        out := out ++ [e]
      | none =>
        remaining := remaining.filter (· != seed)
  pure (sortBy (fun a b => decide (a.label ≤ b.label)) out)

private def optBytesLt (a b : Option ByteArray) : Bool :=
  match a, b with
  | none, none => false
  | none, some _ => true
  | some _, none => false
  | some x, some y => !(TribleId.bytesEq x y) && bytesLe x y

private def optBytesEq (a b : Option ByteArray) : Bool :=
  match a, b with
  | none, none => true
  | some x, some y => TribleId.bytesEq x y
  | _, _ => false

private def queryEntryHistory (entry : EntryRecord) : IO (List RevisionRecord) := do
  let members := entry.members
  let mut predsMap : List (String × List String) := []
  let mut recsMap : List (String × List RevisionRecord) := []
  let mut timeMap : List (String × Option ByteArray) := []
  for m in members do
    let preds ← queryEntityAttrIds KNOWLEDGE_ROLE m ATTR_META_SUPERSEDES
    let inEntry := preds.filter fun p => members.any (· == p)
    predsMap := (m, inEntry) :: predsMap
    let recs ← queryRevisionRecords m
    recsMap := (m, recs) :: recsMap
    let times := sortDedupBytes (recs.filterMap revisionAuthoredAt?)
    let minT := match times with | t :: _ => some t | [] => none
    timeMap := (m, minT) :: timeMap
  let lookupPreds (id : String) := (predsMap.find? (·.1 == id)).map (·.2) |>.getD []
  let lookupRecs (id : String) := (recsMap.find? (·.1 == id)).map (·.2) |>.getD []
  let lookupTime (id : String) := (timeMap.find? (·.1 == id)).map (·.2) |>.getD none
  let orderLe (a b : String) : Bool :=
    let ta := lookupTime a
    let tb := lookupTime b
    if !optBytesEq ta tb then optBytesLt ta tb
    else decide (a ≤ b)

  let mut emitted : List String := []
  let mut output : List RevisionRecord := []
  while emitted.length < members.length do
    let unemitted := members.filter fun m => !emitted.any (· == m)
    let ready0 := unemitted.filter fun m =>
      (lookupPreds m).all fun p => emitted.any (· == p)
    let ready :=
      if ready0.isEmpty then
        match sortBy orderLe unemitted with
        | first :: _ => [first]
        | [] => []
      else
        sortBy orderLe ready0
    if ready.isEmpty then break
    for id in ready do
      emitted := id :: emitted
      output := output ++ lookupRecs id
  pure output

-- ============================================================================
-- Tag Name / Tag Lookup / Original Source Citations / Relations Writer Labels
-- ============================================================================

private def queryTagName (tagHex : String) : IO String := do
  let hs ← queryEntityAttrVals KNOWLEDGE_ROLE tagHex ATTR_META_NAME
  if hs.isEmpty then
    pure ((tagSpecLabel? tagHex).getD tagHex)
  else
    let mut names : List String := []
    for h in sortDedupBytes hs do
      names := (← readTextStrict h) :: names
    pure (joinSep " / " (sortDedupStrings names))

private def queryTagIdsNamed (raw : String) : IO (List String) := do
  let wanted := toLowerStr (trimStr raw)
  let pairs ← queryAttrPairs KNOWLEDGE_ROLE ATTR_META_NAME
  let mut out : List String := []
  for (idHex, h) in pairs do
    let name ← readTextStrict h
    if toLowerStr name == wanted then
      out := idHex :: out
  pure (sortDedupStrings out)

private def formatTagsSuffix (tagHexes : List String) : IO String := do
  if tagHexes.isEmpty then
    return ""
  let mut names : List String := []
  for t in tagHexes do
    names := names ++ [← queryTagName t]
  pure s!" [{joinSep ", " names}]"

private def contentWithOriginalSources (revHex content : String) : IO String := do
  let vS : VarId := 0
  let vH : VarId := 1
  let c := andIO
    [ leafPattern KNOWLEDGE_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_SOURCE_PROVENANCE))
    , leafPattern KNOWLEDGE_ROLE (.var vS) (.const (genId32 ATTR_WIKI_REVISION)) (.const (genId32 (idBytes revHex)))
    , leafPattern KNOWLEDGE_ROLE (.var vS) (.const (genId32 ATTR_WIKI_REFERENCES_FILE_CONTENT)) (.var vH) ]
  let rows ← solveBatchedIO c
  let mut handles : List ByteArray := []
  for r in rows do
    if let some h32 := r.get? vH then
      handles := h32 :: handles
  let mut out := content
  for h32 in sortDedupBytes handles do
    let citation := s!"#link(\"files:{bytesToHex h32}\")[Originalquelle]"
    if (out.splitOn citation).length == 1 then
      out := out ++ "\n\n" ++ citation ++ "\n"
  pure out

private def queryWriterLabel (writerHex : String) : IO String := do
  if !(← isRolePresent RELATIONS_ROLE) then
    return writerHex
  let tags ← queryEntityAttrIds RELATIONS_ROLE writerHex ATTR_META_TAG
  let checkProfile (profTag : ByteArray) : IO (Option String) := do
    let vId : VarId := 0
    let vL : VarId := 1
    let c := andIO
      [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 profTag))
      , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_PROFILE_OF)) (.const (genId32 (idBytes writerHex)))
      , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_NAME)) (.var vL) ]
    let rows ← solveBatchedIO c
    let mut ids : List String := []
    for r in rows do
      if let some id32 := r.get? vId then
        if let some h := hexFromGenId? id32 then ids := h :: ids
    let uniqueIds := sortDedupStrings ids
    let mut sup : List String := []
    for sid in uniqueIds do
      sup := (← queryEntityAttrIds RELATIONS_ROLE sid ATTR_META_SUPERSEDES) ++ sup
    let heads := uniqueIds.filter fun id => !sup.any (· == id)
    match heads with
    | [head] =>
      let hs := sortDedupBytes (← queryEntityAttrVals RELATIONS_ROLE head ATTR_META_NAME)
      match hs with
      | h :: _ => getUtf8Blob? h
      | [] => pure none
    | _ => pure none
  if tags.any (· == bytesToHex KIND_PERSON_ID) then
    if let some lbl ← checkProfile KIND_PERSON_PROFILE then return lbl
  if tags.any (· == bytesToHex KIND_ORGANISATION) then
    if let some lbl ← checkProfile KIND_ORGANISATION_PROFILE then return lbl
  pure writerHex

-- ============================================================================
-- FrontierModel Loader (Shared by `knowledge_links`, `knowledge_check`, & all 6 Health tools)
-- ============================================================================

private def assocAddNat (m : List (String × List Nat)) (k : String) (v : Nat) : List (String × List Nat) :=
  match m with
  | [] => [(k, [v])]
  | (k0, vs) :: rest =>
    if k0 == k then
      if vs.any (· == v) then (k0, vs) :: rest
      else (k0, sortDedupNats (v :: vs)) :: rest
    else (k0, vs) :: assocAddNat rest k v

private def assocSetKind (m : List (String × OtherKind)) (k : String) (v : OtherKind) : List (String × OtherKind) :=
  match m with
  | [] => [(k, v)]
  | (k0, v0) :: rest =>
    if k0 == k then (k, v) :: rest
    else (k0, v0) :: assocSetKind rest k v

private def loadFrontierModel : IO FrontierModel := do
  let records ← queryAllEntries
  let archivedHex := bytesToHex TAG_ARCHIVED_ID
  let mut entries : List FrontierEntry := []
  let mut selectors : List (String × List Nat) := []
  let mut idx : Nat := 0
  for entry in records do
    let mut states : List FrontierState := []
    for rev in entry.frontier do
      let title ← readTextStrict rev.title
      let content ← readTextStrict rev.content
      let mut tagNames : List String := []
      for tid in rev.tags do
        tagNames := (← queryTagName tid) :: tagNames
      let links := extractLinkTargets content
      states := states ++ [{
        revision := rev.id
        title := title
        tags := sortDedupStrings tagNames
        links := links
      }]
    for m in entry.members do
      selectors := assocAddNat selectors m idx
    let active := entry.frontier.any fun rev => !rev.tags.any (· == archivedHex)
    entries := entries ++ [{ label := entry.label, states := states, active := active }]
    idx := idx + 1

  let mut anchors : List (String × List Nat) := []
  let fragPairs ← queryAttrPairs KNOWLEDGE_ROLE ATTR_WIKI_FRAGMENT
  for (revHex, anchorRaw) in fragPairs do
    if let some anchorHex := hexFromGenId? anchorRaw then
      if let some p := selectors.find? (·.1 == revHex) then
        for eIdx in p.2 do
          anchors := assocAddNat anchors anchorHex eIdx

  let mut kinds : List (String × OtherKind) := []
  for (tid, _) in TAG_SPECS do
    kinds := assocSetKind kinds tid .tag
  let namePairs ← queryAttrPairs KNOWLEDGE_ROLE ATTR_META_NAME
  for (idHex, _) in namePairs do
    kinds := assocSetKind kinds idHex .tag
  let sigPairs ← queryAttrPairs KNOWLEDGE_ROLE ATTR_SIGNED_BY
  for (idHex, _) in sigPairs do
    kinds := assocSetKind kinds idHex .author
  let authIds ← querySubjectsOf KNOWLEDGE_ROLE ATTR_META_TAG (genId32 KIND_AUTHORSHIP)
  for idHex in authIds do
    kinds := assocSetKind kinds idHex .authorship

  pure { entries := entries, selectors := selectors, anchors := anchors, kinds := kinds }

-- ============================================================================
-- Selector & Revision Rendering Helpers
-- ============================================================================

private def resolvePrefix (raw : String) : IO String := do
  let clean := toLowerStr (trimStr raw)
  if clean.isEmpty || clean.length > 32 || !isAllHex clean then
    throw (IO.userError s!"invalid Knowledge selector '{raw}'")
  let candidates ← queryRevisionIds
  let matched := candidates.filter fun id => id.startsWith clean
  match matched with
  | [] => throw (IO.userError s!"no Knowledge id matches '{raw}'")
  | [only] => pure only
  | many => throw (IO.userError s!"ambiguous Knowledge id '{raw}' ({many.length} matches)")

private def renderRevision (rev : RevisionRecord) : IO String := do
  let title ← readTextStrict rev.title
  let mut out := s!"# {title}\nrevision: {rev.id}\n"
  if !rev.supersedes.isEmpty then
    out := out ++ s!"supersedes: {joinSep ", " rev.supersedes}\n"
  let tagSuffix ← formatTagsSuffix rev.tags
  if !tagSuffix.isEmpty then
    out := out ++ s!"tags:{tagSuffix}\n"
  let rawContent ← readTextStrict rev.content
  let fullContent ← contentWithOriginalSources rev.id rawContent
  pure (out ++ "\n" ++ fullContent)

-- ============================================================================
-- Exported ABI v2 Tools: KnowledgeHealth (ALL 6/6 Tools!)
-- ============================================================================

@[export erlkonig_knowledge_v2_health]
def knowledgeV2Health (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireKnowledgeRole
  let model ← loadFrontierModel
  let activeEntries := model.entries.filter (·.active)
  let mut totalLinks : Nat := 0
  let mut uniqueLinks : Nat := 0
  let mut ambigLinks : Nat := 0
  let mut missingLinks : Nat := 0
  for e in activeEntries do
    for st in e.states do
      for target in st.links do
        totalLinks := totalLinks + 1
        match model.resolve target with
        | .unique _ => uniqueLinks := uniqueLinks + 1
        | .ambiguous _ => ambigLinks := ambigLinks + 1
        | .missing => missingLinks := missingLinks + 1
  let entryCount := activeEntries.length
  let stateCount := model.stateCount
  let forkCount := (activeEntries.filter fun e => e.states.length > 1).length
  let unanOrphans := (activeEntries.filter fun e => e.states.all fun s => s.links.isEmpty).length
  let mixedOrphans := (activeEntries.filter fun e =>
    e.states.any (fun s => s.links.isEmpty) && e.states.any (fun s => !s.links.isEmpty)).length
  let pct := bankersRoundPct unanOrphans entryCount
  let lines : List String :=
    [ "=== KNOWLEDGE HEALTH: Research Health ===\n"
    , s!"Logical entries:       {entryCount}"
    , s!"Current states:        {stateCount}"
    , s!"Forked entries:        {forkCount}"
    , s!"Outgoing references:   {totalLinks}"
    , s!"  resolved uniquely:   {uniqueLinks}"
    , s!"  ambiguous selector:  {ambigLinks}"
    , s!"  unresolved selector: {missingLinks}"
    , s!"Unanimous orphans:     {unanOrphans} ({pct}% of entries)"
    , s!"Mixed orphan forks:    {mixedOrphans}" ]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_tag_counts]
def knowledgeV2TagCounts (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireKnowledgeRole
  let model ← loadFrontierModel
  let mut counts : List (String × Nat × Nat) := []
  let rec addCount (m : List (String × Nat × Nat)) (tag : String) (dStates dEntries : Nat) : List (String × Nat × Nat) :=
    match m with
    | [] => [(tag, dStates, dEntries)]
    | (t, s, e) :: rest =>
      if t == tag then (t, s + dStates, e + dEntries) :: rest
      else (t, s, e) :: addCount rest tag dStates dEntries
  for entry in model.entries.filter (·.active) do
    let mut entryTags : List String := []
    for st in entry.states do
      for tag in st.tags do
        counts := addCount counts tag 1 0
        entryTags := tag :: entryTags
    for tag in sortDedupStrings entryTags do
      counts := addCount counts tag 0 1
  let sorted := sortBy (fun a b =>
    if a.2.1 != b.2.1 then decide (a.2.1 > b.2.1)
    else if a.2.2 != b.2.2 then decide (a.2.2 > b.2.2)
    else decide (a.1 ≤ b.1)
  ) counts
  let mut lines : List String :=
    [ "=== KNOWLEDGE HEALTH: Current Tag Evidence ===\n"
    , s!"{padRight "tag" 27} {padLeft "states" 8} {padLeft "entries" 8}" ]
  for (tag, stCnt, enCnt) in sorted do
    lines := lines ++ [s!"{padRight tag 27} {padLeft (toString stCnt) 8} {padLeft (toString enCnt) 8}"]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_quality]
def knowledgeV2Quality (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireKnowledgeRole
  let model ← loadFrontierModel
  let mut lines : List String := ["=== KNOWLEDGE HEALTH: Published / Refuted Frontier States ===\n"]
  let mut count : Nat := 0
  for entry in model.entries.filter (·.active) do
    let isFork := entry.states.length > 1
    for st in entry.states do
      let statuses := (["published", "refuted"]).filter fun tag => st.tags.any (· == tag)
      if !statuses.isEmpty then
        count := count + 1
        let forkSuffix := if isFork then " [fork]" else ""
        lines := lines ++ [s!"[{joinSep ", " statuses}] {shortChars st.title 65} — revision {st.revision}{forkSuffix}"]
  if count == 0 then
    lines := lines ++ ["No current frontier state is tagged published or refuted."]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_hubs]
def knowledgeV2Hubs (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["top"]
  requireKnowledgeRole
  let top : Nat ← match ← argInt? "top" with
    | none => pure 15
    | some n => if n < 0 then throw (IO.userError "top must be non-negative") else pure n.toNat
  let model ← loadFrontierModel
  let mut incoming : List Nat := List.replicate model.entries.length 0
  let incAt (xs : List Nat) (idx : Nat) : List Nat :=
    let rec go : List Nat → Nat → List Nat
      | [], _ => []
      | x :: rest, 0 => (x + 1) :: rest
      | x :: rest, k + 1 => x :: go rest k
    go xs idx
  let mut ambig : Nat := 0
  let mut missing : Nat := 0
  for entry in model.entries.filter (·.active) do
    for st in entry.states do
      for target in st.links do
        match model.resolve target with
        | .unique tIdx => incoming := incAt incoming tIdx
        | .ambiguous _ => ambig := ambig + 1
        | .missing => missing := missing + 1
  let mut indexed : List (Nat × Nat) := []
  let mut i : Nat := 0
  for cnt in incoming do
    indexed := indexed ++ [(i, cnt)]
    i := i + 1
  let sorted := sortBy (fun a b =>
    if a.2 != b.2 then decide (a.2 > b.2) else decide (a.1 ≤ b.1)
  ) indexed
  let filtered := (sorted.filter fun (idx, cnt) =>
    cnt > 0 && ((listGet? model.entries idx).map (·.active) |>.getD false)).take top
  let mut lines : List String := ["=== KNOWLEDGE HEALTH: Knowledge Hubs ===\n"]
  for (idx, cnt) in filtered do
    if let some e := listGet? model.entries idx then
      lines := lines ++ [s!"{padLeft (toString cnt) 4} <- {shortChars e.title 65} [knowledge:{e.label}]"]
  lines := lines ++
    [ s!"\nExcluded ambiguous references: {ambig}"
    , s!"Excluded unresolved references: {missing}" ]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_risk]
def knowledgeV2Risk (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireKnowledgeRole
  let model ← loadFrontierModel
  let mut flagged : List Nat := []
  let mut idx : Nat := 0
  for e in model.entries do
    if e.active && e.states.any (fun st => st.tags.any (fun t => t == "refuted" || t == "audit-warning")) then
      flagged := flagged ++ [idx]
    idx := idx + 1
  let mut lines : List String := ["=== KNOWLEDGE HEALTH: Risk Scan ===\n"]
  if flagged.isEmpty then
    lines := lines ++ ["No current entry frontier contains refuted or audit-warning evidence."]
    return ((joinSep "\n" lines) ++ "\n").toUTF8
  let mut rIdx : Nat := 0
  for row in model.entries do
    if row.active && !flagged.any (· == rIdx) then
      let mut uniqueTargets : List Nat := []
      let mut ambigTargets : List (String × List String) := []
      for st in row.states do
        for target in st.links do
          match model.resolve target with
          | .unique tIdx =>
            if flagged.any (· == tIdx) then
              uniqueTargets := sortDedupNats (tIdx :: uniqueTargets)
          | .ambiguous cands =>
            if cands.any (fun c => flagged.any (· == c)) then
              let lbls := cands.filterMap fun c => (listGet? model.entries c).map (·.label)
              if !ambigTargets.any (·.1 == target) then
                ambigTargets := ambigTargets ++ [(target, lbls)]
          | .missing => pure ()
      let mut refStrs : List String := []
      for tIdx in uniqueTargets do
        if let some te := listGet? model.entries tIdx then
          refStrs := refStrs ++ [s!"knowledge:{te.label} {shortChars te.title 45}"]
      for (sel, lbls) in ambigTargets do
        let joined := joinSep ", " (lbls.map fun l => s!"knowledge:{l}")
        refStrs := refStrs ++ [s!"ambiguous selector knowledge:{sel}; candidates: {joined}"]
      if !refStrs.isEmpty then
        lines := lines ++ [s!"{shortChars row.title 65} [knowledge:{row.label}]"]
        for rStr in sortDedupStrings refStrs do
          lines := lines ++ [s!"  cites -> {rStr}"]
    rIdx := rIdx + 1
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_orphans]
def knowledgeV2Orphans (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["top"]
  requireKnowledgeRole
  let top : Nat ← match ← argInt? "top" with
    | none => pure 20
    | some n => if n < 0 then throw (IO.userError "top must be non-negative") else pure n.toNat
  let model ← loadFrontierModel
  let activeEntries := model.entries.filter (·.active)
  let orphanEntries := activeEntries.filter fun e => e.states.all fun st => st.links.isEmpty
  let sorted := sortBy (fun a b =>
    let la := toLowerStr a.title
    let lb := toLowerStr b.title
    if la != lb then decide (la < lb) else decide (a.label ≤ b.label)
  ) orphanEntries
  let total := sorted.length
  let shown := sorted.take top
  let mut lines : List String :=
    [ "=== KNOWLEDGE HEALTH: Unanimous Orphan Entries ===\n"
    , s!"{total} / {activeEntries.length} entries have no outgoing link in any current state\n" ]
  for e in shown do
    let forkSuffix := if e.states.length > 1 then " [fork]" else ""
    lines := lines ++ [s!"{shortChars e.title 65} [knowledge:{e.label}]{forkSuffix}"]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

-- ============================================================================
-- Exported ABI v2 Tools: Pure-Pile Knowledge (8 Tools!)
-- ============================================================================

@[export erlkonig_knowledge_v2_show]
def knowledgeV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "exact"]
  requireKnowledgeRole
  let rawId ← requireStrArg "id"
  let exact := (← argBool? "exact").getD false
  let selHex ← resolvePrefix rawId
  let exactRecs ← queryRevisionRecords selHex
  if exactRecs.isEmpty then
    throw (IO.userError s!"unknown Knowledge selector {selHex}")
  let revisions ←
    if exact then pure exactRecs
    else
      match ← queryEntry selHex with
      | some e => if e.frontier.isEmpty then pure exactRecs else pure e.frontier
      | none => pure exactRecs
  let mut out := ""
  if revisions.length > 1 then
    let idsStr := joinSep ", " (revisions.map (·.id))
    out := s!"fork: {revisions.length} current revisions ({idsStr}); all shown, --exact pins one\n"
  let mut idx : Nat := 0
  for rev in revisions do
    if idx > 0 then
      out := out ++ "\n---\n\n"
    out := out ++ (← renderRevision rev)
    idx := idx + 1
  pure out.toUTF8

@[export erlkonig_knowledge_v2_list]
def knowledgeV2List (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["tags", "with_backlink_tag", "without_backlink_tag", "with_backlink_type", "without_backlink_type", "all"]
  requireKnowledgeRole
  let tagNames ← argStrList "tags"
  let withBlTagNames ← argStrList "with_backlink_tag"
  let withoutBlTagNames ← argStrList "without_backlink_tag"
  let withBlTypes := (← argStrList "with_backlink_type").map toLowerStr
  let withoutBlTypes := (← argStrList "without_backlink_type").map toLowerStr
  let showAll := (← argBool? "all").getD false

  let resolveTagGroup (names : List String) : IO (List (List String)) := do
    let mut out : List (List String) := []
    for n in names do
      let ids ← queryTagIdsNamed n
      if ids.isEmpty then
        throw (IO.userError s!"unknown tag '{trimStr n}'")
      out := out ++ [ids]
    pure out

  let wantedTags ← resolveTagGroup tagNames
  let withBlTags ← resolveTagGroup withBlTagNames
  let withoutBlTags ← resolveTagGroup withoutBlTagNames

  let hasBlFilter := !withBlTags.isEmpty || !withoutBlTags.isEmpty || !withBlTypes.isEmpty || !withoutBlTypes.isEmpty
  let mut blMap : List (String × List String × List String) := []
  if hasBlFilter then
    let allRevIds ← queryRevisionIds
    let addBl (m : List (String × List String × List String)) (target : String) (tags types : List String) :=
      let rec go : List (String × List String × List String) → List (String × List String × List String)
        | [] => [(target, sortDedupStrings tags, sortDedupStrings types)]
        | (k, ts, ks) :: rest =>
          if k == target then (k, sortDedupStrings (tags ++ ts), sortDedupStrings (types ++ ks)) :: rest
          else (k, ts, ks) :: go rest
      go m
    for rid in allRevIds do
      for src in ← queryRevisionRecords rid do
        let content ← readTextStrict src.content
        for (kindOpt, target) in extractLinkCitations content do
          let ks := match kindOpt with | some k => [k] | none => []
          blMap := addBl blMap target src.tags ks

  let archivedHex := bytesToHex TAG_ARCHIVED_ID
  let allEntries ← queryAllEntries
  let filtered :=
    if showAll then allEntries
    else allEntries.filter fun e => !e.frontier.all fun rev => rev.tags.any (· == archivedHex)

  let mut out := ""
  for entry in filtered do
    if !wantedTags.isEmpty then
      let matchesTags := entry.frontier.any fun head =>
        wantedTags.all fun grp => head.tags.any fun t => grp.any (· == t)
      if !matchesTags then continue
    if hasBlFilter then
      let mut inTags : List String := []
      let mut inTypes : List String := []
      for m in entry.members do
        if let some (_, ts, ks) := blMap.find? (·.1 == m) then
          inTags := ts ++ inTags
          inTypes := ks ++ inTypes
      let okWithTags := withBlTags.all fun grp => inTags.any fun t => grp.any (· == t)
      let okWithoutTags := !withoutBlTags.any fun grp => inTags.any fun t => grp.any (· == t)
      let okWithTypes := withBlTypes.all fun k => inTypes.any (· == k)
      let okWithoutTypes := !withoutBlTypes.any fun k => inTypes.any (· == k)
      if !(okWithTags && okWithoutTags && okWithTypes && okWithoutTypes) then continue
    let forkSuffix := if entry.frontier.length > 1 then "  [fork]" else ""
    out := out ++ s!"{entry.label}{forkSuffix}\n"
    for head in entry.frontier do
      let title ← readTextStrict head.title
      let tagSuffix ← formatTagsSuffix head.tags
      out := out ++ s!"  {head.id}  {title}{tagSuffix}\n"
  pure out.toUTF8

@[export erlkonig_knowledge_v2_history]
def knowledgeV2History (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id"]
  requireKnowledgeRole
  let rawId ← requireStrArg "id"
  let selHex ← resolvePrefix rawId
  let entry ← match ← queryEntry selHex with
    | some e => pure e
    | none => throw (IO.userError s!"unknown Knowledge selector {selHex}")
  let history ← queryEntryHistory entry
  let mut lines : List String := [s!"# History: {entry.label}"]
  let mut idx : Nat := 1
  for rev in history do
    let title ← readTextStrict rev.title
    let parentsStr := joinSep "," rev.supersedes
    let writers := sortDedupStrings (rev.authorships.filterMap fun a =>
      match a.author with
      | some w => if some w != rev.author then some w else none
      | none => none)
    let mut writerLabels : List String := []
    for w in writers do
      writerLabels := writerLabels ++ [← queryWriterLabel w]
    let byStr := if writerLabels.isEmpty then "" else s!"  by={joinSep "," writerLabels}"
    let headStr := if entry.frontier.any (·.id == rev.id) then "  [head]" else ""
    lines := lines ++ [s!"v{idx}  {rev.id}  {title}  parents=[{parentsStr}]{byStr}{headStr}"]
    idx := idx + 1
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_diff]
def knowledgeV2Diff (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "from", "to"]
  requireKnowledgeRole
  let rawId ← requireStrArg "id"
  let fromOpt ← argInt? "from"
  let toOpt ← argInt? "to"
  if fromOpt == some 0 || toOpt == some 0 then
    throw (IO.userError "revision positions are one-based")
  match fromOpt with
  | some n => if n < 0 then throw (IO.userError "from must be positive")
  | none => pure ()
  match toOpt with
  | some n => if n < 0 then throw (IO.userError "to must be positive")
  | none => pure ()
  let selHex ← resolvePrefix rawId
  let entry ← match ← queryEntry selHex with
    | some e => pure e
    | none => throw (IO.userError s!"unknown Knowledge selector {selHex}")
  let rows ← queryEntryHistory entry
  if rows.length < 2 then
    throw (IO.userError s!"entry has only {rows.length} revision(s)")
  let leftIdx : Nat := (fromOpt.map Int.toNat |>.getD (rows.length - 1)) - 1
  let rightIdx : Nat := (toOpt.map Int.toNat |>.getD rows.length) - 1
  let oldRev ← match listGet? rows leftIdx with
    | some r => pure r
    | none => throw (IO.userError "--from is out of range")
  let newRev ← match listGet? rows rightIdx with
    | some r => pure r
    | none => throw (IO.userError "--to is out of range")
  let oldTitle ← readTextStrict oldRev.title
  let newTitle ← readTextStrict newRev.title
  let oldContent ← readTextStrict oldRev.content
  let newContent ← readTextStrict newRev.content
  let diffLines := unifiedDiff oldContent newContent
  let lines : List String :=
    [ s!"--- Id({toUpperStr oldRev.id}) {oldTitle}"
    , s!"+++ Id({toUpperStr newRev.id}) {newTitle}" ] ++ diffLines
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_tag_list]
def knowledgeV2TagList (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireKnowledgeRole
  let allRevIds ← queryRevisionIds
  let mut counts : List (String × Nat) := []
  let rec incTag (m : List (String × Nat)) (t : String) : List (String × Nat) :=
    match m with
    | [] => [(t, 1)]
    | (k, n) :: rest => if k == t then (k, n + 1) :: rest else (k, n) :: incTag rest t
  for rid in allRevIds do
    for rev in ← queryRevisionRecords rid do
      for t in rev.tags do
        counts := incTag counts t
  let namePairs ← queryAttrPairs KNOWLEDGE_ROLE ATTR_META_NAME
  let mut rows : List (String × String × Nat) := []
  for (idHex, h) in namePairs do
    let name ← readTextStrict h
    let cnt := (counts.find? (·.1 == idHex)).map (·.2) |>.getD 0
    rows := (name, idHex, cnt) :: rows
  let sorted := sortBy (fun a b =>
    if a.2.2 != b.2.2 then decide (a.2.2 > b.2.2) else decide (a.1 ≤ b.1)
  ) rows
  if sorted.isEmpty then
    pure ByteArray.empty
  else
    let lines := sorted.map fun (name, idHex, cnt) => s!"{idHex}  {name}  ({cnt})"
    pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_tag_mint]
def knowledgeV2TagMint (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["name"]
  requireKnowledgeRole
  let rawName ← requireStrArg "name"
  let normalized := toLowerStr (trimStr rawName)
  if normalized.isEmpty then
    throw (IO.userError "Knowledge tag name must not be empty")
  let existing ← queryTagIdsNamed normalized
  let tagHex ← match existing with
    | first :: _ => pure first
    | [] =>
      let nameH ← putUtf8Blob normalized
      match tagSpecId? normalized with
      | some knownHex =>
        stageRootedFacts KNOWLEDGE_ROLE (idBytes knownHex) [(ATTR_META_NAME, nameH)]
        pure knownHex
      | none =>
        let id16 ← stageIntrinsicEntity KNOWLEDGE_ROLE [(ATTR_META_NAME, nameH)]
        pure (bytesToHex id16)
  pure s!"{tagHex}  {normalized}\n".toUTF8

private def describeTarget (model : FrontierModel) (cls : LinkClass) : String :=
  let fmtEntry (i : Nat) : String :=
    match listGet? model.entries i with
    | some e => s!"{shortChars e.title 55} [knowledge:{e.label}]"
    | none => ""
  match cls with
  | .live i | .retired i => fmtEntry i
  | .ambiguous cands => joinSep " | " (cands.map fmtEntry)
  | .legacy idxs retired =>
    let joined := joinSep " | " (idxs.map fmtEntry)
    if retired then s!"{joined} (archived)" else joined
  | .unwritten (some k) => s!"names a {k.label}, not a page"
  | .unwritten none => "nothing, at any revision"

private def formatAuditClass (model : FrontierModel) (heading : String)
    (rows : List LinkReference) (top : Nat) : List String :=
  if rows.isEmpty then []
  else
    let head := [s!"\n--- {heading} ({rows.length}) ---"]
    let body := (rows.take top).foldl (fun acc r =>
      acc ++
      [ s!"{shortChars r.sourceTitle 60} [knowledge:{r.source}]"
      , s!"  -> knowledge:{r.target}  {describeTarget model r.linkClass}" ]) []
    let tail := if rows.length > top then [s!"  … {rows.length - top} more"] else []
    head ++ body ++ tail

@[export erlkonig_knowledge_v2_links]
def knowledgeV2Links (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "top", "strict"]
  requireKnowledgeRole
  let idOpt ← argStr? "id"
  let top : Nat ← match ← argInt? "top" with
    | none => pure 15
    | some n => if n < 0 then throw (IO.userError "top must be non-negative") else pure n.toNat
  let strict := (← argBool? "strict").getD false
  match idOpt with
  | some rawId =>
    let selHex ← resolvePrefix rawId
    let entry ← match ← queryEntry selHex with
      | some e => pure e
      | none => throw (IO.userError s!"unknown Knowledge selector {selHex}")
    let mut outgoing : List String := []
    for head in entry.frontier do
      let content ← readTextStrict head.content
      outgoing := extractLinkTargets content ++ outgoing
    let outgoingS := sortDedupStrings outgoing
    let allRevIds ← queryRevisionIds
    let mut incoming : List String := []
    for rid in allRevIds do
      for src in ← queryRevisionRecords rid do
        let content ← readTextStrict src.content
        let targets := extractLinkTargets content
        if targets.any (fun t => entry.members.any (· == t)) then
          incoming := src.id :: incoming
    let incomingS := sortDedupStrings incoming
    let lines : List String :=
      ["outgoing:"] ++
      (outgoingS.map fun t => s!"  {t}") ++
      ["incoming:"] ++
      (incomingS.map fun s => s!"  {s}")
    pure ((joinSep "\n" lines) ++ "\n").toUTF8
  | none =>
    let model ← loadFrontierModel
    let audit := model.audit
    let unref := model.unreferenced audit
    let mut lines : List String :=
      [ "=== KNOWLEDGE: Frontier Link Audit ===\n"
      , s!"Live entries:          {model.activeCount} ({audit.states} current states)"
      , s!"Outgoing citations:    {audit.total}"
      , s!"  resolve live:        {audit.live}"
      , s!"  ambiguous selector:  {audit.ambiguous.length}  (a fork is evidence, not breakage)"
      , s!"  archived target:     {audit.retired.length}  <- BROKEN: the frontier dropped it"
      , s!"  legacy anchor only:  {audit.legacy.length}  <- migration signal, still reachable"
      , s!"  never written:       {audit.unwritten.length}  <- forward references, a TODO list"
      , s!"Legacy anchors indexed: {model.anchors.length}  (a zero above means none is CITED, not\n                         that none exists)" ]
    lines := lines ++ formatAuditClass model "ARCHIVED TARGETS" audit.retired top
    lines := lines ++ formatAuditClass model "LEGACY ANCHORS" audit.legacy top
    lines := lines ++ formatAuditClass model "NEVER WRITTEN" audit.unwritten top
    lines := lines ++ formatAuditClass model "AMBIGUOUS SELECTORS" audit.ambiguous top
    lines := lines ++ [s!"\n--- UNREFERENCED LIVE ENTRIES ({unref.length} of {model.activeCount}) ---"]
    for uIdx in unref.take top do
      if let some e := listGet? model.entries uIdx then
        lines := lines ++ [s!"{shortChars e.title 60} [knowledge:{e.label}]"]
    if unref.length > top then
      lines := lines ++ [s!"  … {unref.length - top} more"]
    if strict && audit.retired.length > 0 then
      throw (IO.userError s!"{audit.retired.length} frontier citation(s) point into an archived entry")
    pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_knowledge_v2_check]
def knowledgeV2Check (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireKnowledgeRole
  let model ← loadFrontierModel
  let entries ← queryAllEntries
  let archivedHex := bytesToHex TAG_ARCHIVED_ID
  let mut diagLines : List String := []
  let mut issues : Nat := 0
  let mut legacy : Nat := 0
  let mut unwritten : Nat := 0
  let mut archived : Nat := 0
  let mut stateless : Nat := 0
  let mut several : List String := []
  for entry in entries do
    if entry.frontier.isEmpty then
      stateless := stateless + 1
    let mut seenHeads : List String := []
    for head in entry.frontier do
      if seenHeads.any (· == head.id) then
        several := head.id :: several
      else
        seenHeads := head.id :: seenHeads
    let live := entry.frontier.any fun h => !h.tags.any (· == archivedHex)
    if !live then
      archived := archived + 1
    for head in entry.frontier do
      if live then
        let content ← readTextStrict head.content
        for raw in extractLinkTargets content do
          match model.classify raw with
          | .live _ | .ambiguous _ => pure ()
          | .retired targetIdx =>
            let tLbl := (listGet? model.entries targetIdx).map (·.label) |>.getD ""
            diagLines := diagLines ++ [s!"BROKEN_LINK  {head.id}  knowledge:{raw}  -> archived entry knowledge:{tLbl}"]
            issues := issues + 1
          | .legacy _ _ =>
            diagLines := diagLines ++ [s!"LEGACY_LINK  {head.id}  knowledge:{raw}"]
            legacy := legacy + 1
          | .unwritten _ =>
            unwritten := unwritten + 1
  let liveCount := entries.length - archived
  let summary :=
    s!"Checked {liveCount} live entries ({archived} archived, links not scanned), {issues} issues ({legacy} legacy anchor, {unwritten} unwritten target)"
  if stateless > 0 then
    emitHostNote s!"{stateless} entries have no current state: every member is superseded (a supersedes cycle, or a claim from outside the Knowledge); knowledge history reads them"
  let sevS := sortDedupStrings several
  if !sevS.isEmpty then
    emitHostNote s!"{sevS.length} current revisions carry several titles, contents or authors; knowledge show prints each reading"
  let mut lines := diagLines ++ [summary]
  if issues == 0 then
    lines := lines ++ ["All clear!"]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

end KnowledgeV2
