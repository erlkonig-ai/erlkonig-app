import Lean.Data.Json
import GoalsList
import GoalsRead
import GoalsWrite

open Lean
open GoalsListFaculty
open GoalsReadFaculty
open GoalsWriteFaculty

namespace DecisionsFaculty

/-- Decide collection role ID (`faculties::schemas::decide::DEFAULT_SCOPE_ID`). -/
def DECISIONS_ROLE : String := "c6b9cab355e18cd59af913c870aa3ff8"

def KIND_DECISION : String := "ba824ef82fe972f1315a790068192691"
def KIND_DECISION_GENESIS : String := "4380d62fb2434bd85dfa70df10bfa033"
def KIND_RESOLUTION_SNAPSHOT : String := "921df13b0e932ad46fea8c26a927482d"
def KIND_PRO : String := "01c453f122a83e6255618dfe26984e53"
def KIND_CON : String := "bbd13287e7151b254b49d49a6f11dafd"

def RESULT_BENIGN : String := "0d9e3d34cc9107372c0ae255c599e424"

def ATTR_DESCRIPTION : String := "ae94660a55d2ee3c428d2bb299e02ec3"
def ATTR_FINISHED_AT : String := "9b06aa4060ef9928a923fc7e6a6b6438"

def ATTR_DECIDE_ABOUT : String := "ccb764c79c22f45f11141912c50695d0"
def ATTR_DECIDE_OUTCOME : String := "384e8074db17ffe12faffb4344a6d196"
def ATTR_DECIDE_OF : String := "571c6d5f411476fa197b489687e317e1"

def ATTR_FACTOR_ABOUT_DECISION : String := "d4b3a79837bb2d9e7da985ffa4c2feb2"
def ATTR_FACTOR_OCCURRENCE : String := "ffe5d5c231c39483a9f824649012fd15"

def ATTR_RES_OF : String := "5fba407a4315422cd2ba1bd0a5fbd32a"
def ATTR_RES_FORCED : String := "68dbfb130c7cc5a2017d3eec0d419de3"
def ATTR_RES_EVIDENCE : String := "0d3399d0e9024d344858be1d59133ea6"
/-- Derived attribute ID for `faculties::schemas::decide::resolution::result`. -/
def ATTR_RES_RESULT : String := "ae482a2009bb9a2c55b28872de0d2bc5"

inductive FactorSide where
  | pro
  | con
  deriving BEq, Repr

def FactorSide.kind : FactorSide → String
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
  titleHandle : String
  contextHandle : Option String
  about : Option String
  createdAt : String
  deriving BEq, Repr

structure FactorRecord where
  id : String
  occurrence : String
  decision : String
  side : FactorSide
  textHandle : String
  createdAt : String
  deriving BEq, Repr

structure ResolutionSnapshot where
  id : String
  decision : String
  outcomeHandle : String
  result : Option String
  forced : Bool
  evidence : List String
  predecessors : List String
  finishedAt : String
  deriving BEq, Repr

inductive Resolution where
  | missing
  | unique (s : ResolutionSnapshot)
  | agreed (ss : List ResolutionSnapshot)
  | forked (ss : List ResolutionSnapshot)
  | invalid (reason : String)
  deriving BEq, Repr

-- ============================================================================
-- Core domain invariants with machine-checked compile-time proofs
-- ============================================================================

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
  | zero =>
    simp
  | succ p =>
    cases cons with
    | zero =>
      simp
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
  a.outcomeHandle == b.outcomeHandle && a.result == b.result && a.forced == b.forced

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
-- Helpers: parsing, encoding, validation, presentation
-- ============================================================================

def encodeBoolHex (flag : Bool) : String :=
  if flag then BOOL_TRUE_HEX else BOOL_FALSE_HEX

def isPointInterval (v : String) : Bool :=
  if v.length == 64 then
    let lo := takeStr v 32
    let hi := dropStr v 32
    lo == hi
  else false

def canonicalRequiredProse (value : String) (field : String) : Except String String :=
  let trimmed := trimStr value
  if trimmed.isEmpty then .error s!"{field} is empty"
  else if hasNul trimmed then .error s!"{field} contains a NUL byte"
  else .ok trimmed

