import Atreides
import AtreidesHost
import TribleId
import RelationsCore

open Atreides
open AtreidesHost
open RelationsCore

/-!
# Full 26/26 Zero-JSON `Relations` Faculty (ABI v2 `HostBytes` + Lean Atreides WCOJ)

Migrates ALL 26 `Relations` MCP tools directly onto ABI v2 (`HostBytes`):
- People (7): `relations_add`, `relations_set`, `relations_reconcile`,
  `relations_list`, `relations_show`, `relations_retire`, `relations_unretire`
- Groups (8): `relations_group_create`, `relations_group_add`,
  `relations_group_remove`, `relations_group_rename`, `relations_group_colony`,
  `relations_group_reconcile`, `relations_group_list`, `relations_group_show`
- Identity (2): `relations_identity_resolve`, `relations_identity_list`
- Organisations (6): `relations_org_add`, `relations_org_set`,
  `relations_org_list`, `relations_org_show`, `relations_org_retire`,
  `relations_org_unretire`
- Ties (3): `relations_tie_add`, `relations_tie_end`, `relations_ties`

Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
-/

namespace RelationsV2

-- ============================================================================
-- Low-Level Atreides Queries over `RELATIONS_ROLE`
-- ============================================================================

private def expectOk (r : Except String α) : IO α :=
  match r with
  | .ok v => pure v
  | .error e => throw (IO.userError e)

private def hexFromGenId? (raw32 : ByteArray) : Option String :=
  (decodeGenId16? raw32).map bytesToHex

private def requireRelationsRole : IO Unit := do
  if !(← isRolePresent RELATIONS_ROLE) then
    throw (IO.userError "workspace collection role \"relations\" is unconfigured")

private def queryIdsOfKind (kind16 : ByteArray) : IO (List String) := do
  let vE : VarId := 0
  let c := leafPattern RELATIONS_ROLE (.var vE) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind16))
  let rows ← solveBatchedIO c
  let mut out : List String := []
  for r in rows do
    if let some e32 := r.get? vE then
      if let some h := hexFromGenId? e32 then
        out := h :: out
  pure (sortDedupStrings out)

private def queryEntityAttrVals (entityHex : String) (attr16 : ByteArray) : IO (List ByteArray) := do
  let vV : VarId := 0
  let c := leafPattern RELATIONS_ROLE (.const (genId32 (idBytes entityHex))) (.const (genId32 attr16)) (.var vV)
  let rows ← solveBatchedIO c
  let mut out : List ByteArray := []
  for r in rows do
    if let some v32 := r.get? vV then
      out := v32 :: out
  pure out

private def queryEntityAttrIds (entityHex : String) (attr16 : ByteArray) : IO (List String) := do
  let vals ← queryEntityAttrVals entityHex attr16
  pure (sortDedupStrings (vals.filterMap hexFromGenId?))

private def readTextStrict (handle32 : ByteArray) : IO String := do
  match ← getUtf8Blob? handle32 with
  | some s => pure s
  | none => throw (IO.userError s!"read Relations text payload {bytesToHex handle32}")

private def readTextSet (handles : List ByteArray) : IO (List String) := do
  let mut out : List String := []
  for h in sortDedupBytes handles do
    let s ← readTextStrict h
    out := s :: out
  pure (sortDedupStrings out)

private def queryEntryKinds (anchorHex : String) : IO (List EntryKind) := do
  let tags ← queryEntityAttrIds anchorHex ATTR_META_TAG
  let personHex := bytesToHex KIND_PERSON_ID
  let orgHex := bytesToHex KIND_ORGANISATION
  let mut out : List EntryKind := []
  if tags.any (· == personHex) then out := out ++ [.person]
  if tags.any (· == orgHex) then out := out ++ [.organisation]
  pure out

private def queryColonyAnchors : IO (List String) := do
  let groups ← queryIdsOfKind KIND_GROUP
  let cols ← queryIdsOfKind KIND_COLONY
  pure (sortDedupStrings (cols.filter fun id => groups.any (· == id)))

-- ============================================================================
-- Snapshot Queries (Profile, Lifecycle, Group, Identity, Tie)
-- ============================================================================

private def queryProfileHead (anchorHex : String) (kind : EntryKind) : IO Head := do
  let vId : VarId := 0
  let vLabel : VarId := 1
  let cAll := andIO
    [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind.profileTag))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_PROFILE_OF)) (.const (genId32 (idBytes anchorHex)))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_NAME)) (.var vLabel) ]
  let rows ← solveBatchedIO cAll
  let mut ids : List String := []
  for r in rows do
    if let some id32 := r.get? vId then
      if let some h := hexFromGenId? id32 then
        ids := h :: ids
  let uniqueIds := sortDedupStrings ids
  let mut superseded : List String := []
  for sid in uniqueIds do
    let preds ← queryEntityAttrIds sid ATTR_META_SUPERSEDES
    superseded := preds ++ superseded
  pure (headFrom uniqueIds superseded)

private def queryProfileSnapshot (snapHex : String) (kind : EntryKind) : IO ProfileSnapshot := do
  let vP : VarId := 0
  let vL : VarId := 1
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind.profileTag))
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_PROFILE_OF)) (.var vP)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_META_NAME)) (.var vL) ]
  let rows ← solveBatchedIO c
  let mut pairs : List (String × ByteArray) := []
  for r in rows do
    match r.get? vP, r.get? vL with
    | some p32, some l32 =>
      if let some pHex := hexFromGenId? p32 then
        pairs := (pHex, l32) :: pairs
    | _, _ => pure ()
  let sortedPairs := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 < b.1) else bytesLe a.2 b.2
  ) pairs
  let (personHex, labelH) ← match sortedPairs with
    | (p, l) :: _ => pure (p, l)
    | [] => throw (IO.userError s!"Relations entity {snapHex} has no decodable profile projection")
  let aliases      ← queryEntityAttrVals snapHex ATTR_PROFILE_ALIAS
  let affinities   ← queryEntityAttrVals snapHex ATTR_PROFILE_AFFINITY
  let firstNames   ← queryEntityAttrVals snapHex ATTR_PROFILE_FIRST_NAME
  let lastNames    ← queryEntityAttrVals snapHex ATTR_PROFILE_LAST_NAME
  let displayNames ← queryEntityAttrVals snapHex ATTR_PROFILE_DISPLAY_NAME
  let notes        ← queryEntityAttrVals snapHex ATTR_META_DESCRIPTION
  let teamsIds     ← queryEntityAttrVals snapHex ATTR_PROFILE_TEAMS_USER_ID
  let emails       ← queryEntityAttrVals snapHex ATTR_PROFILE_EMAIL
  let phones       ← queryEntityAttrVals snapHex ATTR_PROFILE_PHONE
  let companies    ← queryEntityAttrVals snapHex ATTR_PROFILE_COMPANY
  let positions    ← queryEntityAttrVals snapHex ATTR_PROFILE_POSITION
  let urls         ← queryEntityAttrVals snapHex ATTR_PROFILE_URL
  let preds        ← queryEntityAttrIds  snapHex ATTR_META_SUPERSEDES
  pure {
    id := snapHex
    person := personHex
    label := labelH
    aliases := sortDedupBytes aliases
    affinities := sortDedupBytes affinities
    firstName := minBytes? firstNames
    lastName := minBytes? lastNames
    displayName := minBytes? displayNames
    note := minBytes? notes
    teamsUserIds := sortDedupBytes teamsIds
    emails := sortDedupBytes emails
    phones := sortDedupBytes phones
    company := minBytes? companies
    position := minBytes? positions
    profileUrls := sortDedupBytes urls
    predecessors := preds
  }

private def loadProfileInput (snap : ProfileSnapshot) : IO ProfileInput := do
  let readList (hs : List ByteArray) : IO (List String) := do
    let mut out : List String := []
    for h in hs do
      out := out ++ [← readTextStrict h]
    pure out
  let readOpt (oh : Option ByteArray) : IO (Option String) := do
    match oh with
    | none => pure none
    | some h => pure (some (← readTextStrict h))
  pure {
    label := ← readTextStrict snap.label
    aliases := ← readList snap.aliases
    affinities := ← readList snap.affinities
    firstName := ← readOpt snap.firstName
    lastName := ← readOpt snap.lastName
    displayName := ← readOpt snap.displayName
    note := ← readOpt snap.note
    teamsUserIds := ← readList snap.teamsUserIds
    emails := ← readList snap.emails
    phones := ← readList snap.phones
    company := ← readOpt snap.company
    position := ← readOpt snap.position
    profileUrls := ← readList snap.profileUrls
  }

