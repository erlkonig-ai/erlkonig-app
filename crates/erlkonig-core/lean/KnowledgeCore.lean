import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Knowledge Core Domain Model, Citation Parser, Frontier Audit, and Proofs (Zero JSON)

Pure zero-JSON domain types, schema constants, citation parser
(`#link("(wiki|knowledge):(?:kind:)?<32-hex>")`), line-level `unifiedDiff`,
`FrontierModel` link classification & research-health projections, and
12 kernel-checked domain theorems (zero `sorry`, portable across Lean 4.15
and Lean 4.37).
-/

namespace KnowledgeCore

-- ============================================================================
-- Roles, Kinds, Tags, and Schema Attribute IDs (16 bytes each)
-- ============================================================================

def KNOWLEDGE_ROLE : ByteArray := idBytes "5e2e291c8cd660400d807e916edeaf1d"
def RELATIONS_ROLE : ByteArray := idBytes "a36ab53b3f9b4d52ac6bd473c1f8c4f1"

def KIND_VERSION_ID        : ByteArray := idBytes "1aa0310347edfed7874e8bfecc6438cf"
def TAG_ARCHIVED_ID        : ByteArray := idBytes "480cb6a663c709478a26a8b49f366c3f"
def KIND_REVISION          : ByteArray := idBytes "f2442f00fb816ae01ec450aa5ffe806f"
def KIND_AUTHORSHIP        : ByteArray := idBytes "46130a9ec858d471273bab519c6fe01a"
def KIND_SOURCE_PROVENANCE : ByteArray := idBytes "02b3830db64357ed4d6a6aa6abccf271"

def TAG_SPECS : List (String × String) :=
  [ ("1aa0310347edfed7874e8bfecc6438cf", "version")
  , ("1a7fb717fbfca81ca3aa7d3d186acc8f", "hypothesis")
  , ("72ce6b03e39a8aac37bc0c4015ed54e2", "critique")
  , ("243ae22c5e020f61ebbc8c0481bf05a4", "finding")
  , ("8871c1709ebfcdd2588369003d3964de", "paper")
  , ("7d58eba4e1e4a1ef868c3c4a58aec22e", "source")
  , ("c86bcf906d270403a0a2083bb95b3552", "concept")
  , ("f8172cc4e495817ab52d2920199ef4bd", "experiment")
  , ("480cb6a663c709478a26a8b49f366c3f", "archived")
  ]

-- Metadata & Attestation attributes (`unsafe as`)
def ATTR_META_TAG        : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_META_NAME       : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_META_CREATED_AT : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_META_SUPERSEDES : ByteArray := idBytes "ea5308c6296520a185de4e5019f779fb"
def ATTR_SIGNED_BY       : ByteArray := idBytes "adb4ffad247c886848161297eff5a05b"

-- Wiki / Knowledge attributes
def ATTR_WIKI_REVISION : ByteArray :=
  TribleId.anchoredAttrIdHex "FF2DD2D2E71E8CD4AC45C0667FECAF4A" TribleId.ENCODING_GENID
def ATTR_WIKI_FRAGMENT               : ByteArray := idBytes "ebfc56d50b748e38a14f5fc768f1b9c1"
def ATTR_WIKI_CONTENT                : ByteArray := idBytes "6dbbe746b7dd7a4793ca098ab882f553"
def ATTR_WIKI_TITLE                  : ByteArray := idBytes "78babef1792531a2e51a372d96fe5f3e"
def ATTR_WIKI_REFERENCES_FILE_CONTENT : ByteArray := idBytes "c61ca2f2a70103fd79e97c2f88b854d8"
def ATTR_WIKI_AUTHOR                 : ByteArray := idBytes "838cc157ffdd37c6ac7cc5a472e43adb"

