import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Zero-JSON `Decisions` Faculty (ABI v2 `HostBytes` + Lean Atreides WCOJ + `TribleId`)

Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
Migrates ALL 7/7 Decisions MCP tools (`decisions_propose`, `decisions_factor`,
`decisions_resolve`, `decisions_reconcile`, `decisions_list`, `decisions_show`,
`decisions_resolve_id`) onto zero-JSON ABI v2 (`HostBytes`):

- Queries run through proved Lean `Atreides` WCOJ (`solveBatchedIO`, `andIO`,
  `leafPattern`) over frozen indexed `FactArchive` views.
- Blobs are read lazily on demand strictly from fact-projected handles (`OP_GET_BLOB`).
- Anchored attribute `resolution::result` (`ae482a2009bb9a2c55b28872de0d2bc5`)
  is derived directly from its 3 language-neutral facts via `TribleId.anchoredAttrIdHex`.
- Writes stage directly into a single-role `Fragment` via `putUtf8Blob`,
  `stageRootedFacts`, and `stageIntrinsicEntity`, receiving real 16-byte
  intrinsic IDs immediately (zero `$alias`).
- Exact byte-for-byte output and error-message parity with built-in Rust
  `faculties::decisions::Decisions`.
-/

namespace DecisionsV2

-- ============================================================================
-- Constants & Language-Neutral Schema Attribute IDs
-- ============================================================================

def DECISIONS_ROLE : ByteArray := idBytes "c6b9cab355e18cd59af913c870aa3ff8"

def ATTR_TAG         : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_NAME        : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_DESCRIPTION : ByteArray := idBytes "ae94660a55d2ee3c428d2bb299e02ec3"
def ATTR_CREATED_AT  : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_FINISHED_AT : ByteArray := idBytes "9b06aa4060ef9928a923fc7e6a6b6438"
def ATTR_SUPERSEDES  : ByteArray := idBytes "ea5308c6296520a185de4e5019f779fb"

def KIND_DECISION            : ByteArray := idBytes "ba824ef82fe972f1315a790068192691"
def KIND_DECISION_GENESIS    : ByteArray := idBytes "4380d62fb2434bd85dfa70df10bfa033"
def KIND_RESOLUTION_SNAPSHOT : ByteArray := idBytes "921df13b0e932ad46fea8c26a927482d"
def KIND_PRO                 : ByteArray := idBytes "01c453f122a83e6255618dfe26984e53"
def KIND_CON                 : ByteArray := idBytes "bbd13287e7151b254b49d49a6f11dafd"

def RESULT_BENIGN_HEX : String := "0d9e3d34cc9107372c0ae255c599e424"
def ZEROS32_HEX       : String := "00000000000000000000000000000000"

def ATTR_DECIDE_ABOUT   : ByteArray := idBytes "ccb764c79c22f45f11141912c50695d0"
def ATTR_DECIDE_OUTCOME : ByteArray := idBytes "384e8074db17ffe12faffb4344a6d196"
def ATTR_DECIDE_OF      : ByteArray := idBytes "571c6d5f411476fa197b489687e317e1"

def ATTR_FACTOR_ABOUT_DECISION : ByteArray := idBytes "d4b3a79837bb2d9e7da985ffa4c2feb2"
def ATTR_FACTOR_OCCURRENCE     : ByteArray := idBytes "ffe5d5c231c39483a9f824649012fd15"

def ATTR_RES_OF       : ByteArray := idBytes "5fba407a4315422cd2ba1bd0a5fbd32a"
def ATTR_RES_FORCED   : ByteArray := idBytes "68dbfb130c7cc5a2017d3eec0d419de3"
def ATTR_RES_EVIDENCE : ByteArray := idBytes "0d3399d0e9024d344858be1d59133ea6"

/-- Language-neutral derived attribute ID for `faculties::schemas::decide::resolution::result`
    (anchor `D0253DE1AFC5F651DEB38B09D2935B18`, `GenId`) — derived natively via `TribleId`! -/
def ATTR_RES_RESULT : ByteArray :=
  TribleId.anchoredAttrIdHex "D0253DE1AFC5F651DEB38B09D2935B18" TribleId.ENCODING_GENID

-- ============================================================================
-- Domain Types & Machine-Checked Invariant Proofs
-- ============================================================================

inductive FactorSide where
  | pro
  | con
  deriving BEq, Repr

def FactorSide.kindBytes : FactorSide → ByteArray
  | .pro => KIND_PRO
  | .con => KIND_CON

def FactorSide.label : FactorSide → String
  | .pro => "pro"
  | .con => "con"

def FactorSide.sign : FactorSide → String
  | .pro => "+"
  | .con => "-"

structure DecisionGenesis where
  id : String
  decision : String
  titleHandle : ByteArray
  contextHandle : Option ByteArray
  about : Option String
  createdAt : ByteArray

structure FactorRecord where
  id : String
  occurrence : String
  decision : String
  side : FactorSide
  textHandle : ByteArray
  createdAt : ByteArray

structure ResolutionSnapshot where
  id : String
  decision : String
  outcomeHandle : ByteArray
  result : Option String
  forced : Bool
  evidence : List String
  predecessors : List String
  finishedAt : ByteArray