def validateSelector (raw : String) : Except String String :=
  let trimmed := trimStr raw
  if trimmed.isEmpty || trimmed.length > 32 || !trimmed.toList.all isHexChar then
    .error "decision selector must be a nonempty hexadecimal ID or prefix, at most 32 characters"
  else
    .ok (toLowerAscii trimmed)

def resultTagOfName (name : String) : Option String :=
  if name == "benign" then some RESULT_BENIGN else none

def resultNameOfId (id : String) : Option String :=
  if id == RESULT_BENIGN then some "benign" else none

def parseResultArg (raw : String) : Except String String :=
  let trimmed := trimStr raw
  match resultTagOfName trimmed with
  | some id => .ok id
  | none =>
    let norm := toLowerAscii trimmed
    if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32 then
      .ok norm
    else
      .error s!"unknown result '{trimmed}'; expected a 32-character id or one of: benign"

def fmtResult (id : String) : String :=
  match resultNameOfId id with
  | some name => s!"{name} ({id})"
  | none => id

def parseOptBoolField (obj : Json) (field : String) : Except String Bool :=
  match obj.getObjVal? field with
  | .error _ => pure false
  | .ok .null => pure false
  | .ok (.bool b) => pure b
  | .ok _ => throw s!"expected boolean for `{field}`"

def getFreshId (env : Json) (idx : Nat) : Except String String := do
  match env.getObjVal? "fresh_ids" with
  | .ok (.arr arr) =>
    match arr.toList[idx]? with
    | some (.str s) =>
      let norm := toLowerAscii (trimStr s)
      if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32 then pure norm
      else throw s!"invalid fresh_ids[{idx}] '{s}'"
    | _ => throw s!"missing fresh_ids[{idx}] in Lean faculty envelope"
  | _ => throw "missing host `fresh_ids` array in Lean faculty envelope"

def mkDecisionsCommit (entities : List Json) : Json :=
  Json.mkObj [
    ("role", Json.str DECISIONS_ROLE),
    ("entities", Json.arr entities.toArray)
  ]

def truncateStr (s : String) (maxChars : Nat) : String :=
  let cs := s.toList
  if cs.length <= maxChars then s
  else charsToString (cs.take (maxChars - 1)) ++ "…"

def firstLineOf (s : String) : String :=
  match s.splitOn "\n" with
  | [] => ""
  | first :: _ => first

-- ============================================================================
-- Decisions graph queries (matching `faculties/src/decisions.rs`)
-- ============================================================================

def decisionAnchorsOf (tribles : List Trible) : List String :=
  sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_DECISION then some t.e else none

def minString? (xs : List String) : Option String :=
  xs.foldl (fun acc x =>
    match acc with
    | none => some x
    | some b => if decide (x < b) then some x else some b
  ) none

def readDecisionGenesis (tribles : List Trible) (id : String) : Except String DecisionGenesis := do
  let isGen := tribles.any fun t =>
    t.e == id && t.a == ATTR_TAG && decodeGenId t.v == some KIND_DECISION_GENESIS
  if !isGen then
    throw s!"Decisions entity {id} has no decodable genesis projection"
  let decs := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_DECIDE_OF then decodeGenId t.v else none
  let titles := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_NAME then some t.v else none
  let times := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_CREATED_AT && (decodeIntervalLower t.v).isSome then some t.v else none
  match decs.head?, titles.head?, times.head? with
  | some dec, some titleH, some createdAt =>
    let ctxH := minString? <| tribles.filterMap fun t =>
      if t.e == id && t.a == ATTR_DESCRIPTION then some t.v else none
    let aboutId := minString? <| tribles.filterMap fun t =>
      if t.e == id && t.a == ATTR_DECIDE_ABOUT then decodeGenId t.v else none
    pure { id, decision := dec, titleHandle := titleH, contextHandle := ctxH, about := aboutId, createdAt }
  | _, _, _ =>
    throw s!"Decisions entity {id} has no decodable genesis projection"

