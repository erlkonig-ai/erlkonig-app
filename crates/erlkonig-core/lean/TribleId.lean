import Blake3

/-!
# Pure Lean 4 TribleSpace Cryptographic Identity & Schema Derivation

Zero FFI, zero `Lean.Data.Json`, portable across Lean 4.15 and Lean 4.37.

Implements TribleSpace's language-neutral content-addressed identity algebra
directly in Lean 4, matching `triblespace-core` (`e501bb64`) bit for bit:

- `blobHandle` / `utf8Handle`: 32-byte BLAKE3 content handles (`Handle<UTF8String>`).
- `genIdValue`: 32-byte `GenId` inline value (`0x00*16 || id16`).
- `intrinsicId`: canonical sorted & deduplicated 64-byte `NIL || A || V` rows,
  hashed with BLAKE3, taking the final 16 bytes (`build_intrinsic_entity`).
- `namespacedIntrinsicId`: namespace-prefixed canonical 64-byte rows
  (`build_namespaced_intrinsic_entity`).
- `intrinsicIdV1`: legacy 48-byte `A || V` stream (`intrinsic_entity_id_v1`).
- `handleEncodingId`: `Handle<T>` encoding ID derived from
  `(metadata::blob_encoding, metadata::hash_schema = Blake3, metadata::tag = KIND_INLINE_ENCODING)`.
- `anchoredAttrId`: language-neutral anchored attribute ID derived from
  `(metadata::anchor, metadata::value_encoding, metadata::tag = KIND_ATTRIBUTE)` —
  completely independent of language or module path.
- `derivedAttrId`: bare name-derived attribute ID from
  `(metadata::name, metadata::value_encoding, metadata::tag = KIND_ATTRIBUTE)`.
-/

namespace TribleId

/-- 16-byte TribleSpace entity / attribute identifier (`Id`). -/
abbrev Id16 := ByteArray

/-- 32-byte TribleSpace inline value (`RawInline`). -/
abbrev Val32 := ByteArray

/-- Parse one ASCII hex nibble. -/
def hexNibble? (c : Char) : Option Nat :=
  if '0' ≤ c && c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c && c ≤ 'f' then some (c.toNat - 'a'.toNat + 10)
  else if 'A' ≤ c && c ≤ 'F' then some (c.toNat - 'A'.toNat + 10)
  else none

/-- Parse an even-length ASCII hex string into raw bytes. -/
def fromHex? (s : String) : Option ByteArray := Id.run do
  let cs := s.toList
  if cs.length % 2 != 0 then
    return none
  let mut out := ByteArray.empty
  let mut rest := cs
  while !rest.isEmpty do
    match rest with
    | hi :: lo :: tail =>
      match hexNibble? hi, hexNibble? lo with
      | some h, some l =>
        out := out.push (h * 16 + l).toUInt8
        rest := tail
      | _, _ => return none
    | _ => return none
  return some out

/-- Parse a compile-time known hex literal (returns empty on malformed input). -/
def fromHex! (s : String) : ByteArray :=
  (fromHex? s).getD ByteArray.empty

def toHexUpper (bytes : ByteArray) : String :=
  Blake3.toHexUpper bytes

def toHexLower (bytes : ByteArray) : String :=
  Blake3.toHexLower bytes

/-- Slice `[start .. start + len)` of a `ByteArray`. -/
def sliceBytes (bytes : ByteArray) (start len : Nat) : ByteArray := Id.run do
  let mut out := ByteArray.empty
  for i in [:len] do
    out := out.push (bytes.get! (start + i))
  return out

/-- Append two `ByteArray`s. -/
def concatBytes (a b : ByteArray) : ByteArray := Id.run do
  let mut out := ByteArray.empty
  for i in [:a.size] do
    out := out.push (a.get! i)
  for i in [:b.size] do
    out := out.push (b.get! i)
  return out

