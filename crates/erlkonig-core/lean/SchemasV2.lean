import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Full 2/2 Zero-JSON `Schemas` Faculty (ABI v2 `HostBytes` + Lean Atreides WCOJ)

Migrates all 2 `Schemas` MCP tools (`schemas_list`, `schemas_show`) directly
onto ABI v2 (`HostBytes`):
- Zero `Lean.Data.Json` anywhere. Portable across Lean 4.15 and Lean 4.37.
- Preserves every additive metadata variant (`metadata::name`,
  `metadata::description`, `metadata::source_module`, `metadata::tag`, and
  reverse `grouped_by` members) deterministically sorted without letting query
  iteration order manufacture a single winning label.
- Strict open-world `GenId` decoding on `metadata::tag`, exact prefix
  resolution (rejecting empty, missing, and ambiguous prefixes), unknown-field
  rejection via `OP_ARG_KEYS`, and byte-for-byte parity with Rust
  `faculties::schema_catalog::mcp::Schemas`.
- Kernel-checked domain theorems (zero `sorry`).
-/

namespace SchemasV2

-- ============================================================================
-- Role and Metadata Attribute IDs (16 bytes each)
-- ============================================================================

/-- `faculties::schemas::atlas::DEFAULT_SCOPE_ID` -/
def SCHEMAS_ROLE : ByteArray := idBytes "37f3b30b4ef60e5adb07ff7961da4ef0"

/-- `triblespace_core::metadata` attributes -/
def ATTR_META_NAME          : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_META_DESCRIPTION   : ByteArray := idBytes "ae94660a55d2ee3c428d2bb299e02ec3"
def ATTR_META_SOURCE_MODULE : ByteArray := idBytes "bcb94c7439215641a3e9760ce3f4f432"
def ATTR_META_TAG           : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"

-- ============================================================================
-- Pure Domain Types, Helpers, and Kernel-Checked Theorems (Zero `sorry`)
-- ============================================================================

structure SchemasEntry where
  id            : String
  names         : List String
  descriptions  : List String
  sourceModules : List String
  tags          : List String
  members       : List String
  deriving BEq, Repr

inductive PrefixOutcome where
  | empty
  | missing (prefixStr : String)
  | unique (id : String)
  | ambiguous (prefixStr : String)
  deriving BEq, DecidableEq, Repr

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

def strListLt : List String → List String → Bool
  | [], [] => false
  | [], _ :: _ => true
  | _ :: _, [] => false
  | x :: xs, y :: ys =>
    if x == y then strListLt xs ys
    else decide (x < y)

def entryLe (a b : SchemasEntry) : Bool :=
  if a.names == b.names then decide (a.id ≤ b.id)
  else strListLt a.names b.names

def namesLabel (names : List String) : String :=
  joinSep " / " names

def renderListLine (row : SchemasEntry) : String :=
  let tags :=
    if row.tags.isEmpty then ""
    else " [tags: " ++ joinSep ", " row.tags ++ "]"
  let groupedBy :=
    if row.members.isEmpty then ""
    else " [groups: " ++ joinSep ", " row.members ++ "]"
  let description :=
    if row.descriptions.isEmpty then ""
    else " - " ++ joinSep " / " row.descriptions
  let sourceModule :=
    if row.sourceModules.isEmpty then ""
    else " @" ++ joinSep " / " row.sourceModules
  let variants :=
    if row.names.length > 1 then " [" ++ toString row.names.length ++ " name variants]"
    else ""
  row.id ++ " " ++ namesLabel row.names ++ variants ++ sourceModule ++ tags ++ groupedBy ++ description

def renderShowLines (row : SchemasEntry) : List String :=
  let base : List String := ["id: " ++ row.id]
  let nameLines := row.names.map fun n => "name: " ++ n
  let descLines := row.descriptions.map fun d => "description: " ++ d
  let modLines := row.sourceModules.map fun m => "source_module: " ++ m
  let tagLines :=
    if row.tags.isEmpty then []
    else ["tags: " ++ joinSep ", " row.tags]
  let groupLines :=
    if row.members.isEmpty then []
    else ["grouped_by: " ++ joinSep ", " row.members]
  base ++ nameLines ++ descLines ++ modLines ++ tagLines ++ groupLines

def classifyMatches (norm : String) : List String → PrefixOutcome
  | [] => .missing norm
  | [one] => .unique one
  | _ :: _ :: _ => .ambiguous norm

def resolvePrefixPure (rawPrefix : String) (candidates : List String) : PrefixOutcome :=
  let norm := toLowerStr (trimStr rawPrefix)
  if norm.isEmpty then .empty
  else
    let unique := sortDedupStrings candidates
    let matched := unique.filter fun id => id.startsWith norm
    classifyMatches norm matched

