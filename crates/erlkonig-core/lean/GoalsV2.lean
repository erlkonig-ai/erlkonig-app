import Atreides
import AtreidesHost

open Atreides
open AtreidesHost

/-!
# Zero-JSON Goals Faculty (ABI v2 `HostBytes` + Lean Atreides WCOJ)

Zero `Lean.Data.Json` anywhere.
- Reads use `solveBatchedIO` / `andIO` / `leafPattern` / `leafLww` over frozen
  `FactArchive` + maintained `LwwQuery` (honouring Astra `46f74600` lagging
  register visibility).
- Blobs are read lazily on demand via `OP_GET_BLOB` strictly from handles
  projected by admitted queries.
- Writes use `putUtf8Blob` + `stageIntrinsicEntity` returning real 16-byte
  TribleSpace intrinsic IDs directly (zero `$alias`, atomic single-role commit).
-/

namespace GoalsV2

def GOALS_ROLE        : ByteArray := idBytes "b9566cf892c55ccb0e58411e1b18cd7f"
def ATTR_META_TAG     : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_META_CREATED : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"

def KIND_GOAL_ID      : ByteArray := idBytes "83476541420f46402a6a9911f46fba3b"
def KIND_STATUS_ID    : ByteArray := idBytes "89602b3277495f4e214d4a417c8cf260"
def KIND_NOTE_ID      : ByteArray := idBytes "d4e49a6f02a14e66b62076ae4c01715f"

def ATTR_TITLE        : ByteArray := idBytes "ee18cec15c18438a2fab670e2e46e00c"
def ATTR_GOAL_TAG     : ByteArray := idBytes "9220dedc79fd99cf87c019210c2884a2"
def ATTR_TASK         : ByteArray := idBytes "c1eaaa039da7f486e4a54cc87d42e72c"
def ATTR_STATUS_OF    : ByteArray := idBytes "181b4be2787c2826c3aeb4b9a2508174"
def ATTR_STATUS       : ByteArray := idBytes "77833b5c71af13d89183684ef8341ef6"
def ATTR_NOTE         : ByteArray := idBytes "47351df00b3dda96cb305157cd53d781"

def statusEventRows (goalId16 statusH32 created32 : ByteArray) : List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_STATUS_ID)
  , (ATTR_STATUS_OF, genId32 goalId16)
  , (ATTR_STATUS, statusH32)
  , (ATTR_META_CREATED, created32) ]

def noteEntityRows (goalId16 bodyH32 created32 : ByteArray) (tagHandles : List ByteArray) :
    List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_NOTE_ID)
  , (ATTR_TASK, genId32 goalId16)
  , (ATTR_NOTE, bodyH32)
  , (ATTR_META_CREATED, created32) ] ++
  tagHandles.map (fun h => (ATTR_GOAL_TAG, h))

theorem statusEventRows_len (g s c : ByteArray) :
    (statusEventRows g s c).length = 4 := rfl

theorem noteEntityRows_len (g b c : ByteArray) (ts : List ByteArray) :
    (noteEntityRows g b c ts).length = 4 + ts.length := by
  simp [noteEntityRows]
  omega

private def dedupStrings (xs : List String) : List String :=
  xs.foldl (fun acc x => if acc.any (· == x) then acc else acc ++ [x]) []

private def canonicalTags (raw : List String) : IO (List String) := do
  let mut out : List String := []
  for t in raw do
    let s := toLowerStr (trimStr t)
    if !s.isEmpty && !out.any (· == s) then
      out := out ++ [s]
  pure (out.mergeSort (· ≤ ·))

private def resolveGoalStatusLww (goalId16 : ByteArray) : IO (Option String) := do
  let vEv : VarId := 0
  let vSt : VarId := 1
  let vAt : VarId := 2
  let q := andIO
    [ leafLww GOALS_ROLE ATTR_STATUS_OF ATTR_META_CREATED vEv
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_STATUS_ID))
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_STATUS_OF)) (.const (genId32 goalId16))
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_STATUS)) (.var vSt)
    , leafPattern GOALS_ROLE (.var vEv) (.const (genId32 ATTR_META_CREATED)) (.var vAt) ]
  let rows ← solveBatchedIO q
  let mut best : Option (Int × ByteArray) := none
  for row in rows do
    match row.get? vSt, row.get? vAt with
    | some stH, some atRaw =>
      let ns := taiLowerNs atRaw
      best := match best with
        | none => some (ns, stH)
        | some (pNs, pH) => if ns > pNs then some (ns, stH) else some (pNs, pH)
    | _, _ => pure ()
  match best with
  | none => pure none
  | some (_, h) => getUtf8Blob? h