/-- Unsigned lexicographic comparison on byte lists (matches Rust `[u8; N]::cmp`). -/
def cmpByteList : List UInt8 → List UInt8 → Ordering
  | [], [] => Ordering.eq
  | [], _ :: _ => Ordering.lt
  | _ :: _, [] => Ordering.gt
  | a :: as, b :: bs =>
    if a.toNat < b.toNat then Ordering.lt
    else if a.toNat > b.toNat then Ordering.gt
    else cmpByteList as bs

/-- Unsigned lexicographic comparison of two `ByteArray`s (matches Rust `[u8; N]::cmp`). -/
def cmpBytes (a b : ByteArray) : Ordering :=
  cmpByteList a.data.toList b.data.toList

theorem cmpByteList_refl (xs : List UInt8) : cmpByteList xs xs = Ordering.eq := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    unfold cmpByteList
    have hlt : ¬(x.toNat < x.toNat) := Nat.lt_irrefl _
    simp [hlt, ih]

theorem cmpByteList_eq_iff (xs ys : List UInt8) :
    cmpByteList xs ys = Ordering.eq ↔ xs = ys := by
  induction xs generalizing ys with
  | nil =>
    cases ys <;> simp [cmpByteList]
  | cons x xs ih =>
    cases ys with
    | nil => simp [cmpByteList]
    | cons y ys =>
      unfold cmpByteList
      by_cases hlt : x.toNat < y.toNat
      · simp only [hlt, ↓reduceIte]
        constructor
        · intro h; cases h
        · intro h; injection h with hxy _; subst hxy; exact absurd hlt (Nat.lt_irrefl _)
      · by_cases hgt : y.toNat < x.toNat
        · simp only [hlt, ↓reduceIte, hgt]
          constructor
          · intro h; cases h
          · intro h; injection h with hxy _; subst hxy; exact absurd hgt (Nat.lt_irrefl _)
        · have hne : x.toNat = y.toNat := Nat.le_antisymm (Nat.not_lt.mp hgt) (Nat.not_lt.mp hlt)
          have hxy : x = y := by
            have h1 : UInt8.ofNat x.toNat = UInt8.ofNat y.toNat := congrArg UInt8.ofNat hne
            simpa using h1
          simp only [hlt, ↓reduceIte, hgt, ih ys]
          constructor
          · intro h; rw [hxy, h]
          · intro h; injection h

theorem cmpByteList_antisymm (xs ys : List UInt8) :
    cmpByteList xs ys = Ordering.lt ↔ cmpByteList ys xs = Ordering.gt := by
  induction xs generalizing ys with
  | nil =>
    cases ys <;> simp [cmpByteList]
  | cons x xs ih =>
    cases ys with
    | nil => simp [cmpByteList]
    | cons y ys =>
      unfold cmpByteList
      by_cases hlt : x.toNat < y.toNat
      · have hnotgt : ¬(y.toNat < x.toNat) := Nat.not_lt.mpr (Nat.le_of_lt hlt)
        simp [hlt, hnotgt]
      · by_cases hgt : y.toNat < x.toNat
        · simp [hlt, hgt]
        · simp [hlt, hgt, ih ys]

theorem cmpBytes_refl (a : ByteArray) : cmpBytes a a = Ordering.eq :=
  cmpByteList_refl a.data.toList

theorem cmpBytes_eq_iff (a b : ByteArray) : cmpBytes a b = Ordering.eq ↔ a = b := by
  unfold cmpBytes
  rw [cmpByteList_eq_iff]
  constructor
  · intro h
    cases a with | mk da =>
    cases b with | mk db =>
    cases da with | mk la =>
    cases db with | mk lb =>
    simp only at h
    subst h
    rfl
  · intro h; subst h; rfl

theorem cmpBytes_lt_iff_gt (a b : ByteArray) :
    cmpBytes a b = Ordering.lt ↔ cmpBytes b a = Ordering.gt :=
  cmpByteList_antisymm a.data.toList b.data.toList

