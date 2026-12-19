import Atreides
import AtreidesHost
import Blake3
import TribleId

/-!
# Zero-JSON Lean 4 Feed Faculty (ABI v2: `HostBytes`, `b246c8b1`)

Implements both pure-pile read tools of the `Feed` faculty:
- `feed_coverage` (interval algebra, cutoff resolution, answered/items/nulls/gaps)
- `feed_show` (parent chain traversal, versions, TAI creation timestamps,
  sightings ordered by `observed_at`, optional raw payload, replies)

Zero `Lean.Data.Json`, zero `BEq ByteArray`
(uses `TribleId.bytesEq` throughout for Lean 4.15 / 4.37 portability), zero `sorry`.
Leaves BM25 lexical search (`feed_search`) on built-in Rust.
-/

namespace FeedV2

open Atreides
open AtreidesHost

-- ============================================================================
-- Schema & Role Constants (`faculties/src/schemas/feed.rs`, `archive.rs`)
-- ============================================================================

def FEED_ROLE          : ByteArray := idBytes "9F7458A202BA15CBF6130E28430F5431"
def SOURCE_HACKER_NEWS : ByteArray := idBytes "B0CA54F9832E09C1426C075D5377FE13"

def KIND_VERSION  : ByteArray := idBytes "28C2734EAAF24FA328D5F0755A2013B3"
def KIND_SIGHTING : ByteArray := idBytes "869E0767C97AF9DBAE1593EC86272C3D"
def KIND_COVERAGE : ByteArray := idBytes "8D6EEFB5FA114458F83D674D2DB3B484"
def KIND_CUTOFF   : ByteArray := idBytes "51E9803DE74EAF73A3EA45222BB4DCD2"
def KIND_DELETED  : ByteArray := idBytes "3E3230369C1240D79E355B838B359592"
def KIND_DEAD     : ByteArray := idBytes "D045D64871AFF550AF7877ECAAEEC25D"

-- Value encoding schema IDs (`triblespace-core`)
def ENCODING_U256BE         : ByteArray := idBytes "DC3CFB719B05F019FB8101A6F471A982"
def ENCODING_NSTAI_INTERVAL : ByteArray := idBytes "2170014368272A2B1B18B86B1F1F1CB5"

-- Unanchored (`unsafe as`) shared metadata / archive attributes
def ATTR_META_TAG        : ByteArray := idBytes "91C50E9FBB1F73E892EBD5FFDE46C251"
def ATTR_META_CREATED_AT : ByteArray := idBytes "9B1E79DFD065F643954141593CD8B9E0"
def ATTR_ARCHIVE_AUTHOR  : ByteArray := idBytes "838CC157FFDD37C6AC7CC5A472E43ADB"
def ATTR_ARCHIVE_CONTENT : ByteArray := idBytes "ACF09FF3D62B73983A222313FF0C52D2"

-- Language-neutral anchored Feed attributes (`attributes! { "HEX" as pub ... }`)
def ATTR_FEED_SOURCE : ByteArray :=
  TribleId.anchoredAttrIdHex "E9BDE6FA6DF0023C247688E464A503BC" TribleId.ENCODING_GENID
def ATTR_FEED_EXTERNAL_ID : ByteArray :=
  TribleId.anchoredAttrIdHex "A958D74C402711EA5DED6B7B65FFA4A8" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_FEED_NUMBER : ByteArray :=
  TribleId.anchoredAttrIdHex "1454E779D5C2AB122B5ADBFD89130EDD" ENCODING_U256BE
def ATTR_FEED_USER_HANDLE : ByteArray :=
  TribleId.anchoredAttrIdHex "87BD78F99265D9C64B9B53F831F1372A" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_FEED_ITEM : ByteArray :=
  TribleId.anchoredAttrIdHex "121026CD4C3813D081AC71E74034FF68" TribleId.ENCODING_GENID
def ATTR_FEED_PARENT : ByteArray :=
  TribleId.anchoredAttrIdHex "67AD95BB66177737277FA97E5D6E1D80" TribleId.ENCODING_GENID
def ATTR_FEED_ITEM_TYPE : ByteArray :=
  TribleId.anchoredAttrIdHex "9DBA9CC5249F3A9A5813955FF483BF56" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_FEED_TITLE : ByteArray :=
  TribleId.anchoredAttrIdHex "B8B00DDF2E3F293288C5C828BFFE6075" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_FEED_URL : ByteArray :=
  TribleId.anchoredAttrIdHex "982C9778FA1B1B5494F8317F217210D8" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_FEED_VERSION : ByteArray :=
  TribleId.anchoredAttrIdHex "35420E1E85233D599F5822A2E1FEA805" TribleId.ENCODING_GENID