-- ============================================================================
-- Kernel-Checked Theorems (Zero `sorry`, at most [propext, Classical.choice, Quot.sound])
-- ============================================================================

theorem namesLabel_nil :
    namesLabel [] = "" := rfl

theorem namesLabel_singleton (n : String) :
    namesLabel [n] = n := rfl

theorem namesLabel_pair (a b : String) :
    namesLabel [a, b] = a ++ " / " ++ b := rfl

theorem renderShowLines_head_is_id (row : SchemasEntry) :
    (renderShowLines row).head? = some ("id: " ++ row.id) := by
  simp [renderShowLines]

theorem renderShowLines_minimal (id n : String) :
    renderShowLines {
      id := id, names := [n], descriptions := [], sourceModules := [], tags := [], members := []
    } = ["id: " ++ id, "name: " ++ n] := by
  simp [renderShowLines]

theorem renderListLine_minimal (id n : String) :
    renderListLine {
      id := id, names := [n], descriptions := [], sourceModules := [], tags := [], members := []
    } = id ++ " " ++ n := by
  simp [renderListLine, namesLabel, joinSep]

theorem renderListLine_two_variants (id a b : String) :
    renderListLine {
      id := id, names := [a, b], descriptions := [], sourceModules := [], tags := [], members := []
    } = id ++ " " ++ (a ++ " / " ++ b) ++ " [2 name variants]" := by
  have h2 : Nat.repr 2 = "2" := by decide
  simp [renderListLine, namesLabel, joinSep, h2]

theorem strListLt_irrefl (xs : List String) :
    strListLt xs xs = false := by
  induction xs with
  | nil => rfl
  | cons x rest ih =>
    simp [strListLt, ih]

theorem entryLe_refl (e : SchemasEntry) :
    entryLe e e = true := by
  simp [entryLe]

theorem classifyMatches_missing (norm : String) :
    classifyMatches norm [] = .missing norm := rfl

theorem classifyMatches_unique (norm id : String) :
    classifyMatches norm [id] = .unique id := rfl

theorem classifyMatches_ambiguous_never_picks_winner (norm a b : String) (rest : List String) :
    classifyMatches norm (a :: b :: rest) = .ambiguous norm := rfl

-- ============================================================================
-- Native Atreides WCOJ Queries over `SCHEMAS_ROLE`
-- ============================================================================

private def entityHexFromGenId? (raw32 : ByteArray) : Option String :=
  (decodeGenId16? raw32).map bytesToHex

private def queryAttrPairs (attr16 : ByteArray) : IO (List (String × ByteArray)) := do
  let vE : VarId := 0
  let vV : VarId := 1
  let c := leafPattern SCHEMAS_ROLE (.var vE) (.const (genId32 attr16)) (.var vV)
  let rows ← solveBatchedIO c
  let mut out : List (String × ByteArray) := []
  for r in rows do
    match r.get? vE, r.get? vV with
    | some e32, some v32 =>
      match entityHexFromGenId? e32 with
      | some eHex => out := out ++ [(eHex, v32)]
      | none => pure ()
    | _, _ => pure ()
  pure out

private def queryAttrForEntity (entityHex : String) (attr16 : ByteArray) : IO (List ByteArray) := do
  let vV : VarId := 0
  let c := leafPattern SCHEMAS_ROLE (.const (genId32 (idBytes entityHex))) (.const (genId32 attr16)) (.var vV)
  let rows ← solveBatchedIO c
  let mut out : List ByteArray := []
  for r in rows do
    match r.get? vV with
    | some v32 => out := out ++ [v32]
    | none => pure ()
  pure out

private def queryMembersForTag (tagHex : String) : IO (List String) := do
  let vE : VarId := 0
  let c := leafPattern SCHEMAS_ROLE (.var vE) (.const (genId32 ATTR_META_TAG)) (.const (genId32 (idBytes tagHex)))
  let rows ← solveBatchedIO c
  let mut out : List String := []
  for r in rows do
    match r.get? vE with
    | some e32 =>
      match entityHexFromGenId? e32 with
      | some eHex => out := out ++ [eHex]
      | none => pure ()
    | none => pure ()
  pure (sortDedupStrings out)

private def dedupHandles (hs : List ByteArray) : List ByteArray := Id.run do
  let mut out : List ByteArray := []
  let mut seen : List String := []
  for h in hs do
    let key := bytesToHex h
    if !seen.any (· == key) then
      seen := seen ++ [key]
      out := out ++ [h]
  pure out

