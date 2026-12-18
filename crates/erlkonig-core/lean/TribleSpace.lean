import Lean.Data.Json

open Lean

/-!
# TribleSpace Lean 4 Prelude

Domain-agnostic substrate helpers shared by workspace-loaded Lean 4 faculties
(`Goals`, `Decisions`, `Habits`, and user-defined domain faculties):

- Standard `triblespace::core::metadata` attribute IDs & encoding constants
- `Trible`, pure sorting/dedup, and `maximalHeads` predecessor-DAG helpers (with proofs)
- Portable ASCII/string/hex, `GenId`, `Bool`, and `NsTAIInterval` codecs
- Exact TAI nanosecond -> Gregorian calendar formatting (`hifitime::Epoch` parity + proofs)
- Unique hex prefix resolution (`resolveIdPrefix` + proof)
- Host request-envelope parsing (`roles`, `now_tai_interval`, `fresh_ids`) & commit response builders
- Pure Lean 4 multi-chunk BLAKE3 (`blake3Hex`) for content-addressed payloads
- Standard optional `Relations` persona & `@mention` resolution helpers
-/

namespace TribleSpace

-- ============================================================================
-- Standard TribleSpace Metadata Attributes & Encoding Constants
-- ============================================================================

def ATTR_TAG : String := "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_CREATED_AT : String := "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_FINISHED_AT : String := "9b06aa4060ef9928a923fc7e6a6b6438"
def ATTR_SUPERSEDES : String := "ea5308c6296520a185de4e5019f779fb"
def ATTR_NAME : String := "7fb28c0b48e1924687857310ee230414"
def ATTR_DESCRIPTION : String := "ae94660a55d2ee3c428d2bb299e02ec3"

def ZEROS32 : String := "00000000000000000000000000000000"
/-- Offset big-endian encoding of `0i128` in `NsTAIInterval` (`0 ^ SIGN_BIT`). -/
def TAI_ZERO : String := "80000000000000000000000000000000"
def BOOL_TRUE_HEX : String := "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
def BOOL_FALSE_HEX : String := "0000000000000000000000000000000000000000000000000000000000000000"

-- ============================================================================
-- Core Trible Type, Pure Sorting, Dedup & Predecessor-DAG Heads
-- ============================================================================

structure Trible where
  e : String
  a : String
  v : String
  deriving BEq, Repr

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

def dedupSorted {α : Type} [BEq α] : List α → List α
  | [] => []
  | [x] => [x]
  | x :: y :: rest =>
    if x == y then dedupSorted (y :: rest) else x :: dedupSorted (y :: rest)

def sortDedupStrings (xs : List String) : List String :=
  dedupSorted (sortBy (fun a b => decide (a <= b)) xs)

-- ============================================================================
-- Portable String, Character & Hex Utilities (Lean 4.15 & 4.37 Compatible)
-- ============================================================================

def charsToString (cs : List Char) : String :=
  cs.foldl String.push ""

def takeStr (s : String) (n : Nat) : String :=
  charsToString (s.toList.take n)

def dropStr (s : String) (n : Nat) : String :=
  charsToString (s.toList.drop n)

def trimStr (s : String) : String :=
  let cs := s.toList.dropWhile Char.isWhitespace
  charsToString (cs.reverse.dropWhile Char.isWhitespace).reverse

def startsWithStr (s pfx : String) : Bool :=
  takeStr s pfx.length == pfx

def stripPrefixOpt (s pfx : String) : Option String :=
  if startsWithStr s pfx then some (dropStr s pfx.length) else none

def lowerAsciiChar (c : Char) : Char :=
  if c >= 'A' && c <= 'Z' then Char.ofNat (c.toNat + 32) else c

def toLowerAscii (s : String) : String :=
  charsToString (s.toList.map lowerAsciiChar)

def lookupKey (s : String) : String :=
  toLowerAscii (trimStr s)

def hasNul (s : String) : Bool :=
  s.any (fun c => c.toNat == 0)

