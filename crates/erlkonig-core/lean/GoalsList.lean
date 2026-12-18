import Lean.Data.Json

open Lean

namespace GoalsListFaculty

/-- Compass collection role ID (`faculties::schemas::compass::DEFAULT_SCOPE_ID`). -/
def GOALS_ROLE : String := "b9566cf892c55ccb0e58411e1b18cd7f"

def ATTR_TAG : String := "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_CREATED_AT : String := "9b1e79dfd065f643954141593cd8b9e0"
def KIND_GOAL_ID : String := "83476541420f46402a6a9911f46fba3b"
def KIND_STATUS_ID : String := "89602b3277495f4e214d4a417c8cf260"
def KIND_NOTE_ID : String := "d4e49a6f02a14e66b62076ae4c01715f"
def KIND_PRIORITY_ID : String := "8ff1aef220e2451f1f5fc90c5306f57d"

def ATTR_TITLE : String := "ee18cec15c18438a2fab670e2e46e00c"
/-- Derived attribute ID for `faculties::schemas::compass::board::tag`. -/
def ATTR_GOAL_TAG : String := "9220dedc79fd99cf87c019210c2884a2"
def ATTR_PARENT : String := "9d2b6ebda67e9bb6be6215959d182041"
def ATTR_TASK : String := "c1eaaa039da7f486e4a54cc87d42e72c"
/-- Derived attribute ID for `faculties::schemas::compass::board::status_of`. -/
def ATTR_STATUS_OF : String := "181b4be2787c2826c3aeb4b9a2508174"
/-- Derived attribute ID for `faculties::schemas::compass::board::status`. -/
def ATTR_STATUS : String := "77833b5c71af13d89183684ef8341ef6"
/-- Derived attribute ID for `faculties::schemas::compass::board::priority_of`. -/
def ATTR_PRIORITY_OF : String := "8a5784709e448467986d8386f108caa2"
/-- Derived attribute ID for `faculties::schemas::compass::board::over`. -/
def ATTR_OVER : String := "58a4b186c608c28e45cee093bb63aa29"

def ZEROS32 : String := "00000000000000000000000000000000"
/-- Offset big-endian encoding of `0i128` in `NsTAIInterval` (`0 ^ SIGN_BIT`). -/
def TAI_ZERO : String := "80000000000000000000000000000000"

def defaultStatuses : List String := ["todo", "doing", "blocked", "done"]

theorem defaultStatuses_order :
    defaultStatuses = ["todo", "doing", "blocked", "done"] := rfl

structure Trible where
  e : String
  a : String
  v : String
  deriving BEq, Repr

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