private def readTextVariants (handles : List ByteArray) (field : String) (idHex : String) : IO (List String) := do
  let uniqueHandles := dedupHandles handles
  let mut texts : List String := []
  for h in uniqueHandles do
    match ← getUtf8Blob? h with
    | some s => texts := texts ++ [s]
    | none => throw (IO.userError s!"read Schemas {field} for {idHex}: blob unavailable or invalid UTF-8")
  pure (sortDedupStrings texts)

private def assocAdd (m : List (String × List α)) (key : String) (val : α) : List (String × List α) :=
  match m with
  | [] => [(key, [val])]
  | (k, vs) :: rest =>
    if k == key then (k, val :: vs) :: rest
    else (k, vs) :: assocAdd rest key val

private def assocGet (m : List (String × List α)) (key : String) : List α :=
  match m.find? (fun p => p.1 == key) with
  | some p => p.2
  | none => []

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) MCP Tools (ALL 2/2 Schemas Tools!)
-- ============================================================================

@[export erlkonig_schemas_v2_list]
def schemasV2List (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  if !(← isRolePresent SCHEMAS_ROLE) then
    throw (IO.userError "workspace collection role \"schemas\" is unconfigured")

  let namePairs ← queryAttrPairs ATTR_META_NAME
  let descPairs ← queryAttrPairs ATTR_META_DESCRIPTION
  let modPairs ← queryAttrPairs ATTR_META_SOURCE_MODULE
  let tagPairs ← queryAttrPairs ATTR_META_TAG

  let mut nameMap : List (String × List ByteArray) := []
  for (idHex, h) in namePairs do
    nameMap := assocAdd nameMap idHex h

  let mut descMap : List (String × List ByteArray) := []
  for (idHex, h) in descPairs do
    descMap := assocAdd descMap idHex h

  let mut modMap : List (String × List ByteArray) := []
  for (idHex, h) in modPairs do
    modMap := assocAdd modMap idHex h

  let mut tagMap : List (String × List String) := []
  let mut memberMap : List (String × List String) := []
  for (eHex, tagRaw) in tagPairs do
    match entityHexFromGenId? tagRaw with
    | some tHex =>
      tagMap := assocAdd tagMap eHex tHex
      memberMap := assocAdd memberMap tHex eHex
    | none => pure ()

  let mut entries : List SchemasEntry := []
  for (idHex, nameHandles) in nameMap do
    let names ← readTextVariants nameHandles "name" idHex
    let descriptions ← readTextVariants (assocGet descMap idHex) "description" idHex
    let sourceModules ← readTextVariants (assocGet modMap idHex) "source module" idHex
    let tags := sortDedupStrings (assocGet tagMap idHex)
    let members := sortDedupStrings (assocGet memberMap idHex)
    entries := entries ++ [{
      id := idHex
      names := names
      descriptions := descriptions
      sourceModules := sourceModules
      tags := tags
      members := members
    }]

  let sorted := sortBy entryLe entries
  let lines := sorted.map renderListLine
  if lines.isEmpty then
    pure ByteArray.empty
  else
    pure ((String.intercalate "\n" lines) ++ "\n").toUTF8

@[export erlkonig_schemas_v2_show]
def schemasV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id"]
  let rawPrefix ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  if !(← isRolePresent SCHEMAS_ROLE) then
    throw (IO.userError "workspace collection role \"schemas\" is unconfigured")

  let namePairs ← queryAttrPairs ATTR_META_NAME
  let candidates := namePairs.map (·.1)
  let idHex ← match resolvePrefixPure rawPrefix candidates with
    | .empty => throw (IO.userError "id prefix is empty")
    | .missing p => throw (IO.userError s!"no id matches prefix '{p}'")
    | .ambiguous p => throw (IO.userError s!"multiple ids match prefix '{p}'")
    | .unique matched => pure matched

  let nameHandles ← queryAttrForEntity idHex ATTR_META_NAME
  let names ← readTextVariants nameHandles "name" idHex
  if names.isEmpty then
    throw (IO.userError s!"resolved Schemas id {idHex} has no typed name")
  let descHandles ← queryAttrForEntity idHex ATTR_META_DESCRIPTION
  let descriptions ← readTextVariants descHandles "description" idHex
  let modHandles ← queryAttrForEntity idHex ATTR_META_SOURCE_MODULE
  let sourceModules ← readTextVariants modHandles "source module" idHex
  let tagRaws ← queryAttrForEntity idHex ATTR_META_TAG
  let tags := sortDedupStrings (tagRaws.filterMap entityHexFromGenId?)
  let members ← queryMembersForTag idHex

  let entry : SchemasEntry := {
    id := idHex
    names := names
    descriptions := descriptions
    sourceModules := sourceModules
    tags := tags
    members := members
  }
  let lines := renderShowLines entry
  pure ((String.intercalate "\n" lines) ++ "\n").toUTF8

end SchemasV2