-- Relations schema constants (for `knowledge_history` writer labels)
def KIND_PERSON_ID           : ByteArray := idBytes "d8adde47121f4e7868017463ec860726"
def KIND_ORGANISATION        : ByteArray := idBytes "05af2d04b026ccc832b787fe43eb6301"
def KIND_GROUP               : ByteArray := idBytes "2cee877c6c996ce66b4572ce8863df04"
def KIND_PERSON_PROFILE      : ByteArray := idBytes "beff639d71f2af70bc01e0dbe99c0304"
def KIND_ORGANISATION_PROFILE : ByteArray := idBytes "143316ed50aed8c0b08be55d86d785fb"
def KIND_GROUP_SNAPSHOT      : ByteArray := idBytes "a42e379e89d2f3a52eea7a40771b51bf"
def ATTR_PROFILE_OF          : ByteArray := idBytes "6bb0306aa13b62f7e5490aeb255430e3"
def ATTR_GROUP_SNAPSHOT_OF   : ByteArray := idBytes "d944552b560826095bceafdaace6df66"

-- ============================================================================
-- Pure Domain Types
-- ============================================================================

structure AuthorshipRecord where
  id         : String
  author     : Option String
  authoredAt : Option ByteArray

structure RevisionRecord where
  id              : String
  title           : ByteArray
  content         : ByteArray
  tags            : List String
  supersedes      : List String
  author          : Option String
  native          : Bool
  legacyCreatedAt : List ByteArray
  authorships     : List AuthorshipRecord

structure EntryRecord where
  roots    : List String
  members  : List String
  frontier : List RevisionRecord

inductive OtherKind where
  | tag
  | author
  | authorship
  deriving BEq, DecidableEq, Repr

def OtherKind.label : OtherKind → String
  | .tag => "tag"
  | .author => "author"
  | .authorship => "authorship"

inductive LinkResolution where
  | missing
  | unique (idx : Nat)
  | ambiguous (indices : List Nat)
  deriving BEq, DecidableEq, Repr

inductive LinkClass where
  | live (idx : Nat)
  | ambiguous (indices : List Nat)
  | retired (idx : Nat)
  | legacy (entries : List Nat) (retired : Bool)
  | unwritten (kind : Option OtherKind)
  deriving BEq, DecidableEq, Repr

def LinkClass.isBreakage : LinkClass → Bool
  | .retired _ => true
  | _ => false

structure FrontierState where
  revision : String
  title    : String
  tags     : List String
  links    : List String

structure FrontierEntry where
  label  : String
  states : List FrontierState
  active : Bool

structure LinkReference where
  source      : String
  sourceEntry : Nat
  sourceTitle : String
  target      : String
  linkClass   : LinkClass

structure LinkAudit where
  states    : Nat
  total     : Nat
  live      : Nat
  ambiguous : List LinkReference
  retired   : List LinkReference
  legacy    : List LinkReference
  unwritten : List LinkReference
  incoming  : List Nat

structure FrontierModel where
  entries   : List FrontierEntry
  selectors : List (String × List Nat)
  anchors   : List (String × List Nat)
  kinds     : List (String × OtherKind)

-- ============================================================================
-- Basic List / String / Byte Helpers (Lean 4.15 & 4.37 Portable)
-- ============================================================================

def joinSep (sep : String) : List String → String
  | [] => ""
  | [x] => x
  | x :: y :: rest => x ++ sep ++ joinSep sep (y :: rest)