theorem cmpByteList_lt_trans (xs ys zs : List UInt8) :
    cmpByteList xs ys = Ordering.lt →
    cmpByteList ys zs = Ordering.lt →
    cmpByteList xs zs = Ordering.lt := by
  induction xs generalizing ys zs with
  | nil =>
    cases ys with
    | nil => intro h; cases h
    | cons _ _ =>
      cases zs with
      | nil => intro _ h; cases h
      | cons _ _ => intro _ _; rfl
  | cons x xs ih =>
    cases ys with
    | nil => intro h; cases h
    | cons y ys =>
      cases zs with
      | nil => intro _ h; cases h
      | cons z zs =>
        unfold cmpByteList
        by_cases hxy : x.toNat < y.toNat
        · by_cases hyz : y.toNat < z.toNat
          · have hxz : x.toNat < z.toNat := Nat.lt_trans hxy hyz
            simp [hxz]
          · by_cases hyz' : z.toNat < y.toNat
            · intro _ h; simp [hyz, hyz'] at h
            · have hyzEq : y.toNat = z.toNat := Nat.le_antisymm (Nat.not_lt.mp hyz') (Nat.not_lt.mp hyz)
              have hxz : x.toNat < z.toNat := hyzEq ▸ hxy
              simp [hxz]
        · by_cases hxy' : y.toNat < x.toNat
          · intro h; simp [hxy, hxy'] at h
          · have hxyEq : x.toNat = y.toNat := Nat.le_antisymm (Nat.not_lt.mp hxy') (Nat.not_lt.mp hxy)
            by_cases hyz : y.toNat < z.toNat
            · have hxz : x.toNat < z.toNat := hxyEq.symm ▸ hyz
              simp [hxz]
            · by_cases hyz' : z.toNat < y.toNat
              · intro _ h; simp [hyz, hyz'] at h
              · have hxz : ¬(x.toNat < z.toNat) := hxyEq.symm ▸ hyz
                have hxz' : ¬(z.toNat < x.toNat) := hxyEq.symm ▸ hyz'
                simp only [hxy, hxy', hyz, hyz', hxz, hxz', ↓reduceIte]
                exact ih ys zs

theorem cmpBytes_lt_trans (a b c : ByteArray) :
    cmpBytes a b = Ordering.lt →
    cmpBytes b c = Ordering.lt →
    cmpBytes a c = Ordering.lt :=
  cmpByteList_lt_trans a.data.toList b.data.toList c.data.toList

theorem cmpBytes_gt_trans (a b c : ByteArray) :
    cmpBytes a b = Ordering.gt →
    cmpBytes b c = Ordering.gt →
    cmpBytes a c = Ordering.gt := by
  intro hab hbc
  exact (cmpBytes_lt_iff_gt c a).mp
    (cmpBytes_lt_trans c b a ((cmpBytes_lt_iff_gt c b).mpr hbc) ((cmpBytes_lt_iff_gt b a).mpr hab))

def bytesEq (a b : ByteArray) : Bool :=
  cmpBytes a b == Ordering.eq

def bytesLt (a b : ByteArray) : Bool :=
  cmpBytes a b == Ordering.lt

/-- 16 zero bytes (`NIL` entity prefix for intrinsic rows). -/
def NIL16 : Id16 := Id.run do
  let mut out := ByteArray.empty
  for _ in [:16] do
    out := out.push 0
  return out

/-- Encode a 16-byte `Id` into a 32-byte `GenId` inline value (`0x00*16 || id16`). -/
def genIdValue (id : Id16) : Val32 :=
  concatBytes NIL16 id

/-- 32-byte BLAKE3 content handle of raw bytes (`Blob::new(bytes).get_handle()`). -/
def blobHandle (bytes : ByteArray) : Val32 :=
  Blake3.hash bytes

/-- 32-byte BLAKE3 content handle of UTF-8 text (`Handle<UTF8String>`). -/
def utf8Handle (s : String) : Val32 :=
  Blake3.hashString s

/-- Construct a 64-byte `IntrinsicEntityRow`: `NIL16 || attr16 || val32`. -/
def canonicalRow64 (attr : Id16) (val : Val32) : ByteArray :=
  concatBytes (concatBytes NIL16 attr) val

/-- Construct a legacy 48-byte v1 pair: `attr16 || val32`. -/
def canonicalPair48 (attr : Id16) (val : Val32) : ByteArray :=
  concatBytes attr val

/-- Insert a byte row into a sorted list without duplicates (canonical set order). -/
def insertSortedUnique (x : ByteArray) : List ByteArray → List ByteArray
  | [] => [x]
  | y :: ys =>
    match cmpBytes x y with
    | Ordering.lt => x :: y :: ys
    | Ordering.eq => y :: ys
    | Ordering.gt => y :: insertSortedUnique x ys

/-- Sort and deduplicate canonical rows in unsigned byte-lexicographic order. -/
def sortUniqueRows (rows : List ByteArray) : List ByteArray :=
  rows.foldl (fun acc r => insertSortedUnique r acc) []

/-- Flatten a list of byte rows into one contiguous `ByteArray`. -/
def flattenRows (rows : List ByteArray) : ByteArray := Id.run do
  let mut out := ByteArray.empty
  for r in rows do
    for i in [:r.size] do
      out := out.push (r.get! i)
  return out

/-- Take the final 16 bytes of a 32-byte BLAKE3 digest as a TribleSpace `Id16`. -/
def last16 (digest : ByteArray) : Id16 :=
  sliceBytes digest (digest.size - 16) 16

/-- Canonical TribleSpace intrinsic entity ID (`triblespace_core::trible::build_intrinsic_entity`).
    Sorts and deduplicates 64-byte `NIL || A || V` rows, hashes their contiguous
    concatenation with BLAKE3, and returns the final 16 bytes. -/
def intrinsicId (pairs : List (Id16 × Val32)) : Id16 :=
  let rows := sortUniqueRows (pairs.map fun (a, v) => canonicalRow64 a v)
  last16 (Blake3.hash (flattenRows rows))

/-- Namespaced intrinsic entity ID (`build_namespaced_intrinsic_entity`).
    Prefixes `namespace` before the sorted, deduplicated 64-byte rows. -/
def namespacedIntrinsicId (namespaceBytes : ByteArray) (pairs : List (Id16 × Val32)) : Id16 :=
  let rows := sortUniqueRows (pairs.map fun (a, v) => canonicalRow64 a v)
  last16 (Blake3.hash (concatBytes namespaceBytes (flattenRows rows)))

/-- Legacy v1 intrinsic entity ID (`intrinsic_entity_id_v1`):
    sorts and deduplicates 48-byte `A || V` pairs and returns the final 16 bytes
    of their BLAKE3 digest. -/
def intrinsicIdV1 (pairs : List (Id16 × Val32)) : Id16 :=
  let rows := sortUniqueRows (pairs.map fun (a, v) => canonicalPair48 a v)
  last16 (Blake3.hash (flattenRows rows))

-- ============================================================================
-- Pinned Bootstrap Metadata Constants (`triblespace-core/src/metadata.rs`)
-- ============================================================================

def KIND_ATTRIBUTE       : Id16 := fromHex! "1611CA4D740B7077EE27EBDD5274074B"
def KIND_INLINE_ENCODING : Id16 := fromHex! "9A169BF2383E7B1A3E019808DFE3C2EB"
def KIND_BLOB_ENCODING   : Id16 := fromHex! "CE488DB0C494C7FDBF3DF1731AED68A6"

def ATTR_METADATA_ANCHOR         : Id16 := fromHex! "E16A3F51AF63084FFE1079E8A0BA57AB"
def ATTR_METADATA_NAME           : Id16 := fromHex! "7FB28C0B48E1924687857310EE230414"
def ATTR_METADATA_VALUE_ENCODING : Id16 := fromHex! "213F89E3F49628A105B3830BD3A6612C"
def ATTR_METADATA_BLOB_ENCODING  : Id16 := fromHex! "43C134652906547383054B1E31E23DF4"
def ATTR_METADATA_HASH_SCHEMA    : Id16 := fromHex! "51C08CFABB2C848CE0B4A799F0EFE5EA"
def ATTR_METADATA_TAG            : Id16 := fromHex! "91C50E9FBB1F73E892EBD5FFDE46C251"

def ENCODING_GENID  : Id16 := fromHex! "B08EE1D45EB081E8C47618178AFE0D81"
def HASH_BLAKE3     : Id16 := fromHex! "4160218D6C8F620652ECFBD7FDC7BDB3"
def BLOB_UTF8STRING : Id16 := fromHex! "8B173C65B7DB601A11E8A190BD774A79"
def BLOB_RAWBYTES   : Id16 := fromHex! "4C1BA1EB2FDCC637C2F269A46FCA2398"

-- ============================================================================
-- Language-Neutral Derived Schema & Attribute IDs
-- ============================================================================

/-- Derive the `MetaDescribe::id()` of `Handle<T>` for any blob encoding ID `blobEncodingId`
    (`triblespace-core/src/inline/encodings/hash.rs:314-320`). -/
def handleEncodingId (blobEncodingId : Id16) : Id16 :=
  intrinsicId [
    (ATTR_METADATA_BLOB_ENCODING, genIdValue blobEncodingId),
    (ATTR_METADATA_HASH_SCHEMA,   genIdValue HASH_BLAKE3),
    (ATTR_METADATA_TAG,           genIdValue KIND_INLINE_ENCODING)
  ]

/-- Derived inline encoding ID for `Handle<UTF8String>`. -/
def ENCODING_HANDLE_UTF8STRING : Id16 :=
  handleEncodingId BLOB_UTF8STRING

/-- Derived inline encoding ID for `Handle<RawBytes>`. -/
def ENCODING_HANDLE_RAWBYTES : Id16 :=
  handleEncodingId BLOB_RAWBYTES

/-- Language-neutral anchored attribute ID (`attributes! { "HEX" as name: Ty; }`,
    `triblespace-macros-common/src/attributes.rs:203-216`).
    Depends ONLY on `(anchor, valueEncoding, KIND_ATTRIBUTE)` — independent of
    programming language, field identifier, or module path. -/
def anchoredAttrId (anchor : Id16) (valueEncoding : Id16) : Id16 :=
  intrinsicId [
    (ATTR_METADATA_ANCHOR,         genIdValue anchor),
    (ATTR_METADATA_VALUE_ENCODING, genIdValue valueEncoding),
    (ATTR_METADATA_TAG,            genIdValue KIND_ATTRIBUTE)
  ]

/-- Convenience wrapper taking an uppercase/lowercase 32-hex anchor string. -/
def anchoredAttrIdHex (anchorHex : String) (valueEncoding : Id16) : Id16 :=
  anchoredAttrId (fromHex! anchorHex) valueEncoding

/-- Language-neutral bare name-derived attribute ID (`attributes! { name: Ty; }`,
    `triblespace-macros-common/src/attributes.rs:218-225`).
    Depends ONLY on `(utf8Handle name, valueEncoding, KIND_ATTRIBUTE)` —
    independent of programming language or module path. -/
def derivedAttrId (name : String) (valueEncoding : Id16) : Id16 :=
  intrinsicId [
    (ATTR_METADATA_NAME,           utf8Handle name),
    (ATTR_METADATA_VALUE_ENCODING, genIdValue valueEncoding),
    (ATTR_METADATA_TAG,            genIdValue KIND_ATTRIBUTE)
  ]

-- ============================================================================
-- Machine-Checked Structural Theorems
-- ============================================================================

theorem insertSortedUnique_nonempty (x : ByteArray) (xs : List ByteArray) :
    insertSortedUnique x xs ≠ [] := by
  cases xs with
  | nil => simp [insertSortedUnique]
  | cons y ys =>
    unfold insertSortedUnique
    cases cmpBytes x y <;> simp

theorem insertSortedUnique_idem (x : ByteArray) (xs : List ByteArray) :
    insertSortedUnique x (insertSortedUnique x xs) = insertSortedUnique x xs := by
  induction xs with
  | nil =>
    simp [insertSortedUnique, cmpBytes_refl]
  | cons y ys ih =>
    unfold insertSortedUnique
    cases hxy : cmpBytes x y with
    | lt =>
      simp [insertSortedUnique, hxy, cmpBytes_refl]
    | eq =>
      simp [insertSortedUnique, hxy]
    | gt =>
      simp [insertSortedUnique, hxy, ih]

theorem insertSortedUnique_comm (a b : ByteArray) (xs : List ByteArray) :
    insertSortedUnique a (insertSortedUnique b xs) =
    insertSortedUnique b (insertSortedUnique a xs) := by
  induction xs with
  | nil =>
    unfold insertSortedUnique
    cases hab : cmpBytes a b with
    | lt =>
      have hba : cmpBytes b a = Ordering.gt := (cmpBytes_lt_iff_gt a b).mp hab
      simp [insertSortedUnique, hab, hba]
    | eq =>
      have heq : a = b := (cmpBytes_eq_iff a b).mp hab
      subst heq
      simp [insertSortedUnique, cmpBytes_refl]
    | gt =>
      have hba : cmpBytes b a = Ordering.lt := (cmpBytes_lt_iff_gt b a).mpr hab
      simp [insertSortedUnique, hab, hba]
  | cons y ys ih =>
    unfold insertSortedUnique
    cases hay : cmpBytes a y with
    | lt =>
      cases hby : cmpBytes b y with
      | lt =>
        cases hab : cmpBytes a b with
        | lt =>
          have hba : cmpBytes b a = Ordering.gt := (cmpBytes_lt_iff_gt a b).mp hab
          simp [insertSortedUnique, hay, hby, hab, hba]
        | eq =>
          have heq : a = b := (cmpBytes_eq_iff a b).mp hab
          subst heq
          simp [insertSortedUnique, hay, cmpBytes_refl]
        | gt =>
          have hba : cmpBytes b a = Ordering.lt := (cmpBytes_lt_iff_gt b a).mpr hab
          simp [insertSortedUnique, hay, hby, hab, hba]
      | eq =>
        have hbyEq : b = y := (cmpBytes_eq_iff b y).mp hby
        subst hbyEq
        have hba : cmpBytes b a = Ordering.gt := (cmpBytes_lt_iff_gt a b).mp hay
        simp [insertSortedUnique, hay, cmpBytes_refl, hba]
      | gt =>
        have hya : cmpBytes y a = Ordering.gt := (cmpBytes_lt_iff_gt a y).mp hay
        have hba : cmpBytes b a = Ordering.gt := cmpBytes_gt_trans b y a hby hya
        simp [insertSortedUnique, hay, hby, hba]
    | eq =>
      have hayEq : a = y := (cmpBytes_eq_iff a y).mp hay
      subst hayEq
      cases hby : cmpBytes b a with
      | lt =>
        have hab : cmpBytes a b = Ordering.gt := (cmpBytes_lt_iff_gt b a).mp hby
        simp [insertSortedUnique, hby, hab, cmpBytes_refl]
      | eq =>
        have hbaEq : b = a := (cmpBytes_eq_iff b a).mp hby
        subst hbaEq
        simp [insertSortedUnique, cmpBytes_refl]
      | gt =>
        simp [insertSortedUnique, hby, cmpBytes_refl]
    | gt =>
      cases hby : cmpBytes b y with
      | lt =>
        have hyb : cmpBytes y b = Ordering.gt := (cmpBytes_lt_iff_gt b y).mp hby
        have hab : cmpBytes a b = Ordering.gt := cmpBytes_gt_trans a y b hay hyb
        simp [insertSortedUnique, hay, hby, hab]
      | eq =>
        have hbyEq : b = y := (cmpBytes_eq_iff b y).mp hby
        subst hbyEq
        simp [insertSortedUnique, hay, cmpBytes_refl]
      | gt =>
        simp [insertSortedUnique, hay, hby, ih]

theorem foldl_insertSortedUnique_comm (a : ByteArray) (rows : List ByteArray) (acc : List ByteArray) :
    rows.foldl (fun acc r => insertSortedUnique r acc) (insertSortedUnique a acc) =
    insertSortedUnique a (rows.foldl (fun acc r => insertSortedUnique r acc) acc) := by
  induction rows generalizing acc with
  | nil => rfl
  | cons r rs ih =>
    simp only [List.foldl_cons]
    rw [insertSortedUnique_comm r a acc, ih]

theorem sortUniqueRows_cons (r : ByteArray) (rs : List ByteArray) :
    sortUniqueRows (r :: rs) = insertSortedUnique r (sortUniqueRows rs) := by
  unfold sortUniqueRows
  simp only [List.foldl_cons]
  exact foldl_insertSortedUnique_comm r rs []

/-- Permuting the input rows never changes `sortUniqueRows`. -/
theorem sortUniqueRows_perm {xs ys : List ByteArray} (h : xs.Perm ys) :
    sortUniqueRows xs = sortUniqueRows ys := by
  induction h with
  | nil => rfl
  | cons x _ ih =>
    rw [sortUniqueRows_cons, sortUniqueRows_cons, ih]
  | swap x y l =>
    rw [sortUniqueRows_cons, sortUniqueRows_cons, sortUniqueRows_cons, sortUniqueRows_cons]
    exact insertSortedUnique_comm y x (sortUniqueRows l)
  | trans _ _ ih1 ih2 =>
    exact Eq.trans ih1 ih2

/-- **Theorem 1 (Order-Invariance of Intrinsic Entity IDs):**
    Any permutation of an entity's `(attribute, value)` facts produces the
    exact same TribleSpace intrinsic ID. -/
theorem intrinsicId_perm_invariant {p₁ p₂ : List (Id16 × Val32)} (h : p₁.Perm p₂) :
    intrinsicId p₁ = intrinsicId p₂ := by
  unfold intrinsicId
  rw [sortUniqueRows_perm (h.map _)]

/-- **Theorem 2 (Duplicate-Invariance of Intrinsic Entity IDs):**
    Repeating a fact `(a, v)` never changes the entity's TribleSpace intrinsic ID. -/
theorem intrinsicId_dup_invariant (pair : Id16 × Val32) (rest : List (Id16 × Val32)) :
    intrinsicId (pair :: pair :: rest) = intrinsicId (pair :: rest) := by
  unfold intrinsicId
  simp only [List.map_cons]
  rw [sortUniqueRows_cons, sortUniqueRows_cons, insertSortedUnique_idem]

/-- Anchored attribute derivation is an exact pure function of
    `(anchor, valueEncoding)` with no language or module-path input. -/
theorem anchoredAttrId_pure (anchor valueEncoding : Id16) :
    anchoredAttrId anchor valueEncoding =
      intrinsicId [
        (ATTR_METADATA_ANCHOR,         genIdValue anchor),
        (ATTR_METADATA_VALUE_ENCODING, genIdValue valueEncoding),
        (ATTR_METADATA_TAG,            genIdValue KIND_ATTRIBUTE)
      ] := rfl

/-- Bare derived attribute identity is an exact pure function of
    `(name, valueEncoding)` with no language or module-path input. -/
theorem derivedAttrId_pure (name : String) (valueEncoding : Id16) :
    derivedAttrId name valueEncoding =
      intrinsicId [
        (ATTR_METADATA_NAME,           utf8Handle name),
        (ATTR_METADATA_VALUE_ENCODING, genIdValue valueEncoding),
        (ATTR_METADATA_TAG,            genIdValue KIND_ATTRIBUTE)
      ] := rfl

end TribleId