inductive Resolution where
  | missing
  | unique (s : ResolutionSnapshot)
  | agreed (ss : List ResolutionSnapshot)
  | forked (ss : List ResolutionSnapshot)
  | invalid (reason : String)

def checkEvidenceCounts (pros cons : Nat) (forced : Bool) : Except String Unit :=
  if !forced && (pros == 0 || cons == 0) then
    .error s!"cannot resolve without force: exact evidence needs at least one pro and one con (have {pros} pro, {cons} con)"
  else
    .ok ()

/-- Proof: non-forced resolution can NEVER succeed without at least one pro AND one con. -/
theorem resolveEvidence_requires_pro_and_con_unless_forced (pros cons : Nat) :
    checkEvidenceCounts pros cons false = .ok () → pros ≠ 0 ∧ cons ≠ 0 := by
  unfold checkEvidenceCounts
  cases pros with
  | zero => simp
  | succ p =>
    cases cons with
    | zero => simp
    | succ c =>
      intro _
      exact ⟨Nat.succ_ne_zero p, Nat.succ_ne_zero c⟩

def ensureMissing (state : Resolution) (action : String) (decision : String) : Except String Unit :=
  match state with
  | .missing => .ok ()
  | .unique s =>
    .error s!"decision {decision} is already resolved at head {s.id}; cannot {action}"
  | .agreed ss =>
    .error s!"decision {decision} is already resolved by {ss.length} agreeing heads; cannot {action}"
  | .forked ss =>
    .error s!"decision {decision} has {ss.length} divergent resolution heads; use `decisions reconcile`"
  | .invalid reason =>
    .error s!"decision {decision} resolution is invalid: {reason}"

/-- Proof: `ensureMissing` succeeds if and only if the decision's resolution track is `.missing`. -/
theorem ensureMissing_ok_iff (state : Resolution) (action decision : String) :
    ensureMissing state action decision = .ok () ↔ state = .missing := by
  cases state <;> simp [ensureMissing]

def reconciliationHeads (state : Resolution) (decision : String) : Except String (List String) :=
  match state with
  | .forked ss => .ok (ss.map (·.id))
  | .missing => .error s!"decision {decision} is unresolved; use `decisions resolve`"
  | .unique s =>
    .error s!"decision {decision} has one closed resolution head {s.id}; there is no fork to reconcile"
  | .agreed ss =>
    .error s!"decision {decision} is already semantically resolved by {ss.length} agreeing heads"
  | .invalid reason =>
    .error s!"decision {decision} resolution is invalid: {reason}"

/-- Proof: `reconciliationHeads` succeeds ONLY on a `.forked` resolution state. -/
theorem reconciliationHeads_only_on_forked
    (state : Resolution) (decision : String) (heads : List String) :
    reconciliationHeads state decision = .ok heads →
    ∃ ss, state = .forked ss ∧ heads = ss.map (·.id) := by
  cases state with
  | forked ss =>
    intro h
    simp [reconciliationHeads] at h
    exact ⟨ss, rfl, h.symm⟩
  | missing => simp [reconciliationHeads]
  | unique _ => simp [reconciliationHeads]
  | agreed _ => simp [reconciliationHeads]
  | invalid _ => simp [reconciliationHeads]

def sameObservable (a b : ResolutionSnapshot) : Bool :=
  bytesToHex a.outcomeHandle == bytesToHex b.outcomeHandle &&
  a.result == b.result &&
  a.forced == b.forced

def classifyLiveHeads (heads : List ResolutionSnapshot) : Resolution :=
  match heads with
  | [] => .invalid "resolution track has no head"
  | [single] => .unique single
  | first :: rest =>
    if rest.all (sameObservable first) then .agreed (first :: rest)
    else .forked (first :: rest)

/-- Proof: two concurrent live heads with identical observable outcome, result tag,
    and forced bit classify as `.agreed`; any difference classifies as `.forked`. -/
theorem classifyLiveHeads_pair (a b : ResolutionSnapshot) :
    (sameObservable a b = true → classifyLiveHeads [a, b] = .agreed [a, b]) ∧
    (sameObservable a b = false → classifyLiveHeads [a, b] = .forked [a, b]) := by
  constructor <;> intro h <;> simp [classifyLiveHeads, h]

-- ============================================================================
-- Portable Helpers (Zero JSON, Lean 4.15 & 4.37 Safe)
-- ============================================================================