private def queryCurrentProfile (anchorHex : String) (kind : EntryKind) : IO ProfileSnapshot := do
  match ← queryProfileHead anchorHex kind with
  | .unique id => queryProfileSnapshot id kind
  | .missing => throw (IO.userError s!"{kind.noun} {anchorHex} has no profile")
  | .forked heads =>
    throw (IO.userError s!"{kind.noun} {anchorHex} profile is forked across {heads.length} heads: {joinSep ", " heads}")

private def queryLifecycleHead (anchorHex : String) (kind : EntryKind) : IO Head := do
  let vId : VarId := 0
  let vRet : VarId := 1
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind.lifecycleTag))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_LIFECYCLE_OF)) (.const (genId32 (idBytes anchorHex)))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_LIFECYCLE_RETIRED)) (.var vRet) ]
  let rows ← solveBatchedIO c
  let mut ids : List String := []
  for r in rows do
    match r.get? vId, r.get? vRet with
    | some id32, some b32 =>
      if (decodeBool32? b32).isSome then
        if let some h := hexFromGenId? id32 then
          ids := h :: ids
    | _, _ => pure ()
  let uniqueIds := sortDedupStrings ids
  let mut superseded : List String := []
  for sid in uniqueIds do
    let preds ← queryEntityAttrIds sid ATTR_META_SUPERSEDES
    superseded := preds ++ superseded
  pure (headFrom uniqueIds superseded)

private def queryLifecycleSnapshot (snapHex : String) (kind : EntryKind) : IO LifecycleSnapshot := do
  let vP : VarId := 0
  let vR : VarId := 1
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind.lifecycleTag))
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_LIFECYCLE_OF)) (.var vP)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_LIFECYCLE_RETIRED)) (.var vR) ]
  let rows ← solveBatchedIO c
  let mut pairs : List (String × Bool) := []
  for r in rows do
    match r.get? vP, r.get? vR with
    | some p32, some b32 =>
      match hexFromGenId? p32, decodeBool32? b32 with
      | some pHex, some flag => pairs := (pHex, flag) :: pairs
      | _, _ => pure ()
    | _, _ => pure ()
  let sortedPairs := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 < b.1) else (!a.2 || b.2)
  ) pairs
  let (personHex, retired) ← match sortedPairs with
    | (p, b) :: _ => pure (p, b)
    | [] => throw (IO.userError s!"Relations entity {snapHex} has no decodable lifecycle projection")
  let preds ← queryEntityAttrIds snapHex ATTR_META_SUPERSEDES
  pure { id := snapHex, person := personHex, retired := retired, predecessors := preds }

private def queryGroupHead (groupHex : String) : IO Head := do
  let vId : VarId := 0
  let vN : VarId := 1
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_GROUP_SNAPSHOT))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_GROUP_SNAPSHOT_OF)) (.const (genId32 (idBytes groupHex)))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_NAME)) (.var vN) ]
  let rows ← solveBatchedIO c
  let mut ids : List String := []
  for r in rows do
    if let some id32 := r.get? vId then
      if let some h := hexFromGenId? id32 then
        ids := h :: ids
  let uniqueIds := sortDedupStrings ids
  let mut superseded : List String := []
  for sid in uniqueIds do
    let preds ← queryEntityAttrIds sid ATTR_META_SUPERSEDES
    superseded := preds ++ superseded
  pure (headFrom uniqueIds superseded)

private def queryGroupSnapshot (snapHex : String) : IO GroupSnapshot := do
  let vG : VarId := 0
  let vN : VarId := 1
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_GROUP_SNAPSHOT))
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_GROUP_SNAPSHOT_OF)) (.var vG)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_META_NAME)) (.var vN) ]
  let rows ← solveBatchedIO c
  let mut pairs : List (String × ByteArray) := []
  for r in rows do
    match r.get? vG, r.get? vN with
    | some g32, some n32 =>
      if let some gHex := hexFromGenId? g32 then
        pairs := (gHex, n32) :: pairs
    | _, _ => pure ()
  let sortedPairs := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 < b.1) else bytesLe a.2 b.2
  ) pairs
  let (groupHex, nameH) ← match sortedPairs with
    | (g, n) :: _ => pure (g, n)
    | [] => throw (IO.userError s!"Relations entity {snapHex} has no decodable group projection")
  let members ← queryEntityAttrIds snapHex ATTR_GROUP_MEMBER
  let preds ← queryEntityAttrIds snapHex ATTR_META_SUPERSEDES
  pure { id := snapHex, group := groupHex, name := nameH, members := members, predecessors := preds }

private def queryCurrentGroup (groupHex : String) : IO GroupSnapshot := do
  match ← queryGroupHead groupHex with
  | .unique id => queryGroupSnapshot id
  | .missing => throw (IO.userError s!"group {groupHex} has no snapshot")
  | .forked heads =>
    throw (IO.userError s!"group {groupHex} is forked across {heads.length} heads: {joinSep ", " heads}")

private def queryIdentityHead (firstHex secondHex : String) : IO Head := do
  let (lo, hi) ← expectOk (canonicalPair firstHex secondHex)
  let vId : VarId := 0
  let vSame : VarId := 1
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_IDENTITY_VERDICT))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_IDENTITY_LOW)) (.const (genId32 (idBytes lo)))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_IDENTITY_HIGH)) (.const (genId32 (idBytes hi)))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_IDENTITY_SAME)) (.var vSame) ]
  let rows ← solveBatchedIO c
  let mut ids : List String := []
  for r in rows do
    match r.get? vId, r.get? vSame with
    | some id32, some b32 =>
      if (decodeBool32? b32).isSome then
        if let some h := hexFromGenId? id32 then
          ids := h :: ids
    | _, _ => pure ()
  let uniqueIds := sortDedupStrings ids
  let mut superseded : List String := []
  for sid in uniqueIds do
    let preds ← queryEntityAttrIds sid ATTR_META_SUPERSEDES
    superseded := preds ++ superseded
  pure (headFrom uniqueIds superseded)

private def queryIdentityVerdict (snapHex : String) : IO IdentityVerdict := do
  let vLo : VarId := 0
  let vHi : VarId := 1
  let vSame : VarId := 2
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_IDENTITY_VERDICT))
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_IDENTITY_LOW)) (.var vLo)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_IDENTITY_HIGH)) (.var vHi)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes snapHex))) (.const (genId32 ATTR_IDENTITY_SAME)) (.var vSame) ]
  let rows ← solveBatchedIO c
  let mut triples : List (String × String × Bool) := []
  for r in rows do
    match r.get? vLo, r.get? vHi, r.get? vSame with
    | some lo32, some hi32, some b32 =>
      match hexFromGenId? lo32, hexFromGenId? hi32, decodeBool32? b32 with
      | some lo, some hi, some flag => triples := (lo, hi, flag) :: triples
      | _, _, _ => pure ()
    | _, _, _ => pure ()
  let sorted := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 < b.1)
    else if a.2.1 != b.2.1 then decide (a.2.1 < b.2.1)
    else (!a.2.2 || b.2.2)
  ) triples
  let (lo, hi, same) ← match sorted with
    | (l, h, s) :: _ => pure (l, h, s)
    | [] => throw (IO.userError s!"Relations entity {snapHex} has no decodable identity projection")
  let preds ← queryEntityAttrIds snapHex ATTR_META_SUPERSEDES
  pure { id := snapHex, low := lo, high := hi, same := same, predecessors := preds }