def ATTR_FEED_OBSERVED_AT : ByteArray :=
  TribleId.anchoredAttrIdHex "000AB0D1BFE86734C2C5AC37B3634419" ENCODING_NSTAI_INTERVAL
def ATTR_FEED_RAW_JSON : ByteArray :=
  TribleId.anchoredAttrIdHex "693442B68736B5756E9E31169F36B94D" TribleId.ENCODING_HANDLE_RAWBYTES
def ATTR_FEED_SCORE : ByteArray :=
  TribleId.anchoredAttrIdHex "05893D1D307637E6ED858EE8090DAFFC" ENCODING_U256BE
def ATTR_FEED_COVERS : ByteArray :=
  TribleId.anchoredAttrIdHex "EA03DE9FEB622552E00413C89AA685FF" TribleId.ENCODING_GENID
def ATTR_FEED_AFTER_EXCLUSIVE : ByteArray :=
  TribleId.anchoredAttrIdHex "99D9BD64362D921F7E68655D4A07B01F" ENCODING_U256BE
def ATTR_FEED_THROUGH_INCLUSIVE : ByteArray :=
  TribleId.anchoredAttrIdHex "65922BD7B9918FC6A695981DE35AB35E" ENCODING_U256BE
def ATTR_FEED_MAX_ID : ByteArray :=
  TribleId.anchoredAttrIdHex "D96BAEB5C6BB0EF35147826928C5835A" ENCODING_U256BE

-- ============================================================================
-- Pure Domain Helpers: Numbers, U256BE, UTF-8 Lossy, Lines
-- ============================================================================

def U64_MAX_NAT : Nat := 18446744073709551615

/-- Parse a canonical non-negative decimal `u64` (matches Rust `canonical_number`):
    `"0"` or `[1-9][0-9]*` fitting in `u64`. Leading zeros like `"08863"` return `none`. -/
def canonicalNumber? (s : String) : Option Nat :=
  match s.toList with
  | [] => none
  | ['0'] => some 0
  | c :: cs =>
    if c < '1' || c > '9' then none
    else
      let rec go (acc : Nat) : List Char → Option Nat
        | [] => if acc ≤ U64_MAX_NAT then some acc else none
        | d :: ds =>
          if '0' ≤ d && d ≤ '9' then
            let next := acc * 10 + (d.toNat - '0'.toNat)
            if next ≤ U64_MAX_NAT then go next ds else none
          else none
      go (c.toNat - '0'.toNat) cs

/-- Pure 8-byte big-endian encoding of a `u64`-range `Nat`. -/
def u64ToBEBytes8 (n : Nat) : List UInt8 :=
  [ ((n / 2 ^ 56) % 256).toUInt8
  , ((n / 2 ^ 48) % 256).toUInt8
  , ((n / 2 ^ 40) % 256).toUInt8
  , ((n / 2 ^ 32) % 256).toUInt8
  , ((n / 2 ^ 24) % 256).toUInt8
  , ((n / 2 ^ 16) % 256).toUInt8
  , ((n / 2 ^ 8)  % 256).toUInt8
  , (n % 256).toUInt8
  ]

/-- Pure 32-byte `U256BE` byte list for a `u64`-range `Nat`. -/
def u64ToU256BEList (n : Nat) : List UInt8 :=
  List.replicate 24 0 ++ u64ToBEBytes8 n

/-- Decode a 32-byte `U256BE` byte list as a `u64`-range `Nat` (rejects non-zero upper 24 bytes). -/
def u256BEListToU64? (bs : List UInt8) : Option Nat :=
  if bs.length != 32 then none
  else
    let hi := bs.take 24
    let lo := bs.drop 24
    if hi.any (fun b => b != 0) then none
    else some (lo.foldl (fun acc b => acc * 256 + b.toNat) 0)

def u64ToU256BE (n : Nat) : ByteArray :=
  ByteArray.mk (u64ToU256BEList n).toArray

def u256BEToU64? (v : ByteArray) : Option Nat :=
  u256BEListToU64? v.data.toList

/-- Lossy UTF-8 decoder matching Rust `String::from_utf8_lossy` (replacing invalid
    byte sequences with U+FFFD). -/