def genesisForDecision (tribles : List Trible) (decisionId : String) : Except String (Option DecisionGenesis) := do
  let candIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_DECISION_GENESIS then some t.e else none
  let matching := candIds.filter fun gid =>
    tribles.any (fun t => t.e == gid && t.a == ATTR_DECIDE_OF && decodeGenId t.v == some decisionId) &&
    tribles.any (fun t => t.e == gid && t.a == ATTR_NAME) &&
    tribles.any (fun t => t.e == gid && t.a == ATTR_CREATED_AT && (decodeIntervalLower t.v).isSome)
  match matching.head? with
  | none => pure none
  | some gid => pure (some (← readDecisionGenesis tribles gid))

def readFactorRecord (tribles : List Trible) (id : String) : Except String FactorRecord := do
  let hasPro := tribles.any fun t => t.e == id && t.a == ATTR_TAG && decodeGenId t.v == some KIND_PRO
  let hasCon := tribles.any fun t => t.e == id && t.a == ATTR_TAG && decodeGenId t.v == some KIND_CON
  -- KIND_PRO ("01c4...") < KIND_CON ("bbd1...") lexicographically, matching `min_by` on `side.kind()`.
  let sideOpt : Option FactorSide :=
    if hasPro then some .pro
    else if hasCon then some .con
    else none
  let occs := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_FACTOR_OCCURRENCE then decodeGenId t.v else none
  let decs := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_FACTOR_ABOUT_DECISION then decodeGenId t.v else none
  let texts := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_NAME then some t.v else none
  let times := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_CREATED_AT && (decodeIntervalLower t.v).isSome then some t.v else none
  match sideOpt, occs.head?, decs.head?, texts.head?, times.head? with
  | some side, some occ, some dec, some textH, some createdAt =>
    pure { id, occurrence := occ, decision := dec, side, textHandle := textH, createdAt }
  | _, _, _, _, _ =>
    throw s!"Decisions entity {id} has no decodable factor projection"

def factorsForDecision (tribles : List Trible) (decisionId : String) : Except String (List FactorRecord) := do
  let candIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && (decodeGenId t.v == some KIND_PRO || decodeGenId t.v == some KIND_CON) then some t.e else none
  let matching := candIds.filter fun fid =>
    tribles.any (fun t => t.e == fid && t.a == ATTR_FACTOR_OCCURRENCE && (decodeGenId t.v).isSome) &&
    tribles.any (fun t => t.e == fid && t.a == ATTR_FACTOR_ABOUT_DECISION && decodeGenId t.v == some decisionId) &&
    tribles.any (fun t => t.e == fid && t.a == ATTR_NAME) &&
    tribles.any (fun t => t.e == fid && t.a == ATTR_CREATED_AT && (decodeIntervalLower t.v).isSome)
  let mut records : List FactorRecord := []
  for fid in matching do
    let rec ← readFactorRecord tribles fid
    if rec.decision == decisionId then
      records := records ++ [rec]
  pure (sortBy (fun a b => decide (a.id <= b.id)) records)

def readResolutionSnapshot (tribles : List Trible) (id : String) : Except String ResolutionSnapshot := do
  let isRes := tribles.any fun t =>
    t.e == id && t.a == ATTR_TAG && decodeGenId t.v == some KIND_RESOLUTION_SNAPSHOT
  if !isRes then
    throw s!"Decisions entity {id} has no decodable resolution projection"
  let decs := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_RES_OF then decodeGenId t.v else none
  let outcomes := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_DECIDE_OUTCOME then some t.v else none
  let forcedVals := tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_RES_FORCED then decodeBoolHex t.v else none
  -- Rust `bool` Ord has `false < true`.
  let forcedOpt : Option Bool :=
    if forcedVals.any (· == false) then some false
    else if forcedVals.any (· == true) then some true
    else none
  let times := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == id && t.a == ATTR_FINISHED_AT && (decodeIntervalLower t.v).isSome then some t.v else none
  match decs.head?, outcomes.head?, forcedOpt, times.head? with
  | some dec, some outcomeH, some forced, some finishedAt =>
    let resOpt := minString? <| tribles.filterMap fun t =>
      if t.e == id && t.a == ATTR_RES_RESULT then decodeGenId t.v else none
    let evidence := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == id && t.a == ATTR_RES_EVIDENCE then decodeGenId t.v else none
    let preds := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == id && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none
    pure {
      id,
      decision := dec,
      outcomeHandle := outcomeH,
      result := resOpt,
      forced,
      evidence,
      predecessors := preds,
      finishedAt
    }
  | _, _, _, _ =>
    throw s!"Decisions entity {id} has no decodable resolution projection"