private def queryIdentityPairs : IO (List (String × String)) := do
  let vV : VarId := 0
  let vLo : VarId := 1
  let vHi : VarId := 2
  let vSame : VarId := 3
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.var vV) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_IDENTITY_VERDICT))
    , leafPattern RELATIONS_ROLE (.var vV) (.const (genId32 ATTR_IDENTITY_LOW)) (.var vLo)
    , leafPattern RELATIONS_ROLE (.var vV) (.const (genId32 ATTR_IDENTITY_HIGH)) (.var vHi)
    , leafPattern RELATIONS_ROLE (.var vV) (.const (genId32 ATTR_IDENTITY_SAME)) (.var vSame)
    , leafPattern RELATIONS_ROLE (.var vLo) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_PERSON_ID))
    , leafPattern RELATIONS_ROLE (.var vHi) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_PERSON_ID)) ]
  let rows ← solveBatchedIO c
  let mut pairs : List (String × String) := []
  for r in rows do
    match r.get? vLo, r.get? vHi, r.get? vSame with
    | some lo32, some hi32, some b32 =>
      if (decodeBool32? b32).isSome then
        match hexFromGenId? lo32, hexFromGenId? hi32 with
        | some lo, some hi =>
          if lo < hi then pairs := (lo, hi) :: pairs
        | _, _ => pure ()
    | _, _, _ => pure ()
  let sorted := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 < b.1) else decide (a.2 ≤ b.2)
  ) pairs
  pure (dedupSorted sorted)

private def loadIdentityComponents : IO IdentityComponents := do
  let people ← queryIdsOfKind KIND_PERSON_ID
  let pairs ← queryIdentityPairs
  let mut samePairs : List (String × String) := []
  let mut distinctPairs : List (String × String) := []
  let mut forkedPairs : List (String × String) := []
  let mut mixedForkedPairs : List (String × String) := []
  for (lo, hi) in pairs do
    match ← queryIdentityHead lo hi with
    | .unique id =>
      let v ← queryIdentityVerdict id
      if v.same then samePairs := (lo, hi) :: samePairs
      else distinctPairs := (lo, hi) :: distinctPairs
    | .forked heads =>
      forkedPairs := (lo, hi) :: forkedPairs
      let mut hasTrue := false
      let mut hasFalse := false
      for hid in heads do
        let v ← queryIdentityVerdict hid
        if v.same then hasTrue := true else hasFalse := true
      if hasTrue && !hasFalse then samePairs := (lo, hi) :: samePairs
      else if hasFalse && !hasTrue then distinctPairs := (lo, hi) :: distinctPairs
      else mixedForkedPairs := (lo, hi) :: mixedForkedPairs
    | .missing => pure ()
  pure (buildIdentityComponents people samePairs distinctPairs forkedPairs mixedForkedPairs)

-- ============================================================================
-- Selector Resolution (People, Organisations, Groups, Ties)
-- ============================================================================

private def profileMatches (snap : ProfileSnapshot) (key : String) : IO Bool := do
  if lookupKey (← readTextStrict snap.label) == key then
    return true
  for ah in snap.aliases do
    if lookupKey (← readTextStrict ah) == key then
      return true
  pure false

private def retiredVerdict (anchorHex : String) (state : Head) (kind : EntryKind) : IO (Option Bool) := do
  match state with
  | .unique id =>
    let snap ← queryLifecycleSnapshot id kind
    pure (some snap.retired)
  | .forked heads =>
    let mut hasTrue := false
    let mut hasFalse := false
    for hid in heads do
      let snap ← queryLifecycleSnapshot hid kind
      if snap.retired then hasTrue := true else hasFalse := true
    if hasTrue && !hasFalse then pure (some true)
    else if hasFalse && !hasTrue then pure (some false)
    else pure none
  | .missing =>
    throw (IO.userError s!"{kind.noun} {anchorHex} has no lifecycle snapshot")

private def resolveEntry (rawInput : String) (includeRetired : Bool) (kinds : List EntryKind) :
    IO SelectorOutcome := do
  let input := trimStr rawInput
  if input.isEmpty then
    return .invalid "empty selector"
  let mut anchors : List (String × EntryKind) := []
  for k in kinds do
    let ids ← queryIdsOfKind k.anchorTag
    for id in ids do
      anchors := anchors ++ [(id, k)]
  let allIds := sortDedupStrings (anchors.map (·.1))
  let normalized := toLowerStr input
  let (exactId, idMatches) := idCandidates normalized allIds
  if exactId && idMatches.isEmpty then
    return .missing
  let key := lookupKey input
  let mut settled : List String := []
  let mut forked : List String := []
  let mut retired : List String := []
  for (anchorHex, kind) in anchors do
    let idHit := idMatches.any (· == anchorHex)
    if exactId && !idHit then continue
    let profileState ← queryProfileHead anchorHex kind
    if profileState == .missing then
      throw (IO.userError s!"{kind.noun} {anchorHex} has no profile snapshot")
    let labelHit ←
      if idHit then pure true
      else if exactId then pure false
      else
        match profileState with
        | .unique sid => profileMatches (← queryProfileSnapshot sid kind) key
        | .forked heads => do
          let mut found := false
          for hid in heads do
            if ← profileMatches (← queryProfileSnapshot hid kind) key then
              found := true
              break
          pure found
        | .missing => throw (IO.userError s!"{kind.noun} {anchorHex} has no profile snapshot")
    if !idHit && (exactId || !labelHit) then continue
    let lifecycleState ← queryLifecycleHead anchorHex kind
    let retState ← retiredVerdict anchorHex lifecycleState kind
    if !includeRetired && retState == some true then
      retired := anchorHex :: retired
      continue
    let isProfileFork := match profileState with | .forked _ => true | _ => false
    if isProfileFork || retState.isNone then
      forked := anchorHex :: forked
      continue
    settled := anchorHex :: settled
  pure (selectorOutcome settled forked retired)

private def resolveEntryAnchor (selector : String) (includeRetired : Bool) (kinds : List EntryKind) :
    IO (String × EntryKind) := do
  let noun := match kinds with | [k] => k.noun | _ => "entry"
  let outcome ← resolveEntry selector includeRetired kinds
  let idHex ← match outcome with
    | .unique id => pure id
    | .forked [only] [] => pure only
    | other => expectOk (other.requireUnique noun selector)
  let ks ← queryEntryKinds idHex
  match ks.find? (fun k => kinds.any (· == k)) with
  | some k => pure (idHex, k)
  | none => throw (IO.userError s!"resolved entry {idHex} lacks requested kind")

private def resolvePersonAnchor (selector : String) (includeRetired : Bool) : IO String := do
  let (id, _) ← resolveEntryAnchor selector includeRetired [.person]
  pure id

private def resolveGroup (rawInput : String) : IO SelectorOutcome := do
  let input := trimStr rawInput
  if input.isEmpty then
    return .invalid "empty selector"
  let anchors ← queryIdsOfKind KIND_GROUP
  let normalized := toLowerStr input
  let (exactId, idMatches) := idCandidates normalized anchors
  if exactId && idMatches.isEmpty then
    return .missing
  let key := lookupKey input
  let mut settled : List String := []
  let mut forked : List String := []
  for gHex in anchors do
    let idHit := idMatches.any (· == gHex)
    if exactId && !idHit then continue
    let state ← queryGroupHead gHex
    let labelHit ←
      if idHit then pure true
      else if exactId then pure false
      else
        match state with
        | .unique sid =>
          let snap ← queryGroupSnapshot sid
          pure (lookupKey (← readTextStrict snap.name) == key)
        | .forked heads => do
          let mut found := false
          for hid in heads do
            let snap ← queryGroupSnapshot hid
            if lookupKey (← readTextStrict snap.name) == key then
              found := true
              break
          pure found
        | .missing => throw (IO.userError s!"group {gHex} has no snapshot")
    if !idHit && (exactId || !labelHit) then continue
    match state with
    | .unique _ => settled := gHex :: settled
    | .forked _ => forked := gHex :: forked
    | .missing => throw (IO.userError s!"group {gHex} has no snapshot")
  pure (selectorOutcome settled forked [])

private def resolveGroupAnchor (selector : String) : IO String := do
  match ← resolveGroup selector with
  | .unique id => pure id
  | .forked [only] [] => pure only
  | other => expectOk (other.requireUnique "group" selector)

private def resolveTieEnd (selector : String) : IO String := do
  try
    let (id, _) ← resolveEntryAnchor selector false [.person, .organisation]
    pure id
  catch liveErr =>
    try
      let (id, _) ← resolveEntryAnchor selector true [.person, .organisation]
      pure id
    catch _ =>
      throw liveErr

private def resolveAuthor (personaOpt : Option String) : IO (Option String) := do
  match personaOpt with
  | none => pure none
  | some p =>
    let outcome ← resolveEntry p false [.person]
    let id ← expectOk (outcome.requireUnique "persona" p)
    pure (some id)