def decodeUtf8Lossy (bytes : ByteArray) : String := Id.run do
  let n := bytes.size
  let mut i : Nat := 0
  let mut chars : List Char := []
  let rep : Char := Char.ofNat 0xFFFD
  let isCont (b : Nat) : Bool := b ≥ 0x80 && b ≤ 0xBF
  while i < n do
    let b0 := (bytes.get! i).toNat
    if b0 < 0x80 then
      chars := Char.ofNat b0 :: chars
      i := i + 1
    else if b0 ≥ 0xC2 && b0 ≤ 0xDF then
      if i + 1 < n && isCont (bytes.get! (i + 1)).toNat then
        let b1 := (bytes.get! (i + 1)).toNat
        let cp := (b0 - 0xC0) * 64 + (b1 - 0x80)
        chars := Char.ofNat cp :: chars
        i := i + 2
      else
        chars := rep :: chars
        i := i + 1
    else if b0 ≥ 0xE0 && b0 ≤ 0xEF then
      let b1Valid (b1 : Nat) : Bool :=
        if b0 == 0xE0 then b1 ≥ 0xA0 && b1 ≤ 0xBF
        else if b0 == 0xED then b1 ≥ 0x80 && b1 ≤ 0x9F
        else isCont b1
      if i + 2 < n && b1Valid (bytes.get! (i + 1)).toNat && isCont (bytes.get! (i + 2)).toNat then
        let b1 := (bytes.get! (i + 1)).toNat
        let b2 := (bytes.get! (i + 2)).toNat
        let cp := (b0 - 0xE0) * 4096 + (b1 - 0x80) * 64 + (b2 - 0x80)
        chars := Char.ofNat cp :: chars
        i := i + 3
      else if i + 1 < n && b1Valid (bytes.get! (i + 1)).toNat then
        chars := rep :: chars
        i := i + 2
      else
        chars := rep :: chars
        i := i + 1
    else if b0 ≥ 0xF0 && b0 ≤ 0xF4 then
      let b1Valid (b1 : Nat) : Bool :=
        if b0 == 0xF0 then b1 ≥ 0x90 && b1 ≤ 0xBF
        else if b0 == 0xF4 then b1 ≥ 0x80 && b1 ≤ 0x8F
        else isCont b1
      if i + 3 < n && b1Valid (bytes.get! (i + 1)).toNat &&
         isCont (bytes.get! (i + 2)).toNat && isCont (bytes.get! (i + 3)).toNat then
        let b1 := (bytes.get! (i + 1)).toNat
        let b2 := (bytes.get! (i + 2)).toNat
        let b3 := (bytes.get! (i + 3)).toNat
        let cp := (b0 - 0xF0) * 262144 + (b1 - 0x80) * 4096 + (b2 - 0x80) * 64 + (b3 - 0x80)
        chars := Char.ofNat cp :: chars
        i := i + 4
      else if i + 2 < n && b1Valid (bytes.get! (i + 1)).toNat && isCont (bytes.get! (i + 2)).toNat then
        chars := rep :: chars
        i := i + 3
      else if i + 1 < n && b1Valid (bytes.get! (i + 1)).toNat then
        chars := rep :: chars
        i := i + 2
      else
        chars := rep :: chars
        i := i + 1
    else
      chars := rep :: chars
      i := i + 1
  return charsToStr chars.reverse

/-- Split text into lines matching Rust `str::lines()` (`\n` or `\r\n`, omitting
    a final empty slice after a trailing newline; `""` -> `[]`). -/
def rustLines (s : String) : List String :=
  if s.isEmpty then []
  else
    let rec go (cur : List Char) (acc : List String) : List Char → List String
      | [] =>
        if cur.isEmpty then acc.reverse
        else (charsToStr cur.reverse :: acc).reverse
      | '\r' :: '\n' :: rest =>
        go [] (charsToStr cur.reverse :: acc) rest
      | '\n' :: rest =>
        go [] (charsToStr cur.reverse :: acc) rest
      | c :: rest =>
        go (c :: cur) acc rest
    go [] [] s.toList

def firstLineChars100 (s : String) : String :=
  let first := match rustLines s with
    | [] => ""
    | l :: _ => l
  charsToStr (first.toList.take 100)

-- ============================================================================
-- Coverage Interval Algebra (Structurally Recursive + Kernel-Verified)
-- ============================================================================

def insertSortedPair (p : Nat × Nat) : List (Nat × Nat) → List (Nat × Nat)
  | [] => [p]
  | q :: qs =>
    if p.1 < q.1 || (p.1 == q.1 && p.2 ≤ q.2) then p :: q :: qs
    else q :: insertSortedPair p qs

def sortPairs (xs : List (Nat × Nat)) : List (Nat × Nat) :=
  xs.foldl (fun acc p => insertSortedPair p acc) []

/-- Structurally recursive merge of sorted inclusive ranges `[lo, hi]`. -/
def mergeSortedAux (cur : Nat × Nat) : List (Nat × Nat) → List (Nat × Nat)
  | [] => [cur]
  | (a2, b2) :: rest =>
    if a2 ≤ cur.2 + 1 then
      mergeSortedAux (cur.1, max cur.2 b2) rest
    else
      cur :: mergeSortedAux (a2, b2) rest

def mergeSortedInclusive : List (Nat × Nat) → List (Nat × Nat)
  | [] => []
  | r :: rs => mergeSortedAux r rs

/-- Merge `(after_exclusive, through_inclusive]` intervals into sorted, disjoint,
    non-adjacent inclusive ranges `[lo, hi]` (`faculties/src/feed.rs:merge_intervals`). -/
