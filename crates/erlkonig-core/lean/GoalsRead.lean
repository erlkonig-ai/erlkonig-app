import Lean.Data.Json
import TribleSpace
import GoalsList

open Lean
open TribleSpace
open GoalsListFaculty

namespace GoalsReadFaculty

def ATTR_BY : String := "34718cdc13d0e3d8750db58105390ab3"
def ATTR_NOTE : String := "47351df00b3dda96cb305157cd53d781"
def ATTR_REFERENCE : String := "fd59b704d0f1d06af14102adcb5f6ff0"

-- ============================================================================
-- 1. goals_resolve
-- ============================================================================

def runGoalsResolve (envelopeStr : String) : Except String String := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  let entries ← jsonObjToList argsJson
  for (k, _) in entries do
    if k != "prefix" then
      throw s!"unknown field `{k}`, expected `prefix`"
  let pfx ← match argsJson.getObjVal? "prefix" with
    | .ok (.str s) => pure s
    | _ => throw "missing required string field `prefix`"
  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, _) ← parseRoleBundle roleJson
  let goalIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_GOAL_ID then some t.e else none
  let resolved ← resolveIdPrefix pfx goalIds
  pure (resolved ++ "\n")

@[export erlkonig_goals_resolve]
def goalsResolveEntry (envelopeStr : String) : String :=
  match runGoalsResolve envelopeStr with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

-- ============================================================================
-- 2. goals_priorities
-- ============================================================================

/-- Split explicit snapshot edges from child-before-parent edges so `goals_priorities` labels each kind identically. -/
def computeExplicitAndAllPriorityEdges
    (goalIds : List String)
    (tribles : List Trible) : List (String × String) × List (String × String) × List String :=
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
  let goalsOf (sid : String) : List String :=
    sortDedupStrings <| snapGoalPairs.filterMap fun p => if p.1 == sid then some p.2.1 else none
  let currentOf (g : String) : List String :=
    match currentPerGoal.find? (fun p => p.1 == g) with
    | some p => p.2
    | none => []
  let explicitEdges := dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 <= b.1) else decide (a.2 <= b.2)
  ) <| currentPerGoal.flatMap fun (g, snaps) =>
    snaps.flatMap fun snap =>
      let lowers := overEdges.filterMap fun p => if p.1 == snap then some p.2 else none
      lowers.flatMap fun lowerSnap =>
        (goalsOf lowerSnap).filterMap fun lg =>
          if lg == g then none
          else
            let lcur := currentOf lg
            let holds :=
              if lcur.isEmpty then true
              else if lcur.any (· == lowerSnap) then true
              else !reachesFrom overEdges lcur snap
            if holds then some (g, lg) else none
  let (allEdges, baseNotes) := computePriorityEdgesAndNotes goalIds tribles
  (explicitEdges, allEdges, baseNotes)

