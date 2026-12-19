import Atreides

open Atreides

/-!
# Zero-JSON Native TribleSpace Batched-Leaf FFI + Lean Atreides WCOJ Runner

Zero `Lean.Data.Json` import. Communicates with the Rust host exclusively in
packed fixed-width binary frames (`16B` `Id`, `32B` `RawInline`, `u32`/`u64` LE)
through one thread-local C callback (`erlkonig_host_op`).

The join loop (`solveBatchedIO`, dynamic variable ordering, tightest-proposer
selection in `andIO`, frontier expansion) runs **natively in Lean 4**, while
compressed index leaves (`FactArchive` / `Rank9` / `LwwQuery`) run in Rust in
batched frontier calls.
-/

namespace AtreidesHost

@[extern "erlkonig_host_op"]
opaque hostOp (op : UInt32) (req : @& ByteArray) : IO ByteArray

def OP_LEAF_PATTERN_ESTIMATE  : UInt32 := 1
def OP_LEAF_PATTERN_PROPOSE   : UInt32 := 2
def OP_LEAF_PATTERN_CONFIRM   : UInt32 := 3
def OP_LEAF_LWW_ESTIMATE      : UInt32 := 4
def OP_LEAF_LWW_PROPOSE       : UInt32 := 5
def OP_LEAF_LWW_CONFIRM       : UInt32 := 6
def OP_GET_BLOB               : UInt32 := 7
def OP_PUT_BLOB               : UInt32 := 8
def OP_STAGE_INTRINSIC        : UInt32 := 9
def OP_STAGE_ROOTED           : UInt32 := 10
def OP_NOW_TAI                : UInt32 := 11
def OP_FRESH_ID               : UInt32 := 12
def OP_ROLE_PRESENT           : UInt32 := 13
def OP_ARG_GET                : UInt32 := 14
def OP_EMIT_NOTE              : UInt32 := 15
def OP_LEAF_PATTERN_SATISFIED : UInt32 := 16
def OP_ARG_KEYS               : UInt32 := 17
def OP_ROLE_COLLECTION        : UInt32 := 18
def OP_ARG_KEYS_PATH          : UInt32 := 19
def OP_ARG_GET_PATH           : UInt32 := 20

-- ============================================================================
-- Binary Packing Helpers (Fixed-Width LE, Zero JSON, Zero Hex)
-- ============================================================================

def newBuffer : Nat → ByteArray := by
  first | exact ByteArray.emptyWithCapacity | exact ByteArray.mkEmpty

def pushU32LE (buf : ByteArray) (n : Nat) : ByteArray :=
  let b0 : UInt8 := UInt8.ofNat (n % 256)
  let b1 : UInt8 := UInt8.ofNat ((n / 256) % 256)
  let b2 : UInt8 := UInt8.ofNat ((n / 65536) % 256)
  let b3 : UInt8 := UInt8.ofNat ((n / 16777216) % 256)
  (((buf.push b0).push b1).push b2).push b3

def readU32LE (buf : ByteArray) (off : Nat) : Nat :=
  (buf.get! off).toNat +
  (buf.get! (off + 1)).toNat * 256 +
  (buf.get! (off + 2)).toNat * 65536 +
  (buf.get! (off + 3)).toNat * 16777216

def readU64LE (buf : ByteArray) (off : Nat) : Nat :=
  readU32LE buf off + readU32LE buf (off + 4) * 4294967296

def sliceBytes (buf : ByteArray) (off len : Nat) : ByteArray := Id.run do
  let mut out := newBuffer len
  for i in [0:len] do
    out := out.push (buf.get! (off + i))
  pure out

def zeros32 : ByteArray := Id.run do
  let mut out := newBuffer 32
  for _ in [0:32] do
    out := out.push 0
  pure out

def appendBytes (dst src : ByteArray) : ByteArray := Id.run do
  let mut out := dst
  for i in [0:src.size] do
    out := out.push (src.get! i)
  pure out

def hexNibble (c : Char) : Nat :=
  if c >= '0' && c <= '9' then c.toNat - '0'.toNat
  else if c >= 'a' && c <= 'f' then 10 + (c.toNat - 'a'.toNat)
  else if c >= 'A' && c <= 'F' then 10 + (c.toNat - 'A'.toNat)
  else 0