def validateFactorSemantics (tribles : List Trible) (anchors : List String) (id : String) : Except String FactorRecord := do
  let rec ← readFactorRecord tribles id
  if !anchors.any (· == rec.decision) then
    throw s!"factor {id} names undeclared decision {rec.decision}"
  if !isPointInterval rec.createdAt then
    throw "factor creation time must be a point interval"
  pure rec

def validateResolutionSemantics (tribles : List Trible) (anchors : List String) (id : String) : Except String ResolutionSnapshot := do
  let snap ← readResolutionSnapshot tribles id
  if !anchors.any (· == snap.decision) then
    throw s!"resolution {id} names undeclared decision {snap.decision}"
  if !isPointInterval snap.finishedAt then
    throw "resolution finish time must be a point interval"
  let mut hasPro := false
  let mut hasCon := false
  for evId in snap.evidence do
    let fac ← validateFactorSemantics tribles anchors evId
    if fac.decision != snap.decision then
      throw s!"resolution {id} cites evidence from another decision"
    match fac.side with
    | .pro => hasPro := true
    | .con => hasCon := true
  if !snap.forced && (!hasPro || !hasCon) then
    throw s!"non-forced resolution {id} must cite at least one pro and one con factor"
  pure snap

def checkDagNoCycles (nodes : List (String × List String)) (label : String) : Except String Unit := do
  let nodeIds := nodes.map (·.1)
  for (nid, preds) in nodes do
    for p in preds do
      if !nodeIds.any (· == p) then
        throw s!"{label} {nid} cites missing or wrong-track predecessor {p}"
  -- Check if any node reaches itself via predecessor edges.
  let edges := nodes.flatMap fun (nid, preds) => preds.map fun p => (nid, p)
  for (nid, _) in nodes do
    if reachesFrom edges [nid] nid then
      throw s!"{label} predecessor graph contains a cycle at {nid}"
  pure ()

def computeResolution (tribles : List Trible) (decisionId : String) : Resolution :=
  let run : Except String Resolution := do
    let anchors := decisionAnchorsOf tribles
    let candIds := sortDedupStrings <| tribles.filterMap fun t =>
      if t.a == ATTR_TAG && decodeGenId t.v == some KIND_RESOLUTION_SNAPSHOT then some t.e else none
    let matching := candIds.filter fun rid =>
      tribles.any (fun t => t.e == rid && t.a == ATTR_RES_OF && decodeGenId t.v == some decisionId) &&
      tribles.any (fun t => t.e == rid && t.a == ATTR_DECIDE_OUTCOME) &&
      tribles.any (fun t => t.e == rid && t.a == ATTR_RES_FORCED && (decodeBoolHex t.v).isSome) &&
      tribles.any (fun t => t.e == rid && t.a == ATTR_FINISHED_AT && (decodeIntervalLower t.v).isSome)
    if matching.isEmpty then
      pure .missing
    else
      let mut snaps : List ResolutionSnapshot := []
      for rid in matching do
        let snap ← validateResolutionSemantics tribles anchors rid
        snaps := snaps ++ [snap]
      let graph := snaps.map fun s => (s.id, s.predecessors)
      checkDagNoCycles graph s!"resolution track for decision {decisionId}"
      let superseded := sortDedupStrings (snaps.flatMap (·.predecessors))
      let liveHeads := snaps.filter fun s => !superseded.any (· == s.id)
      let orderedHeads := sortBy (fun a b => decide (a.id <= b.id)) liveHeads
      pure (classifyLiveHeads orderedHeads)
  match run with
  | .ok res => res
  | .error err => .invalid err

def commonSnapshot : Resolution → Option ResolutionSnapshot
  | .unique s => some s
  | .agreed (s :: _) => some s
  | _ => none

def listStatusStr : Resolution → String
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

def readRequiredBlob (blobs : List (String × String)) (h : String) : Except String String :=
  match lookupBlob blobs h with
  | some s => .ok s
  | none => .error s!"read Decisions text payload {h}"