def mergeIntervals (intervals : List (Nat × Nat)) : List (Nat × Nat) :=
  let inclusive := intervals.filterMap fun (afterExcl, throughIncl) =>
    if throughIncl > afterExcl then some (afterExcl + 1, throughIncl) else none
  mergeSortedInclusive (sortPairs inclusive)

/-- Whether any merged inclusive range covers `id`. -/
def inRanges (covered : List (Nat × Nat)) (id : Nat) : Bool :=
  covered.any fun (lo, hi) => lo ≤ id && id ≤ hi

/-- Number of ids in `[lo, hi]` covered by `covered` (disjoint sorted inclusive ranges). -/
def coveredCount (covered : List (Nat × Nat)) (lo hi : Nat) : Nat :=
  covered.foldl (fun acc (a, b) =>
    let a' := max a lo
    let b' := min b hi
    if a' ≤ b' then acc + (b' - a' + 1) else acc) 0

/-- Uncovered inclusive sub-ranges of `[lo, hi]`. -/
def gapsAux (next hi : Nat) : List (Nat × Nat) → List (Nat × Nat)
  | [] => if next ≤ hi then [(next, hi)] else []
  | (a, b) :: rest =>
    if b < next then
      gapsAux next hi rest
    else if a > hi then
      if next ≤ hi then [(next, hi)] else []
    else
      let prefixGap := if a > next then [(next, a - 1)] else []
      let next' := b + 1
      if next' > hi then prefixGap
      else prefixGap ++ gapsAux next' hi rest

def gaps (covered : List (Nat × Nat)) (lo hi : Nat) : List (Nat × Nat) :=
  if hi < lo then [] else gapsAux lo hi covered

-- ============================================================================
-- Machine-Checked Theorems (Portable Lean 4.15 & 4.37, Axiom-Clean)
-- ============================================================================

theorem canonicalNumber_zero : canonicalNumber? "0" = some 0 := by
  decide

theorem canonicalNumber_leading_zero_rejected : canonicalNumber? "08863" = none := by
  decide

theorem canonicalNumber_empty_rejected : canonicalNumber? "" = none := by
  decide

theorem canonicalNumber_non_digit_rejected : canonicalNumber? "t3_abc" = none := by
  decide

theorem mergeIntervals_nil : mergeIntervals [] = [] := by
  rfl

theorem mergeIntervals_empty_dropped : mergeIntervals [(5, 5), (9, 3)] = [] := by
  decide

theorem mergeIntervals_adjacent_joins :
    mergeIntervals [(0, 3), (3, 5), (7, 9), (20, 25)] = [(1, 5), (8, 9), (21, 25)] := by
  decide

theorem inRanges_nil (x : Nat) : inRanges [] x = false := by
  rfl

theorem gaps_inverted (covered : List (Nat × Nat)) (lo hi : Nat) (h : hi < lo) :
    gaps covered lo hi = [] := by
  simp [gaps, h]

theorem gaps_nil (lo hi : Nat) (h : lo ≤ hi) :
    gaps [] lo hi = [(lo, hi)] := by
  have hnot : ¬(hi < lo) := Nat.not_lt.mpr h
  simp [gaps, hnot, gapsAux, h]

theorem coveredCount_nil (lo hi : Nat) : coveredCount [] lo hi = 0 := by
  rfl

theorem coveredCount_single_le_total (a b lo hi : Nat) (h : lo ≤ hi) :
    coveredCount [(a, b)] lo hi ≤ hi - lo + 1 := by
  simp only [coveredCount, List.foldl_cons, List.foldl_nil, Nat.zero_add]
  split
  · omega
  · omega

theorem u256BEList_roundtrip_8863 : u256BEListToU64? (u64ToU256BEList 8863) = some 8863 := by
  decide

theorem u64ToU256BEList_length (n : Nat) : (u64ToU256BEList n).length = 32 := by
  rfl

-- ============================================================================
-- Sorting & Dedup Helpers (ByteArray / Nat, Zero `BEq ByteArray`)
-- ============================================================================

private def insertSortedUniqueBytes (x : ByteArray) : List ByteArray → List ByteArray
  | [] => [x]
  | y :: ys =>
    match TribleId.cmpBytes x y with
    | .lt => x :: y :: ys
    | .eq => y :: ys
    | .gt => y :: insertSortedUniqueBytes x ys

private def sortDedupBytes (xs : List ByteArray) : List ByteArray :=
  xs.foldl (fun acc x => insertSortedUniqueBytes x acc) []

private def containsBytes (xs : List ByteArray) (x : ByteArray) : Bool :=
  xs.any fun y => TribleId.bytesEq y x