private def resolveTieSelector (rawInput : String) : IO String := do
  let norm := toLowerStr (trimStr rawInput)
  let outcome : SelectorOutcome ←
    if norm.isEmpty then pure (.invalid "empty selector")
    else if !isAllHex norm || norm.length > 32 then
      pure (.invalid "a tie is selected by its id or an id prefix")
    else
      let allTies ← queryIdsOfKind KIND_TIE
      let (_, matched) := idCandidates norm allTies
      pure (selectorOutcome matched [] [])
  expectOk (outcome.requireUnique "tie" rawInput)

private def queryEntryLabel (anchorHex : String) : IO String := do
  let kinds ← queryEntryKinds anchorHex
  for k in kinds do
    try
      let prof ← queryCurrentProfile anchorHex k
      return (← readTextStrict prof.label)
    catch _ => pure ()
  try
    let grp ← queryCurrentGroup anchorHex
    return (← readTextStrict grp.name)
  catch _ => pure ()
  pure anchorHex

-- ============================================================================
-- Tie Queries & Rendering
-- ============================================================================

private def queryTiesTouching (anchorHex : String) : IO (List TieClaim) := do
  let vId : VarId := 0
  let vRel : VarId := 1
  let vOther : VarId := 2
  let cOut := andIO
    [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_TIE))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_TIE_SUBJECT)) (.const (genId32 (idBytes anchorHex)))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_TIE_RELATION)) (.var vRel)
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_TIE_OBJECT)) (.var vOther) ]
  let cIn := andIO
    [ leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_TIE))
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_TIE_SUBJECT)) (.var vOther)
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_TIE_RELATION)) (.var vRel)
    , leafPattern RELATIONS_ROLE (.var vId) (.const (genId32 ATTR_TIE_OBJECT)) (.const (genId32 (idBytes anchorHex))) ]
  let outRows ← solveBatchedIO cOut
  let inRows ← solveBatchedIO cIn
  let mut claims : List TieClaim := []
  for r in outRows do
    match r.get? vId, r.get? vRel, r.get? vOther with
    | some id32, some rel32, some obj32 =>
      match hexFromGenId? id32, hexFromGenId? obj32 with
      | some tid, some oid => claims := { id := tid, subject := anchorHex, relation := rel32, object := oid } :: claims
      | _, _ => pure ()
    | _, _, _ => pure ()
  for r in inRows do
    match r.get? vId, r.get? vRel, r.get? vOther with
    | some id32, some rel32, some subj32 =>
      match hexFromGenId? id32, hexFromGenId? subj32 with
      | some tid, some sid => claims := { id := tid, subject := sid, relation := rel32, object := anchorHex } :: claims
      | _, _ => pure ()
    | _, _, _ => pure ()
  let sorted := sortBy (fun a b =>
    if a.id != b.id then decide (a.id < b.id)
    else if a.subject != b.subject then decide (a.subject < b.subject)
    else if !(TribleId.bytesEq a.relation b.relation) then bytesLe a.relation b.relation
    else decide (a.object ≤ b.object)
  ) claims
  let mut deduped : List TieClaim := []
  for c in sorted do
    let dup := deduped.any fun prev =>
      prev.id == c.id && prev.subject == c.subject && TribleId.bytesEq prev.relation c.relation && prev.object == c.object
    if !dup then
      deduped := deduped ++ [c]
  pure deduped

private def queryTieExists (tieHex : String) : IO Bool := do
  let vS : VarId := 0
  let vR : VarId := 1
  let vO : VarId := 2
  let c := andIO
    [ leafPattern RELATIONS_ROLE (.const (genId32 (idBytes tieHex))) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_TIE))
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes tieHex))) (.const (genId32 ATTR_TIE_SUBJECT)) (.var vS)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes tieHex))) (.const (genId32 ATTR_TIE_RELATION)) (.var vR)
    , leafPattern RELATIONS_ROLE (.const (genId32 (idBytes tieHex))) (.const (genId32 ATTR_TIE_OBJECT)) (.var vO) ]
  let rows ← solveBatchedIO c
  pure (!rows.isEmpty)

private def formatTiesSection (anchorHex : String) : IO (List String) := do
  let claims ← queryTiesTouching anchorHex
  if claims.isEmpty then
    return []
  let mut lines : List String := [s!"ties: {claims.length}"]
  for claim in claims do
    let subjLbl ← queryEntryLabel claim.subject
    let relText ← readTextStrict claim.relation
    let objLbl ← queryEntryLabel claim.object
    lines := lines ++ [s!"- {claim.id}: {subjLbl} ({claim.subject}) --{relText}--> {objLbl} ({claim.object})"]
    let roles ← queryEntityAttrVals claim.id ATTR_TIE_ROLE
    for rh in sortDedupBytes roles do
      lines := lines ++ [s!"  role: {← readTextStrict rh}"]
    let starts ← queryEntityAttrVals claim.id ATTR_META_STARTED_AT
    for st in sortDedupBytes (starts.filter isValidTaiInterval32) do
      lines := lines ++ [s!"  since: {formatWhen st}"]
    let finishes ← queryEntityAttrVals claim.id ATTR_META_FINISHED_AT
    for fn in sortDedupBytes (finishes.filter isValidTaiInterval32) do
      lines := lines ++ [s!"  until: {formatWhen fn}"]
    let srcHandles ← queryEntityAttrVals claim.id ATTR_SOURCE
    let srcs ← readTextSet srcHandles
    for s in srcs do
      lines := lines ++ [s!"  source: {s}"]
    let authors ← queryEntityAttrIds claim.id ATTR_TIE_AUTHOR
    for a in authors do
      lines := lines ++ [s!"  by: {← queryEntryLabel a}"]
  pure lines

-- ============================================================================
-- Staging Helpers (Profile, Lifecycle, Provenance, Group, Identity, Tie)
-- ============================================================================

private def stageProfileSnapshot (kind : EntryKind) (personHex : String)
    (input : ProfileInput) (predecessors : List String) : IO String := do
  let label ← expectOk (requiredText input.label "label")
  let aliases ← expectOk (textSet input.aliases "alias")
  let affinities ← expectOk (textSet input.affinities "affinity")
  let teamsUserIds ← expectOk (textSet input.teamsUserIds "Teams user id")
  let emails ← expectOk (textSet input.emails "email")
  let phones ← expectOk (textSet input.phones "phone")
  let profileUrls ← expectOk (textSet input.profileUrls "profile URL")
  let firstName ← expectOk (optionalText input.firstName "first name")
  let lastName ← expectOk (optionalText input.lastName "last name")
  let displayName ← expectOk (optionalText input.displayName "display name")
  let company ← expectOk (optionalText input.company "company")
  let position ← expectOk (optionalText input.position "position")

  let putList (xs : List String) : IO (List ByteArray) := do
    let mut out : List ByteArray := []
    for x in xs do
      out := out ++ [← putUtf8Blob x]
    pure out
  let putOpt (ox : Option String) : IO (Option ByteArray) := do
    match ox with
    | none => pure none
    | some x => pure (some (← putUtf8Blob x))

  let labelH ← putUtf8Blob label
  let aliasHs ← putList aliases
  let affHs ← putList affinities
  let fnH ← putOpt firstName
  let lnH ← putOpt lastName
  let dnH ← putOpt displayName
  let noteH ← putOpt input.note
  let teamsHs ← putList teamsUserIds
  let emailHs ← putList emails
  let phoneHs ← putList phones
  let compH ← putOpt company
  let posH ← putOpt position
  let urlHs ← putList profileUrls

  let rows := profileCoreRows kind personHex labelH aliasHs affHs fnH lnH dnH noteH
    teamsHs emailHs phoneHs compH posH urlHs predecessors
  let id16 ← stageIntrinsicEntity RELATIONS_ROLE rows
  pure (bytesToHex id16)

private def stageLifecycleSnapshot (kind : EntryKind) (personHex : String)
    (retired : Bool) (predecessors : List String) : IO String := do
  let rows := lifecycleCoreRows kind personHex retired predecessors
  let id16 ← stageIntrinsicEntity RELATIONS_ROLE rows
  pure (bytesToHex id16)