def insertBy (le : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if le x y then x :: y :: ys else y :: insertBy le x ys

def sortBy (le : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertBy le x (sortBy le xs)

def dedupSorted [BEq α] : List α → List α
  | [] => []
  | [x] => [x]
  | x :: y :: xs =>
    if x == y then dedupSorted (y :: xs) else x :: dedupSorted (y :: xs)

def sortDedupStrings (xs : List String) : List String :=
  dedupSorted (sortBy (fun a b => decide (a ≤ b)) xs)

def sortDedupNats (xs : List Nat) : List Nat :=
  dedupSorted (sortBy (fun a b => decide (a ≤ b)) xs)

def bytesLe (a b : ByteArray) : Bool := Id.run do
  let n := if a.size < b.size then a.size else b.size
  for i in [0:n] do
    let av := (a.get! i).toNat
    let bv := (b.get! i).toNat
    if av < bv then return true
    if av > bv then return false
  return a.size ≤ b.size

def sortDedupBytes (xs : List ByteArray) : List ByteArray :=
  letI : BEq ByteArray := ⟨TribleId.bytesEq⟩
  dedupSorted (sortBy bytesLe xs)

def isAsciiHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

def isAsciiIdentStart (c : Char) : Bool :=
  ('a' ≤ c && c ≤ 'z') || ('A' ≤ c && c ≤ 'Z') || c == '_'

def isAsciiIdentCont (c : Char) : Bool :=
  isAsciiIdentStart c || ('0' ≤ c && c ≤ '9')

def isAllHex (s : String) : Bool :=
  !s.isEmpty && s.toList.all isAsciiHexChar

def shortChars (s : String) (n : Nat) : String :=
  charsToStr (s.toList.take n)

def padRight (s : String) (width : Nat) : String :=
  let len := s.toList.length
  if len ≥ width then s
  else s ++ charsToStr (List.replicate (width - len) ' ')

def padLeft (s : String) (width : Nat) : String :=
  let len := s.toList.length
  if len ≥ width then s
  else charsToStr (List.replicate (width - len) ' ') ++ s

def bankersRoundPct (num den : Nat) : Nat :=
  if den == 0 then 0
  else
    let scaled := 100 * num
    let q := scaled / den
    let r := scaled % den
    let twice := 2 * r
    if twice > den then q + 1
    else if twice < den then q
    else if q % 2 == 1 then q + 1 else q

def tagSpecId? (nameLower : String) : Option String :=
  (TAG_SPECS.find? fun p => p.2 == nameLower).map (·.1)

def tagSpecLabel? (idHex : String) : Option String :=
  (TAG_SPECS.find? fun p => p.1 == idHex).map (·.2)

def EntryRecord.label (e : EntryRecord) : String :=
  match e.roots with
  | r :: _ => r
  | [] => match e.members with | m :: _ => m | [] => ""

def FrontierEntry.title (e : FrontierEntry) : String :=
  let titles := sortDedupStrings (e.states.map (·.title))
  match titles with
  | [single] => single
  | many => "FORK: " ++ joinSep " | " many

-- ============================================================================
-- Exact `#link("(wiki|knowledge):(?:kind:)?<32-hex>")` Citation Extractor
-- ============================================================================

private def consumePrefix (cs pre : List Char) : Option (List Char) :=
  match pre with
  | [] => some cs
  | p :: ps =>
    match cs with
    | c :: rest => if c == p then consumePrefix rest ps else none
    | [] => none

private def takeExactHex32 (cs : List Char) : Option (String × List Char) :=
  let rec go : Nat → List Char → List Char → Option (String × List Char)
    | 0, acc, rest => some (toLowerStr (charsToStr acc.reverse), rest)
    | n + 1, acc, c :: rest =>
      if isAsciiHexChar c then go n (c :: acc) rest else none
    | _ + 1, _, [] => none
  go 32 [] cs

private def takeKindPrefix (cs : List Char) : Option (String × List Char) :=
  match cs with
  | c :: rest =>
    if isAsciiIdentStart c then
      let rec go (acc : List Char) : List Char → Option (String × List Char)
        | ':' :: after => some (toLowerStr (charsToStr acc.reverse), after)
        | x :: xs => if isAsciiIdentCont x then go (x :: acc) xs else none
        | [] => none
      go [c] rest
    else none
  | [] => none

private def parseLinkAt (cs : List Char) : Option (Option String × String × List Char) := do
  let afterOpen ← consumePrefix cs ['#', 'l', 'i', 'n', 'k', '(', '"']
  let afterScheme ←
    match consumePrefix afterOpen ['w', 'i', 'k', 'i', ':'] with
    | some r => some r
    | none => consumePrefix afterOpen ['k', 'n', 'o', 'w', 'l', 'e', 'd', 'g', 'e', ':']
  -- Try direct 32-hex first; if not followed by `")`, try optional `kind:<32-hex>")`.
  match takeExactHex32 afterScheme with
  | some (idHex, '"' :: ')' :: rest) => some (none, idHex, rest)
  | _ =>
    let (kind, afterKind) ← takeKindPrefix afterScheme
    let (idHex, afterId) ← takeExactHex32 afterKind
    match afterId with
    | '"' :: ')' :: rest => some (some kind, idHex, rest)
    | _ => none

/-- Extract `(Option kindLower, idLowerHex)` pairs from `#link("...")` citations. -/
def extractLinkCitations (content : String) : List (Option String × String) :=
  let rec scan : Nat → List Char → List (Option String × String) → List (Option String × String)
    | 0, _, acc => acc.reverse
    | _ + 1, [], acc => acc.reverse
    | n + 1, cs@(_ :: tail), acc =>
      match parseLinkAt cs with
      | some (kindOpt, idHex, rest) => scan n rest ((kindOpt, idHex) :: acc)
      | none => scan n tail acc
  let cs := content.toList
  scan (cs.length + 1) cs []

/-- Sorted, deduplicated 32-hex target IDs matching `schemas::wiki::extract_link_targets`. -/
def extractLinkTargets (content : String) : List String :=
  sortDedupStrings ((extractLinkCitations content).map (·.2))

-- ============================================================================
-- Exact Line-by-Line `unifiedDiff` (Matching `knowledge/operations.rs:1540`)
-- ============================================================================

def splitRustLines (s : String) : List String :=
  if s.isEmpty then []
  else
    let trimmed := if s.endsWith "\n" then charsToStr (s.toList.dropLast) else s
    let raw := trimmed.splitOn "\n"
    raw.map fun line =>
      if line.endsWith "\r" then charsToStr (line.toList.dropLast) else line

def unifiedDiffLines : List String → List String → List String
  | [], [] => []
  | l :: ls, [] => ("-" ++ l) :: unifiedDiffLines ls []
  | [], r :: rs => ("+" ++ r) :: unifiedDiffLines [] rs
  | l :: ls, r :: rs =>
    if l == r then
      (" " ++ l) :: unifiedDiffLines ls rs
    else
      ("-" ++ l) :: ("+" ++ r) :: unifiedDiffLines ls rs

def unifiedDiff (old new : String) : List String :=
  unifiedDiffLines (splitRustLines old) (splitRustLines new)

-- ============================================================================
-- FrontierModel Pure Classification & Audit
-- ============================================================================

private def listGet? : List α → Nat → Option α
  | [], _ => none
  | x :: _, 0 => some x
  | _ :: xs, n + 1 => listGet? xs n

private def assocLookup (m : List (String × α)) (k : String) : Option α :=
  (m.find? fun p => p.1 == k).map (·.2)

def FrontierModel.resolve (m : FrontierModel) (target : String) : LinkResolution :=
  match assocLookup m.selectors target with
  | none => .missing
  | some [one] => .unique one
  | some many => .ambiguous many

def FrontierModel.classify (m : FrontierModel) (target : String) : LinkClass :=
  match m.resolve target with
  | .unique idx =>
    match listGet? m.entries idx with
    | some e => if e.active then .live idx else .retired idx
    | none => .unwritten none
  | .ambiguous cands => .ambiguous cands
  | .missing =>
    match assocLookup m.anchors target with
    | some idxs =>
      let anyActive := idxs.any fun i => (listGet? m.entries i).map (·.active) |>.getD false
      .legacy idxs (!anyActive)
    | none => .unwritten (assocLookup m.kinds target)

def FrontierModel.activeCount (m : FrontierModel) : Nat :=
  (m.entries.filter (·.active)).length

def FrontierModel.stateCount (m : FrontierModel) : Nat :=
  (m.entries.filter (·.active)).foldl (fun acc e => acc + e.states.length) 0

private def incAt (xs : List Nat) (idx : Nat) : List Nat :=
  match xs, idx with
  | [], _ => []
  | x :: rest, 0 => (x + 1) :: rest
  | x :: rest, n + 1 => x :: incAt rest n

def FrontierModel.audit (m : FrontierModel) : LinkAudit := Id.run do
  let mut states : Nat := 0
  let mut total : Nat := 0
  let mut live : Nat := 0
  let mut ambiguous : List LinkReference := []
  let mut retired : List LinkReference := []
  let mut legacy : List LinkReference := []
  let mut unwritten : List LinkReference := []
  let mut incoming : List Nat := List.replicate m.entries.length 0
  let mut idx : Nat := 0
  for entry in m.entries do
    if entry.active then
      for st in entry.states do
        states := states + 1
        for target in st.links do
          total := total + 1
          let cls := m.classify target
          let ref : LinkReference := {
            source := st.revision
            sourceEntry := idx
            sourceTitle := st.title
            target := target
            linkClass := cls
          }
          match cls with
          | .live targetIdx =>
            live := live + 1
            if targetIdx != idx then
              incoming := incAt incoming targetIdx
          | .ambiguous _ => ambiguous := ambiguous ++ [ref]
          | .retired _ => retired := retired ++ [ref]
          | .legacy _ _ => legacy := legacy ++ [ref]
          | .unwritten _ => unwritten := unwritten ++ [ref]
    idx := idx + 1
  pure {
    states := states
    total := total
    live := live
    ambiguous := ambiguous
    retired := retired
    legacy := legacy
    unwritten := unwritten
    incoming := incoming
  }

def FrontierModel.unreferenced (m : FrontierModel) (a : LinkAudit) : List Nat := Id.run do
  let mut out : List Nat := []
  let mut idx : Nat := 0
  for entry in m.entries do
    if entry.active && a.incoming.getD idx 0 == 0 then
      out := out ++ [idx]
    idx := idx + 1
  pure out

-- ============================================================================
-- Kernel-Checked Domain Theorems (Zero `sorry`, Portable Lean 4.15 & 4.37)
-- ============================================================================

theorem linkClass_isBreakage_iff_retired (c : LinkClass) :
    c.isBreakage = true ↔ ∃ idx, c = .retired idx := by
  cases c with
  | live _ => simp [LinkClass.isBreakage]
  | ambiguous _ => simp [LinkClass.isBreakage]
  | retired i => simp [LinkClass.isBreakage]
  | legacy _ _ => simp [LinkClass.isBreakage]
  | unwritten _ => simp [LinkClass.isBreakage]

theorem otherKind_labels_distinct :
    OtherKind.tag.label ≠ OtherKind.author.label ∧
    OtherKind.tag.label ≠ OtherKind.authorship.label ∧
    OtherKind.author.label ≠ OtherKind.authorship.label := by
  decide

theorem unifiedDiffLines_nil :
    unifiedDiffLines [] [] = [] := by
  simp [unifiedDiffLines]

theorem unifiedDiffLines_same (xs : List String) :
    unifiedDiffLines xs xs = xs.map (fun s => " " ++ s) := by
  induction xs with
  | nil => simp [unifiedDiffLines]
  | cons x rest ih =>
    simp [unifiedDiffLines, ih]

theorem unifiedDiffLines_add_only (xs : List String) :
    unifiedDiffLines [] xs = xs.map (fun s => "+" ++ s) := by
  induction xs with
  | nil => simp [unifiedDiffLines]
  | cons x rest ih =>
    simp [unifiedDiffLines, ih]

theorem unifiedDiffLines_del_only (xs : List String) :
    unifiedDiffLines xs [] = xs.map (fun s => "-" ++ s) := by
  induction xs with
  | nil => simp [unifiedDiffLines]
  | cons x rest ih =>
    simp [unifiedDiffLines, ih]

theorem frontierEntryTitle_single (lbl rev t : String) :
    FrontierEntry.title {
      label := lbl
      states := [{ revision := rev, title := t, tags := [], links := [] }]
      active := true
    } = t := by
  simp [FrontierEntry.title, sortDedupStrings, sortBy, insertBy, dedupSorted]

theorem bankersRoundPct_zero_den (num : Nat) :
    bankersRoundPct num 0 = 0 := rfl

theorem bankersRoundPct_zero_num (den : Nat) :
    bankersRoundPct 0 den = 0 := by
  cases den with
  | zero => rfl
  | succ d => simp [bankersRoundPct]

theorem tagSpecLabel_archived :
    tagSpecLabel? "480cb6a663c709478a26a8b49f366c3f" = some "archived" := by
  decide

theorem extractLinkTargets_plain_wiki :
    extractLinkTargets "see #link(\"wiki:0B7BAAC2A1D34E5F8091A2B3C4D5E6F7\")[x]" =
      ["0b7baac2a1d34e5f8091a2b3c4d5e6f7"] := by
  decide

theorem extractLinkTargets_typed_knowledge :
    extractLinkTargets "#link(\"knowledge:cites:AABBCCDDEEFF00112233445566778899\")[y]" =
      ["aabbccddeeff00112233445566778899"] := by
  decide

end KnowledgeCore