def isHexChar (c : Char) : Bool :=
  (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')

def hexDigitVal (c : Char) : Nat :=
  if c >= '0' && c <= '9' then c.toNat - '0'.toNat
  else if c >= 'a' && c <= 'f' then 10 + (c.toNat - 'a'.toNat)
  else if c >= 'A' && c <= 'F' then 10 + (c.toNat - 'A'.toNat)
  else 0

def parseHexNat (s : String) : Nat :=
  s.toList.foldl (fun acc c => acc * 16 + hexDigitVal c) 0

def padZero (width : Nat) (n : Nat) : String :=
  let s := toString n
  if s.length >= width then s
  else charsToString (List.replicate (width - s.length) '0') ++ s

def padRight (s : String) (width : Nat) : String :=
  let len := s.toList.length
  if len >= width then s
  else s ++ charsToString (List.replicate (width - len) ' ')

def isAsciiAlnum (c : Char) : Bool :=
  (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')

def isAsciiAlnumOrUnderscore (c : Char) : Bool :=
  isAsciiAlnum c || c == '_'

def isWordAlnum (c : Char) : Bool :=
  isAsciiAlnum c || c.toNat >= 128

def splitAtChar (c : Char) (cs : List Char) : Option (List Char × List Char) :=
  let rec go (acc : List Char) : List Char → Option (List Char × List Char)
    | [] => none
    | x :: xs =>
      if x == c then some (acc.reverse, xs)
      else go (x :: acc) xs
  go [] cs

-- ============================================================================
-- Inline Value Codecs (`GenId`, `Bool`, `NsTAIInterval`) & Blob Lookup
-- ============================================================================

/-- Decode a 64-hex `GenId` value (16 leading zero bytes + 16 non-zero ID bytes). -/
def decodeGenId (v : String) : Option String :=
  if v.length == 64 then
    let hi := takeStr v 32
    let lo := dropStr v 32
    if hi == ZEROS32 && lo != ZEROS32 then some lo else none
  else
    none

def encodeGenId (idHex32 : String) : String :=
  ZEROS32 ++ toLowerAscii idHex32

theorem decodeGenId_encodeGenId_example :
    decodeGenId (encodeGenId ATTR_TAG) = some ATTR_TAG := by decide

def decodeBoolHex (v : String) : Option Bool :=
  if v == BOOL_TRUE_HEX then some true
  else if v == BOOL_FALSE_HEX then some false
  else none

def encodeBoolHex (flag : Bool) : String :=
  if flag then BOOL_TRUE_HEX else BOOL_FALSE_HEX

/-- Decode a 64-hex `NsTAIInterval` value, returning its 32-hex offset-BE lower bound iff valid (`lower <= upper`). -/
def decodeIntervalLower (v : String) : Option String :=
  if v.length == 64 then
    let lo := takeStr v 32
    let hi := dropStr v 32
    if decide (lo <= hi) then some lo else none
  else
    none

def isPointInterval (v : String) : Bool :=
  v.length == 64 && takeStr v 32 == dropStr v 32

def lookupBlob (blobs : List (String × String)) (h : String) : Option String :=
  match blobs.find? (fun p => p.1 == h) with
  | some p => some p.2
  | none => none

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

def maximalHeads (ids : List String) (tribles : List Trible) : List String :=
  let superseded := sortDedupStrings <| tribles.filterMap fun t =>
    if ids.any (· == t.e) && t.a == ATTR_SUPERSEDES then decodeGenId t.v else none
  ids.filter fun id => !superseded.any (· == id)

theorem maximalHeads_subset (ids : List String) (tribles : List Trible) (id : String) :
    id ∈ maximalHeads ids tribles → id ∈ ids := by
  unfold maximalHeads
  intro h
  exact (List.mem_filter.mp h).1

/-- Check if any node in `starts` reaches `target` in directed graph `edges` (bounded fuel). -/
def reachesFrom (edges : List (String × String)) (starts : List String) (target : String) : Bool :=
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

-- ============================================================================
-- TAI Nanosecond Clock & Proleptic Gregorian Calendar (`hifitime::Epoch` parity)
-- ============================================================================

def NS_PER_SEC : Int := 1000000000
def NS_PER_MIN : Int := 60000000000
def NS_PER_HOUR : Int := 3600000000000
def NS_PER_DAY : Int := 86400000000000
def DAYS_1900_TO_1970 : Int := 25567
def SIGN_BIT_128 : Int := Int.ofNat (2 ^ 127)

def decodeOrderedBeI128 (hex32 : String) : Int :=
  Int.ofNat (parseHexNat hex32) - SIGN_BIT_128

/-- Proleptic Gregorian civil date from days since 1970-01-01 (Howard Hinnant's algorithm). -/
def civilFromUnixDays (z0 : Int) : Int × Nat × Nat :=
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

/-- Format TAI nanoseconds since 1900-01-01T00:00:00 TAI identically to `hifitime::Epoch`'s TAI Display. -/
def formatTaiNanos (nanos : Int) : String :=
  let days1900 := Int.ediv nanos NS_PER_DAY
  let remNs := (Int.emod nanos NS_PER_DAY).toNat
  let unixDays := days1900 - DAYS_1900_TO_1970
  let (year, month, day) := civilFromUnixDays unixDays
  let secs := remNs / 1000000000
  let subNs := remNs % 1000000000
  let hour := secs / 3600
  let minute := (secs % 3600) / 60
  let second := secs % 60
  let yearStr :=
    if year < 0 then "-" ++ padZero 4 (-year).toNat
    else padZero 4 year.toNat
  let fracStr :=
    if subNs == 0 then ""
    else "." ++ padZero 9 subNs
  s!"{yearStr}-{padZero 2 month}-{padZero 2 day}T{padZero 2 hour}:{padZero 2 minute}:{padZero 2 second}{fracStr} TAI"

theorem formatTaiNanos_1900 :
    formatTaiNanos 0 = "1900-01-01T00:00:00 TAI" := by decide

theorem formatTaiNanos_1970 :
    formatTaiNanos (25567 * 86400000000000) = "1970-01-01T00:00:00 TAI" := by decide

theorem formatTaiNanos_2026_frac :
    formatTaiNanos ((25567 + 20805) * 86400000000000 + 123456789) =
      "2026-12-18T00:00:00.123456789 TAI" := by decide

def formatIntervalValue (v : String) : Option String :=
  match decodeIntervalLower v with
  | none => none
  | some lo => some (formatTaiNanos (decodeOrderedBeI128 lo))

def intervalSeconds (v : String) : Option Int :=
  match decodeIntervalLower v with
  | none => none
  | some lo =>
    let ns := decodeOrderedBeI128 lo
    some (Int.tdiv ns NS_PER_SEC)

-- ============================================================================
-- Entity ID Prefix Resolution
-- ============================================================================

/-- Resolve an entity ID or unique hex prefix against `candidates`, matching `faculties::resolve_id_prefix`. -/
def resolveIdPrefix (input : String) (candidates : List String) : Except String String :=
  let trimmed := (trimStr input).toLower
  if trimmed.isEmpty then
    .error "empty id"
  else if trimmed.length == 32 then
    if trimmed.toList.all isHexChar && trimmed != ZEROS32 then
      .ok trimmed
    else
      .error s!"invalid id '{trimmed}'"
  else
    let hits := sortDedupStrings (candidates.filter fun id => startsWithStr id trimmed)
    match hits with
    | [] => .error s!"no id starts with '{trimmed}'"
    | [single] => .ok single
    | many => .error s!"{many.length} matches for prefix '{trimmed}'; provide a longer prefix"

theorem startsWith_filter_mem (pfx : String) :
    ∀ (xs : List String) (id : String),
      id ∈ xs.filter (fun c => startsWithStr c pfx) →
      id ∈ xs ∧ startsWithStr id pfx = true
  | [], _, h => by cases h
  | x :: xs, id, h => by
    simp only [List.filter] at h
    cases hp : startsWithStr x pfx with
    | false =>
      rw [hp] at h
      have ⟨hmem, hst⟩ := startsWith_filter_mem pfx xs id h
      exact ⟨List.mem_cons_of_mem x hmem, hst⟩
    | true =>
      rw [hp] at h
      cases h with
      | head => exact ⟨List.mem_cons_self .., hp⟩
      | tail _ htail =>
        have ⟨hmem, hst⟩ := startsWith_filter_mem pfx xs id htail
        exact ⟨List.mem_cons_of_mem x hmem, hst⟩

-- ============================================================================
-- Host Envelope JSON Parsing & Commit Response Builders
-- ============================================================================

def jsonObjToList (j : Json) : Except String (List (String × Json)) :=
  match j with
  | .obj m =>
    .ok (by first
      | exact m.toList
      | exact m.revFold (fun acc k v => (k, v) :: acc) [])
  | _ => .error "expected JSON object"

def checkAllowedKeys (obj : Json) (allowed : List String) : Except String Unit := do
  let entries ← jsonObjToList obj
  for (k, _) in entries do
    if !allowed.any (· == k) then
      throw s!"unknown field `{k}`"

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

def parseStringListField (obj : Json) (key : String) : Except String (List String) :=
  match obj.getObjVal? key with
  | .error _ => .ok []
  | .ok (.arr arr) =>
    arr.toList.mapM fun item =>
      match item.getStr? with
      | .ok s => .ok s
      | .error e => .error s!"field '{key}' items must be strings: {e}"
  | .ok _ => .error s!"field '{key}' must be an array"

def parseOptBoolField (obj : Json) (field : String) : Except String Bool :=
  match obj.getObjVal? field with
  | .error _ => pure false
  | .ok .null => pure false
  | .ok (.bool b) => pure b
  | .ok _ => throw s!"expected boolean for `{field}`"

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

def getNowTaiInterval (env : Json) : Except String String := do
  match env.getObjVal? "now_tai_interval" with
  | .ok (.str s) =>
    if s.length == 64 && s.toList.all isHexChar then pure s.toLower
    else throw s!"invalid now_tai_interval '{s}'"
  | _ => throw "missing host `now_tai_interval` in Lean faculty envelope"

def getFreshId (env : Json) (idx : Nat) : Except String String := do
  match env.getObjVal? "fresh_ids" with
  | .ok (.arr arr) =>
    match arr.toList.drop idx with
    | (.str s) :: _ =>
      let norm := toLowerAscii (trimStr s)
      if norm.length == 32 && norm.toList.all isHexChar && norm != ZEROS32 then pure norm
      else throw s!"invalid host fresh_id '{s}'"
    | _ => throw s!"missing host fresh_ids[{idx}] in Lean faculty envelope"
  | _ => throw "missing host `fresh_ids` in Lean faculty envelope"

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

def mkRoleCommit (roleHex : String) (entities : List Json) : Json :=
  Json.mkObj [
    ("role", Json.str roleHex),
    ("entities", Json.arr entities.toArray)
  ]

def outputId (name : String) : Json := Json.mkObj [("alias", Json.str name)]

def okEnvelope (text : String) (notes : List String := []) : String :=
  let j := Json.mkObj [
    ("erlkonig_result", Json.bool true),
    ("text", Json.str text),
    ("notes", Json.arr (notes.map Json.str).toArray)
  ]
  j.compress

def okCommitEnvelope (text : Json) (commits : List Json) (notes : List String := []) : String :=
  let j := Json.mkObj [
    ("erlkonig_result", Json.bool true),
    ("text", text),
    ("notes", Json.arr (notes.map Json.str).toArray),
    ("commits", Json.arr commits.toArray)
  ]
  j.compress

def errEnvelope (msg : String) : String :=
  let j := Json.mkObj [
    ("erlkonig_result", Json.bool true),
    ("error", Json.str msg)
  ]
  j.compress

-- ============================================================================
-- Pure Lean 4 Multi-Chunk BLAKE3 (Content-Addressed Payload Digests)
-- ============================================================================

private def B3_IV : Array UInt32 := #[
  0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
  0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19
]

private def B3_MSG_PERM : Array Nat := #[2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]

private def rotr32 (x : UInt32) (n : UInt32) : UInt32 :=
  (x >>> n) ||| (x <<< (32 - n))

private def b3G (st : Array UInt32) (a b c d : Nat) (mx my : UInt32) : Array UInt32 :=
  let sa := st.getD a 0
  let sb := st.getD b 0
  let sc := st.getD c 0
  let sd := st.getD d 0
  let sa := sa + sb + mx
  let sd := rotr32 (sd ^^^ sa) 16
  let sc := sc + sd
  let sb := rotr32 (sb ^^^ sc) 12
  let sa := sa + sb + my
  let sd := rotr32 (sd ^^^ sa) 8
  let sc := sc + sd
  let sb := rotr32 (sb ^^^ sc) 7
  (((st.set! a sa).set! b sb).set! c sc).set! d sd

private def b3Round (st : Array UInt32) (m : Array UInt32) : Array UInt32 :=
  let st := b3G st 0 4  8 12 (m.getD 0 0)  (m.getD 1 0)
  let st := b3G st 1 5  9 13 (m.getD 2 0)  (m.getD 3 0)
  let st := b3G st 2 6 10 14 (m.getD 4 0)  (m.getD 5 0)
  let st := b3G st 3 7 11 15 (m.getD 6 0)  (m.getD 7 0)
  let st := b3G st 0 5 10 15 (m.getD 8 0)  (m.getD 9 0)
  let st := b3G st 1 6 11 12 (m.getD 10 0) (m.getD 11 0)
  let st := b3G st 2 7  8 13 (m.getD 12 0) (m.getD 13 0)
  b3G st 3 4  9 14 (m.getD 14 0) (m.getD 15 0)

private def b3Permute (m : Array UInt32) : Array UInt32 :=
  B3_MSG_PERM.map fun idx => m.getD idx 0

private def b3Compress (cv : Array UInt32) (blockWords : Array UInt32) (counter : UInt64) (blockLen : UInt32) (flags : UInt32) : Array UInt32 :=
  let init : Array UInt32 := #[
    cv.getD 0 0, cv.getD 1 0, cv.getD 2 0, cv.getD 3 0,
    cv.getD 4 0, cv.getD 5 0, cv.getD 6 0, cv.getD 7 0,
    B3_IV.getD 0 0, B3_IV.getD 1 0, B3_IV.getD 2 0, B3_IV.getD 3 0,
    counter.toUInt32, (counter >>> 32).toUInt32, blockLen, flags
  ]
  let st0 := b3Round init blockWords
  let m1 := b3Permute blockWords
  let st1 := b3Round st0 m1
  let m2 := b3Permute m1
  let st2 := b3Round st1 m2
  let m3 := b3Permute m2
  let st3 := b3Round st2 m3
  let m4 := b3Permute m3
  let st4 := b3Round st3 m4
  let m5 := b3Permute m4
  let st5 := b3Round st4 m5
  let m6 := b3Permute m5
  let st6 := b3Round st5 m6
  Id.run do
    let mut out := st6
    for i in [0:8] do
      let lo := out.getD i 0
      let hi := out.getD (i + 8) 0
      out := out.set! i (lo ^^^ hi)
      out := out.set! (i + 8) (hi ^^^ cv.getD i 0)
    pure out

private def b3First8 (st : Array UInt32) : Array UInt32 :=
  #[st.getD 0 0, st.getD 1 0, st.getD 2 0, st.getD 3 0,
    st.getD 4 0, st.getD 5 0, st.getD 6 0, st.getD 7 0]