private def queryGoalTags (goalId16 : ByteArray) : IO (List String) := do
  let vTag : VarId := 0
  let q := leafPattern GOALS_ROLE (.const (genId32 goalId16)) (.const (genId32 ATTR_GOAL_TAG)) (.var vTag)
  let rows ← solveBatchedIO q
  let mut out : List String := []
  for row in rows do
    match row.get? vTag with
    | some h =>
      match ← getUtf8Blob? h with
      | some s => if !out.any (· == s) then out := out ++ [s]
      | none => pure ()
    | none => pure ()
  pure (out.mergeSort (· ≤ ·))

private def queryAllGoalIds : IO (List ByteArray) := do
  let vG : VarId := 0
  let q := leafPattern GOALS_ROLE (.var vG) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_GOAL_ID))
  let rows ← solveBatchedIO q
  let mut out : List ByteArray := []
  for row in rows do
    match row.get? vG with
    | some g32 =>
      let g16 := sliceBytes g32 16 16
      if !out.any (fun prev => bytesToHex prev == bytesToHex g16) then
        out := out ++ [g16]
    | none => pure ()
  pure out

private def queryGoalTitle (goalId16 : ByteArray) : IO String := do
  let vT : VarId := 0
  let q := leafPattern GOALS_ROLE (.const (genId32 goalId16)) (.const (genId32 ATTR_TITLE)) (.var vT)
  let rows ← solveBatchedIO q
  match rows with
  | row :: _ =>
    match row.get? vT with
    | some h => pure ((← getUtf8Blob? h).getD "<unreadable>")
    | none => pure "<untitled>"
  | [] => pure "<untitled>"

private def queryGoalNotes (goalId16 : ByteArray) : IO (List (Int × String × String)) := do
  let vN : VarId := 0
  let vB : VarId := 1
  let vAt : VarId := 2
  let q := andIO
    [ leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_NOTE_ID))
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_TASK)) (.const (genId32 goalId16))
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_NOTE)) (.var vB)
    , leafPattern GOALS_ROLE (.var vN) (.const (genId32 ATTR_META_CREATED)) (.var vAt) ]
  let rows ← solveBatchedIO q
  let mut seen : List String := []
  let mut out : List (Int × String × String) := []
  for row in rows do
    match row.get? vN, row.get? vB, row.get? vAt with
    | some n32, some bH, some atRaw =>
      let nidHex := bytesToHex (sliceBytes n32 16 16)
      if !seen.any (· == nidHex) then
        seen := seen ++ [nidHex]
        let body := (← getUtf8Blob? bH).getD "<unreadable>"
        out := out ++ [(taiLowerNs atRaw, nidHex, body)]
    | _, _, _ => pure ()
  pure (out.mergeSort (fun a b => a.1 ≤ b.1))

private def resolveGoalByPrefix (rawPrefix : String) : IO ByteArray := do
  let pref := toLowerStr (trimStr rawPrefix)
  if pref.isEmpty then
    throw (IO.userError "goal id prefix cannot be empty")
  let all ← queryAllGoalIds
  let found := all.filter fun g16 =>
    let hx := bytesToHex g16
    pref.length ≤ hx.length && (charsToStr (hx.toList.take pref.length) == pref)
  match found with
  | [one] => pure one
  | [] => throw (IO.userError s!"no goal matching prefix '{pref}'")
  | _ => throw (IO.userError s!"ambiguous goal prefix '{pref}' ({found.length} matches)")

-- ============================================================================
-- Exported Zero-JSON `HostBytes` MCP Tool Entrypoints
-- ============================================================================

@[export erlkonig_goals_v2_list]
def goalsV2List (_input : ByteArray) : IO ByteArray := do
  let showAll := (← argBool? "all").getD false
  let statusFilter := (← argStrList "statuses").map (fun s => toLowerStr (trimStr s))
  let tagFilter := (← argStrList "tags").map (fun s => toLowerStr (trimStr s))
  let goalIds ← queryAllGoalIds
  let mut lines : List String := []
  for g16 in goalIds do
    let statusOpt ← resolveGoalStatusLww g16
    let status := statusOpt.getD "unknown"
    let statusOk :=
      if statusFilter.isEmpty then
        showAll || status != "done"
      else
        statusFilter.any (· == status)
    if statusOk then
      let tags ← queryGoalTags g16
      let tagsOk := tagFilter.all (fun req => tags.any (· == req))
      if tagsOk then
        let title ← queryGoalTitle g16
        let notes ← queryGoalNotes g16
        let tagStr :=
          if tags.isEmpty then ""
          else " " ++ String.intercalate " " (tags.map (fun t => "#" ++ t))
        lines := lines ++ [s!"- [{bytesToHex g16}] ({status}) {title}{tagStr} ({notes.length} notes)"]
  let sorted := lines.mergeSort (· ≤ ·)
  let rendered :=
    if sorted.isEmpty then "No goals."
    else String.intercalate "\n" sorted
  pure rendered.toUTF8