/-- Stable insertion sort on `(id, taiNs)` ascending by `taiNs`. -/
private def insertSightingStable (item : ByteArray × Int) : List (ByteArray × Int) → List (ByteArray × Int)
  | [] => [item]
  | x :: xs =>
    if item.2 < x.2 then item :: x :: xs
    else x :: insertSightingStable item xs

private def sortSightingsStable (xs : List (ByteArray × Int)) : List (ByteArray × Int) :=
  xs.foldl (fun acc x => insertSightingStable x acc) []

-- ============================================================================
-- Atreides WCOJ Query Helpers over `FEED_ROLE`
-- ============================================================================

private def queryEntityAttrVals (e16 attr16 : ByteArray) : IO (List ByteArray) := do
  let vVal : VarId := 0
  let rows ← solveBatchedIO (leafPattern FEED_ROLE (.const (genId32 e16)) (.const (genId32 attr16)) (.var vVal))
  pure (rows.filterMap fun r => r.get? vVal)

private def resolveSource (label : String) : IO (ByteArray × String) :=
  if label == "hn" then
    pure (SOURCE_HACKER_NEWS, "hn")
  else
    throw (IO.userError s!"no feed source \"{label}\"; this build knows: hn")

private def readUtf8OrFail (handle : ByteArray) (what : String) : IO String := do
  match ← getUtf8Blob? handle with
  | some s => pure s
  | none => throw (IO.userError s!"read Feed {what} blob {bytesToHex handle}")

private def readRawOrFail (handle : ByteArray) : IO ByteArray := do
  try
    hostOp OP_GET_BLOB handle
  catch e =>
    throw (IO.userError s!"read Feed raw payload {bytesToHex handle}: {e}")

private def anchorsOf (source16 : ByteArray) (idStr : String) : IO (List ByteArray) := do
  let vAnchor : VarId := 0
  let c := match canonicalNumber? idStr with
    | some num =>
      andIO [
        leafPattern FEED_ROLE (.var vAnchor) (.const (genId32 ATTR_FEED_SOURCE)) (.const (genId32 source16)),
        leafPattern FEED_ROLE (.var vAnchor) (.const (genId32 ATTR_FEED_NUMBER)) (.const (u64ToU256BE num))
      ]
    | none =>
      let extHandle := TribleId.utf8Handle idStr
      andIO [
        leafPattern FEED_ROLE (.var vAnchor) (.const (genId32 ATTR_FEED_SOURCE)) (.const (genId32 source16)),
        leafPattern FEED_ROLE (.var vAnchor) (.const (genId32 ATTR_FEED_EXTERNAL_ID)) (.const extHandle)
      ]
  let rows ← solveBatchedIO c
  let ids := rows.filterMap fun r =>
    match r.get? vAnchor with
    | some v => decodeGenId16? v
    | none => none
  pure (sortDedupBytes ids)

private def versionsOf (anchor16 : ByteArray) : IO (List ByteArray) := do
  let vVer : VarId := 0
  let rows ← solveBatchedIO (andIO [
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_VERSION)),
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_FEED_ITEM)) (.const (genId32 anchor16))
  ])
  let ids := rows.filterMap fun r =>
    match r.get? vVer with
    | some v => decodeGenId16? v
    | none => none
  pure (sortDedupBytes ids)

private def parentsOf (version16 : ByteArray) : IO (List ByteArray) := do
  let vals ← queryEntityAttrVals version16 ATTR_FEED_PARENT
  pure (sortDedupBytes (vals.filterMap decodeGenId16?))

private def childrenOf (anchor16 : ByteArray) : IO (List ByteArray) := do
  let vVer : VarId := 0
  let vChild : VarId := 1
  let rows ← solveBatchedIO (andIO [
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_VERSION)),
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_FEED_PARENT)) (.const (genId32 anchor16)),
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_FEED_ITEM)) (.var vChild)
  ])
  let ids := rows.filterMap fun r =>
    match r.get? vChild with
    | some v => decodeGenId16? v
    | none => none
  pure (sortDedupBytes ids)

private def idsOf (anchor16 : ByteArray) : IO (List String) := do
  let mut out : List String := []
  let numVals ← queryEntityAttrVals anchor16 ATTR_FEED_NUMBER
  for v in numVals do
    match u256BEToU64? v with
    | some n => out := out ++ [toString n]
    | none => throw (IO.userError "item number exceeds u64")
  let extVals ← queryEntityAttrVals anchor16 ATTR_FEED_EXTERNAL_ID
  for h in extVals do
    let text ← readUtf8OrFail h "text"
    out := out ++ [text]
  pure out