private def b3LoadWords (bytes : ByteArray) (offset len : Nat) : Array UInt32 := Id.run do
  let mut words : Array UInt32 := #[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
  for w in [0:16] do
    let base := w * 4
    let b0 : UInt32 := if base < len then (bytes.get! (offset + base)).toUInt32 else 0
    let b1 : UInt32 := if base + 1 < len then (bytes.get! (offset + base + 1)).toUInt32 else 0
    let b2 : UInt32 := if base + 2 < len then (bytes.get! (offset + base + 2)).toUInt32 else 0
    let b3 : UInt32 := if base + 3 < len then (bytes.get! (offset + base + 3)).toUInt32 else 0
    words := words.set! w (b0 ||| (b1 <<< 8) ||| (b2 <<< 16) ||| (b3 <<< 24))
  pure words

private def b3Chunk (bytes : ByteArray) (chunkOffset chunkLen : Nat) (chunkCounter : UInt64) (isRoot : Bool) : Array UInt32 := Id.run do
  let mut cv := B3_IV
  let numBlocks := if chunkLen == 0 then 1 else (chunkLen + 63) / 64
  for b in [0:numBlocks] do
    let off := chunkOffset + b * 64
    let rem := if chunkLen > b * 64 then chunkLen - b * 64 else 0
    let blen := if rem > 64 then 64 else rem
    let words := b3LoadWords bytes off blen
    let mut fl : UInt32 := 0
    if b == 0 then fl := fl ||| 1           -- CHUNK_START
    if b + 1 == numBlocks then fl := fl ||| 2 -- CHUNK_END
    if isRoot && b + 1 == numBlocks then fl := fl ||| 8 -- ROOT
    let st := b3Compress cv words chunkCounter (UInt32.ofNat blen) fl
    cv := b3First8 st
  pure cv