private def stageEntryProvenance (anchorHex : String) (sources : List String)
    (observedAt : List ByteArray) : IO Unit := do
  let srcs ← expectOk (sourceSet sources)
  let mut rows : List (ByteArray × ByteArray) := []
  for s in srcs do
    let h ← putUtf8Blob s
    rows := rows ++ [(ATTR_SOURCE, h)]
  for obs in sortDedupBytes observedAt do
    rows := rows ++ [(ATTR_META_CREATED_AT, obs)]
  if !rows.isEmpty then
    stageRootedFacts RELATIONS_ROLE (idBytes anchorHex) rows

private def stageGroupSnapshot (groupHex : String) (rawName : String)
    (members predecessors : List String) : IO String := do
  let name ← expectOk (requiredText rawName "group name")
  let nameH ← putUtf8Blob name
  let rows := groupCoreRows groupHex nameH members predecessors
  let id16 ← stageIntrinsicEntity RELATIONS_ROLE rows
  pure (bytesToHex id16)

-- ============================================================================
-- Argument Decoders for Nested `profile` / `patch` / `filter`
-- ============================================================================

private def parsePersonClearField (s : String) : IO ProfileField :=
  match s with
  | "aliases" => pure .aliases
  | "affinities" => pure .affinities
  | "first_name" => pure .firstName
  | "last_name" => pure .lastName
  | "display_name" => pure .displayName
  | "note" => pure .note
  | "teams_user_ids" => pure .teamsUserIds
  | "emails" => pure .emails
  | "phones" => pure .phones
  | "company" => pure .company
  | "position" => pure .position
  | "profile_urls" => pure .profileUrls
  | other => throw (IO.userError s!"unknown clear field `{other}`")

private def parseOrgClearField (s : String) : IO ProfileField :=
  match s with
  | "aliases" => pure .aliases
  | "display_name" => pure .displayName
  | "note" => pure .note
  | "urls" => pure .profileUrls
  | "emails" => pure .emails
  | "phones" => pure .phones
  | other => throw (IO.userError s!"unknown clear field `{other}`")

private def decodePersonProfile (label : String) : IO ProfileInput := do
  checkAllowedPathArgs ["profile"]
    ["aliases", "affinities", "first_name", "last_name", "display_name", "note",
     "teams_user_ids", "emails", "phones", "company", "position", "profile_urls"]
  pure {
    label := label
    aliases := (← argPathStrList? ["profile", "aliases"]).getD []
    affinities := (← argPathStrList? ["profile", "affinities"]).getD []
    firstName := ← argPathStr? ["profile", "first_name"]
    lastName := ← argPathStr? ["profile", "last_name"]
    displayName := ← argPathStr? ["profile", "display_name"]
    note := ← argPathStr? ["profile", "note"]
    teamsUserIds := (← argPathStrList? ["profile", "teams_user_ids"]).getD []
    emails := (← argPathStrList? ["profile", "emails"]).getD []
    phones := (← argPathStrList? ["profile", "phones"]).getD []
    company := ← argPathStr? ["profile", "company"]
    position := ← argPathStr? ["profile", "position"]
    profileUrls := (← argPathStrList? ["profile", "profile_urls"]).getD []
  }

private def decodePersonPatch : IO ProfilePatch := do
  checkAllowedPathArgs ["patch"]
    ["label", "aliases", "affinities", "first_name", "last_name", "display_name", "note",
     "teams_user_ids", "emails", "phones", "company", "position", "profile_urls", "clear"]
  let rawClear := (← argPathStrList? ["patch", "clear"]).getD []
  let mut clears : List ProfileField := []
  for c in rawClear do
    clears := clears ++ [← parsePersonClearField c]
  pure {
    label := ← argPathStr? ["patch", "label"]
    aliases := ← argPathStrList? ["patch", "aliases"]
    affinities := ← argPathStrList? ["patch", "affinities"]
    firstName := ← argPathStr? ["patch", "first_name"]
    lastName := ← argPathStr? ["patch", "last_name"]
    displayName := ← argPathStr? ["patch", "display_name"]
    note := ← argPathStr? ["patch", "note"]
    teamsUserIds := ← argPathStrList? ["patch", "teams_user_ids"]
    emails := ← argPathStrList? ["patch", "emails"]
    phones := ← argPathStrList? ["patch", "phones"]
    company := ← argPathStr? ["patch", "company"]
    position := ← argPathStr? ["patch", "position"]
    profileUrls := ← argPathStrList? ["patch", "profile_urls"]
    clear := clears
  }

private def decodeOrgProfile (label : String) : IO ProfileInput := do
  checkAllowedPathArgs ["profile"] ["aliases", "display_name", "note", "urls", "emails", "phones"]
  pure {
    label := label
    aliases := (← argPathStrList? ["profile", "aliases"]).getD []
    displayName := ← argPathStr? ["profile", "display_name"]
    note := ← argPathStr? ["profile", "note"]
    profileUrls := (← argPathStrList? ["profile", "urls"]).getD []
    emails := (← argPathStrList? ["profile", "emails"]).getD []
    phones := (← argPathStrList? ["profile", "phones"]).getD []
  }

private def decodeOrgPatch : IO ProfilePatch := do
  checkAllowedPathArgs ["patch"]
    ["label", "aliases", "display_name", "note", "urls", "emails", "phones", "clear"]
  let rawClear := (← argPathStrList? ["patch", "clear"]).getD []
  let mut clears : List ProfileField := []
  for c in rawClear do
    clears := clears ++ [← parseOrgClearField c]
  pure {
    label := ← argPathStr? ["patch", "label"]
    aliases := ← argPathStrList? ["patch", "aliases"]
    displayName := ← argPathStr? ["patch", "display_name"]
    note := ← argPathStr? ["patch", "note"]
    profileUrls := ← argPathStrList? ["patch", "urls"]
    emails := ← argPathStrList? ["patch", "emails"]
    phones := ← argPathStrList? ["patch", "phones"]
    clear := clears
  }

private def decodePeopleFilter : IO PeopleFilter := do
  match ← argStr? "filter" with
  | none | some "active" => pure .active
  | some "all" => pure .all
  | some "retired" => pure .retired
  | some other => throw (IO.userError s!"unknown filter `{other}`")

private def requireStrArg (key : String) : IO String := do
  match ← argStr? key with
  | some s => pure s
  | none => throw (IO.userError s!"missing required string field `{key}`")

-- ============================================================================
-- Shared Implementation Helpers (Entries, Lifecycle, Show, List)
-- ============================================================================

private def runSetProfile (kind : EntryKind) (selector : String)
    (sources : List String) (patch : ProfilePatch) : IO ByteArray := do
  requireRelationsRole
  let (anchorHex, _) ← resolveEntryAnchor selector true [kind]
  let current ← queryCurrentProfile anchorHex kind
  let curInput ← loadProfileInput current
  let (updated, changed) ← expectOk (applyProfilePatch curInput patch)
  let newIdOpt : Option String ←
    if changed then
      pure (some (← stageProfileSnapshot kind anchorHex updated [current.id]))
    else
      pure none
  let provAdded := !sources.isEmpty
  if provAdded then
    stageEntryProvenance anchorHex sources []
  let mut lines : List String := []
  if let some cur := newIdOpt then
    lines := lines ++ [s!"profile: {current.id} -> {cur}"]
  if provAdded then
    lines := lines ++ [s!"Added provenance for {anchorHex}."]
  else if newIdOpt.isNone then
    lines := lines ++ [s!"No profile change for {anchorHex}."]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

private def runSetRetired (kind : EntryKind) (selector : String) (retired : Bool) : IO ByteArray := do
  requireRelationsRole
  let (anchorHex, _) ← resolveEntryAnchor selector true [kind]
  let (heads, currentOpt) ← match ← queryLifecycleHead anchorHex kind with
    | .missing => throw (IO.userError s!"{kind.noun} {anchorHex} has no lifecycle")
    | .unique id =>
      let snap ← queryLifecycleSnapshot id kind
      pure ([id], some snap.retired)
    | .forked ids => pure (ids, none)
  let stateStr := if retired then "retired" else "active"
  if currentOpt == some retired then
    pure s!"{anchorHex} is already {stateStr}.\n".toUTF8
  else
    let succ ← stageLifecycleSnapshot kind anchorHex retired heads
    pure s!"{stateStr}: {anchorHex} ({succ})\n".toUTF8

