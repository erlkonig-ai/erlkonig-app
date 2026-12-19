import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Full Zero-JSON `Patience` (1/1) & `Reason` (1/1) Faculties (ABI v2 `HostBytes`)

Migrates BOTH complete faculties on the shared `COGNITION_ROLE` collection
directly onto ABI v2 (`HostBytes`):
- `patience_extend` (`erlkonig_patience_v2_extend`): publishes an intrinsic
  timeout-extension event (`KIND_TIMEOUT_EXTENSION_ID`, `about_request`,
  `worker`, `U256BE` `timeout_ms`, `requested_at`).
- `reason_record` (`erlkonig_reason_v2_record`): publishes an intrinsic
  reasoning note (and optional separate intended-action event when
  `command_text` is provided, never executing the command).

Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
-/

namespace CognitionEventsV2

-- ============================================================================
-- Role, Kinds, and Schema Attribute IDs (16 bytes each)
-- ============================================================================

def COGNITION_ROLE : ByteArray := idBytes "1cdb716a21ee56231cb454ef85be93d3"

def KIND_TIMEOUT_EXTENSION_ID : ByteArray := idBytes "75bc66a1c39131b9a0975613ac9b59fd"
def KIND_REASON_ID            : ByteArray := idBytes "9d43bb36d8b4a6275caf38a1d5dacf36"

def ATTR_META_TAG        : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_META_CREATED_AT : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"

def ATTR_PATIENCE_ABOUT_REQUEST : ByteArray := idBytes "c4c3870642cab5f55e7e575b1a62e640"
def ATTR_PATIENCE_WORKER        : ByteArray := idBytes "442a275abc6834231fc65a4b89773ecd"
def ATTR_PATIENCE_TIMEOUT_MS    : ByteArray := idBytes "7fff32386ebb2ae92094b7d88de2743d"
def ATTR_PATIENCE_REQUESTED_AT  : ByteArray := idBytes "d8910a14b31096df94de9e807b87645f"

def ATTR_REASON_TEXT         : ByteArray := idBytes "b10329d5d1087d15a3daff7a7cc50696"
def ATTR_REASON_ABOUT_TURN   : ByteArray := idBytes "e6b1c728f1ae9f46cab4dbb60d1a9528"
def ATTR_REASON_WORKER       : ByteArray := idBytes "721ded6da776f2cf4fb91c54d9f82358"
def ATTR_REASON_COMMAND_TEXT : ByteArray := idBytes "514f4fe9f560fb155450462c8cf50749"

-- ============================================================================
-- Pure Encoders, Validators, Core Row Builders, and Kernel-Checked Proofs
-- ============================================================================

def isAsciiHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

def parseExactNonZeroHexId (raw : String) : Option String :=
  let norm := toLowerStr (trimStr raw)
  if norm.length == 32 && norm.toList.all isAsciiHexChar &&
     norm != "00000000000000000000000000000000" then
    some norm
  else
    none

def u64ToBEBytes8 (n : Nat) : List UInt8 :=
  [ UInt8.ofNat ((n / 72057594037927936) % 256)
  , UInt8.ofNat ((n / 281474976710656) % 256)
  , UInt8.ofNat ((n / 1099511627776) % 256)
  , UInt8.ofNat ((n / 4294967296) % 256)
  , UInt8.ofNat ((n / 16777216) % 256)
  , UInt8.ofNat ((n / 65536) % 256)
  , UInt8.ofNat ((n / 256) % 256)
  , UInt8.ofNat (n % 256) ]

def beBytesToNat : List UInt8 → Nat
  | [] => 0
  | b :: rest =>
    let rec go (acc : Nat) : List UInt8 → Nat
      | [] => acc
      | x :: xs => go (acc * 256 + x.toNat) xs
    go b.toNat rest

/-- Encode a `Nat` (unsigned 64-bit) as 32-byte big-endian `U256BE`. -/
def encodeU256BE (n : Nat) : ByteArray := Id.run do
  let mut out := newBuffer 32
  for _ in [0:24] do
    out := out.push 0
  for b in u64ToBEBytes8 n do
    out := out.push b
  pure out

def timeoutExtensionCoreRows (requestHex workerHex : String) (timeoutMs : Nat)
    (requestedAt32 : ByteArray) : List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_TIMEOUT_EXTENSION_ID)
  , (ATTR_PATIENCE_ABOUT_REQUEST, genId32 (idBytes requestHex))
  , (ATTR_PATIENCE_WORKER, genId32 (idBytes workerHex))
  , (ATTR_PATIENCE_TIMEOUT_MS, encodeU256BE timeoutMs)
  , (ATTR_PATIENCE_REQUESTED_AT, requestedAt32) ]

def reasonCoreRows (textH created32 : ByteArray)
    (turnHexOpt workerHexOpt : Option String)
    (commandHOpt : Option ByteArray) : List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_REASON_ID)
  , (ATTR_REASON_TEXT, textH)
  , (ATTR_META_CREATED_AT, created32) ] ++
  (match turnHexOpt with | some t => [(ATTR_REASON_ABOUT_TURN, genId32 (idBytes t))] | none => []) ++
  (match workerHexOpt with | some w => [(ATTR_REASON_WORKER, genId32 (idBytes w))] | none => []) ++
  (match commandHOpt with | some c => [(ATTR_REASON_COMMAND_TEXT, c)] | none => [])