def runGoalsPriorities (envelopeStr : String) : Except String (String × List String) := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  let spec ← parseArgs argsJson
  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let goalIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_GOAL_ID then some t.e else none
  let statusEvents := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_STATUS_ID then some t.e else none

  let (explicitEdges, allEdges, baseNotes) := computeExplicitAndAllPriorityEdges goalIds tribles
  let (ranks, cyclic) := computePriorityTiers goalIds allEdges
  let cycleNotes :=
    if cyclic.isEmpty then []
    else [s!"goals {String.intercalate ", " cyclic} are on or below a priority cycle; they share the last priority tier"]
  let notes := baseNotes ++ cycleNotes

  let titleOf (gid : String) : String :=
    let titles := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_TITLE then lookupBlob blobs t.v else none
    titles.headD ""

  let allRows : List GoalRow := goalIds.map fun gid =>
    let (status, _) := resolveGoalStatus statusEvents tribles blobs gid
    let tags := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_GOAL_TAG then lookupBlob blobs t.v else none
    { id := gid, status, title := titleOf gid, tags, sortKey := TAI_ZERO, noteCount := 0, parents := [] }

  let selectedRows := filterRows spec allRows
  let selectedIds := selectedRows.map (·.id)
  let isSelected (id : String) : Bool := selectedIds.any (· == id)

  let ordered := sortBy (fun a b =>
    let ra := lookupRank ranks a.id
    let rb := lookupRank ranks b.id
    if ra != rb then decide (ra < rb) else decide (a.id <= b.id)
  ) selectedRows

  let intro :=
    "Priority layers use the full board, including filtered goals; ID order is display only.\n" ++
    "Within acyclic layers, goals are incomparable; different layers can also be incomparable.\n"

  let (layersText, _) := ordered.foldl (fun (acc, curLayer) row =>
    let r := lookupRank ranks row.id
    let acc1 :=
      if curLayer != some r then acc ++ s!"\n== LAYER {r + 1} ==\n"
      else acc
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
      let isStructural :=
        goalIds.any (· == lower) &&
        tribles.any fun t => t.e == higher && t.a == ATTR_PARENT && decodeGenId t.v == some lower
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

  pure (layersText ++ headerRel ++ relBody, notes)

@[export erlkonig_goals_priorities]
def goalsPrioritiesEntry (envelopeStr : String) : String :=
  match runGoalsPriorities envelopeStr with
  | .ok (text, notes) => okEnvelope text notes
  | .error msg => errEnvelope msg

-- ============================================================================
-- 3. goals_show
-- ============================================================================

def isFacultyChar (c : Char) : Bool :=
  c.isAlphanum || c == '_'

/-- Extract `[text](faculty:<hex>)` references from note text, matching `extract_references`. -/
def extractInlineReferences (text : String) : List (String × String) :=
  let rec go (fuel : Nat) (cs : List Char) (acc : List (String × String)) : List (String × String) :=
    match fuel, cs with
    | 0, _ => acc
    | _, [] => acc
    | fuel + 1, ']' :: '(' :: rest =>
      let beforeClose := rest.takeWhile (· != ')')
      let afterClose := rest.dropWhile (· != ')')
      let found :=
        match beforeClose.span (· != ':') with
        | (facCs, ':' :: hexRest) =>
          let hexCs := hexRest.takeWhile isHexChar
          if hexCs.length >= 4 && !facCs.isEmpty && facCs.all isFacultyChar then
            some (charsToString facCs, charsToString hexCs)
          else none
        | _ => none
      let acc1 := match found with | some p => p :: acc | none => acc
      match afterClose with
      | ')' :: tail => go fuel tail acc1
      | _ => acc1
    | fuel + 1, _ :: tail => go fuel tail acc
  let raw := go (text.length + 1) text.toList []
  dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 <= b.1) else decide (a.2 <= b.2)
  ) raw

/-- Split a string into lines identically to Rust's `str::lines()`. -/
def rustLines (s : String) : List String :=
  let rec go (cs : List Char) (cur : List Char) (acc : List String) : List String :=
    match cs with
    | [] =>
      if cur.isEmpty then acc.reverse
      else (charsToString cur.reverse :: acc).reverse
    | '\r' :: '\n' :: rest => go rest [] (charsToString cur.reverse :: acc)
    | '\n' :: rest => go rest [] (charsToString cur.reverse :: acc)
    | c :: rest => go rest (c :: cur) acc
  go s.toList [] []