-- ============================================================================
-- 1. decisions_propose
-- ============================================================================

def runDecisionsPropose (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  if !isPointInterval nowTai then
    throw "decision creation time must be a point interval"
  let decisionId ← getFreshId env 0
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["title", "context", "about"]

  let titleRaw ← parseReqStringField argsJson "title"
  let title ← canonicalRequiredProse titleRaw "decision title"
  let ctxOpt ← match (← parseOptStringField argsJson "context") with
    | none => pure none
    | some c => pure (some (← canonicalRequiredProse c "decision context"))
  let aboutOpt ← match (← parseOptStringField argsJson "about") with
    | none => pure none
    | some raw =>
      let norm := toLowerAscii (trimStr raw)
      if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32 then pure (some norm)
      else throw s!"invalid about ID '{raw}'"

  let anchorEnt := mkEntitySpec none (some decisionId) [(ATTR_TAG, encodeGenId KIND_DECISION)] []
  let genesisFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_DECISION_GENESIS),
     (ATTR_DECIDE_OF, encodeGenId decisionId),
     (ATTR_CREATED_AT, nowTai)] ++
    (match aboutOpt with | some aid => [(ATTR_DECIDE_ABOUT, encodeGenId aid)] | none => [])
  let genesisTextFacts : List (String × String) :=
    [(ATTR_NAME, title)] ++
    (match ctxOpt with | some ctx => [(ATTR_DESCRIPTION, ctx)] | none => [])
  let genesisEnt := mkEntitySpec (some "genesis") none genesisFacts genesisTextFacts
  pure (Json.str s!"Proposed decision {decisionId}\n", [mkDecisionsCommit [anchorEnt, genesisEnt]])

@[export erlkonig_decisions_propose]
def decisionsProposeEntry (envelopeStr : String) : String :=
  match runDecisionsPropose envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 2. decisions_factor
-- ============================================================================

def runDecisionsFactor (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  if !isPointInterval nowTai then
    throw "factor creation time must be a point interval"
  let occurrenceId ← getFreshId env 0
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["decision", "text", "side"]

  let decIn ← parseReqStringField argsJson "decision"
  let decSel ← validateSelector decIn
  let textRaw ← parseReqStringField argsJson "text"
  let text ← canonicalRequiredProse textRaw "factor text"
  let sideRaw ← parseReqStringField argsJson "side"
  let side ← match sideRaw with
    | "pro" => pure FactorSide.pro
    | "con" => pure FactorSide.con
    | other => throw s!"invalid side '{other}', expected 'pro' or 'con'"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? DECISIONS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let anchors := decisionAnchorsOf tribles
  let decisionId ← resolveIdPrefix decSel anchors

  let state := computeResolution tribles decisionId
  ensureMissing state "add a factor" decisionId

  let factorFacts : List (String × String) := [
    (ATTR_TAG, encodeGenId side.kind),
    (ATTR_FACTOR_OCCURRENCE, encodeGenId occurrenceId),
    (ATTR_FACTOR_ABOUT_DECISION, encodeGenId decisionId),
    (ATTR_CREATED_AT, nowTai)
  ]
  let factorEnt := mkEntitySpec (some "factor") none factorFacts [(ATTR_NAME, text)]
  let outParts := Json.arr #[
    Json.str s!"Added {side.label} factor ",
    outputId "factor",
    Json.str s!" to {decisionId}\n"
  ]
  pure (outParts, [mkDecisionsCommit [factorEnt]])

@[export erlkonig_decisions_factor]
def decisionsFactorEntry (envelopeStr : String) : String :=
  match runDecisionsFactor envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 3. decisions_resolve & 4. decisions_reconcile
-- ============================================================================