/-- Pure sorting primitive with a machine-checked length preservation theorem. -/
def insertBy {α : Type} (before : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if before x y then x :: y :: ys else y :: insertBy before x ys

def sortBy {α : Type} (before : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertBy before x (sortBy before xs)

theorem insertBy_length {α : Type} (before : α → α → Bool) (x : α) :
    ∀ xs, (insertBy before x xs).length = xs.length + 1
  | [] => rfl
  | y :: ys => by
    unfold insertBy
    cases before x y <;> simp [insertBy_length before x ys]

theorem sortBy_length {α : Type} (before : α → α → Bool) :
    ∀ xs, (sortBy before xs).length = xs.length
  | [] => rfl
  | x :: xs => by
    simp [sortBy, insertBy_length, sortBy_length before xs]

/-- Whether a goal row satisfies the user's `goals_list` filter criteria. -/
def matchesFilter (spec : FilterSpec) (row : GoalRow) : Bool :=
  let statusOk :=
    if spec.statusFilter.isEmpty then
      spec.showDone || row.status != "done"
    else
      spec.statusFilter.any (fun s => s == row.status)
  let tagOk :=
    if spec.tagFilter.isEmpty then
      true
    else
      spec.tagFilter.any (fun t => row.tags.any (fun rt => rt == t))
  statusOk && tagOk

def filterRows (spec : FilterSpec) : List GoalRow → List GoalRow
  | [] => []
  | r :: rs =>
    if matchesFilter spec r then r :: filterRows spec rs else filterRows spec rs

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

def dedupSorted {α : Type} [BEq α] : List α → List α
  | [] => []
  | [x] => [x]
  | x :: y :: rest =>
    if x == y then dedupSorted (y :: rest) else x :: dedupSorted (y :: rest)

def sortDedupStrings (xs : List String) : List String :=
  dedupSorted (sortBy (fun a b => decide (a <= b)) xs)

def charsToString (cs : List Char) : String :=
  cs.foldl String.push ""

def takeStr (s : String) (n : Nat) : String :=
  charsToString (s.toList.take n)

def dropStr (s : String) (n : Nat) : String :=
  charsToString (s.toList.drop n)

def trimStr (s : String) : String :=
  let cs := s.toList.dropWhile Char.isWhitespace
  charsToString (cs.reverse.dropWhile Char.isWhitespace).reverse

/-- Decode a 64-hex `GenId` value (16 leading zero bytes + 16 non-zero ID bytes). -/
def decodeGenId (v : String) : Option String :=
  if v.length == 64 then
    let hi := takeStr v 32
    let lo := dropStr v 32
    if hi == ZEROS32 && lo != ZEROS32 then some lo else none
  else
    none

/-- Decode a 64-hex `NsTAIInterval` value, returning its 32-hex offset-BE lower bound iff valid (`lower <= upper`). -/
def decodeIntervalLower (v : String) : Option String :=
  if v.length == 64 then
    let lo := takeStr v 32
    let hi := dropStr v 32
    if decide (lo <= hi) then some lo else none
  else
    none

def lookupBlob (blobs : List (String × String)) (h : String) : Option String :=
  match blobs.find? (fun p => p.1 == h) with
  | some p => some p.2
  | none => none

def normalizeStatus (s : String) : String :=
  (trimStr s).toLower

def hasNul (s : String) : Bool :=
  s.any (fun c => c.toNat == 0)

def pairMax (a b : Option String × String) : Option String × String :=
  match a.1, b.1 with
  | none, some _ => b
  | some _, none => a
  | some ta, some tb =>
    if decide (ta < tb) then b
    else if ta == tb then
      if decide (a.2 < b.2) then b else a
    else a
  | none, none =>
    if decide (a.2 < b.2) then b else a

def maxByTimeAndKey (items : List (Option String × String)) : Option (Option String × String) :=
  items.foldl (fun acc x =>
    match acc with
    | none => some x
    | some best => some (pairMax best x)
  ) none

/-- Resolve the latest status event for `goalId`, matching `compass::latest_status_event`. -/
def resolveGoalStatus
    (statusEvents : List String)
    (tribles : List Trible)
    (blobs : List (String × String))
    (goalId : String) : String × Option String :=
  -- Candidate complete status events for this goal: must have status_of=goalId, status, created_at
  let matchingEvents := statusEvents.filterMap fun ev =>
    let hasGoal := tribles.any fun t =>
      t.e == ev && t.a == ATTR_STATUS_OF && decodeGenId t.v == some goalId
    if !hasGoal then none
    else
      let statuses := tribles.filterMap fun t =>
        if t.e == ev && t.a == ATTR_STATUS then some t.v else none
      let times := tribles.filterMap fun t =>
        if t.e == ev && t.a == ATTR_CREATED_AT then some t.v else none
      if statuses.isEmpty || times.isEmpty then none
      else
        let validLowers := times.filterMap decodeIntervalLower
        let maxTime := validLowers.foldl (fun acc lo =>
          match acc with
          | none => some lo
          | some best => if decide (best < lo) then some lo else some best
        ) none
        some (maxTime, ev, statuses, times)
  -- Pick LWW winning event by (created_at_lower, event_id)
  let winner := matchingEvents.foldl (fun acc cur =>
    match acc with
    | none => some cur
    | some best =>
      let bKey := (best.1, best.2.1)
      let cKey := (cur.1, cur.2.1)
      if pairMax bKey cKey == cKey && bKey != cKey then some cur else some best
  ) none
  match winner with
  | none => ("todo", none)
  | some (_, _, statuses, times) =>
    -- Within the winning event, pick max (decoded_lower, status_handle)
    let pairs := times.flatMap fun tv =>
      let lo := decodeIntervalLower tv
      statuses.map fun sv => (lo, sv)
    match maxByTimeAndKey pairs with
    | none => ("todo", none)
    | some (lo, sh) =>
      let word := (lookupBlob blobs sh).getD sh
      (word, lo)

/-- Check if `start` reaches `target` in directed graph `overEdges` (bounded fuel). -/
def reachesFrom (overEdges : List (String × String)) (starts : List String) (target : String) : Bool :=
  let rec go (fuel : Nat) (visited : List String) (pending : List String) : Bool :=
    match fuel, pending with
    | 0, _ => false
    | _, [] => false
    | fuel + 1, node :: rest =>
      if node == target then true
      else if visited.any (· == node) then go fuel visited rest
      else
        let nexts := overEdges.filterMap fun p => if p.1 == node then some p.2 else none
        go fuel (node :: visited) (nexts ++ rest)
  let init := starts.flatMap fun s =>
    overEdges.filterMap fun p => if p.1 == s then some p.2 else none
  go (overEdges.length + starts.length + 16) [] init

/-- Compute active priority edges (explicit snapshots + child-before-parent) and priority notes. -/
def computePriorityEdgesAndNotes
    (goalIds : List String)
    (tribles : List Trible) : List (String × String) × List String :=
  let snapIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_PRIORITY_ID then some t.e else none
  -- Complete snapshots only: must have priority_of and created_at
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
  -- Current snapshot(s) per goal (LWW by (created_at_lower, snapshot_id))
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
  let explicitEdges := currentPerGoal.flatMap fun (g, snaps) =>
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
  let parentEdges := goalIds.flatMap fun child =>
    let ps := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == child && t.a == ATTR_PARENT then decodeGenId t.v else none
    ps.filterMap fun parent =>
      if goalIds.any (· == parent) then some (child, parent) else none
  let allEdges := dedupSorted <| sortBy (fun a b =>
    if a.1 != b.1 then decide (a.1 <= b.1) else decide (a.2 <= b.2)
  ) (explicitEdges ++ parentEdges)
  -- Advisory notes for cyclic snapshots / multi-goal snapshots
  let uniqueSnaps := sortDedupStrings (snapGoalPairs.map fun p => p.1)
  let selfCycleNotes := uniqueSnaps.filterMap fun sid =>
    if reachesFrom overEdges [sid] sid then
      some s!"priority snapshot {sid} ranks over itself through a cycle no intrinsic writer builds; its links are read as written"
    else none
  let multiGoalNotes := uniqueSnaps.filterMap fun sid =>
    let gs := goalsOf sid
    if gs.length > 1 then
      some s!"priority snapshot {sid} is a priority of {gs.length} goals ({String.intercalate ", " gs}); it is read for each"
    else none
  (allEdges, selfCycleNotes ++ multiGoalNotes)

/-- Assign topological priority tiers via Kahn's algorithm (lower tier = higher priority). -/
def computePriorityTiers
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

def lookupRank (ranks : List (String × Nat)) (id : String) : Nat :=
  match ranks.find? (fun p => p.1 == id) with
  | some p => p.2
  | none => 1000000000

/-- Order rows within one status column: priority tier asc, sortKey desc, id asc; nest children under first visible parent. -/
def orderColumnRows (rows : List GoalRow) (ranks : List (String × Nat)) : List (GoalRow × Nat) :=
  let colIds := rows.map (·.id)
  let findRow (id : String) : Option GoalRow := rows.find? (fun r => r.id == id)
  let firstVisibleParent (r : GoalRow) : Option String :=
    r.parents.find? (fun p => colIds.any (· == p))
  let beforeId (a b : String) : Bool :=
    let ra := lookupRank ranks a
    let rb := lookupRank ranks b
    if ra != rb then decide (ra < rb)
    else
      let ka := (findRow a).map (·.sortKey) |>.getD TAI_ZERO
      let kb := (findRow b).map (·.sortKey) |>.getD TAI_ZERO
      if ka != kb then decide (kb < ka) -- most recent first
      else decide (a <= b)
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
  -- Cycle fallback: smallest unvisited id first
  let remaining := sortDedupStrings colIds
  let (ordered2, _) := remaining.foldl (fun (accOut, accVis) id =>
    if accVis.any (· == id) then (accOut, accVis)
    else
      let (rOut, rVis) := walk fuel id 0 accVis
      (accOut ++ rOut, rVis)
  ) (ordered1, vis1)
  ordered2

def repeatTwoSpaces : Nat → String
  | 0 => ""
  | n + 1 => "  " ++ repeatTwoSpaces n

def formatRow (row : GoalRow) (depth : Nat) : String :=
  let indent := repeatTwoSpaces depth
  let tagSuffix :=
    if row.tags.isEmpty then ""
    else " " ++ String.intercalate " " (row.tags.map fun t => "#" ++ t)
  let noteSuffix :=
    if row.noteCount == 0 then ""
    else if row.noteCount == 1 then " (1 note)"
    else s!" ({row.noteCount} notes)"
  s!"{indent}- [{row.id}] {row.title}{tagSuffix}{noteSuffix}\n"

def parseStringListField (obj : Json) (key : String) : Except String (List String) :=
  match obj.getObjVal? key with
  | .error _ => .ok []
  | .ok (.arr arr) =>
    arr.toList.mapM fun item =>
      match item.getStr? with
      | .ok s => .ok s
      | .error e => .error s!"field '{key}' items must be strings: {e}"
  | .ok _ => .error s!"field '{key}' must be an array"

def jsonObjToList (j : Json) : Except String (List (String × Json)) :=
  match j with
  | .obj m =>
    .ok (by first
      | exact m.toList
      | exact m.revFold (fun acc k v => (k, v) :: acc) [])
  | _ => .error "expected JSON object"

def parseArgs (argsJson : Json) : Except String FilterSpec := do
  let entries ← match jsonObjToList argsJson with
    | .ok kvs => pure kvs
    | .error _ => throw "arguments must be a JSON object"
  for (k, _) in entries do
    if k != "all" && k != "tags" && k != "statuses" then
      throw s!"unknown field `{k}`, expected one of `all`, `tags`, `statuses`"
  let showDone ← match argsJson.getObjVal? "all" with
    | .error _ => pure false
    | .ok (.bool b) => pure b
    | .ok _ => throw "field 'all' must be a boolean"
  let rawStatuses ← parseStringListField argsJson "statuses"
  let tags ← parseStringListField argsJson "tags"
  let statuses := rawStatuses.map normalizeStatus
  for s in statuses do
    if hasNul s then
      throw s!"status contains NUL bytes: {s}"
  pure { statusFilter := statuses, tagFilter := tags, showDone := showDone }

def parseRoleBundle (roleJson : Json) : Except String (List Trible × List (String × String)) := do
  let tribles ← match roleJson.getObjVal? "tribles" with
    | .ok (.arr arr) =>
      arr.toList.mapM fun item =>
        match item with
        | .arr #[.str e, .str a, .str v] => pure (Trible.mk e a v)
        | _ => throw "each trible must be [e, a, v]"
    | _ => throw "role bundle missing 'tribles' array"
  let blobs ← match roleJson.getObjVal? "utf8_blobs" with
    | .ok obj =>
      match jsonObjToList obj with
      | .ok kvs =>
        kvs.mapM fun (k, v) =>
          match v.getStr? with
          | .ok s => pure (k, s)
          | .error e => throw s!"utf8_blobs[{k}] must be string: {e}"
      | .error _ => throw "role bundle missing 'utf8_blobs' object"
    | _ => throw "role bundle missing 'utf8_blobs' object"
  pure (tribles, blobs)

def runGoalsList (envelopeStr : String) : Except String (String × List String) := do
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
  let noteIds := sortDedupStrings <| tribles.filterMap fun t =>
    if t.a == ATTR_TAG && decodeGenId t.v == some KIND_NOTE_ID then some t.e else none

  let (edges, baseNotes) := computePriorityEdgesAndNotes goalIds tribles
  let (ranks, cyclic) := computePriorityTiers goalIds edges
  let cycleNotes :=
    if cyclic.isEmpty then []
    else [s!"goals {String.intercalate ", " cyclic} are on or below a priority cycle; they share the last priority tier"]
  let notes := baseNotes ++ cycleNotes

  let allRows : List GoalRow := goalIds.map fun gid =>
    let (status, statusAt) := resolveGoalStatus statusEvents tribles blobs gid
    let titles := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_TITLE then lookupBlob blobs t.v else none
    let title := titles.headD ""
    let tags := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_GOAL_TAG then lookupBlob blobs t.v else none
    let parents := sortDedupStrings <| tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_PARENT then decodeGenId t.v else none
    let createdAt := (tribles.filterMap fun t =>
      if t.e == gid && t.a == ATTR_CREATED_AT then decodeIntervalLower t.v else none
    ).foldl (fun acc lo =>
      match acc with
      | none => some lo
      | some b => if decide (b < lo) then some lo else some b
    ) none
    let sortKey := match statusAt with
      | some lo => lo
      | none => createdAt.getD TAI_ZERO
    let noteCount := (noteIds.filter fun nid =>
      tribles.any fun t => t.e == nid && t.a == ATTR_TASK && decodeGenId t.v == some gid
    ).length
    { id := gid, status, title, tags, sortKey, noteCount, parents }

  let visibleRows := filterRows spec allRows
  let presentStatuses := sortDedupStrings (visibleRows.map (·.status))
  let orderedDefaults := defaultStatuses.filter fun s => presentStatuses.any (· == s)
  let extraStatuses := presentStatuses.filter fun s => !defaultStatuses.any (· == s)
  let orderedStatuses := orderedDefaults ++ extraStatuses

  if orderedStatuses.isEmpty then
    pure ("No goals yet.\n", notes)
  else
    let body := orderedStatuses.foldl (fun acc st =>
      let colRows := visibleRows.filter (fun r => r.status == st)
      let ordered := orderColumnRows colRows ranks
      let header := s!"\n== {st.toUpper} ({colRows.length}) ==\n"
      let lines := ordered.foldl (fun s (row, depth) => s ++ formatRow row depth) ""
      acc ++ header ++ lines
    ) ""
    pure (body ++ "\n", notes)

@[export erlkonig_goals_list]
def goalsListEntry (envelopeStr : String) : String :=
  match runGoalsList envelopeStr with
  | .ok (text, notes) =>
    let j := Json.mkObj [
      ("erlkonig_result", Json.bool true),
      ("text", Json.str text),
      ("notes", Json.arr (notes.map Json.str).toArray)
    ]
    j.compress
  | .error msg =>
    let j := Json.mkObj [
      ("erlkonig_result", Json.bool true),
      ("error", Json.str msg)
    ]
    j.compress

end GoalsListFaculty