private def sightingsOf (version16 : ByteArray) : IO (List (ByteArray × Int)) := do
  let vS : VarId := 0
  let vAt : VarId := 1
  let rows ← solveBatchedIO (andIO [
    leafPattern FEED_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_SIGHTING)),
    leafPattern FEED_ROLE (.var vS) (.const (genId32 ATTR_FEED_VERSION)) (.const (genId32 version16)),
    leafPattern FEED_ROLE (.var vS) (.const (genId32 ATTR_FEED_OBSERVED_AT)) (.var vAt)
  ])
  let mut out : List (ByteArray × Int) := []
  for r in rows do
    match r.get? vS, r.get? vAt with
    | some sVal, some atVal =>
      if isValidTaiInterval32 atVal then
        match decodeGenId16? sVal with
        | some s16 => out := out ++ [(s16, taiOrderedLowerNs atVal)]
        | none => pure ()
    | _, _ => pure ()
  pure out

private def sightingScore? (sighting16 : ByteArray) : IO (Option Nat) := do
  let vals ← queryEntityAttrVals sighting16 ATTR_FEED_SCORE
  for v in vals do
    match u256BEToU64? v with
    | some n => return some n
    | none => pure ()
  pure none

private def summaryLine (anchor16 : ByteArray) : IO String := do
  let label := String.intercalate "/" (← idsOf anchor16)
  let versions ← versionsOf anchor16
  match versions with
  | [] => pure s!"{label} (not fetched)"
  | ver :: _ =>
    let mut parts : List String := [label]
    for tH in ← queryEntityAttrVals ver ATTR_FEED_ITEM_TYPE do
      parts := parts ++ [← readUtf8OrFail tH "text"]
    for uVal in ← queryEntityAttrVals ver ATTR_ARCHIVE_AUTHOR do
      match decodeGenId16? uVal with
      | some u16 =>
        for hH in ← queryEntityAttrVals u16 ATTR_FEED_USER_HANDLE do
          parts := parts ++ [s!"by {← readUtf8OrFail hH "text"}"]
      | none => pure ()
    let mut line := String.intercalate " " parts
    let titles ← queryEntityAttrVals ver ATTR_FEED_TITLE
    let contents ← queryEntityAttrVals ver ATTR_ARCHIVE_CONTENT
    let textH? := match titles with
      | h :: _ => some h
      | [] => match contents with
        | h :: _ => some h
        | [] => none
    match textH? with
    | some h =>
      let text ← readUtf8OrFail h "text"
      line := line ++ ": " ++ firstLineChars100 text
    | none => pure ()
    pure line

private def printVersionLines (version16 : ByteArray) : IO (List String) := do
  let mut lines : List String := []
  for atVal in ← queryEntityAttrVals version16 ATTR_META_CREATED_AT do
    match formatTaiInterval32? atVal with
    | some formatted => lines := lines ++ [s!"  created {formatted}"]
    | none => throw (IO.userError "bad created_at")
  let tagVals ← queryEntityAttrVals version16 ATTR_META_TAG
  if containsBytes tagVals (genId32 KIND_DELETED) then
    lines := lines ++ ["  deleted"]
  if containsBytes tagVals (genId32 KIND_DEAD) then
    lines := lines ++ ["  dead"]
  for tH in ← queryEntityAttrVals version16 ATTR_FEED_TITLE do
    lines := lines ++ [s!"  title {← readUtf8OrFail tH "text"}"]
  for uH in ← queryEntityAttrVals version16 ATTR_FEED_URL do
    lines := lines ++ [s!"  url {← readUtf8OrFail uH "text"}"]
  for cH in ← queryEntityAttrVals version16 ATTR_ARCHIVE_CONTENT do
    lines := lines ++ ["  text:"]
    let body ← readUtf8OrFail cH "text"
    for l in rustLines body do
      lines := lines ++ [s!"    {l}"]
  pure lines

private def optU64Arg (key : String) : IO (Option Nat) := do
  match ← argPathInt? [key] with
  | none => pure none
  | some i =>
    if i < 0 then
      throw (IO.userError s!"invalid integer for `{key}`: must be non-negative")
    pure (some i.toNat)

private def mergeIntervalsArray (intervals : Array (Nat × Nat)) : Array (Nat × Nat) := Id.run do
  let mut inclusive : Array (Nat × Nat) := #[]
  for (afterExcl, throughIncl) in intervals do
    if throughIncl > afterExcl then
      inclusive := inclusive.push (afterExcl + 1, throughIncl)
  let sorted := inclusive.qsort fun a b => a.1 < b.1 || (a.1 == b.1 && a.2 < b.2)
  let mut merged : Array (Nat × Nat) := #[]
  for (lo, hi) in sorted do
    if merged.size == 0 then
      merged := merged.push (lo, hi)
    else
      let lastIdx := merged.size - 1
      let (curLo, curHi) := merged[lastIdx]!
      if lo ≤ curHi + 1 then
        merged := merged.set! lastIdx (curLo, max curHi hi)
      else
        merged := merged.push (lo, hi)
  return merged