def runDecisionsFinish (reconcile : Bool) (envelopeStr : String) : Except String (Json × List Json) := do
  let env ← Json.parse envelopeStr
  let nowTai ← getNowTaiInterval env
  if !isPointInterval nowTai then
    throw "resolution finish time must be a point interval"
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["decision", "outcome", "result", "force"]

  let decIn ← parseReqStringField argsJson "decision"
  let decSel ← validateSelector decIn
  let outcomeRaw ← parseReqStringField argsJson "outcome"
  let outcome ← canonicalRequiredProse outcomeRaw "resolution outcome"
  let resOpt ← match (← parseOptStringField argsJson "result") with
    | none => pure none
    | some r => pure (some (← parseResultArg r))
  let forced ← parseOptBoolField argsJson "force"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? DECISIONS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let anchors := decisionAnchorsOf tribles
  let decisionId ← resolveIdPrefix decSel anchors

  let state := computeResolution tribles decisionId
  let predecessors ←
    if reconcile then
      reconciliationHeads state decisionId
    else do
      ensureMissing state "resolve it again" decisionId
      pure []
  let predecessors := sortDedupStrings predecessors

  let factors ← factorsForDecision tribles decisionId
  let pros := (factors.filter fun f => f.side == .pro).length
  let cons := (factors.filter fun f => f.side == .con).length
  checkEvidenceCounts pros cons forced
  let evidenceIds := sortDedupStrings (factors.map (·.id))

  let resFacts : List (String × String) :=
    [(ATTR_TAG, encodeGenId KIND_RESOLUTION_SNAPSHOT),
     (ATTR_RES_OF, encodeGenId decisionId),
     (ATTR_RES_FORCED, encodeBoolHex forced),
     (ATTR_FINISHED_AT, nowTai)] ++
    (match resOpt with | some rid => [(ATTR_RES_RESULT, encodeGenId rid)] | none => []) ++
    evidenceIds.map (fun eid => (ATTR_RES_EVIDENCE, encodeGenId eid)) ++
    predecessors.map (fun pid => (ATTR_SUPERSEDES, encodeGenId pid))
  let resEnt := mkEntitySpec (some "head") none resFacts [(ATTR_DECIDE_OUTCOME, outcome)]

  let mut parts : Array Json :=
    if reconcile then
      #[Json.str s!"Reconciled {predecessors.length} resolution heads for {decisionId} at ",
        outputId "head", Json.str "\n"]
    else
      #[Json.str s!"Resolved decision {decisionId} at ", outputId "head", Json.str "\n"]
  let resultLine := match resOpt with
    | some rid => s!"Result: {fmtResult rid}\n"
    | none => "Result: none — no gate will read this outcome\n"
  parts := parts.push (Json.str resultLine)
  if forced then
    let forcedLine :=
      if reconcile then "Reconciliation is explicitly forced\n"
      else "Resolution is explicitly forced\n"
    parts := parts.push (Json.str forcedLine)
  pure (Json.arr parts, [mkDecisionsCommit [resEnt]])

@[export erlkonig_decisions_resolve]
def decisionsResolveEntry (envelopeStr : String) : String :=
  match runDecisionsFinish false envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

@[export erlkonig_decisions_reconcile]
def decisionsReconcileEntry (envelopeStr : String) : String :=
  match runDecisionsFinish true envelopeStr with
  | .ok (text, commits) => okCommitEnvelope text commits
  | .error msg => errEnvelope msg

-- ============================================================================
-- 5. decisions_list
-- ============================================================================

