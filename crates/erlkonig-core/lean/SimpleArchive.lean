import Blake3
import TribleId

/-!
# Pure Lean 4 `SimpleArchive` Canonical Codec

Zero FFI, zero `Lean.Data.Json`, portable across Lean 4.15 and Lean 4.37.

Implements TribleSpace's canonical 64-byte flat `SimpleArchive` binary format
(`triblespace-core/src/blob/encodings/simplearchive.rs`) bit for bit:

- A `SimpleArchive` blob is a flat sequence of 64-byte tribles (`E16 || A16 || V32`).
- Validation runs in the exact fixed error order of `CanonicalTribles::validate`:
  1. Length must be a multiple of 64 bytes (`badArchive`).
  2. No row anywhere in the archive may have a nil entity or nil attribute (`badTrible`).
  3. Adjacent rows must be strictly increasing in unsigned byte order
     (`badCanonicalizationRedundancy` on equal, `badCanonicalizationOrdering` on decreasing).
- Encoding canonicalizes via `TribleId.sortUniqueRows`, matching `TribleSet::iter_ordered`
  byte for byte and producing the exact same BLAKE3 `Handle<SimpleArchive>`.
-/

namespace SimpleArchive

open TribleId

/-- Exact 4-variant mirror of `triblespace_core::blob::encodings::simplearchive::UnarchiveError`. -/
inductive UnarchiveError where
  | badArchive
  | badTrible
  | badCanonicalizationRedundancy
  | badCanonicalizationOrdering
  deriving BEq, DecidableEq, Repr

def UnarchiveError.tag : UnarchiveError → String
  | .badArchive => "BadArchive"
  | .badTrible => "BadTrible"
  | .badCanonicalizationRedundancy => "BadCanonicalizationRedundancy"
  | .badCanonicalizationOrdering => "BadCanonicalizationOrdering"

/-- One 64-byte Trible (`E16 || A16 || V32`). -/
structure Trible64 where
  entity : Id16
  attr   : Id16
  val    : Val32

def isNil16 (bytes : ByteArray) : Bool := Id.run do
  if bytes.size != 16 then
    return true
  for i in [:16] do
    if bytes.get! i != 0 then
      return false
  return true

def Trible64.isValid (t : Trible64) : Bool :=
  t.entity.size == 16 && t.attr.size == 16 && t.val.size == 32 &&
  !isNil16 t.entity && !isNil16 t.attr

def Trible64.toBytes64 (t : Trible64) : ByteArray :=
  concatBytes (concatBytes t.entity t.attr) t.val

def Trible64.ofBytes64 (raw : ByteArray) : Trible64 :=
  { entity := sliceBytes raw 0 16
  , attr   := sliceBytes raw 16 16
  , val    := sliceBytes raw 32 32 }

/-- Check strict ascending unsigned byte order over consecutive 64-byte rows. -/
def checkIncreasingRows : List ByteArray → Except UnarchiveError Unit
  | [] => Except.ok ()
  | [_] => Except.ok ()
  | a :: b :: rest =>
    match cmpBytes a b with
    | Ordering.lt => checkIncreasingRows (b :: rest)
    | Ordering.eq => Except.error UnarchiveError.badCanonicalizationRedundancy
    | Ordering.gt => Except.error UnarchiveError.badCanonicalizationOrdering

/-- Decode and validate raw `SimpleArchive` bytes in the exact fixed check order
    of `CanonicalTribles::validate`:
    1. `size % 64 == 0` (`badArchive`)
    2. every row has non-nil entity and non-nil attribute (`badTrible`)
    3. rows are strictly increasing (`badCanonicalizationRedundancy` / `badCanonicalizationOrdering`) -/