private def insertBy {α : Type} (before : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if before x y then x :: y :: ys else y :: insertBy before x ys

private def sortBy {α : Type} (before : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertBy before x (sortBy before xs)

private def sortDedupStrings (xs : List String) : List String :=
  let sorted := sortBy (fun a b => decide (a <= b)) xs
  sorted.foldl (fun acc x =>
    match acc.getLast? with
    | some prev => if prev == x then acc else acc ++ [x]
    | none => [x]
  ) []

private def sortDedupBytes (xs : List ByteArray) : List ByteArray :=
  let sorted := sortBy (fun a b => decide (bytesToHex a <= bytesToHex b)) xs
  sorted.foldl (fun acc x =>
    match acc.getLast? with
    | some prev => if bytesToHex prev == bytesToHex x then acc else acc ++ [x]
    | none => [x]
  ) []

private def isHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

private def hasNulChar (s : String) : Bool :=
  s.toList.any fun c => c.toNat == 0

private def takeChars (s : String) (n : Nat) : String :=
  charsToStr (s.toList.take n)

private def startsWithStr (s pfx : String) : Bool :=
  let sl := s.toList
  let pl := pfx.toList
  pl.length ≤ sl.length && sl.take pl.length == pl

private def canonicalRequiredProse (value field : String) : IO String := do
  let trimmed := trimStr value
  if trimmed.isEmpty then
    throw (IO.userError s!"{field} is empty")
  else if hasNulChar trimmed then
    throw (IO.userError s!"{field} contains a NUL byte")
  else
    pure trimmed

private def validateSelector (raw : String) : IO String := do
  let trimmed := trimStr raw
  if trimmed.isEmpty || trimmed.length > 32 || !trimmed.toList.all isHexChar then
    throw (IO.userError "decision selector must be a nonempty hexadecimal ID or prefix, at most 32 characters")
  else
    pure (toLowerStr trimmed)

private def resolveIdPrefixIO (input : String) (candidates : List String) : IO String := do
  let trimmed := toLowerStr (trimStr input)
  if trimmed.isEmpty then
    throw (IO.userError "empty id")
  else if trimmed.length == 32 then
    if trimmed.toList.all isHexChar && trimmed != ZEROS32_HEX then
      pure trimmed
    else
      throw (IO.userError s!"invalid id '{trimmed}'")
  else
    let hits := sortDedupStrings (candidates.filter fun id => startsWithStr id trimmed)
    match hits with
    | [] => throw (IO.userError s!"no id starts with '{trimmed}'")
    | [single] => pure single
    | many => throw (IO.userError s!"{many.length} matches for prefix '{trimmed}'; provide a longer prefix")

private def resultTagOfName (name : String) : Option String :=
  if name == "benign" then some RESULT_BENIGN_HEX else none

private def resultNameOfId (id : String) : Option String :=
  if id == RESULT_BENIGN_HEX then some "benign" else none

private def parseResultArg (raw : String) : IO String := do
  let trimmed := trimStr raw
  match resultTagOfName trimmed with
  | some id => pure id
  | none =>
    let norm := toLowerStr trimmed
    if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32_HEX then
      pure norm
    else
      throw (IO.userError s!"unknown result '{trimmed}'; expected a 32-character id or one of: benign")

private def fmtResult (id : String) : String :=
  match resultNameOfId id with
  | some name => s!"{name} ({id})"
  | none => id

private def truncateStr (s : String) (maxChars : Nat) : String :=
  let cs := s.toList
  if cs.length <= maxChars then s
  else charsToStr (cs.take (maxChars - 1)) ++ "…"

private def firstLineOf (s : String) : String :=
  match s.splitOn "\n" with
  | [] => ""
  | first :: _ => first

private def reachesFrom (edges : List (String × String)) (starts : List String) (target : String) : Bool :=
  let rec go (fuel : Nat) (visited : List String) (pending : List String) : Bool :=
    match fuel, pending with
    | 0, _ => false
    | _, [] => false
    | fuel + 1, node :: rest =>
      if node == target then true
      else if visited.any (· == node) then go fuel visited rest
      else
        let nexts := edges.filterMap fun p => if p.1 == node then some p.2 else none
        go fuel (node :: visited) (nexts ++ rest)
  let init := starts.flatMap fun s =>
    edges.filterMap fun p => if p.1 == s then some p.2 else none
  go (edges.length + starts.length + 16) [] init

private def readRequiredBlobIO (handle32 : ByteArray) : IO String := do
  match ← getUtf8Blob? handle32 with
  | some s => pure s
  | none => throw (IO.userError s!"read Decisions text payload {bytesToHex handle32}")

private def requireStrArg (key : String) : IO String := do
  match ← argStr? key with
  | some s => pure s
  | none => throw (IO.userError s!"missing field `{key}`")

-- ============================================================================
-- Indexed Atreides WCOJ Queries over `DECISIONS_ROLE` (Zero JSON, Zero Full Scan)
-- ============================================================================

private def queryAttrValues (entity16 attr16 : ByteArray) : IO (List ByteArray) := do
  let vVal : VarId := 0
  let q := leafPattern DECISIONS_ROLE (.const (genId32 entity16)) (.const (genId32 attr16)) (.var vVal)
  let rows ← solveBatchedIO q
  let vals := rows.filterMap fun r => r.get? vVal
  pure (sortDedupBytes vals)

private def queryGenIdValues (entity16 attr16 : ByteArray) : IO (List String) := do
  let vals ← queryAttrValues entity16 attr16
  let ids := vals.filterMap fun v => (decodeGenId16? v).map bytesToHex
  pure (sortDedupStrings ids)

private def queryDecisionAnchors : IO (List String) := do
  let vE : VarId := 0
  let q := leafPattern DECISIONS_ROLE (.var vE) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_DECISION))
  let rows ← solveBatchedIO q
  let ids := rows.filterMap fun r => (r.get? vE).bind (fun raw => (decodeGenId16? raw).map bytesToHex)
  pure (sortDedupStrings ids)