private def runListEntries (kind : EntryKind) (limit : Nat) (filter : PeopleFilter) : IO ByteArray := do
  requireRelationsRole
  let allFlag := filter == .all
  let retiredOnly := filter == .retired
  let anchors ← queryIdsOfKind kind.anchorTag
  let mut rows : List (String × String × String × String × String) := []
  for anchorHex in anchors do
    let lcHead ← queryLifecycleHead anchorHex kind
    let retiredOpt : Option Bool ← match lcHead with
      | .unique id => pure (some (← queryLifecycleSnapshot id kind).retired)
      | .missing | .forked _ => pure none
    if retiredOnly && retiredOpt != some true then continue
    if !allFlag && !retiredOnly && retiredOpt == some true then continue
    let profHead ← queryProfileHead anchorHex kind
    let (label, marker) ← match profHead with
      | .unique id =>
        let snap ← queryProfileSnapshot id kind
        pure (← readTextStrict snap.label, "")
      | .forked ids =>
        pure ("<forked profile>", s!" [profile fork: {ids.length} heads]")
      | .missing =>
        pure ("<missing profile>", " [invalid]")
    let lcMarker := match lcHead with
      | .forked ids => s!" [lifecycle fork: {ids.length} heads]"
      | _ => if retiredOpt == some true then " [retired]" else ""
    rows := (lookupKey label, anchorHex, label, marker, lcMarker) :: rows
  let sorted := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 < b.1) else decide (a.2.1 ≤ b.2.1)
  ) rows
  if sorted.isEmpty then
    let emptyMsg := match kind with | .person => "No people.\n" | .organisation => "No organisations.\n"
    pure emptyMsg.toUTF8
  else
    let taken := sorted.take limit
    let lines := taken.map fun (_, id, lbl, m, lc) => s!"[{id}] {lbl}{m}{lc}"
    pure ((joinSep "\n" lines) ++ "\n").toUTF8

private def runShowEntry (selector : String) (kinds : List EntryKind) : IO ByteArray := do
  requireRelationsRole
  let (anchorHex, kind) ← resolveEntryAnchor selector true kinds
  let mut lines : List String := [s!"{kind.noun}: {anchorHex}"]
  let srcHandles ← queryEntityAttrVals anchorHex ATTR_SOURCE
  let srcs ← readTextSet srcHandles
  for s in srcs do
    lines := lines ++ [s!"source: {s}"]
  let obsVals ← queryEntityAttrVals anchorHex ATTR_META_CREATED_AT
  let obs := sortDedupBytes (obsVals.filter isValidTaiInterval32)
  if !obs.isEmpty then
    lines := lines ++ [s!"creation_observations: {obs.length}"]
  match ← queryProfileHead anchorHex kind with
  | .missing => lines := lines ++ ["profile: missing"]
  | .unique id =>
    let snap ← queryProfileSnapshot id kind
    let inp ← loadProfileInput snap
    lines := lines ++ renderProfileLines id inp
  | .forked ids =>
    lines := lines ++ [s!"profile_fork: {ids.length} heads"]
    for id in ids do
      let snap ← queryProfileSnapshot id kind
      let inp ← loadProfileInput snap
      lines := lines ++ renderProfileLines id inp
  match ← queryLifecycleHead anchorHex kind with
  | .missing => lines := lines ++ ["lifecycle: missing"]
  | .unique id =>
    let snap ← queryLifecycleSnapshot id kind
    let retStr := if snap.retired then "true" else "false"
    lines := lines ++ [s!"retired: {retStr}", s!"lifecycle: {id}"]
  | .forked ids =>
    lines := lines ++ [s!"lifecycle_fork: {ids.length} heads"]
    for id in ids do
      let snap ← queryLifecycleSnapshot id kind
      let retStr := if snap.retired then "true" else "false"
      lines := lines ++ [s!"- {id} retired={retStr}"]
  let tieLines ← formatTiesSection anchorHex
  lines := lines ++ tieLines
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) Tools: People (7/7)
-- ============================================================================