/-- Compile-time helper to turn a 32-hex attribute/role literal into 16 raw bytes. -/
def idBytes (hex32 : String) : ByteArray := Id.run do
  let cs := hex32.toList
  let mut out := newBuffer 16
  for i in [0:16] do
    let hi := hexNibble (cs.getD (2 * i) '0')
    let lo := hexNibble (cs.getD (2 * i + 1) '0')
    out := out.push (UInt8.ofNat (hi * 16 + lo))
  pure out

/-- Convert 16-byte `Id` into 32-byte `GenId` (`[16 zero bytes ++ 16 id bytes]`). -/
def genId32 (id16 : ByteArray) : ByteArray := Id.run do
  let mut out := newBuffer 32
  for _ in [0:16] do
    out := out.push 0
  for i in [0:16] do
    out := out.push (id16.get! i)
  pure out

-- ============================================================================
-- Batched Frontier `IOConstraint` (Native Lean Atreides WCOJ over Rust Leaves)
-- ============================================================================

inductive Term32 where
  | var (v : VarId)
  | const (val : ByteArray) -- 32 bytes

/-- A row of bindings for the current frontier (`VarId -> Option ByteArray(32)`). -/
abbrev Row32 := List (VarId × ByteArray)

def Row32.get? (row : Row32) (v : VarId) : Option ByteArray :=
  match row.find? (fun p => p.1 == v) with
  | some p => some p.2
  | none => none

def Row32.set (row : Row32) (v : VarId) (val : ByteArray) : Row32 :=
  (v, val) :: row

def Term32.resolve (t : Term32) (row : Row32) : Option ByteArray :=
  match t with
  | .const val => some val
  | .var v => row.get? v

def pushOptVal32 (buf : ByteArray) (v : Option ByteArray) : ByteArray :=
  match v with
  | some bytes => appendBytes (buf.push 1) bytes
  | none => appendBytes (buf.push 0) zeros32

/-- Batched constraint over a frontier of parent rows:
    - `estimate`: returns estimated fanout for `(v, sampleRow)` (or `none` if unconstrained)
    - `proposeBatch`: expands ALL `rows` in one batched FFI call, returning one candidate list per row
    - `confirmBatch`: filters ALL `(row, cand)` pairs in one batched FFI call -/
structure IOConstraint where
  vars : List VarId
  estimate : VarId → Row32 → IO (Option Nat)
  proposeBatch : VarId → List Row32 → IO (List (List ByteArray))
  confirmBatch : VarId → List (Row32 × ByteArray) → IO (List Bool)

def IOConstraint.scaleEstimate (c : IOConstraint) (f : Nat → Nat) : IOConstraint :=
  { c with
    estimate := fun v r => do
      match (← c.estimate v r) with
      | some n => pure (some (f n))
      | none => pure none }