private def readDecisionGenesisIO (gidHex : String) : IO DecisionGenesis := do
  let gid16 := idBytes gidHex
  let tags ← queryGenIdValues gid16 ATTR_TAG
  if !tags.any (· == bytesToHex KIND_DECISION_GENESIS) then
    throw (IO.userError s!"Decisions entity {gidHex} has no decodable genesis projection")
  let decs ← queryGenIdValues gid16 ATTR_DECIDE_OF
  let titles ← queryAttrValues gid16 ATTR_NAME
  let times := (← queryAttrValues gid16 ATTR_CREATED_AT).filter isValidTaiInterval32
  match decs.head?, titles.head?, times.head? with
  | some dec, some titleH, some createdAt =>
    let ctxH := (← queryAttrValues gid16 ATTR_DESCRIPTION).head?
    let aboutId := (← queryGenIdValues gid16 ATTR_DECIDE_ABOUT).head?
    pure { id := gidHex, decision := dec, titleHandle := titleH, contextHandle := ctxH, about := aboutId, createdAt }
  | _, _, _ =>
    throw (IO.userError s!"Decisions entity {gidHex} has no decodable genesis projection")

private def genesisForDecisionIO (decisionHex : String) : IO (Option DecisionGenesis) := do
  let dec16 := idBytes decisionHex
  let vG : VarId := 0
  let vT : VarId := 1
  let vAt : VarId := 2
  let q := andIO
    [ leafPattern DECISIONS_ROLE (.var vG) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_DECISION_GENESIS))
    , leafPattern DECISIONS_ROLE (.var vG) (.const (genId32 ATTR_DECIDE_OF)) (.const (genId32 dec16))
    , leafPattern DECISIONS_ROLE (.var vG) (.const (genId32 ATTR_NAME)) (.var vT)
    , leafPattern DECISIONS_ROLE (.var vG) (.const (genId32 ATTR_CREATED_AT)) (.var vAt) ]
  let rows ← solveBatchedIO q
  let candIds := sortDedupStrings <| rows.filterMap fun r =>
    match r.get? vG, r.get? vAt with
    | some gRaw, some atRaw =>
      if isValidTaiInterval32 atRaw then (decodeGenId16? gRaw).map bytesToHex else none
    | _, _ => none
  match candIds.head? with
  | none => pure none
  | some gid => pure (some (← readDecisionGenesisIO gid))

private def readFactorRecordIO (fidHex : String) : IO FactorRecord := do
  let fid16 := idBytes fidHex
  let tags ← queryGenIdValues fid16 ATTR_TAG
  let hasPro := tags.any (· == bytesToHex KIND_PRO)
  let hasCon := tags.any (· == bytesToHex KIND_CON)
  -- KIND_PRO ("01c4...") < KIND_CON ("bbd1...") lexicographically.
  let sideOpt : Option FactorSide :=
    if hasPro then some .pro else if hasCon then some .con else none
  let occs ← queryGenIdValues fid16 ATTR_FACTOR_OCCURRENCE
  let decs ← queryGenIdValues fid16 ATTR_FACTOR_ABOUT_DECISION
  let texts ← queryAttrValues fid16 ATTR_NAME
  let times := (← queryAttrValues fid16 ATTR_CREATED_AT).filter isValidTaiInterval32
  match sideOpt, occs.head?, decs.head?, texts.head?, times.head? with
  | some side, some occ, some dec, some textH, some createdAt =>
    pure { id := fidHex, occurrence := occ, decision := dec, side, textHandle := textH, createdAt }
  | _, _, _, _, _ =>
    throw (IO.userError s!"Decisions entity {fidHex} has no decodable factor projection")

private def factorsForDecisionIO (decisionHex : String) : IO (List FactorRecord) := do
  let dec16 := idBytes decisionHex
  let querySide (kind16 : ByteArray) : IO (List String) := do
    let vF : VarId := 0
    let vOcc : VarId := 1
    let vTxt : VarId := 2
    let vAt : VarId := 3
    let q := andIO
      [ leafPattern DECISIONS_ROLE (.var vF) (.const (genId32 ATTR_TAG)) (.const (genId32 kind16))
      , leafPattern DECISIONS_ROLE (.var vF) (.const (genId32 ATTR_FACTOR_ABOUT_DECISION)) (.const (genId32 dec16))
      , leafPattern DECISIONS_ROLE (.var vF) (.const (genId32 ATTR_FACTOR_OCCURRENCE)) (.var vOcc)
      , leafPattern DECISIONS_ROLE (.var vF) (.const (genId32 ATTR_NAME)) (.var vTxt)
      , leafPattern DECISIONS_ROLE (.var vF) (.const (genId32 ATTR_CREATED_AT)) (.var vAt) ]
    let rows ← solveBatchedIO q
    pure <| rows.filterMap fun r =>
      match r.get? vF, r.get? vOcc, r.get? vAt with
      | some fRaw, some occRaw, some atRaw =>
        if (decodeGenId16? occRaw).isSome && isValidTaiInterval32 atRaw then
          (decodeGenId16? fRaw).map bytesToHex
        else none
      | _, _, _ => none
  let proIds ← querySide KIND_PRO
  let conIds ← querySide KIND_CON
  let candIds := sortDedupStrings (proIds ++ conIds)
  let mut records : List FactorRecord := []
  for fid in candIds do
    let rec ← readFactorRecordIO fid
    if rec.decision == decisionHex then
      records := records ++ [rec]
  pure (sortBy (fun a b => decide (a.id <= b.id)) records)