def decode (bytes : ByteArray) : Except UnarchiveError (List Trible64) :=
  if bytes.size == 0 then
    Except.ok []
  else if bytes.size % 64 != 0 then
    Except.error UnarchiveError.badArchive
  else
    let count := bytes.size / 64
    let rawRows : List ByteArray := Id.run do
      let mut acc : Array ByteArray := #[]
      for i in [:count] do
        acc := acc.push (sliceBytes bytes (i * 64) 64)
      return acc.toList
    -- Check (2) over the WHOLE archive before check (3), matching `view_rows` then `check_increasing`.
    let allNonNil := rawRows.all fun r =>
      !isNil16 (sliceBytes r 0 16) && !isNil16 (sliceBytes r 16 16)
    if !allNonNil then
      Except.error UnarchiveError.badTrible
    else
      match checkIncreasingRows rawRows with
      | Except.error err => Except.error err
      | Except.ok () => Except.ok (rawRows.map Trible64.ofBytes64)

/-- Encode a list of `Trible64`s into canonical sorted, deduplicated `SimpleArchive` bytes.
    Returns `badTrible` if any entry has invalid lengths or a nil entity/attribute. -/
def encode (tribles : List Trible64) : Except UnarchiveError ByteArray :=
  if tribles.all Trible64.isValid then
    let rows := sortUniqueRows (tribles.map Trible64.toBytes64)
    Except.ok (flattenRows rows)
  else
    Except.error UnarchiveError.badTrible

/-- Materialize an intrinsic entity (`TribleId.intrinsicId` + its canonical `Trible64` rows)
    directly in pure Lean, matching `triblespace_core::trible::build_intrinsic_entity`. -/
def buildIntrinsicEntity (pairs : List (Id16 × Val32)) : Id16 × List Trible64 :=
  let eid := intrinsicId pairs
  let tribles := pairs.map fun (a, v) => { entity := eid, attr := a, val := v }
  (eid, tribles)

/-- Derived inline encoding ID for `Handle<SimpleArchive>`. -/
def BLOB_SIMPLEARCHIVE : Id16 := fromHex! "8F4A27C8581DADCBA1ADA8BA228069B6"

def ENCODING_HANDLE_SIMPLEARCHIVE : Id16 :=
  handleEncodingId BLOB_SIMPLEARCHIVE

-- ============================================================================
-- Machine-Checked Canonicalization Invariance Theorems
-- ============================================================================

/-- Permuting a list of valid tribles produces byte-identical `SimpleArchive` bytes
    (and therefore the exact same BLAKE3 `Handle<SimpleArchive>`). -/
theorem encode_perm_invariant {ts₁ ts₂ : List Trible64} (h : ts₁.Perm ts₂) :
    encode ts₁ = encode ts₂ := by
  have hall : ts₁.all Trible64.isValid = ts₂.all Trible64.isValid := by
    induction h with
    | nil => rfl
    | cons x _ ih => simp only [List.all_cons, ih]
    | swap x y l =>
      simp only [List.all_cons]
      cases x.isValid <;> cases y.isValid <;> rfl
    | trans _ _ ih1 ih2 => exact Eq.trans ih1 ih2
  unfold encode
  rw [hall]
  split
  · rw [sortUniqueRows_perm (h.map Trible64.toBytes64)]
  · rfl

/-- Duplicating a trible never changes the canonical `SimpleArchive` bytes. -/
theorem encode_dup_invariant (t : Trible64) (rest : List Trible64) :
    encode (t :: t :: rest) = encode (t :: rest) := by
  have hall : (t :: t :: rest).all Trible64.isValid = (t :: rest).all Trible64.isValid := by
    simp only [List.all_cons]
    cases t.isValid <;> rfl
  unfold encode
  rw [hall]
  split
  · simp only [List.map_cons]
    rw [sortUniqueRows_cons, sortUniqueRows_cons, insertSortedUnique_idem]
  · rfl

theorem decode_empty : decode ByteArray.empty = Except.ok [] := by
  rfl

theorem encode_empty : encode [] = Except.ok ByteArray.empty := by
  rfl

end SimpleArchive