def runGoalsShow (envelopeStr : String) : Except String String := do
  let env ← Json.parse envelopeStr
  let argsJson ← env.getObjVal? "arguments"
  let entries ← jsonObjToList argsJson
  for (k, _) in entries do
    if k != "id" then
      throw s!"unknown field `{k}`, expected `id`"
  let idArg ← match argsJson.getObjVal? "id" with
    | .ok (.str s) => pure s
    | _ => throw "missing required string field `id`"
  let rolesJson ← env.getObjVal? "roles"
  let roleJson ← rolesJson.getObjVal? GOALS_ROLE
  let (tribles, blobs) ← parseRoleBundle roleJson

  let goalIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_GOAL_ID then some t.e else none
  let taskId ← resolveIdPrefix idArg goalIds

  let titleOf (gid : String) : String :=
    let titles := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_TITLE then lookupBlob blobs t.v else none
    titles.headD ""

  let mut out := s!"Goal {taskId}\n"

  let titles := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == taskId && t.a == ATTR_TITLE then lookupBlob blobs t.v else none
  for t in titles do
    out := out ++ s!"Title: {t}\n"

  let createdVals := tribles.filterMap fun t =>
    if t.e == taskId && t.a == ATTR_CREATED_AT then
      match decodeIntervalLower t.v with
      | some lo => some (lo, t.v)
      | none => none
    else none
  let createdBest := createdVals.foldl (fun acc cur =>
    match acc with
    | none => some cur
    | some b => if decide (b.1 < cur.1) then some cur else some b
  ) none
  match createdBest with
  | some (_, rawV) =>
    match formatIntervalValue rawV with
    | some ts => out := out ++ s!"Created: {ts}\n"
    | none => pure ()
  | none => pure ()

  let statusEvents := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_STATUS_ID then some t.e else none
  let hasAnyStatusEv := statusEvents.any fun ev =>
    tribles.any (fun t => t.e == ev && t.a == ATTR_STATUS_OF && decodeGenId t.v == some taskId) &&
    tribles.any (fun t => t.e == ev && t.a == ATTR_STATUS) &&
    tribles.any (fun t => t.e == ev && t.a == ATTR_CREATED_AT)
  if hasAnyStatusEv then
    let (st, stAt) := resolveGoalStatus statusEvents tribles blobs taskId
    match stAt with
    | some lo =>
      let ts := formatTaiNanos (decodeOrderedBeI128 lo)
      out := out ++ s!"Status: {st} (since {ts})\n"
    | none =>
      out := out ++ s!"Status: {st}\n"

  let tags := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == taskId && t.a == ATTR_GOAL_TAG then lookupBlob blobs t.v else none
  if !tags.isEmpty then
    out := out ++ s!"Tags: {String.intercalate ", " tags}\n"

  let parents := sortDedupStrings <| tribles.filterMap fun t =>
    if t.e == taskId && t.a == ATTR_PARENT then decodeGenId t.v else none
  for pid in parents do
    let pTitle := titleOf pid
    if pTitle.isEmpty then
      out := out ++ s!"Parent: {pid}\n"
    else
      out := out ++ s!"Parent: {pTitle} ({pid})\n"

  let eventActors (evId : String) : List String :=
    sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == evId && t.a == ATTR_BY then decodeGenId t.v else none

  -- Status history
  let historyRaw := statusEvents.flatMap fun ev =>
    let matchesTask := tribles.any fun t =>
      t.e == ev && t.a == ATTR_STATUS_OF && decodeGenId t.v == some taskId
    if !matchesTask then []
    else
      let sts := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == ev && t.a == ATTR_STATUS then some t.v else none
      let ats := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == ev && t.a == ATTR_CREATED_AT then some t.v else none
      let actors := eventActors ev
      sts.flatMap fun sh =>
        ats.filterMap fun av =>
          match decodeIntervalLower av with
          | none => none
          | some lo =>
            let stWord := (lookupBlob blobs sh).getD sh
            let ts := formatTaiNanos (decodeOrderedBeI128 lo)
            some (lo, ev, stWord, ts, actors)
  let history := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 <= b.1)
    else if a.2.1 != b.2.1 then decide (a.2.1 <= b.2.1)
    else decide (a.2.2.1 <= b.2.2.1)
  ) historyRaw
  if !history.isEmpty then
    out := out ++ "\nStatus history:\n"
    for (_, _, stWord, ts, actors) in history do
      if actors.isEmpty then
        out := out ++ s!"- {ts} {stWord}\n"
      else
        out := out ++ s!"- {ts} {stWord} by {String.intercalate ", " actors}\n"

  -- Notes
  let noteIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_NOTE_ID then some t.e else none
  let notesRaw := noteIds.flatMap fun nid =>
    let matchesTask := tribles.any fun t =>
      t.e == nid && t.a == ATTR_TASK && decodeGenId t.v == some taskId
    if !matchesTask then []
    else
      let bodies := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == nid && t.a == ATTR_NOTE then some t.v else none
      let ats := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == nid && t.a == ATTR_CREATED_AT then some t.v else none
      let actors := eventActors nid
      let nTags := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == nid && t.a == ATTR_GOAL_TAG then lookupBlob blobs t.v else none
      let nRefs := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == nid && t.a == ATTR_REFERENCE then lookupBlob blobs t.v else none
      let nSup := sortDedupStrings <| tribles.filterMap fun t =>
        if t.e == nid && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none
      bodies.flatMap fun bh =>
        ats.filterMap fun av =>
          match decodeIntervalLower av with
          | none => none
          | some lo =>
            let body := (lookupBlob blobs bh).getD ""
            let ts := formatTaiNanos (decodeOrderedBeI128 lo)
            some (lo, nid, body, ts, actors, nTags, nRefs, nSup)
  let notes := sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 <= b.1)
    else if a.2.1 != b.2.1 then decide (a.2.1 <= b.2.1)
    else decide (a.2.2.1 <= b.2.2.1)
  ) notesRaw
  if !notes.isEmpty then
    out := out ++ "\nNotes:\n"
    let mut inlineRefs : List (String × String) := []
    for (_, nid, body, ts, actors, nTags, nRefs, nSup) in notes do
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
      if a.1 != b.1 then decide (a.1 <= b.1) else decide (a.2 <= b.2)
    ) inlineRefs
    if !allInline.isEmpty then
      out := out ++ "\nReferences:\n"
      for (fac, hx) in allInline do
        out := out ++ s!"  ⇢ {fac}:{hx}\n"

  pure out

@[export erlkonig_goals_show]
def goalsShowEntry (envelopeStr : String) : String :=
  match runGoalsShow envelopeStr with
  | .ok text => okEnvelope text
  | .error msg => errEnvelope msg

end GoalsReadFaculty