private def readResolutionSnapshotIO (ridHex : String) : IO ResolutionSnapshot := do
  let rid16 := idBytes ridHex
  let tags ← queryGenIdValues rid16 ATTR_TAG
  if !tags.any (· == bytesToHex KIND_RESOLUTION_SNAPSHOT) then
    throw (IO.userError s!"Decisions entity {ridHex} has no decodable resolution projection")
  let decs ← queryGenIdValues rid16 ATTR_RES_OF
  let outcomes ← queryAttrValues rid16 ATTR_DECIDE_OUTCOME
  let forcedVals := (← queryAttrValues rid16 ATTR_RES_FORCED).filterMap decodeBool32?
  let forcedOpt : Option Bool :=
    if forcedVals.any (· == false) then some false
    else if forcedVals.any (· == true) then some true
    else none
  let times := (← queryAttrValues rid16 ATTR_FINISHED_AT).filter isValidTaiInterval32
  match decs.head?, outcomes.head?, forcedOpt, times.head? with
  | some dec, some outcomeH, some forced, some finishedAt =>
    let resOpt := (← queryGenIdValues rid16 ATTR_RES_RESULT).head?
    let evidence ← queryGenIdValues rid16 ATTR_RES_EVIDENCE
    let preds ← queryGenIdValues rid16 ATTR_SUPERSEDES
    pure {
      id := ridHex,
      decision := dec,
      outcomeHandle := outcomeH,
      result := resOpt,
      forced,
      evidence,
      predecessors := preds,
      finishedAt
    }
  | _, _, _, _ =>
    throw (IO.userError s!"Decisions entity {ridHex} has no decodable resolution projection")

private def validateFactorSemanticsIO (anchors : List String) (idHex : String) : IO FactorRecord := do
  let rec ← readFactorRecordIO idHex
  if !anchors.any (· == rec.decision) then
    throw (IO.userError s!"factor {idHex} names undeclared decision {rec.decision}")
  if !isPointTaiInterval32 rec.createdAt then
    throw (IO.userError "factor creation time must be a point interval")
  pure rec

private def validateResolutionSemanticsIO (anchors : List String) (idHex : String) : IO ResolutionSnapshot := do
  let snap ← readResolutionSnapshotIO idHex
  if !anchors.any (· == snap.decision) then
    throw (IO.userError s!"resolution {idHex} names undeclared decision {snap.decision}")
  if !isPointTaiInterval32 snap.finishedAt then
    throw (IO.userError "resolution finish time must be a point interval")
  let mut hasPro := false
  let mut hasCon := false
  for evId in snap.evidence do
    let fac ← validateFactorSemanticsIO anchors evId
    if fac.decision != snap.decision then
      throw (IO.userError s!"resolution {idHex} cites evidence from another decision")
    match fac.side with
    | .pro => hasPro := true
    | .con => hasCon := true
  if !snap.forced && (!hasPro || !hasCon) then
    throw (IO.userError s!"non-forced resolution {idHex} must cite at least one pro and one con factor")
  pure snap

private def checkDagNoCyclesIO (nodes : List (String × List String)) (label : String) : IO Unit := do
  let nodeIds := nodes.map (·.1)
  for (nid, preds) in nodes do
    for p in preds do
      if !nodeIds.any (· == p) then
        throw (IO.userError s!"{label} {nid} cites missing or wrong-track predecessor {p}")
  let edges := nodes.flatMap fun (nid, preds) => preds.map fun p => (nid, p)
  for (nid, _) in nodes do
    if reachesFrom edges [nid] nid then
      throw (IO.userError s!"{label} predecessor graph contains a cycle at {nid}")

private def computeResolutionIO (anchors : List String) (decisionHex : String) : IO Resolution := do
  try
    let dec16 := idBytes decisionHex
    let vR : VarId := 0
    let vOut : VarId := 1
    let vFor : VarId := 2
    let vFin : VarId := 3
    let q := andIO
      [ leafPattern DECISIONS_ROLE (.var vR) (.const (genId32 ATTR_TAG)) (.const (genId32 KIND_RESOLUTION_SNAPSHOT))
      , leafPattern DECISIONS_ROLE (.var vR) (.const (genId32 ATTR_RES_OF)) (.const (genId32 dec16))
      , leafPattern DECISIONS_ROLE (.var vR) (.const (genId32 ATTR_DECIDE_OUTCOME)) (.var vOut)
      , leafPattern DECISIONS_ROLE (.var vR) (.const (genId32 ATTR_RES_FORCED)) (.var vFor)
      , leafPattern DECISIONS_ROLE (.var vR) (.const (genId32 ATTR_FINISHED_AT)) (.var vFin) ]
    let rows ← solveBatchedIO q
    let matching := sortDedupStrings <| rows.filterMap fun r =>
      match r.get? vR, r.get? vFor, r.get? vFin with
      | some rRaw, some fRaw, some finRaw =>
        if (decodeBool32? fRaw).isSome && isValidTaiInterval32 finRaw then
          (decodeGenId16? rRaw).map bytesToHex
        else none
      | _, _, _ => none
    if matching.isEmpty then
      pure .missing
    else
      let mut snaps : List ResolutionSnapshot := []
      for rid in matching do
        let snap ← validateResolutionSemanticsIO anchors rid
        snaps := snaps ++ [snap]
      let graph := snaps.map fun s => (s.id, s.predecessors)
      checkDagNoCyclesIO graph s!"resolution track for decision {decisionHex}"
      let superseded := sortDedupStrings (snaps.flatMap (·.predecessors))
      let liveHeads := snaps.filter fun s => !superseded.any (· == s.id)
      let orderedHeads := sortBy (fun a b => decide (a.id <= b.id)) liveHeads
      pure (classifyLiveHeads orderedHeads)
  catch err =>
    pure (.invalid err.toString)