@[export erlkonig_relations_v2_add]
def relationsV2Add (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["label", "id", "sources", "profile"]
  requireRelationsRole
  let label ← requireStrArg "label"
  let personHex ← match ← argStr? "id" with
    | none =>
      let fresh16 ← freshId16
      pure (bytesToHex fresh16)
    | some rawId =>
      match parseExactNonZeroHexId rawId with
      | some h => pure h
      | none => throw (IO.userError "id must be an exact 32-character nonzero hex id")
  let sources := (← argPathStrList? ["sources"]).getD []
  let profileInput ← decodePersonProfile label
  let _ ← expectOk (sourceSet sources)
  stageRootedFacts RELATIONS_ROLE (idBytes personHex) [(ATTR_META_TAG, genId32 KIND_PERSON_ID)]
  let profileHex ← stageProfileSnapshot .person personHex profileInput []
  let lifecycleHex ← stageLifecycleSnapshot .person personHex false []
  let now32 ← nowTaiInterval
  stageEntryProvenance personHex sources [now32]
  pure s!"person: {personHex}\nprofile: {profileHex}\nlifecycle: {lifecycleHex}\n".toUTF8

@[export erlkonig_relations_v2_set]
def relationsV2Set (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["person", "sources", "patch"]
  let person ← requireStrArg "person"
  let sources := (← argPathStrList? ["sources"]).getD []
  let patch ← decodePersonPatch
  runSetProfile .person person sources patch

@[export erlkonig_relations_v2_reconcile]
def relationsV2Reconcile (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["person", "base", "patch"]
  requireRelationsRole
  let personSel ← requireStrArg "person"
  let baseOpt ← argStr? "base"
  let patch ← decodePersonPatch
  let personHex ← resolvePersonAnchor personSel true
  let heads ← match ← queryProfileHead personHex .person with
    | .missing => throw (IO.userError "person profile has no snapshot")
    | .unique id => pure [id]
    | .forked ids => pure ids
  let mut snapshots : List (ProfileSnapshot × ProfileInput) := []
  for hid in heads do
    let snap ← queryProfileSnapshot hid .person
    let inp ← loadProfileInput snap
    snapshots := snapshots ++ [(snap, inp)]
  let baseId ← match baseOpt with
    | some rawBase => expectOk (resolveHeadSelector rawBase heads "profile")
    | none =>
      match snapshots with
      | [] => throw (IO.userError "person profile has no snapshot")
      | (firstSnap, firstInp) :: rest =>
        if rest.any (fun p => !(p.2 == firstInp)) then
          throw (IO.userError "profile heads disagree; choose the intended value with --base <head>")
        pure firstSnap.id
  let baseVal ← match snapshots.find? (fun p => p.1.id == baseId) with
    | some p => pure p.2
    | none => throw (IO.userError s!"'{baseId}' is not a current profile head")
  let (updated, changed) ← expectOk (applyProfilePatch baseVal patch)
  if heads.length == 1 && !changed then
    pure s!"Profile {baseId} is already settled.\n".toUTF8
  else
    let succ ← stageProfileSnapshot .person personHex updated heads
    pure s!"profile: {heads.length} heads -> {succ}\n".toUTF8

@[export erlkonig_relations_v2_list]
def relationsV2List (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["limit", "filter"]
  let limit : Nat ← match ← argPathInt? ["limit"] with
    | none => pure 50
    | some n =>
      if n < 0 then throw (IO.userError "limit must be non-negative")
      else pure n.toNat
  let filter ← decodePeopleFilter
  runListEntries .person limit filter

@[export erlkonig_relations_v2_show]
def relationsV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["person"]
  let person ← requireStrArg "person"
  runShowEntry person [.person, .organisation]

@[export erlkonig_relations_v2_retire]
def relationsV2Retire (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["person"]
  let person ← requireStrArg "person"
  runSetRetired .person person true

@[export erlkonig_relations_v2_unretire]
def relationsV2Unretire (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["person"]
  let person ← requireStrArg "person"
  runSetRetired .person person false

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) Tools: Groups (8/8)
-- ============================================================================

@[export erlkonig_relations_v2_group_create]
def relationsV2GroupCreate (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["name"]
  requireRelationsRole
  let name ← requireStrArg "name"
  match ← resolveGroup name with
  | .missing => pure ()
  | other =>
    let existing ← expectOk (other.requireUnique "group" name)
    throw (IO.userError s!"group '{name}' already resolves to {existing}")
  let groupHex := bytesToHex (← freshId16)
  stageRootedFacts RELATIONS_ROLE (idBytes groupHex) [(ATTR_META_TAG, genId32 KIND_GROUP)]
  let snapHex ← stageGroupSnapshot groupHex name [] []
  let now32 ← nowTaiInterval
  stageEntryProvenance groupHex [] [now32]
  pure s!"group: {groupHex}\nsnapshot: {snapHex}\n".toUTF8

@[export erlkonig_relations_v2_group_add]
def relationsV2GroupAdd (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["group", "person"]
  requireRelationsRole
  let groupSel ← requireStrArg "group"
  let personSel ← requireStrArg "person"
  let groupHex ← resolveGroupAnchor groupSel
  let personHex ← resolvePersonAnchor personSel true
  let current ← queryCurrentGroup groupHex
  let comps ← loadIdentityComponents
  for m in current.members do
    if ← expectOk (identityEquivalent comps personHex m) then
      return s!"{personHex} is already represented in the group.\n".toUTF8
  let name ← readTextStrict current.name
  let newSnap ← stageGroupSnapshot groupHex name (personHex :: current.members) [current.id]
  pure s!"snapshot: {current.id} -> {newSnap}\n".toUTF8

@[export erlkonig_relations_v2_group_remove]
def relationsV2GroupRemove (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["group", "person"]
  requireRelationsRole
  let groupSel ← requireStrArg "group"
  let personSel ← requireStrArg "person"
  let groupHex ← resolveGroupAnchor groupSel
  let personHex ← resolvePersonAnchor personSel true
  let current ← queryCurrentGroup groupHex
  let comps ← loadIdentityComponents
  let mut kept : List String := []
  for m in current.members do
    if !(← expectOk (identityEquivalent comps personHex m)) then
      kept := kept ++ [m]
  if kept.length == current.members.length then
    return s!"{personHex} is not represented in the group.\n".toUTF8
  let name ← readTextStrict current.name
  let newSnap ← stageGroupSnapshot groupHex name kept [current.id]
  pure s!"snapshot: {current.id} -> {newSnap}\n".toUTF8

@[export erlkonig_relations_v2_group_rename]
def relationsV2GroupRename (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["group", "name"]
  requireRelationsRole
  let groupSel ← requireStrArg "group"
  let name ← requireStrArg "name"
  let groupHex ← resolveGroupAnchor groupSel
  let current ← queryCurrentGroup groupHex
  let oldName ← readTextStrict current.name
  if trimStr oldName == trimStr name then
    return s!"Group is already named {oldName}.\n".toUTF8
  let newSnap ← stageGroupSnapshot groupHex name current.members [current.id]
  pure s!"snapshot: {current.id} -> {newSnap}\n".toUTF8

@[export erlkonig_relations_v2_group_colony]
def relationsV2GroupColony (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["group"]
  requireRelationsRole
  let groupSel ← requireStrArg "group"
  let groupHex ← resolveGroupAnchor groupSel
  let colonies ← queryColonyAnchors
  if colonies.any (· == groupHex) then
    return s!"Group {groupHex} is already a colony.\n".toUTF8
  stageRootedFacts RELATIONS_ROLE (idBytes groupHex) [(ATTR_META_TAG, genId32 KIND_COLONY)]
  pure s!"Group {groupHex} is now a colony.\n".toUTF8

@[export erlkonig_relations_v2_group_reconcile]
def relationsV2GroupReconcile (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["group", "name"]
  requireRelationsRole
  let groupSel ← requireStrArg "group"
  let nameOpt ← argStr? "name"
  let groupHex ← resolveGroupAnchor groupSel
  let heads ← match ← queryGroupHead groupHex with
    | .missing => throw (IO.userError "group has no snapshot")
    | .unique id => pure [id]
    | .forked ids => pure ids
  if heads.length == 1 && nameOpt.isNone then
    return s!"Group is already settled at {heads.getD 0 ""}.\n".toUTF8
  if heads.length == 1 then
    throw (IO.userError "group has one head; use `relations group rename` to change its name")
  let mut snapshots : List GroupSnapshot := []
  let mut allMembers : List String := []
  let mut names : List String := []
  for hid in heads do
    let snap ← queryGroupSnapshot hid
    if snap.group != groupHex then
      throw (IO.userError s!"group reconciliation predecessor {hid} belongs to group {snap.group}, not {groupHex}")
    snapshots := snapshots ++ [snap]
    allMembers := allMembers ++ snap.members
    names := names ++ [← readTextStrict snap.name]
  let chosenName ← match nameOpt with
    | some n => pure n
    | none =>
      match sortDedupStrings names with
      | [single] => pure single
      | _ => throw (IO.userError "group heads disagree on the name; provide --name")
  let succ ← stageGroupSnapshot groupHex chosenName (sortDedupStrings allMembers) heads
  pure s!"group: {heads.length} heads -> {succ}\n".toUTF8

@[export erlkonig_relations_v2_group_list]
def relationsV2GroupList (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireRelationsRole
  let colonies ← queryColonyAnchors
  let groups ← queryIdsOfKind KIND_GROUP
  let mut rows : List (String × String × String) := []
  for gHex in groups do
    match ← queryGroupHead gHex with
    | .unique sid =>
      let snap ← queryGroupSnapshot sid
      let name ← readTextStrict snap.name
      rows := (name, gHex, s!"{snap.members.length} members") :: rows
    | .forked ids =>
      rows := ("<forked group>", gHex, s!"fork: {ids.length} heads") :: rows
    | .missing =>
      rows := ("<missing group>", gHex, "invalid") :: rows
  let sorted := sortBy (fun a b =>
    let ka := lookupKey a.1
    let kb := lookupKey b.1
    if ka != kb then decide (ka < kb) else decide (a.2.1 ≤ b.2.1)
  ) rows
  if sorted.isEmpty then
    pure "No groups.\n".toUTF8
  else
    let lines := sorted.map fun (name, gHex, state) =>
      let colStr := if colonies.any (· == gHex) then ", colony" else ""
      s!"[{gHex}] {name} ({state}{colStr})"
    pure ((joinSep "\n" lines) ++ "\n").toUTF8

@[export erlkonig_relations_v2_group_show]
def relationsV2GroupShow (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["group"]
  requireRelationsRole
  let groupSel ← requireStrArg "group"
  let groupHex ← resolveGroupAnchor groupSel
  let colonies ← queryColonyAnchors
  let mut lines : List String := [s!"group: {groupHex}"]
  if colonies.any (· == groupHex) then
    lines := lines ++ ["colony: yes"]
  let renderSnap (snap : GroupSnapshot) : IO (List String) := do
    let name ← readTextStrict snap.name
    let mut ls : List String := [s!"snapshot: {snap.id}", s!"name: {name}"]
    for m in snap.members do
      let lbl ←
        try
          let prof ← queryCurrentProfile m .person
          readTextStrict prof.label
        catch _ =>
          pure "<unsettled profile>"
      ls := ls ++ [s!"member: {m} {lbl}"]
    pure ls
  match ← queryGroupHead groupHex with
  | .missing => lines := lines ++ ["snapshot: missing"]
  | .unique sid =>
    lines := lines ++ (← renderSnap (← queryGroupSnapshot sid))
  | .forked ids =>
    lines := lines ++ [s!"group_fork: {ids.length} heads"]
    for sid in ids do
      lines := lines ++ (← renderSnap (← queryGroupSnapshot sid))
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) Tools: Identity (2/2)
-- ============================================================================

@[export erlkonig_relations_v2_identity_resolve]
def relationsV2IdentityResolve (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["first", "second", "same"]
  requireRelationsRole
  let firstSel ← requireStrArg "first"
  let secondSel ← requireStrArg "second"
  let same ← match ← argBool? "same" with
    | some b => pure b
    | none => throw (IO.userError "missing required boolean field `same`")
  let firstHex ← resolvePersonAnchor firstSel true
  let secondHex ← resolvePersonAnchor secondSel true
  if firstHex == secondHex then
    throw (IO.userError "an identity verdict requires two different person anchors")
  let (lo, hi) ← expectOk (canonicalPair firstHex secondHex)
  let preds ← match ← queryIdentityHead firstHex secondHex with
    | .missing => pure []
    | .unique id =>
      let v ← queryIdentityVerdict id
      if v.same == same then
        return s!"Identity verdict is already settled at {id}.\n".toUTF8
      pure [id]
    | .forked ids => pure ids
  let rows := identityCoreRows lo hi same preds
  let succHex := bytesToHex (← stageIntrinsicEntity RELATIONS_ROLE rows)
  let relStr := if same then "same-as" else "distinct-from"
  pure s!"identity: {firstHex} {relStr} {secondHex} ({succHex})\n".toUTF8

@[export erlkonig_relations_v2_identity_list]
def relationsV2IdentityList (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireRelationsRole
  let pairs ← queryIdentityPairs
  if pairs.isEmpty then
    return "No identity verdicts.\n".toUTF8
  let mut lines : List String := []
  for (lo, hi) in pairs do
    match ← queryIdentityHead lo hi with
    | .missing => pure ()
    | .unique id =>
      let v ← queryIdentityVerdict id
      let relStr := if v.same then "same-as" else "distinct-from"
      lines := lines ++ [s!"{lo} {relStr} {hi} [{id}]"]
    | .forked ids =>
      lines := lines ++ [s!"{lo} ? {hi} [fork: {ids.length} heads]"]
      for id in ids do
        let v ← queryIdentityVerdict id
        let relStr := if v.same then "same-as" else "distinct-from"
        lines := lines ++ [s!"- {id} {relStr}"]
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) Tools: Organisations (6/6)
-- ============================================================================

@[export erlkonig_relations_v2_org_add]
def relationsV2OrgAdd (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["label", "sources", "profile"]
  requireRelationsRole
  let label ← requireStrArg "label"
  let sources := (← argPathStrList? ["sources"]).getD []
  let profileInput ← decodeOrgProfile label
  let _ ← expectOk (sourceSet sources)
  for key in label :: profileInput.aliases do
    match ← resolveEntry key true [.organisation] with
    | .missing | .invalid _ => pure ()
    | outcome =>
      let cands := joinSep ", " outcome.candidates
      throw (IO.userError s!"organisation '{key}' already exists: {cands} (use `relations org set`)")
  let orgHex := bytesToHex (← freshId16)
  stageRootedFacts RELATIONS_ROLE (idBytes orgHex) [(ATTR_META_TAG, genId32 KIND_ORGANISATION)]
  let profileHex ← stageProfileSnapshot .organisation orgHex profileInput []
  let lifecycleHex ← stageLifecycleSnapshot .organisation orgHex false []
  let now32 ← nowTaiInterval
  stageEntryProvenance orgHex sources [now32]
  pure s!"organisation: {orgHex}\nprofile: {profileHex}\nlifecycle: {lifecycleHex}\n".toUTF8

@[export erlkonig_relations_v2_org_set]
def relationsV2OrgSet (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["organisation", "sources", "patch"]
  let org ← requireStrArg "organisation"
  let sources := (← argPathStrList? ["sources"]).getD []
  let patch ← decodeOrgPatch
  runSetProfile .organisation org sources patch

@[export erlkonig_relations_v2_org_list]
def relationsV2OrgList (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["limit", "filter"]
  let limit : Nat ← match ← argPathInt? ["limit"] with
    | none => pure 200
    | some n =>
      if n < 0 then throw (IO.userError "limit must be non-negative")
      else pure n.toNat
  let filter ← decodePeopleFilter
  runListEntries .organisation limit filter

@[export erlkonig_relations_v2_org_show]
def relationsV2OrgShow (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["organisation"]
  let org ← requireStrArg "organisation"
  runShowEntry org [.organisation]

@[export erlkonig_relations_v2_org_retire]
def relationsV2OrgRetire (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["organisation"]
  let org ← requireStrArg "organisation"
  runSetRetired .organisation org true

@[export erlkonig_relations_v2_org_unretire]
def relationsV2OrgUnretire (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["organisation"]
  let org ← requireStrArg "organisation"
  runSetRetired .organisation org false

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) Tools: Ties (3/3)
-- ============================================================================

@[export erlkonig_relations_v2_tie_add]
def relationsV2TieAdd (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["subject", "relation", "object", "role", "since", "until", "sources", "persona"]
  requireRelationsRole
  let subjSel ← requireStrArg "subject"
  let relRaw ← requireStrArg "relation"
  let objSel ← requireStrArg "object"
  let roleOpt ← argStr? "role"
  let sinceOpt ← argStr? "since"
  let untilOpt ← argStr? "until"
  let sourcesRaw := (← argPathStrList? ["sources"]).getD []
  let personaOpt ← argStr? "persona"

  let since32 ← match sinceOpt with
    | none => pure none
    | some s => pure (some (← expectOk (parseWhen s)))
  let until32 ← match untilOpt with
    | none => pure none
    | some u => pure (some (← expectOk (parseWhen u)))
  let now32 ← nowTaiInterval

  let subjHex ← resolveTieEnd subjSel
  let objHex ← resolveTieEnd objSel
  if subjHex == objHex then
    throw (IO.userError "a tie needs two different entries")
  let authorOpt ← resolveAuthor personaOpt
  let relText ← expectOk (requiredText relRaw "relation")
  let roleText ← expectOk (optionalText roleOpt "role")
  let sources ← expectOk (textSet sourcesRaw "source")

  let relH ← putUtf8Blob relText
  let roleH ← match roleText with
    | none => pure none
    | some r => pure (some (← putUtf8Blob r))
  let coreRows := tieCoreRows subjHex relH objHex roleH
  let tieId16 ← stageIntrinsicEntity RELATIONS_ROLE coreRows
  let tieHex := bytesToHex tieId16
  let known ← queryTieExists tieHex

  let mut annRows : List (ByteArray × ByteArray) := []
  for s in sources do
    let sh ← putUtf8Blob s
    annRows := annRows ++ [(ATTR_SOURCE, sh)]
  if let some st := since32 then
    annRows := annRows ++ [(ATTR_META_STARTED_AT, st)]
  if let some un := until32 then
    annRows := annRows ++ [(ATTR_META_FINISHED_AT, un)]
  annRows := annRows ++ [(ATTR_META_CREATED_AT, now32)]
  if let some aHex := authorOpt then
    annRows := annRows ++ [(ATTR_TIE_AUTHOR, genId32 (idBytes aHex))]
  stageRootedFacts RELATIONS_ROLE tieId16 annRows

  let suffix := if known then " (claim already recorded; annotations added)" else ""
  pure s!"tie: {tieHex}\n{subjHex} -> {objHex}{suffix}\n".toUTF8

@[export erlkonig_relations_v2_tie_end]
def relationsV2TieEnd (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["tie", "until", "sources", "persona"]
  requireRelationsRole
  let tieSel ← requireStrArg "tie"
  let untilRaw ← requireStrArg "until"
  let sourcesRaw := (← argPathStrList? ["sources"]).getD []
  let personaOpt ← argStr? "persona"

  let finished32 ← expectOk (parseWhen untilRaw)
  let tieHex ← resolveTieSelector tieSel
  let authorOpt ← resolveAuthor personaOpt
  let sources ← expectOk (textSet sourcesRaw "source")

  let mut annRows : List (ByteArray × ByteArray) := []
  for s in sources do
    let sh ← putUtf8Blob s
    annRows := annRows ++ [(ATTR_SOURCE, sh)]
  annRows := annRows ++ [(ATTR_META_FINISHED_AT, finished32)]
  if let some aHex := authorOpt then
    annRows := annRows ++ [(ATTR_TIE_AUTHOR, genId32 (idBytes aHex))]
  stageRootedFacts RELATIONS_ROLE (idBytes tieHex) annRows

  pure s!"tie: {tieHex} until {formatWhen finished32}\n".toUTF8

@[export erlkonig_relations_v2_ties]
def relationsV2Ties (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["entry"]
  requireRelationsRole
  let entrySel ← requireStrArg "entry"
  let (anchorHex, kind) ← resolveEntryAnchor entrySel true [.person, .organisation]
  let lbl ← queryEntryLabel anchorHex
  let mut lines : List String := [s!"{kind.noun}: {anchorHex} {lbl}"]
  let tieLines ← formatTiesSection anchorHex
  if tieLines.isEmpty then
    lines := lines ++ ["No ties."]
  else
    lines := lines ++ tieLines
  pure ((joinSep "\n" lines) ++ "\n").toUTF8

end RelationsV2