private def coveredCountArray (covered : Array (Nat × Nat)) (lo hi : Nat) : Nat := Id.run do
  let mut acc : Nat := 0
  for (a, b) in covered do
    let a' := max a lo
    let b' := min b hi
    if a' ≤ b' then
      acc := acc + (b' - a' + 1)
  return acc

private def gapsArray (covered : Array (Nat × Nat)) (lo hi : Nat) : Array (Nat × Nat) := Id.run do
  if hi < lo then return #[]
  let mut out : Array (Nat × Nat) := #[]
  let mut next := lo
  for (a, b) in covered do
    if b < next then
      continue
    if a > hi then
      break
    if a > next then
      out := out.push (next, a - 1)
    if b ≥ hi then
      return out
    next := b + 1
  if next ≤ hi then
    out := out.push (next, hi)
  return out

/-- Linear deduplication + two-pointer sweep of sorted `nums` against sorted,
    disjoint inclusive `covered` ranges, counting `(withItems, outside)` in
    `O(N + R)` time after `O(N log N)` `Array.qsort`. -/
private def countItemsTwoPointer (covered : Array (Nat × Nat)) (nums : Array Nat) : Nat × Nat := Id.run do
  let sorted := nums.qsort (fun a b => a < b)
  let mut withItems : Nat := 0
  let mut outside : Nat := 0
  let mut prev? : Option Nat := none
  let mut covIdx : Nat := 0
  let covLen := covered.size
  for n in sorted do
    match prev? with
    | some p =>
      if p == n then continue
    | none => pure ()
    prev? := some n
    while covIdx < covLen && (covered[covIdx]!).2 < n do
      covIdx := covIdx + 1
    if covIdx < covLen && (covered[covIdx]!).1 ≤ n then
      withItems := withItems + 1
    else
      outside := outside + 1
  return (withItems, outside)

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) MCP Tools (`feed_coverage`, `feed_show`)
-- ============================================================================

@[export erlkonig_feed_v2_coverage]
def feedV2Coverage (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["source", "from", "to", "gaps"]
  let sourceLabel := (← argStr? "source").getD "hn"
  let fromId := (← optU64Arg "from").getD 1
  let toOpt ← optU64Arg "to"
  let maxGaps := (← optU64Arg "gaps").getD 10
  let (source16, label) ← resolveSource sourceLabel
  if fromId == 0 || (match toOpt with | some t => t < fromId | none => false) then
    throw (IO.userError "coverage needs 1 <= from <= to")
  if !(← isRolePresent FEED_ROLE) then
    throw (IO.userError "workspace collection role \"feed\" is unconfigured")

  -- Coverage receipts: (after_exclusive, through_inclusive)
  let vR : VarId := 0
  let vAfter : VarId := 1
  let vThrough : VarId := 2
  let covRows ← solveBatchedIO (andIO [
    leafPattern FEED_ROLE (.var vR) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_COVERAGE)),
    leafPattern FEED_ROLE (.var vR) (.const (genId32 ATTR_FEED_COVERS)) (.const (genId32 source16)),
    leafPattern FEED_ROLE (.var vR) (.const (genId32 ATTR_FEED_AFTER_EXCLUSIVE)) (.var vAfter),
    leafPattern FEED_ROLE (.var vR) (.const (genId32 ATTR_FEED_THROUGH_INCLUSIVE)) (.var vThrough)
  ])
  let mut intervals : Array (Nat × Nat) := #[]
  for r in covRows do
    match r.get? vAfter, r.get? vThrough with
    | some aVal, some tVal =>
      match u256BEToU64? aVal, u256BEToU64? tVal with
      | some a, some t => intervals := intervals.push (a, t)
      | _, _ => throw (IO.userError "coverage end exceeds u64")
    | _, _ => pure ()
  let covered := mergeIntervalsArray intervals

  -- Cutoffs (single-pass maximum, O(C))
  let vC : VarId := 0
  let vMax : VarId := 1
  let cutRows ← solveBatchedIO (andIO [
    leafPattern FEED_ROLE (.var vC) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_CUTOFF)),
    leafPattern FEED_ROLE (.var vC) (.const (genId32 ATTR_FEED_COVERS)) (.const (genId32 source16)),
    leafPattern FEED_ROLE (.var vC) (.const (genId32 ATTR_FEED_MAX_ID)) (.var vMax)
  ])
  let mut latest? : Option Nat := none
  for r in cutRows do
    match r.get? vMax with
    | some mVal =>
      match u256BEToU64? mVal with
      | some m =>
        latest? := match latest? with
          | some prev => some (max prev m)
          | none => some m
      | none => throw (IO.userError "cutoff exceeds u64")
    | none => pure ()

  let (toId, whence) := match toOpt, latest? with
    | some t, _ => (t, "--to")
    | none, some l => (l, "the newest cutoff")
    | none, none =>
      let highest :=
        if covered.size == 0 then fromId
        else (covered[covered.size - 1]!).2
      (highest, "the highest answered id")
  if toId < fromId then
    throw (IO.userError s!"coverage --from {fromId} is above --to {toId} ({whence})")

  let answered := coveredCountArray covered fromId toId

  -- Numbers with at least one version (native Atreides WCOJ join; O(N log N) sort + two-pointer sweep)
  let vAnchor : VarId := 0
  let vNum : VarId := 1
  let vVer : VarId := 2
  let verNumRows ← solveBatchedIO (andIO [
    leafPattern FEED_ROLE (.var vAnchor) (.const (genId32 ATTR_FEED_SOURCE)) (.const (genId32 source16)),
    leafPattern FEED_ROLE (.var vAnchor) (.const (genId32 ATTR_FEED_NUMBER)) (.var vNum),
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_VERSION)),
    leafPattern FEED_ROLE (.var vVer) (.const (genId32 ATTR_FEED_ITEM)) (.var vAnchor)
  ])
  let mut numsInRange : Array Nat := #[]
  for r in verNumRows do
    match r.get? vNum with
    | some nVal =>
      match u256BEToU64? nVal with
      | some n =>
        if fromId ≤ n && n ≤ toId then
          numsInRange := numsInRange.push n
      | none => throw (IO.userError "item number exceeds u64")
    | none => pure ()

  let (withItems, outside) := countItemsTwoPointer covered numsInRange

  let total := toId - fromId + 1
  let holes := gapsArray covered fromId toId
  let latestStr := match latest? with
    | some l => toString l
    | none => "none"
  let mut lines : Array String := #[
    s!"{label} ids {fromId}..={toId} (newest cutoff {latestStr}): {total} ids, answered {answered} (items {withItems}, nulls {answered - withItems}), unanswered {total - answered} in {holes.size} ranges"
  ]
  if outside > 0 then
    lines := lines.push s!"  {outside} items seen only through updates.json, outside every answered range"
  let showGaps := min maxGaps holes.size
  for i in [0:showGaps] do
    let (a, b) := holes[i]!
    lines := lines.push s!"  unanswered {a}..={b}"
  pure ((String.intercalate "\n" lines.toList) ++ "\n").toUTF8