private def commonSnapshot : Resolution → Option ResolutionSnapshot
  | .unique s => some s
  | .agreed (s :: _) => some s
  | _ => none

private def listStatusStr : Resolution → String
  | .missing => "open"
  | .unique s => if s.forced then "resolved [forced]" else "resolved"
  | .agreed ss =>
    match ss with
    | first :: _ =>
      if first.forced then s!"resolved [forced agreement: {ss.length} heads]"
      else s!"resolved [agreement: {ss.length} heads]"
    | [] => "resolved"
  | .forked ss => s!"FORKED: {ss.length} divergent heads"
  | .invalid reason => s!"INVALID: {reason}"

private def liftExcept {α : Type} : Except String α → IO α
  | .ok v => pure v
  | .error e => throw (IO.userError e)

-- ============================================================================
-- 1. decisions_propose
-- ============================================================================

@[export erlkonig_decisions_v2_propose]
def decisionsV2Propose (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["title", "context", "about"]
  let nowTai ← nowTaiInterval
  if !isPointTaiInterval32 nowTai then
    throw (IO.userError "decision creation time must be a point interval")
  let titleRaw ← requireStrArg "title"
  let title ← canonicalRequiredProse titleRaw "decision title"
  let ctxOpt ← match ← argStr? "context" with
    | none => pure none
    | some c => pure (some (← canonicalRequiredProse c "decision context"))
  let aboutOpt ← match ← argStr? "about" with
    | none => pure none
    | some raw =>
      let norm := toLowerStr (trimStr raw)
      if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32_HEX then
        pure (some (idBytes norm))
      else
        throw (IO.userError s!"invalid about ID '{raw}'")

  let decisionId16 ← freshId16
  let titleH ← putUtf8Blob title
  stageRootedFacts DECISIONS_ROLE decisionId16 [(ATTR_TAG, genId32 KIND_DECISION)]

  let mut genesisRows : List (ByteArray × ByteArray) :=
    [ (ATTR_TAG, genId32 KIND_DECISION_GENESIS)
    , (ATTR_DECIDE_OF, genId32 decisionId16)
    , (ATTR_NAME, titleH)
    , (ATTR_CREATED_AT, nowTai) ]
  match ctxOpt with
  | some ctx =>
    let ctxH ← putUtf8Blob ctx
    genesisRows := genesisRows ++ [(ATTR_DESCRIPTION, ctxH)]
  | none => pure ()
  match aboutOpt with
  | some aid16 =>
    genesisRows := genesisRows ++ [(ATTR_DECIDE_ABOUT, genId32 aid16)]
  | none => pure ()

  let _genesisId ← stageIntrinsicEntity DECISIONS_ROLE genesisRows
  pure (s!"Proposed decision {bytesToHex decisionId16}\n").toUTF8

-- ============================================================================
-- 2. decisions_factor
-- ============================================================================

@[export erlkonig_decisions_v2_factor]
def decisionsV2Factor (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["decision", "text", "side"]
  let nowTai ← nowTaiInterval
  if !isPointTaiInterval32 nowTai then
    throw (IO.userError "factor creation time must be a point interval")
  let decIn ← requireStrArg "decision"
  let decSel ← validateSelector decIn
  let textRaw ← requireStrArg "text"
  let text ← canonicalRequiredProse textRaw "factor text"
  let sideRaw ← requireStrArg "side"
  let side ← match sideRaw with
    | "pro" => pure FactorSide.pro
    | "con" => pure FactorSide.con
    | other => throw (IO.userError s!"invalid side '{other}', expected 'pro' or 'con'")

  let anchors ← queryDecisionAnchors
  let decisionHex ← resolveIdPrefixIO decSel anchors
  let state ← computeResolutionIO anchors decisionHex
  liftExcept (ensureMissing state "add a factor" decisionHex)

  let occId16 ← freshId16
  let textH ← putUtf8Blob text
  let factorId16 ← stageIntrinsicEntity DECISIONS_ROLE
    [ (ATTR_TAG, genId32 side.kindBytes)
    , (ATTR_FACTOR_OCCURRENCE, genId32 occId16)
    , (ATTR_FACTOR_ABOUT_DECISION, genId32 (idBytes decisionHex))
    , (ATTR_NAME, textH)
    , (ATTR_CREATED_AT, nowTai) ]
  pure (s!"Added {side.label} factor {bytesToHex factorId16} to {decisionHex}\n").toUTF8

-- ============================================================================
-- 3. decisions_resolve & 4. decisions_reconcile
-- ============================================================================

private def runDecisionsFinish (reconcile : Bool) : IO ByteArray := do
  checkAllowedArgs ["decision", "outcome", "result", "force"]
  let nowTai ← nowTaiInterval
  if !isPointTaiInterval32 nowTai then
    throw (IO.userError "resolution finish time must be a point interval")
  let decIn ← requireStrArg "decision"
  let decSel ← validateSelector decIn
  let outcomeRaw ← requireStrArg "outcome"
  let outcome ← canonicalRequiredProse outcomeRaw "resolution outcome"
  let resOpt ← match ← argStr? "result" with
    | none => pure none
    | some r => pure (some (← parseResultArg r))
  let forced := (← argBool? "force").getD false

  let anchors ← queryDecisionAnchors
  let decisionHex ← resolveIdPrefixIO decSel anchors
  let state ← computeResolutionIO anchors decisionHex
  let predecessors ←
    if reconcile then
      liftExcept (reconciliationHeads state decisionHex)
    else do
      liftExcept (ensureMissing state "resolve it again" decisionHex)
      pure []
  let predecessors := sortDedupStrings predecessors

  let factors ← factorsForDecisionIO decisionHex
  let pros := (factors.filter fun f => f.side == .pro).length
  let cons := (factors.filter fun f => f.side == .con).length
  liftExcept (checkEvidenceCounts pros cons forced)
  let evidenceIds := sortDedupStrings (factors.map (·.id))

  let outcomeH ← putUtf8Blob outcome
  let mut resRows : List (ByteArray × ByteArray) :=
    [ (ATTR_TAG, genId32 KIND_RESOLUTION_SNAPSHOT)
    , (ATTR_RES_OF, genId32 (idBytes decisionHex))
    , (ATTR_DECIDE_OUTCOME, outcomeH)
    , (ATTR_RES_FORCED, encodeBool32 forced)
    , (ATTR_FINISHED_AT, nowTai) ]
  match resOpt with
  | some ridHex => resRows := resRows ++ [(ATTR_RES_RESULT, genId32 (idBytes ridHex))]
  | none => pure ()
  for eid in evidenceIds do
    resRows := resRows ++ [(ATTR_RES_EVIDENCE, genId32 (idBytes eid))]
  for pid in predecessors do
    resRows := resRows ++ [(ATTR_SUPERSEDES, genId32 (idBytes pid))]

  let headId16 ← stageIntrinsicEntity DECISIONS_ROLE resRows
  let headHex := bytesToHex headId16
  let mut out :=
    if reconcile then
      s!"Reconciled {predecessors.length} resolution heads for {decisionHex} at {headHex}\n"
    else
      s!"Resolved decision {decisionHex} at {headHex}\n"
  out := out ++ match resOpt with
    | some rid => s!"Result: {fmtResult rid}\n"
    | none => "Result: none — no gate will read this outcome\n"
  if forced then
    out := out ++ (if reconcile then "Reconciliation is explicitly forced\n"
                   else "Resolution is explicitly forced\n")
  pure out.toUTF8

@[export erlkonig_decisions_v2_resolve]
def decisionsV2Resolve (_input : ByteArray) : IO ByteArray :=
  runDecisionsFinish false

@[export erlkonig_decisions_v2_reconcile]
def decisionsV2Reconcile (_input : ByteArray) : IO ByteArray :=
  runDecisionsFinish true

-- ============================================================================
-- 5. decisions_list
-- ============================================================================

@[export erlkonig_decisions_v2_list]
def decisionsV2List (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["all", "forced"]
  let showAll := (← argBool? "all").getD false
  let onlyForced := (← argBool? "forced").getD false

  let anchors ← queryDecisionAnchors
  let mut rows : List (String × DecisionGenesis × Nat × Nat × Resolution) := []
  for id in anchors do
    let genesis ← match ← genesisForDecisionIO id with
      | some g => pure g
      | none => throw (IO.userError s!"decision {id} has no genesis")
    let factors ← factorsForDecisionIO id
    let pros := (factors.filter fun f => f.side == .pro).length
    let cons := (factors.filter fun f => f.side == .con).length
    let res ← computeResolutionIO anchors id
    rows := rows ++ [(id, genesis, pros, cons, res)]

  -- Reverse sort by (createdAt offset-BE lower bound, id)
  let sortedRows := sortBy (fun a b =>
    let ta := taiOrderedLowerNs a.2.1.createdAt
    let tb := taiOrderedLowerNs b.2.1.createdAt
    if ta != tb then decide (tb < ta)
    else decide (b.1 <= a.1)
  ) rows

  let filtered := sortedRows.filter fun (_, _, _, _, res) =>
    if onlyForced then
      match commonSnapshot res with
      | some s => s.forced
      | none => false
    else if showAll then
      true
    else
      match res with
      | .missing | .forked _ | .invalid _ => true
      | .unique _ | .agreed _ => false

  if filtered.isEmpty then
    pure "(no decisions)\n".toUTF8
  else
    let mut out := ""
    for (id, genesis, pros, cons, res) in filtered do
      let title ← readRequiredBlobIO genesis.titleHandle
      let mut line := s!"  {takeChars id 8} [{listStatusStr res}] +{pros}/-{cons} {title}"
      match commonSnapshot res with
      | some snap =>
        match snap.result with
        | some rid =>
          let label := (resultNameOfId rid).getD rid
          line := line ++ s!"  → [{label}]"
        | none =>
          line := line ++ "  →"
        let outcome ← readRequiredBlobIO snap.outcomeHandle
        line := line ++ s!" {truncateStr (firstLineOf outcome) 60}"
      | none => pure ()
      out := out ++ line ++ "\n"
    pure out.toUTF8

-- ============================================================================
-- 6. decisions_show
-- ============================================================================

private def renderResolutionSnapshotIO (snap : ResolutionSnapshot) : IO String := do
  let outcome ← readRequiredBlobIO snap.outcomeHandle
  let finishedStr := (formatTaiInterval32? snap.finishedAt).getD (bytesToHex snap.finishedAt)
  let resultStr := match snap.result with
    | some rid => fmtResult rid
    | none => "(none - prose only, no gate reads it)"
  let forcedStr := if snap.forced then "true" else "false"
  let evStr :=
    if snap.evidence.isEmpty then "(none)"
    else String.intercalate ", " snap.evidence
  let mut out := s!"    head {snap.id}\n"
  out := out ++ s!"      result: {resultStr}\n"
  out := out ++ s!"      forced: {forcedStr}\n"
  out := out ++ s!"      finished: {finishedStr}\n"
  out := out ++ s!"      evidence: {evStr}\n"
  if !snap.predecessors.isEmpty then
    out := out ++ s!"      supersedes: {String.intercalate ", " snap.predecessors}\n"
  out := out ++ "      outcome:\n"
  let outcomeLines :=
    if outcome.isEmpty then []
    else
      let raw := outcome.splitOn "\n"
      if outcome.endsWith "\n" then raw.dropLast else raw
  for l in outcomeLines do
    out := out ++ s!"        {l}\n"
  pure out

@[export erlkonig_decisions_v2_show]
def decisionsV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["decision"]
  let decIn ← requireStrArg "decision"
  let decSel ← validateSelector decIn

  let anchors ← queryDecisionAnchors
  let id ← resolveIdPrefixIO decSel anchors
  let genesis ← match ← genesisForDecisionIO id with
    | some g => pure g
    | none => throw (IO.userError s!"decision {id} has no genesis")
  let title ← readRequiredBlobIO genesis.titleHandle
  let ctxOpt ← match genesis.contextHandle with
    | none => pure none
    | some h => pure (some (← readRequiredBlobIO h))
  let factors ← factorsForDecisionIO id
  let res ← computeResolutionIO anchors id

  let createdStr := (formatTaiInterval32? genesis.createdAt).getD (bytesToHex genesis.createdAt)
  let mut out := s!"decision {id}\n"
  out := out ++ s!"  title: {title}\n"
  out := out ++ s!"  created: {createdStr}\n"
  match ctxOpt with
  | some ctx =>
    out := out ++ "  context:\n"
    let ctxLines :=
      if ctx.isEmpty then []
      else
        let raw := ctx.splitOn "\n"
        if ctx.endsWith "\n" then raw.dropLast else raw
    for l in ctxLines do
      out := out ++ s!"    {l}\n"
  | none => pure ()
  match genesis.about with
  | some aid => out := out ++ s!"  about: {aid}\n"
  | none => pure ()

  for (side, label) in [(FactorSide.pro, "pros"), (FactorSide.con, "cons")] do
    let sideFactors := factors.filter fun f => f.side == side
    out := out ++ s!"  {label} ({sideFactors.length}):\n"
    for f in sideFactors do
      let fText ← readRequiredBlobIO f.textHandle
      let fAt := (formatTaiInterval32? f.createdAt).getD (bytesToHex f.createdAt)
      out := out ++ s!"    {side.sign} [{f.id}] {fText} ({fAt})\n"

  match res with
  | .missing =>
    out := out ++ "  resolution: MISSING (open)\n"
  | .unique s =>
    out := out ++ "  resolution: UNIQUE\n"
    out := out ++ (← renderResolutionSnapshotIO s)
  | .agreed ss =>
    out := out ++ s!"  resolution: AGREED ({ss.length} concurrent heads; all remain join obligations)\n"
    for s in ss do
      out := out ++ (← renderResolutionSnapshotIO s)
  | .forked ss =>
    out := out ++ s!"  resolution: FORKED ({ss.length} divergent heads; no outcome selected)\n"
    for s in ss do
      out := out ++ (← renderResolutionSnapshotIO s)
  | .invalid reason =>
    out := out ++ s!"  resolution: INVALID ({reason})\n"

  pure out.toUTF8

-- ============================================================================
-- 7. decisions_resolve_id
-- ============================================================================

@[export erlkonig_decisions_v2_resolve_id]
def decisionsV2ResolveId (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["prefix"]
  let pfxIn ← requireStrArg "prefix"
  let pfx ← validateSelector pfxIn
  let anchors ← queryDecisionAnchors
  let resolved ← resolveIdPrefixIO pfx anchors
  pure (resolved ++ "\n").toUTF8

end DecisionsV2