@[export erlkonig_goals_v2_show]
def goalsV2Show (_input : ByteArray) : IO ByteArray := do
  let idArg ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required argument 'id'")
  let g16 ← resolveGoalByPrefix idArg
  let title ← queryGoalTitle g16
  let status := (← resolveGoalStatusLww g16).getD "unknown"
  let tags ← queryGoalTags g16
  let notes ← queryGoalNotes g16
  let mut lines : List String :=
    [ s!"Goal {bytesToHex g16}"
    , s!"Title: {title}"
    , s!"Status: {status}" ]
  if !tags.isEmpty then
    lines := lines ++ [s!"Tags: {String.intercalate ", " tags}"]
  if !notes.isEmpty then
    lines := lines ++ ["", "Notes:"]
    for (_, nidHex, body) in notes do
      lines := lines ++ [s!"- [{nidHex}] {body}"]
  pure (String.intercalate "\n" lines).toUTF8

@[export erlkonig_goals_v2_add]
def goalsV2Add (_input : ByteArray) : IO ByteArray := do
  let title ← match ← argStr? "title" with
    | some s =>
      let t := trimStr s
      if t.isEmpty then throw (IO.userError "goal title cannot be empty")
      else pure t
    | none => throw (IO.userError "missing required argument 'title'")
  let status := toLowerStr (trimStr ((← argStr? "status").getD "todo"))
  let tags ← canonicalTags (← argStrList "tags")
  let noteOpt ← argStr? "note"
  let now32 ← nowTaiInterval
  let titleH ← putUtf8Blob title
  let mut tagHandles : List ByteArray := []
  for t in tags do
    tagHandles := tagHandles ++ [← putUtf8Blob t]
  let goalRows : List (ByteArray × ByteArray) :=
    [ (ATTR_META_TAG, genId32 KIND_GOAL_ID)
    , (ATTR_TITLE, titleH)
    , (ATTR_META_CREATED, now32) ] ++
    tagHandles.map (fun h => (ATTR_GOAL_TAG, h))
  let goalId16 ← stageIntrinsicEntity GOALS_ROLE goalRows
  let statusH ← putUtf8Blob status
  let _statusEvId ← stageIntrinsicEntity GOALS_ROLE (statusEventRows goalId16 statusH now32)
  match noteOpt with
  | some body =>
    let trimmed := trimStr body
    if !trimmed.isEmpty then
      let bodyH ← putUtf8Blob trimmed
      let _noteId ← stageIntrinsicEntity GOALS_ROLE (noteEntityRows goalId16 bodyH now32 [])
  | none => pure ()
  pure (s!"Added goal {bytesToHex goalId16} ({status}): {title}").toUTF8

@[export erlkonig_goals_v2_move]
def goalsV2Move (_input : ByteArray) : IO ByteArray := do
  let idArg ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required argument 'id'")
  let status ← match ← argStr? "status" with
    | some s =>
      let c := toLowerStr (trimStr s)
      if c.isEmpty then throw (IO.userError "status cannot be empty")
      else pure c
    | none => throw (IO.userError "missing required argument 'status'")
  let g16 ← resolveGoalByPrefix idArg
  let now32 ← nowTaiInterval
  let statusH ← putUtf8Blob status
  let evId ← stageIntrinsicEntity GOALS_ROLE (statusEventRows g16 statusH now32)
  pure (s!"Moved goal {bytesToHex g16} to {status} (event {bytesToHex evId})").toUTF8

@[export erlkonig_goals_v2_note]
def goalsV2Note (_input : ByteArray) : IO ByteArray := do
  let idArg ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required argument 'id'")
  let body ← match ← argStr? "note" with
    | some s =>
      let t := trimStr s
      if t.isEmpty then throw (IO.userError "note body cannot be empty")
      else pure t
    | none => throw (IO.userError "missing required argument 'note'")
  let tags ← canonicalTags (← argStrList "tags")
  let g16 ← resolveGoalByPrefix idArg
  let now32 ← nowTaiInterval
  let bodyH ← putUtf8Blob body
  let mut tagHandles : List ByteArray := []
  for t in tags do
    tagHandles := tagHandles ++ [← putUtf8Blob t]
  let noteId ← stageIntrinsicEntity GOALS_ROLE (noteEntityRows g16 bodyH now32 tagHandles)
  pure (s!"Added note {bytesToHex noteId} to goal {bytesToHex g16}").toUTF8

/-- Security probe: attempts to read an arbitrary caller-supplied 32-byte blob
    handle without projecting it from any admitted pattern query (must fail). -/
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

/-- Rollback probe: stages a real intrinsic goal entity and then fails (host
    must drop the staged fragment with zero bytes written). -/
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