def validateDurationMs (n : Int) : Except String Nat :=
  if n ≤ 0 then .error "duration_ms must be greater than zero"
  else .ok n.toNat

-- ============================================================================
-- Kernel-Checked Theorems (Zero `sorry`, Portable Lean 4.15 & 4.37)
-- ============================================================================

theorem validateDurationMs_zero :
    validateDurationMs 0 = .error "duration_ms must be greater than zero" := rfl

theorem validateDurationMs_neg (n : Nat) :
    validateDurationMs (Int.negSucc n) = .error "duration_ms must be greater than zero" := by
  simp [validateDurationMs, Int.negSucc_le_zero]

theorem validateDurationMs_pos (n : Nat) :
    validateDurationMs (Int.ofNat (n + 1)) = .ok (n + 1) := by
  simp [validateDurationMs] <;> omega

theorem timeoutExtensionCoreRows_length (req wrk : String) (ms : Nat) (at32 : ByteArray) :
    (timeoutExtensionCoreRows req wrk ms at32).length = 5 := rfl

theorem reasonCoreRows_base_length (textH created32 : ByteArray) :
    (reasonCoreRows textH created32 none none none).length = 3 := rfl

theorem reasonCoreRows_full_length (textH created32 cmdH : ByteArray) (turn wrk : String) :
    (reasonCoreRows textH created32 (some turn) (some wrk) (some cmdH)).length = 6 := rfl

theorem u64ToBEBytes8_length (n : Nat) :
    (u64ToBEBytes8 n).length = 8 := rfl

theorem u64ToBEBytes8_roundtrip_90000 :
    beBytesToNat (u64ToBEBytes8 90000) = 90000 := by
  decide

theorem parseExactNonZeroHexId_zeros_rejected :
    parseExactNonZeroHexId "00000000000000000000000000000000" = none := by
  decide

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) Tools: `patience_extend` & `reason_record`
-- ============================================================================

private def requireCognitionRole : IO Unit := do
  if !(← isRolePresent COGNITION_ROLE) then
    throw (IO.userError "workspace collection role \"cognition\" is unconfigured")

@[export erlkonig_patience_v2_extend]
def patienceV2Extend (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["turn_id", "worker_id", "duration_ms"]
  requireCognitionRole
  let rawTurn ← match ← argStr? "turn_id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `turn_id`")
  let rawWorker ← match ← argStr? "worker_id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `worker_id`")
  let rawDur ← match ← argPathInt? ["duration_ms"] with
    | some n => pure n
    | none => throw (IO.userError "missing required integer field `duration_ms`")
  let durationMs ← match validateDurationMs rawDur with
    | .ok v => pure v
    | .error e => throw (IO.userError e)
  let turnHex ← match parseExactNonZeroHexId rawTurn with
    | some h => pure h
    | none => throw (IO.userError "invalid turn id")
  let workerHex ← match parseExactNonZeroHexId rawWorker with
    | some h => pure h
    | none => throw (IO.userError "invalid worker id")
  let now32 ← nowTaiInterval
  let rows := timeoutExtensionCoreRows turnHex workerHex durationMs now32
  let eventId16 ← stageIntrinsicEntity COGNITION_ROLE rows
  pure s!"[{bytesToHex eventId16}] timeout extended by {durationMs} ms\n".toUTF8

@[export erlkonig_reason_v2_record]
def reasonV2Record (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["text", "turn_id", "worker_id", "command_text"]
  requireCognitionRole
  let text ← match ← argStr? "text" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `text`")
  if (trimStr text).isEmpty then
    throw (IO.userError "reason text is empty")
  let turnOpt ← match ← argStr? "turn_id" with
    | none => pure none
    | some raw =>
      match parseExactNonZeroHexId raw with
      | some h => pure (some h)
      | none => throw (IO.userError "invalid turn id")
  let workerOpt ← match ← argStr? "worker_id" with
    | none => pure none
    | some raw =>
      match parseExactNonZeroHexId raw with
      | some h => pure (some h)
      | none => throw (IO.userError "invalid worker id")
  let cmdOpt ← argStr? "command_text"
  if let some cmd := cmdOpt then
    if (trimStr cmd).isEmpty then
      throw (IO.userError "command text is empty")
  let now32 ← nowTaiInterval
  let textH ← putUtf8Blob text
  let reasonRows := reasonCoreRows textH now32 turnOpt workerOpt none
  let reasonId16 ← stageIntrinsicEntity COGNITION_ROLE reasonRows
  match cmdOpt with
  | none =>
    pure s!"reason_id: {bytesToHex reasonId16}\n".toUTF8
  | some cmd =>
    let cmdH ← putUtf8Blob cmd
    let actionRows := reasonCoreRows cmdH now32 turnOpt workerOpt (some cmdH)
    let actionId16 ← stageIntrinsicEntity COGNITION_ROLE actionRows
    pure s!"reason_id: {bytesToHex reasonId16}\nreason_action_id: {bytesToHex actionId16}\n".toUTF8

end CognitionEventsV2