@[export erlkonig_feed_v2_show]
def feedV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "source", "raw"]
  let rawId ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let idStr := trimStr rawId
  if idStr.isEmpty then
    throw (IO.userError "feed item id is empty")
  let sourceLabel := (← argStr? "source").getD "hn"
  let showRaw := (← argBool? "raw").getD false
  let (source16, label) ← resolveSource sourceLabel
  if !(← isRolePresent FEED_ROLE) then
    throw (IO.userError "workspace collection role \"feed\" is unconfigured")

  let anchors ← anchorsOf source16 idStr
  if anchors.isEmpty then
    return (s!"{label} {idStr}: not in the pile\n").toUTF8

  let mut lines : List String := []
  for anchor in anchors do
    -- Stack-based parent chain walk matching `faculties/src/feed/cli.rs:584-598`.
    let mut chain : List ByteArray := []
    let mut seen : List ByteArray := []
    let mut frontier : List ByteArray := [anchor]
    while !frontier.isEmpty do
      match frontier with
      | [] => pure ()
      | next :: rest =>
        frontier := rest
        if !containsBytes seen next then
          seen := next :: seen
          for ver in ← versionsOf next do
            for par in ← parentsOf ver do
              if !containsBytes seen par then
                chain := chain ++ [par]
                frontier := par :: frontier
    for par in chain.reverse do
      lines := lines ++ [s!"^ {← summaryLine par}"]
    lines := lines ++ [s!"= {← summaryLine anchor}"]
    for ver in ← versionsOf anchor do
      lines := lines ++ [s!"  version {TribleId.toHexUpper ver}"]
      lines := lines ++ (← printVersionLines ver)
      let sightings := sortSightingsStable (← sightingsOf ver)
      lines := lines ++ [s!"  sightings {sightings.length}"]
      match sightings.getLast? with
      | some (lastSighting, _) =>
        match ← sightingScore? lastSighting with
        | some score => lines := lines ++ [s!"  score {score}"]
        | none => pure ()
        if showRaw then
          for rawH in ← queryEntityAttrVals lastSighting ATTR_FEED_RAW_JSON do
            let rawBytes ← readRawOrFail rawH
            lines := lines ++ [decodeUtf8Lossy rawBytes]
      | none => pure ()
    let children ← childrenOf anchor
    lines := lines ++ [s!"  replies in the pile: {children.length}"]
    for child in children do
      lines := lines ++ [s!"v {← summaryLine child}"]
  pure ((String.intercalate "\n" lines) ++ "\n").toUTF8

end FeedV2