private def b3ParentWords (left right : Array UInt32) : Array UInt32 :=
  #[left.getD 0 0, left.getD 1 0, left.getD 2 0, left.getD 3 0,
    left.getD 4 0, left.getD 5 0, left.getD 6 0, left.getD 7 0,
    right.getD 0 0, right.getD 1 0, right.getD 2 0, right.getD 3 0,
    right.getD 4 0, right.getD 5 0, right.getD 6 0, right.getD 7 0]

private def hexDigitChar (n : Nat) : Char :=
  match n with
  | 0 => '0' | 1 => '1' | 2 => '2' | 3 => '3'
  | 4 => '4' | 5 => '5' | 6 => '6' | 7 => '7'
  | 8 => '8' | 9 => '9' | 10 => 'a' | 11 => 'b'
  | 12 => 'c' | 13 => 'd' | 14 => 'e' | _ => 'f'

private def b3WordsToHex (words : Array UInt32) : String := Id.run do
  let mut cs : List Char := []
  for i in [0:8] do
    let w := words.getD i 0
    for shift in [0, 8, 16, 24] do
      let byte := ((w >>> UInt32.ofNat shift) &&& 0xff).toNat
      cs := cs ++ [hexDigitChar (byte / 16), hexDigitChar (byte % 16)]
  pure (charsToString cs)