def runDecisionsList (envelopeStr : String) : Except String String := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["all", "forced"]
  let showAll ← parseOptBoolField argsJson "all"
  let onlyForced ← parseOptBoolField argsJson "forced"

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? DECISIONS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson
  let anchors := decisionAnchorsOf tribles

  let mut rows : List (String × DecisionGenesis × Nat × Nat × Resolution) := []
  for id in anchors do
    let genesis ← match (← genesisForDecision tribles id) with
      | some g => pure g
      | none => throw s!"decision {id} has no genesis"
    let factors ← factorsForDecision tribles id
    let pros := (factors.filter fun f => f.side == .pro).length
    let cons := (factors.filter fun f => f.side == .con).length
    let res := computeResolution tribles id
    rows := rows ++ [(id, genesis, pros, cons, res)]

  -- Reverse sort by (createdAt lower, id)
  let sortedRows := sortBy (fun a b =>
    let ta := (decodeIntervalLower a.2.1.createdAt).getD TAI_ZERO
    let tb := (decodeIntervalLower b.2.1.createdAt).getD TAI_ZERO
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
    pure "(no decisions)\n"
  else
    let mut out := ""
    for (id, genesis, pros, cons, res) in filtered do
      let title ← readRequiredBlob blobs genesis.titleHandle
      let mut line := s!"  {takeStr id 8} [{listStatusStr res}] +{pros}/-{cons} {title}"
      match commonSnapshot res with
      | some snap =>
        match snap.result with
        | some rid =>
          let label := (resultNameOfId rid).getD rid
          line := line ++ s!"  → [{label}]"
        | none =>
          line := line ++ "  →"
        let outcome ← readRequiredBlob blobs snap.outcomeHandle
        line := line ++ s!" {truncateStr (firstLineOf outcome) 60}"
      | none => pure ()
      out := out ++ line ++ "\n"
    pure out

@[export erlkonig_decisions_list]
def decisionsListEntry (envelopeStr : String) : String :=
  match runDecisionsList envelopeStr with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

-- ============================================================================
-- 6. decisions_show
-- ============================================================================

def renderResolutionSnapshot
    (blobs : List (String × String))
    (snap : ResolutionSnapshot) : Except String String := do
  let outcome ← readRequiredBlob blobs snap.outcomeHandle
  let finishedStr := (formatIntervalValue snap.finishedAt).getD snap.finishedAt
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
  -- Match Rust `str::lines()` (no trailing empty line when ending with `\n`)
  let outcomeLines :=
    if outcome.isEmpty then []
    else
      let raw := outcome.splitOn "\n"
      if outcome.endsWith "\n" then raw.dropLast else raw
  for l in outcomeLines do
    out := out ++ s!"        {l}\n"
  pure out

def runDecisionsShow (envelopeStr : String) : Except String String := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["decision"]
  let decIn ← parseReqStringField argsJson "decision"
  let decSel ← validateSelector decIn

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? DECISIONS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson
  let anchors := decisionAnchorsOf tribles
  let id ← resolveIdPrefix decSel anchors

  let genesis ← match (← genesisForDecision tribles id) with
    | some g => pure g
    | none => throw s!"decision {id} has no genesis"
  let title ← readRequiredBlob blobs genesis.titleHandle
  let ctxOpt ← match genesis.contextHandle with
    | none => pure none
    | some h => pure (some (← readRequiredBlob blobs h))
  let factors ← factorsForDecision tribles id
  let res := computeResolution tribles id

  let createdStr := (formatIntervalValue genesis.createdAt).getD genesis.createdAt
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
      let fText ← readRequiredBlob blobs f.textHandle
      let fAt := (formatIntervalValue f.createdAt).getD f.createdAt
      out := out ++ s!"    {side.sign} [{f.id}] {fText} ({fAt})\n"

  match res with
  | .missing =>
    out := out ++ "  resolution: MISSING (open)\n"
  | .unique s =>
    out := out ++ "  resolution: UNIQUE\n"
    out := out ++ (← renderResolutionSnapshot blobs s)
  | .agreed ss =>
    out := out ++ s!"  resolution: AGREED ({ss.length} concurrent heads; all remain join obligations)\n"
    for s in ss do
      out := out ++ (← renderResolutionSnapshot blobs s)
  | .forked ss =>
    out := out ++ s!"  resolution: FORKED ({ss.length} divergent heads; no outcome selected)\n"
    for s in ss do
      out := out ++ (← renderResolutionSnapshot blobs s)
  | .invalid reason =>
    out := out ++ s!"  resolution: INVALID ({reason})\n"

  pure out

@[export erlkonig_decisions_show]
def decisionsShowEntry (envelopeStr : String) : String :=
  match runDecisionsShow envelopeStr with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

-- ============================================================================
-- 7. decisions_resolve_id
-- ============================================================================

def runDecisionsResolveId (envelopeStr : String) : Except String String := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  checkAllowedKeys argsJson ["prefix"]
  let pfxIn ← parseReqStringField argsJson "prefix"
  let pfx ← validateSelector pfxIn

  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? DECISIONS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let anchors := decisionAnchorsOf tribles
  let resolved ← resolveIdPrefix pfx anchors
  pure (resolved ++ "\n")

@[export erlkonig_decisions_resolve_id]
def decisionsResolveIdEntry (envelopeStr : String) : String :=
  match runDecisionsResolveId envelopeStr with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

end DecisionsFaculty