/-- Leaf constraint backed by Rust's indexed `FactArchive::pattern` (batched across frontier). -/
def leafPattern (role16 : ByteArray) (e a v : Term32) : IOConstraint :=
  let slotOf (target : VarId) : Option UInt8 :=
    match e, a, v with
    | .var ve, _, _ => if ve == target then some 0 else
      match a, v with
      | .var va, _ => if va == target then some 1 else
        match v with | .var vv => if vv == target then some 2 else none | _ => none
      | _, .var vv => if vv == target then some 2 else none
      | _, _ => none
    | _, .var va, _ => if va == target then some 1 else
      match v with | .var vv => if vv == target then some 2 else none | _ => none
    | _, _, .var vv => if vv == target then some 2 else none
    | _, _, _ => none
  let rawVars : List VarId :=
    (match e with | .var x => [x] | _ => []) ++
    (match a with | .var x => [x] | _ => []) ++
    (match v with | .var x => [x] | _ => [])
  { vars := dedup rawVars
  , estimate := fun target row => do
      match slotOf target with
      | none => pure none
      | some slot =>
        let mut req := appendBytes ByteArray.empty role16
        req := req.push slot
        req := pushOptVal32 req (e.resolve row)
        req := pushOptVal32 req (a.resolve row)
        req := pushOptVal32 req (v.resolve row)
        let resp ← hostOp OP_LEAF_PATTERN_ESTIMATE req
        pure (some (readU64LE resp 0))
  , proposeBatch := fun target rows => do
      match slotOf target with
      | none => pure (rows.map fun _ => [])
      | some slot =>
        let mut req := appendBytes ByteArray.empty role16
        req := req.push slot
        req := pushU32LE req rows.length
        for row in rows do
          req := pushOptVal32 req (e.resolve row)
          req := pushOptVal32 req (a.resolve row)
          req := pushOptVal32 req (v.resolve row)
        let resp ← hostOp OP_LEAF_PATTERN_PROPOSE req
        let mut off := 0
        let mut out : List (List ByteArray) := []
        for _ in rows do
          let cnt := readU32LE resp off
          off := off + 4
          let mut cands : List ByteArray := []
          for _ in [0:cnt] do
            cands := cands ++ [sliceBytes resp off 32]
            off := off + 32
          out := out ++ [cands]
        pure out
  , confirmBatch := fun target pairs => do
      match slotOf target with
      | none => pure (pairs.map fun _ => true)
      | some slot =>
        if pairs.isEmpty then pure []
        else
          let mut req := appendBytes ByteArray.empty role16
          req := req.push slot
          req := pushU32LE req pairs.length
          for (row, cand) in pairs do
            let r' := row.set target cand
            req := pushOptVal32 req (e.resolve r')
            req := pushOptVal32 req (a.resolve r')
            req := pushOptVal32 req (v.resolve r')
          let resp ← hostOp OP_LEAF_PATTERN_CONFIRM req
          let mut out : List Bool := []
          for i in [0:pairs.length] do
            out := out ++ [resp.get! i != 0]
          pure out }

/-- Leaf constraint backed by Rust's maintained `LwwQuery::has(var)`. -/
def leafLww (role16 identityAttr16 ordersAttr16 : ByteArray) (var : VarId) : IOConstraint :=
  let header : ByteArray :=
    appendBytes (appendBytes role16 identityAttr16) ordersAttr16
  { vars := [var]
  , estimate := fun target _ => do
      if target != var then pure none
      else
        let resp ← hostOp OP_LEAF_LWW_ESTIMATE header
        pure (some (readU64LE resp 0))
  , proposeBatch := fun target rows => do
      if target != var || rows.isEmpty then pure (rows.map fun _ => [])
      else
        let resp ← hostOp OP_LEAF_LWW_PROPOSE header
        let cnt := readU32LE resp 0
        let mut cands : List ByteArray := []
        for i in [0:cnt] do
          cands := cands ++ [sliceBytes resp (4 + i * 32) 32]
        pure (rows.map fun _ => cands)
  , confirmBatch := fun target pairs => do
      if target != var then pure (pairs.map fun _ => true)
      else if pairs.isEmpty then pure []
      else
        let mut req := pushU32LE header pairs.length
        for (_, cand) in pairs do
          req := appendBytes req cand
        let resp ← hostOp OP_LEAF_LWW_CONFIRM req
        let mut out : List Bool := []
        for i in [0:pairs.length] do
          out := out ++ [resp.get! i != 0]
        pure out }

/-- Batched Atreides `IntersectionConstraint` running natively in Lean 4:
    picks the child with the tightest `estimate`, runs one batched `proposeBatch`
    across the whole frontier, and filters all survivors in one batched
    `confirmBatch` per remaining child! -/
def andIO (cs : List IOConstraint) : IOConstraint :=
  { vars := dedup (cs.flatMap (·.vars))
  , estimate := fun target row => do
      let mut best : Option Nat := none
      for c in cs do
        match (← c.estimate target row) with
        | none => pure ()
        | some n =>
          best := match best with
            | none => some n
            | some b => some (min b n)
      pure best
  , proposeBatch := fun target rows => do
      if rows.isEmpty then pure []
      else
        let sample := rows.head!
        let mut bestIdx : Option (Nat × Nat) := none
        let mut idx := 0
        for c in cs do
          match (← c.estimate target sample) with
          | none => pure ()
          | some n =>
            bestIdx := match bestIdx with
              | none => some (idx, n)
              | some (bi, bn) => if n < bn then some (idx, n) else some (bi, bn)
          idx := idx + 1
        match bestIdx with
        | none => pure (rows.map fun _ => [])
        | some (proposerIdx, _) =>
          match cs.drop proposerIdx with
          | [] => pure (rows.map fun _ => [])
          | proposer :: _ =>
          let rawGroups ← proposer.proposeBatch target rows
          -- Flatten (rowIdx, row, cand) for batched confirm across every other child
          let mut flat : List (Nat × Row32 × ByteArray) := []
          let mut ri := 0
          for (row, cands) in rows.zip rawGroups do
            for cand in cands do
              flat := flat ++ [(ri, row, cand)]
            ri := ri + 1
          let mut alive := flat
          let mut ci := 0
          for c in cs do
            if ci != proposerIdx && !alive.isEmpty then
              if c.vars.any (· == target) then
                let flags ← c.confirmBatch target (alive.map fun p => (p.2.1, p.2.2))
                alive := (alive.zip flags).filterMap fun (item, ok) => if ok then some item else none
            ci := ci + 1
          -- Regroup survivors per parent row
          let mut grouped : Array (List ByteArray) := Array.mk (rows.map fun _ => [])
          for (rIdx, _, cand) in alive do
            let prev := grouped.getD rIdx []
            grouped := grouped.set! rIdx (prev ++ [cand])
          pure grouped.toList
  , confirmBatch := fun target pairs => do
      let mut flags : List Bool := pairs.map fun _ => true
      for c in cs do
        if c.vars.any (· == target) then
          let cf ← c.confirmBatch target pairs
          flags := (flags.zip cf).map fun (a, b) => a && b
      pure flags }

/-- Native Lean 4 frontier-batched Atreides WCOJ solver.
    At every depth, chooses the tightest unbound variable dynamically via
    `c.estimate` and expands the entire frontier in ONE batched pass! -/
def solveBatchedIO (c : IOConstraint) : IO (List Row32) := do
  let mut unbound := c.vars
  let mut frontier : List Row32 := [[]]
  while !unbound.isEmpty && !frontier.isEmpty do
    let sample := frontier.head!
    let mut chosen := unbound.head!
    let mut bestEst : Option Nat := none
    for v in unbound do
      match (← c.estimate v sample) with
      | none => pure ()
      | some n =>
        match bestEst with
        | none => chosen := v; bestEst := some n
        | some b => if n < b then chosen := v; bestEst := some n
    let groups ← c.proposeBatch chosen frontier
    let mut nextFrontier : List Row32 := []
    for (row, cands) in frontier.zip groups do
      for cand in cands do
        nextFrontier := nextFrontier ++ [row.set chosen cand]
    frontier := nextFrontier
    unbound := eraseVar chosen unbound
  pure frontier

-- ============================================================================
-- Exported Entrypoints for Zero-JSON Benchmark & Invariant Verification
-- ============================================================================

def ATTR_STATUS_OF : ByteArray := idBytes "181b4be2787c2826c3aeb4b9a2508174"
def ATTR_STATUS    : ByteArray := idBytes "77833b5c71af13d89183684ef8341ef6"
def ATTR_CREATED   : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"

/-- `"which goals are doing?"` executed by our native Lean 4 Atreides WCOJ engine
    over batched Rust `FactArchive` + `LwwQuery` leaves (zero JSON!).
    Input (49 bytes): `[invert_estimates: 1B] [goals_role: 16B] [doing_handle: 32B]`
    Output: packed `N * 32` bytes (`[goal_id: 16B, event_id: 16B]` per row). -/
@[export erlkonig_atreides_doing_goals]
def doingGoalsEntry (input : ByteArray) : IO ByteArray := do
  if input.size != 49 then
    throw (IO.userError s!"expected 49-byte binary input, got {input.size}")
  let invert := input.get! 0 != 0
  let role16 := sliceBytes input 1 16
  let doingHandle32 := sliceBytes input 17 32
  let varEv : VarId := 0
  let varGoal : VarId := 1
  let cLww0 := leafLww role16 ATTR_STATUS_OF ATTR_CREATED varEv
  let cStatus0 := leafPattern role16 (.var varEv) (.const (genId32 ATTR_STATUS)) (.const doingHandle32)
  let cGoal0 := leafPattern role16 (.var varEv) (.const (genId32 ATTR_STATUS_OF)) (.var varGoal)
  let (cLww, cStatus, cGoal) :=
    if invert then
      -- Adversarial inverted estimates: flips both proposer order AND variable order!
      ( cLww0.scaleEstimate (fun n => 1000000 - min n 999999)
      , cStatus0.scaleEstimate (fun n => 1000000 - min n 999999)
      , cGoal0.scaleEstimate (fun n => 1000000 - min n 999999) )
    else
      (cLww0, cStatus0, cGoal0)
  let query := andIO [cLww, cStatus, cGoal]
  let rows ← solveBatchedIO query
  let mut out := newBuffer (rows.length * 32)
  for row in rows do
    let g32 := (row.get? varGoal).getD zeros32
    let ev32 := (row.get? varEv).getD zeros32
    -- GenId low 16 bytes are the 16-byte entity ID
    out := appendBytes out (sliceBytes g32 16 16)
    out := appendBytes out (sliceBytes ev32 16 16)
  pure out

/-- Read a blob by 32-byte handle through the host vtable (proves unreferenced
    hashes cannot bypass admitted-role authorization). -/
@[export erlkonig_atreides_blob_probe]
def blobProbeEntry (input : ByteArray) : IO ByteArray := do
  if input.size != 32 then
    throw (IO.userError s!"expected 32-byte blob handle, got {input.size}")
  hostOp OP_GET_BLOB input

/-- Stage an intrinsic entity (and optionally attempt a second destination role
    or fail to verify rollback).
    Input: `[mode: 1B] [role1: 16B] [role2: 16B] [attr: 16B] [payload...]`
    - mode 0: put_blob(payload) + stage_intrinsic(role1, [(attr, handle)]) -> returns 16B id
    - mode 1: stage to role1 AND role2 -> must fail (multi-role write rejected)
    - mode 2: stage to role1 then throw error -> must roll back with zero bytes written -/
@[export erlkonig_atreides_write_probe]
def writeProbeEntry (input : ByteArray) : IO ByteArray := do
  if input.size < 49 then
    throw (IO.userError s!"expected >= 49 bytes, got {input.size}")
  let mode := input.get! 0
  let role1 := sliceBytes input 1 16
  let role2 := sliceBytes input 17 16
  let attr16 := sliceBytes input 33 16
  let payload := sliceBytes input 49 (input.size - 49)
  let handle32 ← hostOp OP_PUT_BLOB payload
  let mut req1 := appendBytes role1 (pushU32LE ByteArray.empty 1)
  req1 := appendBytes req1 attr16
  req1 := appendBytes req1 handle32
  let id16 ← hostOp OP_STAGE_INTRINSIC req1
  if mode == 1 then
    let mut req2 := appendBytes role2 (pushU32LE ByteArray.empty 1)
    req2 := appendBytes req2 attr16
    req2 := appendBytes req2 handle32
    let _ ← hostOp OP_STAGE_INTRINSIC req2
    pure id16
  else if mode == 2 then
    throw (IO.userError "intentional rollback after staging")
  else
    pure id16

-- ============================================================================
-- Typed Zero-JSON MCP Faculty Helpers (Opcodes 7..=16, Portable 4.15 & 4.37)
-- ============================================================================

def nibbleToHexChar (n : Nat) : Char :=
  if n < 10 then Char.ofNat ('0'.toNat + n)
  else Char.ofNat ('a'.toNat + (n - 10))

def charsToStr (cs : List Char) : String :=
  cs.foldl (fun acc c => acc.push c) ""

def bytesToHex (bs : ByteArray) : String := Id.run do
  let mut out := ""
  for i in [0:bs.size] do
    let b := (bs.get! i).toNat
    out := out.push (nibbleToHexChar (b / 16))
    out := out.push (nibbleToHexChar (b % 16))
  pure out

def trimStr (s : String) : String :=
  let isWs (c : Char) := c == ' ' || c == '\t' || c == '\n' || c == '\r'
  let dropped := s.toList.dropWhile isWs
  let rev := dropped.reverse.dropWhile isWs
  charsToStr rev.reverse

def toLowerStr (s : String) : String :=
  charsToStr (s.toList.map fun c =>
    if 'A' ≤ c && c ≤ 'Z' then Char.ofNat (c.toNat + 32) else c)

/-- Decode big-endian signed 128-bit TAI nanosecond lower bound from a 32-byte `NsTAIInterval`. -/
def taiLowerNs (raw32 : ByteArray) : Int := Id.run do
  if raw32.size < 16 then
    return 0
  let mut acc : Nat := 0
  for i in [0:16] do
    acc := acc * 256 + (raw32.get! i).toNat
  let signBit : Nat := Nat.pow 2 127
  if acc ≥ signBit then
    (acc : Int) - ((Nat.pow 2 128 : Nat) : Int)
  else
    (acc : Int)

def getUtf8Blob? (handle32 : ByteArray) : IO (Option String) := do
  try
    let bs ← hostOp OP_GET_BLOB handle32
    pure (String.fromUTF8? bs)
  catch _ =>
    pure none

def putUtf8Blob (text : String) : IO ByteArray :=
  hostOp OP_PUT_BLOB text.toUTF8

def nowTaiInterval : IO ByteArray :=
  hostOp OP_NOW_TAI ByteArray.empty

def freshId16 : IO ByteArray :=
  hostOp OP_FRESH_ID ByteArray.empty

def isRolePresent (role16 : ByteArray) : IO Bool := do
  let resp ← hostOp OP_ROLE_PRESENT role16
  pure (resp.size > 0 && resp.get! 0 != 0)

def roleCollectionHex? (role16 : ByteArray) : IO (Option String) := do
  let resp ← hostOp OP_ROLE_COLLECTION role16
  if resp.size == 32 then
    pure (some (bytesToHex resp))
  else
    pure none

def emitHostNote (note : String) : IO Unit := do
  let _ ← hostOp OP_EMIT_NOTE note.toUTF8
  pure ()

def stageIntrinsicEntity (role16 : ByteArray) (rows : List (ByteArray × ByteArray)) : IO ByteArray := do
  let mut req := appendBytes role16 (pushU32LE ByteArray.empty rows.length)
  for (attr16, val32) in rows do
    req := appendBytes (appendBytes req attr16) val32
  hostOp OP_STAGE_INTRINSIC req

def stageRootedFacts (role16 entity16 : ByteArray) (rows : List (ByteArray × ByteArray)) : IO Unit := do
  let mut req := appendBytes (appendBytes role16 entity16) (pushU32LE ByteArray.empty rows.length)
  for (attr16, val32) in rows do
    req := appendBytes (appendBytes req attr16) val32
  let _ ← hostOp OP_STAGE_ROOTED req
  pure ()

def argStr? (key : String) : IO (Option String) := do
  let resp ← hostOp OP_ARG_GET key.toUTF8
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 2 then
    let payload := sliceBytes resp 1 (resp.size - 1)
    match String.fromUTF8? payload with
    | some s => pure (some s)
    | none => throw (IO.userError s!"argument '{key}' is not valid UTF-8")
  else
    throw (IO.userError s!"argument '{key}' must be a string")

def argBool? (key : String) : IO (Option Bool) := do
  let resp ← hostOp OP_ARG_GET key.toUTF8
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 1 && resp.size >= 2 then
    pure (some (resp.get! 1 != 0))
  else
    throw (IO.userError s!"argument '{key}' must be a boolean")

def argStrList (key : String) : IO (List String) := do
  let resp ← hostOp OP_ARG_GET key.toUTF8
  if resp.size == 0 || resp.get! 0 == 0 then
    pure []
  else if resp.get! 0 == 3 && resp.size >= 5 then
    let cnt := readU32LE resp 1
    let mut off := 5
    let mut out : List String := []
    for _ in [0:cnt] do
      let slen := readU32LE resp off
      off := off + 4
      let payload := sliceBytes resp off slen
      off := off + slen
      match String.fromUTF8? payload with
      | some s => out := out ++ [s]
      | none => throw (IO.userError s!"argument '{key}' item is not valid UTF-8")
    pure out
  else
    throw (IO.userError s!"argument '{key}' must be an array of strings")

def argKeys : IO (List String) := do
  let resp ← hostOp OP_ARG_KEYS ByteArray.empty
  if resp.size < 4 then
    pure []
  else
    let cnt := readU32LE resp 0
    let mut off := 4
    let mut out : List String := []
    for _ in [0:cnt] do
      let slen := readU32LE resp off
      off := off + 4
      let payload := sliceBytes resp off slen
      off := off + slen
      match String.fromUTF8? payload with
      | some s => out := out ++ [s]
      | none => throw (IO.userError "argument key is not valid UTF-8")
    pure out

def checkAllowedArgs (allowed : List String) : IO Unit := do
  let keys ← argKeys
  for k in keys do
    if !allowed.any (· == k) then
      throw (IO.userError s!"unknown field `{k}`")

private def encodeArgPath (path : List String) : ByteArray := Id.run do
  let mut buf := pushU32LE ByteArray.empty path.length
  for seg in path do
    let bytes := seg.toUTF8
    buf := appendBytes (pushU32LE buf bytes.size) bytes
  pure buf

def argPathKeys? (path : List String) : IO (Option (List String)) := do
  let resp ← hostOp OP_ARG_KEYS_PATH (encodeArgPath path)
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 1 && resp.size >= 5 then
    let cnt := readU32LE resp 1
    let mut off := 5
    let mut out : List String := []
    for _ in [0:cnt] do
      let slen := readU32LE resp off
      off := off + 4
      let payload := sliceBytes resp off slen
      off := off + slen
      match String.fromUTF8? payload with
      | some s => out := out ++ [s]
      | none => throw (IO.userError "argument key is not valid UTF-8")
    pure (some out)
  else
    throw (IO.userError "malformed OP_ARG_KEYS_PATH response")

def checkAllowedPathArgs (path : List String) (allowed : List String) : IO Unit := do
  match ← argPathKeys? path with
  | none => pure ()
  | some keys =>
    for k in keys do
      if !allowed.any (· == k) then
        throw (IO.userError s!"unknown field `{k}`")

def argPathStr? (path : List String) : IO (Option String) := do
  let resp ← hostOp OP_ARG_GET_PATH (encodeArgPath path)
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 2 then
    let payload := sliceBytes resp 1 (resp.size - 1)
    match String.fromUTF8? payload with
    | some s => pure (some s)
    | none => throw (IO.userError s!"argument '{String.intercalate "." path}' is not valid UTF-8")
  else
    throw (IO.userError s!"argument '{String.intercalate "." path}' must be a string")

def argPathBool? (path : List String) : IO (Option Bool) := do
  let resp ← hostOp OP_ARG_GET_PATH (encodeArgPath path)
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 1 && resp.size >= 2 then
    pure (some (resp.get! 1 != 0))
  else
    throw (IO.userError s!"argument '{String.intercalate "." path}' must be a boolean")

def argPathInt? (path : List String) : IO (Option Int) := do
  let resp ← hostOp OP_ARG_GET_PATH (encodeArgPath path)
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
    throw (IO.userError s!"argument '{String.intercalate "." path}' must be an integer")

def argPathStrList? (path : List String) : IO (Option (List String)) := do
  let resp ← hostOp OP_ARG_GET_PATH (encodeArgPath path)
  if resp.size == 0 || resp.get! 0 == 0 then
    pure none
  else if resp.get! 0 == 3 && resp.size >= 5 then
    let cnt := readU32LE resp 1
    let mut off := 5
    let mut out : List String := []
    for _ in [0:cnt] do
      let slen := readU32LE resp off
      off := off + 4
      let payload := sliceBytes resp off slen
      off := off + slen
      match String.fromUTF8? payload with
      | some s => out := out ++ [s]
      | none => throw (IO.userError s!"argument '{String.intercalate "." path}' item is not valid UTF-8")
    pure (some out)
  else
    throw (IO.userError s!"argument '{String.intercalate "." path}' must be an array of strings")

/-- True iff `raw32` is a 32-byte `GenId` (upper 16 bytes all zero, lower 16 non-zero). -/
def decodeGenId16? (raw32 : ByteArray) : Option ByteArray := Id.run do
  if raw32.size != 32 then
    return none
  for i in [0:16] do
    if raw32.get! i != 0 then
      return none
  let mut anyNonZero := false
  for i in [16:32] do
    if raw32.get! i != 0 then
      anyNonZero := true
  if anyNonZero then
    return some (sliceBytes raw32 16 16)
  else
    return none

def encodeBool32 (flag : Bool) : ByteArray := Id.run do
  let fill : UInt8 := if flag then 0xFF else 0x00
  let mut out := newBuffer 32
  for _ in [0:32] do
    out := out.push fill
  pure out

def decodeBool32? (raw32 : ByteArray) : Option Bool := Id.run do
  if raw32.size != 32 then
    return none
  let mut allZero := true
  let mut allFF := true
  for i in [0:32] do
    let b := raw32.get! i
    if b != 0x00 then allZero := false
    if b != 0xFF then allFF := false
  if allZero then return some false
  if allFF then return some true
  return none

/-- Unsigned 16-byte big-endian comparison (`raw[aOff..aOff+16] <= raw[bOff..bOff+16]`). -/
private def slice16Le (raw : ByteArray) (aOff bOff : Nat) : Bool := Id.run do
  for i in [0:16] do
    let a := (raw.get! (aOff + i)).toNat
    let b := (raw.get! (bOff + i)).toNat
    if a < b then return true
    if a > b then return false
  return true

/-- Check whether `raw32` is a valid `NsTAIInterval` (`lower <= upper` in offset-BE). -/
def isValidTaiInterval32 (raw32 : ByteArray) : Bool :=
  raw32.size == 32 && slice16Le raw32 0 16

/-- Check whether `raw32` is a point `NsTAIInterval` (`lower == upper`). -/
def isPointTaiInterval32 (raw32 : ByteArray) : Bool := Id.run do
  if raw32.size != 32 then
    return false
  for i in [0:16] do
    if raw32.get! i != raw32.get! (16 + i) then
      return false
  return true

/-- Decode offset-BE signed 128-bit TAI nanoseconds from `raw32[0..16]` (`NsTAIInterval` lower bound). -/
def taiOrderedLowerNs (raw32 : ByteArray) : Int := Id.run do
  if raw32.size < 16 then
    return 0
  let mut acc : Nat := 0
  for i in [0:16] do
    acc := acc * 256 + (raw32.get! i).toNat
  (acc : Int) - ((Nat.pow 2 127 : Nat) : Int)

private def padZeroNat (width n : Nat) : String :=
  let s := toString n
  if s.length >= width then s
  else charsToStr (List.replicate (width - s.length) '0') ++ s

private def civilFromUnixDays (z0 : Int) : Int × Nat × Nat :=
  let z := z0 + 719468
  let era := Int.ediv z 146097
  let doe := (z - era * 146097).toNat
  let yoe := (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365
  let y := Int.ofNat yoe + era * 400
  let doy := doe - (365 * yoe + yoe / 4 - yoe / 100)
  let mp := (5 * doy + 2) / 153
  let d := doy - (153 * mp + 2) / 5 + 1
  let m := if mp < 10 then mp + 3 else mp - 9
  let year := if m <= 2 then y + 1 else y
  (year, m, d)

/-- Format TAI nanoseconds since 1900-01-01T00:00:00 TAI identically to `hifitime::Epoch` Display. -/
def formatTaiNanos (nanos : Int) : String :=
  let nsPerDay : Int := 86400000000000
  let days1900 := Int.ediv nanos nsPerDay
  let remNs := (Int.emod nanos nsPerDay).toNat
  let unixDays := days1900 - 25567
  let (year, month, day) := civilFromUnixDays unixDays
  let secs := remNs / 1000000000
  let subNs := remNs % 1000000000
  let hour := secs / 3600
  let minute := (secs % 3600) / 60
  let second := secs % 60
  let yearStr :=
    if year < 0 then "-" ++ padZeroNat 4 (-year).toNat
    else padZeroNat 4 year.toNat
  let fracStr :=
    if subNs == 0 then ""
    else "." ++ padZeroNat 9 subNs
  s!"{yearStr}-{padZeroNat 2 month}-{padZeroNat 2 day}T{padZeroNat 2 hour}:{padZeroNat 2 minute}:{padZeroNat 2 second}{fracStr} TAI"

def formatTaiInterval32? (raw32 : ByteArray) : Option String :=
  if isValidTaiInterval32 raw32 then
    some (formatTaiNanos (taiOrderedLowerNs raw32))
  else
    none

end AtreidesHost