def blake3Hex (bytes : ByteArray) : String := Id.run do
  let total := bytes.size
  if total <= 1024 then
    return b3WordsToHex (b3Chunk bytes 0 total 0 true)
  let numChunks := (total + 1023) / 1024
  let mut stack : List (Array UInt32) := []
  for c in [0:numChunks] do
    let off := c * 1024
    let len := if total - off > 1024 then 1024 else total - off
    let cv := b3Chunk bytes off len (UInt64.ofNat c) false
    let mut newCv := cv
    if c + 1 < numChunks then
      let mut totalChunks := c + 1
      while totalChunks % 2 == 0 do
        match stack with
        | prev :: rest =>
          stack := rest
          let st := b3Compress B3_IV (b3ParentWords prev newCv) 0 64 4 -- PARENT
          newCv := b3First8 st
          totalChunks := totalChunks / 2
        | [] => break
    stack := newCv :: stack
  match stack with
  | [] => b3WordsToHex B3_IV
  | [only] => b3WordsToHex only
  | top :: rest =>
    let mut cur := top
    let mut rem := rest
    while rem.length > 1 do
      match rem with
      | prev :: tail =>
        let st := b3Compress B3_IV (b3ParentWords prev cur) 0 64 4
        cur := b3First8 st
        rem := tail
      | [] => break
    match rem with
    | [last] =>
      let st := b3Compress B3_IV (b3ParentWords last cur) 0 64 (4 ||| 8) -- PARENT | ROOT
      b3WordsToHex (b3First8 st)
    | _ => b3WordsToHex cur

-- ============================================================================
-- Optional `Relations` Read-Only Persona & `@mention` Resolution Helpers
-- ============================================================================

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

def isMentionBodyChar (c : Char) : Bool :=
  isAsciiAlnum c || c == '_' || c == '.' || c == '-'

def isMentionTrailChar (c : Char) : Bool :=
  c == '_' || c == '.' || c == '-'

/-- Extract `@label` mention tokens in first-seen order, deduplicated by `lookupKey`. -/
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

/-- Resolve an active Relations persona selector (label, alias, prefix, or full 32-hex ID). -/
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

end TribleSpace
