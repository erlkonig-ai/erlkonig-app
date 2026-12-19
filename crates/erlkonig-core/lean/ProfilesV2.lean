import Atreides
import AtreidesHost
import Blake3
import TribleId

/-!
# Zero-JSON Lean 4 Profiles Faculty (ABI v2: `HostBytes`, `b246c8b1`)

Migrates all 6 pure-pile, Secrets-independent `Profiles` MCP tools directly onto
ABI v2 (`HostBytes` + Lean `Atreides` WCOJ) over `PROFILES_ROLE`:
- `profiles_list`
- `profiles_use`
- `profiles_set`
- `profiles_unset`
- `profiles_secret_unset`
- `profiles_reconcile`

Leaves `profiles_show` (`show_secrets` decryption), `profiles_add` (`model_secret_version`
Secrets check), and `profiles_secret_set` (Secrets sealing) on built-in Rust.

Zero `Lean.Data.Json`, zero `BEq ByteArray` (uses `TribleId.bytesEq` throughout
for Lean 4.15 / 4.37 portability), zero `sorry`.
-/

namespace ProfilesV2

open Atreides
open AtreidesHost

-- ============================================================================
-- Role, Kind, and Attribute IDs (`faculties/src/schemas/headspace.rs`)
-- ============================================================================

def PROFILES_ROLE      : ByteArray := idBytes "0A497071DF78800A265608C70849828A"
def COGNITION_SCOPE_ID : ByteArray := idBytes "1CDB716A21EE56231CB454EF85BE93D3"

def KIND_LIVE_RECORD       : ByteArray := idBytes "B033F57E1A820DFB137A9685CDA38CAA"
def KIND_PROFILE_ANCHOR_ID : ByteArray := idBytes "140BB1AF97C1971819CAB83D8ACA6B65"
def KIND_CONFIG_ID         : ByteArray := idBytes "A8DCBFD625F386AA7CDFD62A81183E82"
def KIND_MODEL_PROFILE_ID  : ByteArray := idBytes "B08E356C4B08F44AB7EC177D47129447"

def ATTR_META_TAG        : ByteArray := idBytes "91C50E9FBB1F73E892EBD5FFDE46C251"
def ATTR_META_NAME       : ByteArray := idBytes "7FB28C0B48E1924687857310EE230414"
def ATTR_META_SUPERSEDES : ByteArray := idBytes "EA5308C6296520A185DE4E5019F779FB"

-- Unanchored (`unsafe as`) `playground_config` attributes
def ATTR_SYSTEM_PROMPT        : ByteArray := idBytes "950B556A74F71AC7CB008AB23FBB6544"
def ATTR_AUTHOR               : ByteArray := idBytes "F0F90572249284CD57E48580369DEB6D"
def ATTR_AUTHOR_ROLE          : ByteArray := idBytes "98A194178CFD7CBB915C1BC9EB561A7F"
def ATTR_PERSONA_ID           : ByteArray := idBytes "D1DC11B303725409AB8A30C6B59DB2D7"
def ATTR_ACTIVE_PROFILE_ID    : ByteArray := idBytes "79E1B50756FB64A30916E9353225E179"
def ATTR_POLL_MS              : ByteArray := idBytes "698519DFB681FABC3F06160ACAC9DA8E"
def ATTR_MODEL_PROFILE_ID     : ByteArray := idBytes "6691CF3F872C6107DCFAD0BCF7CDC1A0"
def ATTR_MODEL_NAME           : ByteArray := idBytes "85BE7BDA465B3CB0F800F76EEF8FAC9B"
def ATTR_MODEL_BASE_URL       : ByteArray := idBytes "B216CFBBF85AA1350B142D510E26268B"
def ATTR_MODEL_REASONING      : ByteArray := idBytes "BA4E05799CA2ACDCF3F9350FC8742F2F"
def ATTR_MODEL_STREAM         : ByteArray := idBytes "5F04F7A0EB4EBBE6161022B336F83513"
def ATTR_MODEL_CTX_WINDOW     : ByteArray := idBytes "F9CEA1A2E81D738BB125B4D144B7A746"
def ATTR_MODEL_MAX_OUTPUT     : ByteArray := idBytes "4200F6746B36F2784DEBA1555595D6AC"
def ATTR_MODEL_SAFETY_MARGIN  : ByteArray := idBytes "1FF004BB48F7A4F8F72541F4D4FA75FF"
def ATTR_MODEL_CHARS_PER_TOK  : ByteArray := idBytes "095FAECDB8FF205DF591DF594E593B01"
def ATTR_EXEC_DEFAULT_CWD     : ByteArray := idBytes "120F9C6BBB103FAFFB31A66E2ABC15E6"
def ATTR_EXEC_SANDBOX_PROFILE : ByteArray := idBytes "D18A351B6E03A460E4F400D97D285F96"

-- Language-neutral anchored (`as`) `playground_config` attributes (all GenId)
def ATTR_COGNITION_SCOPE : ByteArray :=
  TribleId.anchoredAttrIdHex "DAE53BDA7C5D7878AF846490BF3DC62F" TribleId.ENCODING_GENID
def ATTR_MODEL_SECRET_VER : ByteArray :=
  TribleId.anchoredAttrIdHex "740B82A5C35A7577171627F01F13A1BA" TribleId.ENCODING_GENID
def ATTR_TAVILY_SECRET_VER : ByteArray :=
  TribleId.anchoredAttrIdHex "7B2CAEA05A9B7247E86916E13372EDF1" TribleId.ENCODING_GENID
def ATTR_EXA_SECRET_VER : ByteArray :=
  TribleId.anchoredAttrIdHex "05C8F916018E3E4DDAD5D5F2DBE148B2" TribleId.ENCODING_GENID

-- Defaults (`faculties/src/schemas/headspace.rs`)
def DEFAULT_MODEL : String := "gpt-oss:120b"
def DEFAULT_BASE_URL : String := "http://localhost:11434/v1"
def DEFAULT_STREAM : Bool := false
def DEFAULT_CONTEXT_WINDOW_TOKENS : Nat := 32768
def DEFAULT_MAX_OUTPUT_TOKENS : Nat := 1024
def DEFAULT_CONTEXT_SAFETY_MARGIN_TOKENS : Nat := 512
def DEFAULT_CHARS_PER_TOKEN : Nat := 4
def DEFAULT_SYSTEM_PROMPT : String :=
  "You are a terminal-based agent. Respond with exactly one shell command per turn. You can include an optional leading comment block for context. Faculties are executable helper scripts in ./faculties; run them with no arguments to see usage and prefer them over ad-hoc commands when applicable."
def DEFAULT_AUTHOR : String := "agent"
def DEFAULT_AUTHOR_ROLE : String := "user"
def DEFAULT_POLL_MS : Nat := 1

-- ============================================================================
-- Pure Domain Algebra: Snapshots, Resolutions, Frontier, Validation, U256BE
-- ============================================================================

structure ProfileValue where
  anchor                    : String -- lowercase 32-hex Id
  name                      : String
  model                     : String
  baseUrl                   : String
  modelSecretVersion        : Option String
  reasoningEffort           : Option String
  stream                    : Bool
  contextWindowTokens       : Nat
  maxOutputTokens           : Nat
  contextSafetyMarginTokens : Nat
  charsPerToken             : Nat
  deriving BEq, DecidableEq, Repr

structure ConfigValue where
  activeProfile       : String -- lowercase 32-hex Id
  systemPrompt        : String
  cognitionScope      : String -- lowercase 32-hex Id
  author              : String
  authorRole          : String
  persona             : Option String
  pollMs              : Nat
  tavilySecretVersion : Option String
  exaSecretVersion    : Option String
  execDefaultCwd      : Option String
  execSandboxProfile  : Option String
  deriving BEq, DecidableEq, Repr

structure Snap (α : Type) where
  id           : String      -- lowercase 32-hex Id
  value        : α
  predecessors : List String -- sorted lowercase 32-hex Ids
  deriving BEq, DecidableEq, Repr

inductive Resolution (α : Type) where
  | missing
  | unique (snap : Snap α)
  | agreed (snaps : List (Snap α))
  | forked (snaps : List (Snap α))
  deriving BEq, DecidableEq, Repr

def resolveVariants [BEq α] : List (Snap α) → Resolution α
  | [] => .missing
  | [s] => .unique s
  | s :: rest =>
    if rest.all (fun x => x.value == s.value) then
      .agreed (s :: rest)
    else
      .forked (s :: rest)

def resolutionHeadIds : Resolution α → List String
  | .missing => []
  | .unique s => [s.id]
  | .agreed ss => ss.map (·.id)
  | .forked ss => ss.map (·.id)

def resolutionIsUniqueValue [BEq α] (res : Resolution α) (intended : α) : Bool :=
  match res with
  | .unique s => s.value == intended
  | _ => false

def resolutionSettledValue (label : String) : Resolution α → Except String (Option α)
  | .missing => .ok none
  | .unique s => .ok (some s.value)
  | .agreed ss =>
    match ss with
    | s :: _ => .ok (some s.value)
    | [] => .ok none
  | .forked ss =>
    let ids := String.intercalate ", " (ss.map (·.id))
    .error s!"{label} is forked across heads {ids}"

/-- Compute the typed observation-DAG frontier purely from `(candidates, edges)`:
    only edges whose successor and predecessor are both typed candidates hide
    the predecessor (`faculties/src/profiles.rs:typed_frontier`). -/
def typedFrontierPure (candidates : List String) (edges : List (String × String)) : List String :=
  let superseded := edges.filterMap fun (succ, pred) =>
    if candidates.contains succ && candidates.contains pred then some pred else none
  candidates.filter fun c => !superseded.contains c

def hasNul (s : String) : Bool :=
  s.toList.any (fun c => c.toNat == 0)

def validateNonNul (value field : String) : Except String Unit :=
  if hasNul value then .error s!"Profiles {field} contains NUL"
  else .ok ()

def validateRequiredTrimmed (value field : String) : Except String Unit :=
  if value.isEmpty || trimStr value != value || hasNul value then
    .error s!"Profiles {field} is empty, contains NUL, or has surrounding whitespace"
  else
    .ok ()

def validateProfileValue (v : ProfileValue) : Except String Unit := do
  validateRequiredTrimmed v.name "profile name"
  validateRequiredTrimmed v.model "model name"
  validateRequiredTrimmed v.baseUrl "model base URL"
  match v.reasoningEffort with
  | some eff => validateRequiredTrimmed eff "reasoning effort"
  | none => .ok ()

def validateConfigValue (v : ConfigValue) : Except String Unit := do
  validateNonNul v.systemPrompt "system prompt"
  validateRequiredTrimmed v.author "author"
  validateRequiredTrimmed v.authorRole "author role"
  match v.execDefaultCwd with
  | some cwd => validateNonNul cwd "execution cwd"
  | none => .ok ()

def defaultConfig (activeProfile : String) : ConfigValue :=
  { activeProfile := activeProfile
  , systemPrompt := DEFAULT_SYSTEM_PROMPT
  , cognitionScope := bytesToHex COGNITION_SCOPE_ID
  , author := DEFAULT_AUTHOR
  , authorRole := DEFAULT_AUTHOR_ROLE
  , persona := none
  , pollMs := DEFAULT_POLL_MS
  , tavilySecretVersion := none
  , exaSecretVersion := none
  , execDefaultCwd := some "/workspace"
  , execSandboxProfile := none
  }

def defaultProfile (anchor name : String) : ProfileValue :=
  { anchor := anchor
  , name := name
  , model := DEFAULT_MODEL
  , baseUrl := DEFAULT_BASE_URL
  , modelSecretVersion := none
  , reasoningEffort := none
  , stream := DEFAULT_STREAM
  , contextWindowTokens := DEFAULT_CONTEXT_WINDOW_TOKENS
  , maxOutputTokens := DEFAULT_MAX_OUTPUT_TOKENS
  , contextSafetyMarginTokens := DEFAULT_CONTEXT_SAFETY_MARGIN_TOKENS
  , charsPerToken := DEFAULT_CHARS_PER_TOKEN
  }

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

def u64ToU256BEList (n : Nat) : List UInt8 :=
  List.replicate 24 0 ++ u64ToBEBytes8 n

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

def isHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

def parseExactHexId? (raw : String) : Option String :=
  let s := toLowerStr (trimStr raw)
  if s.length == 32 && s.toList.all isHexChar && s != "00000000000000000000000000000000" then
    some s
  else
    none

-- ============================================================================
-- Kernel-Checked Theorems (Portable Lean 4.15 & 4.37, Axiom-Clean)
-- ============================================================================

theorem resolveVariants_nil [BEq α] :
    resolveVariants ([] : List (Snap α)) = .missing := rfl

theorem resolveVariants_singleton [BEq α] (s : Snap α) :
    resolveVariants [s] = .unique s := rfl

theorem resolveVariants_pair_equal (id1 id2 : String) (v : Nat) (p1 p2 : List String) :
    resolveVariants [{ id := id1, value := v, predecessors := p1 },
                     { id := id2, value := v, predecessors := p2 }] =
      .agreed [{ id := id1, value := v, predecessors := p1 },
               { id := id2, value := v, predecessors := p2 }] := by
  simp [resolveVariants]

theorem resolveVariants_pair_distinct (id1 id2 : String) (p1 p2 : List String) :
    resolveVariants [{ id := id1, value := (1 : Nat), predecessors := p1 },
                     { id := id2, value := (2 : Nat), predecessors := p2 }] =
      .forked [{ id := id1, value := (1 : Nat), predecessors := p1 },
               { id := id2, value := (2 : Nat), predecessors := p2 }] := by
  simp [resolveVariants]

theorem resolutionIsUniqueValue_agreed_false [BEq α] (ss : List (Snap α)) (v : α) :
    resolutionIsUniqueValue (.agreed ss) v = false := rfl

theorem resolutionIsUniqueValue_forked_false [BEq α] (ss : List (Snap α)) (v : α) :
    resolutionIsUniqueValue (.forked ss) v = false := rfl

theorem resolutionHeadIds_agreed_keeps_all (s1 s2 : Snap α) :
    resolutionHeadIds (.agreed [s1, s2]) = [s1.id, s2.id] := rfl

theorem resolutionSettledValue_forked_errors (label : String) (ss : List (Snap α)) :
    ∃ msg, resolutionSettledValue label (.forked ss) = .error msg :=
  ⟨_, rfl⟩

theorem typedFrontierPure_ignores_external_successor :
    typedFrontierPure ["a", "b"] [("ext", "a"), ("b", "a")] = ["b"] := by
  decide

theorem typedFrontierPure_keeps_unlinked_fork :
    typedFrontierPure ["a", "b", "c"] [("b", "a"), ("c", "a")] = ["b", "c"] := by
  decide

theorem u256BEList_roundtrip_32768 :
    u256BEListToU64? (u64ToU256BEList 32768) = some 32768 := by
  decide

theorem validateRequiredTrimmed_empty_fails (field : String) :
    ∃ msg, validateRequiredTrimmed "" field = .error msg :=
  ⟨s!"Profiles {field} is empty, contains NUL, or has surrounding whitespace",
    by simp [validateRequiredTrimmed]⟩

-- ============================================================================
-- Pure Sorting, Dedup, and Presentation Helpers
-- ============================================================================

private def insertSortedStr (x : String) : List String → List String
  | [] => [x]
  | y :: ys =>
    if x < y then x :: y :: ys
    else if x == y then y :: ys
    else y :: insertSortedStr x ys

private def sortDedupStrings (xs : List String) : List String :=
  xs.foldl (fun acc x => insertSortedStr x acc) []

private def insertBy (le : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if le x y then x :: y :: ys else y :: insertBy le x ys

private def sortBy (le : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertBy le x (sortBy le xs)

private def optionalVariants [BEq α] (xs : List α) : List (Option α) :=
  if xs.isEmpty then [none]
  else xs.map some

private def dedupPush [BEq α] (xs : List α) (x : α) : List α :=
  if xs.contains x then xs else xs ++ [x]

private def formatOptQuoted : Option String → String
  | some s => s!"\"{s}\""
  | none => "null"

private def formatSecretLines (role : String) (ver : Option String) : List String :=
  [ s!"  {role}_secret_version = {formatOptQuoted ver}"
  , s!"  {role}_api_key = {match ver with | none => "null" | some _ => "\"<redacted>\""}"
  ]

private def formatProfileLines (anchor : Option String) (p : ProfileValue) : List String :=
  [ s!"  profile_id = {formatOptQuoted anchor}"
  , s!"  profile_name = \"{p.name}\""
  , s!"  model = \"{p.model}\""
  , s!"  base_url = \"{p.baseUrl}\""
  ] ++ formatSecretLines "model" p.modelSecretVersion ++
  [ s!"  reasoning_effort = {formatOptQuoted p.reasoningEffort}"
  , s!"  stream = {if p.stream then "true" else "false"}"
  , s!"  context_window_tokens = {p.contextWindowTokens}"
  , s!"  max_output_tokens = {p.maxOutputTokens}"
  , s!"  context_safety_margin_tokens = {p.contextSafetyMarginTokens}"
  , s!"  chars_per_token = {p.charsPerToken}"
  ]

private def formatProfileResolutions
    (config : Resolution ConfigValue)
    (profiles : List (String × Resolution ProfileValue)) : List String :=
  let active : Option String := match config with
    | .unique s => some s.value.activeProfile
    | .agreed (s :: _) => some s.value.activeProfile
    | _ => none
  let configLines : List String := match config with
    | .missing => ["config\t<missing>"]
    | .unique s => [s!"config\t{s.id}\tactive={s.value.activeProfile}"]
    | .agreed ss =>
      let heads := String.intercalate "," (ss.map (·.id))
      [s!"config\t<agreed:{ss.length}>\theads={heads}"]
    | .forked ss =>
      let heads := String.intercalate "," (ss.map (·.id))
      let hdr := s!"config\t<forked:{ss.length}>\theads={heads}"
      let sub := ss.map fun s => s!"  head\t{s.id}\tactive={s.value.activeProfile}"
      hdr :: sub
  let rawRows : List (String × String) := profiles.map fun (anchor, res) =>
    let marker := if active == some anchor then "*" else " "
    match res with
    | .unique s =>
      (toLowerStr s.value.name, s!"{marker} {s.value.name}\t{anchor}\tsnapshot={s.id}")
    | .agreed ss =>
      match ss with
      | s :: _ =>
        let heads := String.intercalate "," (ss.map (·.id))
        (toLowerStr s.value.name, s!"{marker} {s.value.name}\t{anchor}\t[agreed:{ss.length}]\theads={heads}")
      | [] => ("", s!"! <missing>\t{anchor}")
    | .forked ss =>
      let heads := String.intercalate "," (ss.map (·.id))
      let names := sortDedupStrings (ss.map (·.value.name))
      let namesStr := String.intercalate " | " names
      ("", s!"! <forked:{ss.length}>\t{anchor}\theads={heads}\t{namesStr}")
    | .missing =>
      ("", s!"! <missing>\t{anchor}")
  let sortedRows := sortBy (fun a b =>
    if a.1 == b.1 then decide (a.2 ≤ b.2) else decide (a.1 < b.1)) rawRows
  configLines ++ sortedRows.map (·.2)

private def formatProfilesView
    (config : Resolution ConfigValue)
    (profiles : List (String × Resolution ProfileValue)) : Except String String := do
  let settledCfg? ← resolutionSettledValue "Profiles config" config
  let mut lines : List String := ["active:"]
  match settledCfg? with
  | none =>
    let defP := defaultProfile "01010101010101010101010101010101" "default"
    lines := lines ++ formatProfileLines none defP
    lines := lines ++ [
      "  tavily_secret_version = null",
      "  tavily_api_key = null",
      "  exa_secret_version = null",
      "  exa_api_key = null",
      "",
      "profiles:"
    ]
    lines := lines ++ formatProfileResolutions config profiles
  | some cfg =>
    let profRes ← match profiles.find? (fun p => p.1 == cfg.activeProfile) with
      | some (_, r) => .ok r
      | none => .error s!"unknown profile {cfg.activeProfile}"
    let profVal ← match ← resolutionSettledValue s!"profile {cfg.activeProfile}" profRes with
      | some p => .ok p
      | none => .error s!"profile {cfg.activeProfile} has no snapshot"
    lines := lines ++ formatProfileLines (some cfg.activeProfile) profVal
    lines := lines ++ formatSecretLines "tavily" cfg.tavilySecretVersion
    lines := lines ++ formatSecretLines "exa" cfg.exaSecretVersion
    lines := lines ++ ["", "profiles:"]
    lines := lines ++ formatProfileResolutions config profiles
  .ok ((String.intercalate "\n" lines) ++ "\n")

-- ============================================================================
-- Native Atreides WCOJ Queries over `PROFILES_ROLE`
-- ============================================================================

private def readTextOrFail (h : ByteArray) : IO String := do
  match ← getUtf8Blob? h with
  | some s => pure s
  | none => throw (IO.userError s!"read Profiles text payload {bytesToHex h}")

private def queryEntityAttrVals (eHex : String) (attr16 : ByteArray) : IO (List ByteArray) := do
  let vVal : VarId := 0
  let rows ← solveBatchedIO (leafPattern PROFILES_ROLE (.const (genId32 (idBytes eHex))) (.const (genId32 attr16)) (.var vVal))
  pure (rows.filterMap fun r => r.get? vVal)

private def queryEntityAttrIds (eHex : String) (attr16 : ByteArray) : IO (List String) := do
  let vals ← queryEntityAttrVals eHex attr16
  pure (sortDedupStrings (vals.filterMap fun v => (decodeGenId16? v).map bytesToHex))

private def queryEntityAttrHandles (eHex : String) (attr16 : ByteArray) : IO (List ByteArray) := do
  let vals ← queryEntityAttrVals eHex attr16
  let mut out : List ByteArray := []
  let mut seen : List String := []
  for h in vals do
    let k := bytesToHex h
    if !seen.contains k then
      seen := seen ++ [k]
      out := out ++ [h]
  pure out

private def directPredecessors (idHex : String) : IO (List String) :=
  queryEntityAttrIds idHex ATTR_META_SUPERSEDES

private def typedFrontierIO (candidates : List String) : IO (List String) := do
  let mut edges : List (String × String) := []
  for c in candidates do
    let preds ← directPredecessors c
    for p in preds do
      edges := edges ++ [(c, p)]
  pure (typedFrontierPure candidates edges)

private structure RawProfileRow where
  idHex   : String
  anchor  : String
  nameH   : ByteArray
  modelH  : ByteArray
  baseUrlH : ByteArray
  stream  : Nat
  ctxWin  : Nat
  maxOut  : Nat
  margin  : Nat
  cpt     : Nat

private def queryProfileRowsForAnchor (anchorHex : String) : IO (List RawProfileRow) := do
  let vId : VarId := 0
  let vName : VarId := 1
  let vModel : VarId := 2
  let vBase : VarId := 3
  let vStream : VarId := 4
  let vCtx : VarId := 5
  let vMaxOut : VarId := 6
  let vMargin : VarId := 7
  let vCpt : VarId := 8
  let rows ← solveBatchedIO (andIO [
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_LIVE_RECORD)),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_MODEL_PROFILE_ID)),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_PROFILE_ID)) (.const (genId32 (idBytes anchorHex))),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_META_NAME)) (.var vName),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_NAME)) (.var vModel),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_BASE_URL)) (.var vBase),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_STREAM)) (.var vStream),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_CTX_WINDOW)) (.var vCtx),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_MAX_OUTPUT)) (.var vMaxOut),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_SAFETY_MARGIN)) (.var vMargin),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_MODEL_CHARS_PER_TOK)) (.var vCpt)
  ])
  let mut out : List RawProfileRow := []
  for r in rows do
    match r.get? vId, r.get? vName, r.get? vModel, r.get? vBase,
          r.get? vStream, r.get? vCtx, r.get? vMaxOut, r.get? vMargin, r.get? vCpt with
    | some idV, some nH, some mH, some bH, some stV, some cwV, some moV, some mgV, some cpV =>
      match decodeGenId16? idV, u256BEToU64? stV, u256BEToU64? cwV, u256BEToU64? moV,
            u256BEToU64? mgV, u256BEToU64? cpV with
      | some id16, some st, some cw, some mo, some mg, some cp =>
        if st ≤ 1 then
          out := out ++ [{
            idHex := bytesToHex id16, anchor := anchorHex,
            nameH := nH, modelH := mH, baseUrlH := bH,
            stream := st, ctxWin := cw, maxOut := mo, margin := mg, cpt := cp
          }]
      | _, _, _, _, _, _ => pure ()
    | _, _, _, _, _, _, _, _, _ => pure ()
  pure out

private def profileReadingsForId (rows : List RawProfileRow) (idHex : String) : IO (List (Snap ProfileValue)) := do
  let preds ← directPredecessors idHex
  let modelSecrets := optionalVariants (← queryEntityAttrIds idHex ATTR_MODEL_SECRET_VER)
  let effortHs := optionalVariants (← queryEntityAttrHandles idHex ATTR_MODEL_REASONING)
  let mut snaps : List (Snap ProfileValue) := []
  for row in rows do
    if row.idHex == idHex then
      let name ← readTextOrFail row.nameH
      let model ← readTextOrFail row.modelH
      let baseUrl ← readTextOrFail row.baseUrlH
      for ms in modelSecrets do
        for effH in effortHs do
          let eff ← match effH with
            | some h => pure (some (← readTextOrFail h))
            | none => pure none
          let val : ProfileValue := {
            anchor := row.anchor, name := name, model := model, baseUrl := baseUrl,
            modelSecretVersion := ms, reasoningEffort := eff,
            stream := row.stream == 1,
            contextWindowTokens := row.ctxWin,
            maxOutputTokens := row.maxOut,
            contextSafetyMarginTokens := row.margin,
            charsPerToken := row.cpt
          }
          snaps := dedupPush snaps { id := idHex, value := val, predecessors := preds }
  pure snaps

private def currentProfile (anchorHex : String) : IO (Resolution ProfileValue) := do
  let rows ← queryProfileRowsForAnchor anchorHex
  let candidates := sortDedupStrings (rows.map (·.idHex))
  let frontier ← typedFrontierIO candidates
  let mut snaps : List (Snap ProfileValue) := []
  for idHex in frontier do
    for s in ← profileReadingsForId rows idHex do
      snaps := dedupPush snaps s
  pure (resolveVariants snaps)

private def allProfileAnchors : IO (List String) := do
  let vA : VarId := 0
  let declaredRows ← solveBatchedIO (andIO [
    leafPattern PROFILES_ROLE (.var vA) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_LIVE_RECORD)),
    leafPattern PROFILES_ROLE (.var vA) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_PROFILE_ANCHOR_ID))
  ])
  let vS : VarId := 0
  let vAnchor : VarId := 1
  let refRows ← solveBatchedIO (andIO [
    leafPattern PROFILES_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_LIVE_RECORD)),
    leafPattern PROFILES_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_MODEL_PROFILE_ID)),
    leafPattern PROFILES_ROLE (.var vS) (.const (genId32 ATTR_MODEL_PROFILE_ID)) (.var vAnchor)
  ])
  let mut ids : List String := []
  for r in declaredRows do
    match r.get? vA with
    | some v =>
      match decodeGenId16? v with
      | some id16 => ids := bytesToHex id16 :: ids
      | none => pure ()
    | none => pure ()
  for r in refRows do
    match r.get? vAnchor with
    | some v =>
      match decodeGenId16? v with
      | some id16 => ids := bytesToHex id16 :: ids
      | none => pure ()
    | none => pure ()
  pure (sortDedupStrings ids)

private def currentProfiles : IO (List (String × Resolution ProfileValue)) := do
  let anchors ← allProfileAnchors
  let mut out : List (String × Resolution ProfileValue) := []
  for a in anchors do
    out := out ++ [(a, ← currentProfile a)]
  pure out

private structure RawConfigRow where
  idHex        : String
  activeHex    : String
  sysPromptH   : ByteArray
  cogScopeHex  : String
  authorH      : ByteArray
  authorRoleH  : ByteArray
  pollMs       : Nat

private def queryConfigRows : IO (List RawConfigRow) := do
  let vId : VarId := 0
  let vAct : VarId := 1
  let vSys : VarId := 2
  let vCog : VarId := 3
  let vAuth : VarId := 4
  let vRole : VarId := 5
  let vPoll : VarId := 6
  let rows ← solveBatchedIO (andIO [
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_LIVE_RECORD)),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_CONFIG_ID)),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_ACTIVE_PROFILE_ID)) (.var vAct),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_SYSTEM_PROMPT)) (.var vSys),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_COGNITION_SCOPE)) (.var vCog),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_AUTHOR)) (.var vAuth),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_AUTHOR_ROLE)) (.var vRole),
    leafPattern PROFILES_ROLE (.var vId) (.const (genId32 ATTR_POLL_MS)) (.var vPoll)
  ])
  let mut out : List RawConfigRow := []
  for r in rows do
    match r.get? vId, r.get? vAct, r.get? vSys, r.get? vCog, r.get? vAuth, r.get? vRole, r.get? vPoll with
    | some idV, some actV, some sysH, some cogV, some authH, some roleH, some pollV =>
      match decodeGenId16? idV, decodeGenId16? actV, decodeGenId16? cogV, u256BEToU64? pollV with
      | some id16, some act16, some cog16, some poll =>
        out := out ++ [{
          idHex := bytesToHex id16,
          activeHex := bytesToHex act16,
          sysPromptH := sysH,
          cogScopeHex := bytesToHex cog16,
          authorH := authH,
          authorRoleH := roleH,
          pollMs := poll
        }]
      | _, _, _, _ => pure ()
    | _, _, _, _, _, _, _ => pure ()
  pure out

private def configReadingsForId (rows : List RawConfigRow) (idHex : String) : IO (List (Snap ConfigValue)) := do
  let preds ← directPredecessors idHex
  let personas := optionalVariants (← queryEntityAttrIds idHex ATTR_PERSONA_ID)
  let tavilies := optionalVariants (← queryEntityAttrIds idHex ATTR_TAVILY_SECRET_VER)
  let exas := optionalVariants (← queryEntityAttrIds idHex ATTR_EXA_SECRET_VER)
  let cwds := optionalVariants (← queryEntityAttrHandles idHex ATTR_EXEC_DEFAULT_CWD)
  let sandboxes := optionalVariants (← queryEntityAttrIds idHex ATTR_EXEC_SANDBOX_PROFILE)
  let mut snaps : List (Snap ConfigValue) := []
  for row in rows do
    if row.idHex == idHex then
      let sysPrompt ← readTextOrFail row.sysPromptH
      let author ← readTextOrFail row.authorH
      let authorRole ← readTextOrFail row.authorRoleH
      for p in personas do
        for tav in tavilies do
          for exa in exas do
            for cwdH in cwds do
              let cwd ← match cwdH with
                | some h => pure (some (← readTextOrFail h))
                | none => pure none
              for sb in sandboxes do
                let val : ConfigValue := {
                  activeProfile := row.activeHex,
                  systemPrompt := sysPrompt,
                  cognitionScope := row.cogScopeHex,
                  author := author,
                  authorRole := authorRole,
                  persona := p,
                  pollMs := row.pollMs,
                  tavilySecretVersion := tav,
                  exaSecretVersion := exa,
                  execDefaultCwd := cwd,
                  execSandboxProfile := sb
                }
                snaps := dedupPush snaps { id := idHex, value := val, predecessors := preds }
  pure snaps

private def currentConfig : IO (Resolution ConfigValue) := do
  let rows ← queryConfigRows
  let candidates := sortDedupStrings (rows.map (·.idHex))
  let frontier ← typedFrontierIO candidates
  let mut snaps : List (Snap ConfigValue) := []
  for idHex in frontier do
    for s in ← configReadingsForId rows idHex do
      snaps := dedupPush snaps s
  pure (resolveVariants snaps)

-- ============================================================================
-- Staging Helpers (Single-Role Intrinsic Snapshot Writes)
-- ============================================================================

private def stageProfileSnapshot (v : ProfileValue) (predecessors : List String) : IO String := do
  match validateProfileValue v with
  | .error e => throw (IO.userError e)
  | .ok () => pure ()
  let nameH ← putUtf8Blob v.name
  let modelH ← putUtf8Blob v.model
  let baseH ← putUtf8Blob v.baseUrl
  let mut rows : List (ByteArray × ByteArray) := [
    (ATTR_META_TAG, genId32 KIND_LIVE_RECORD),
    (ATTR_META_TAG, genId32 KIND_MODEL_PROFILE_ID),
    (ATTR_MODEL_PROFILE_ID, genId32 (idBytes v.anchor)),
    (ATTR_META_NAME, nameH),
    (ATTR_MODEL_NAME, modelH),
    (ATTR_MODEL_BASE_URL, baseH),
    (ATTR_MODEL_STREAM, u64ToU256BE (if v.stream then 1 else 0)),
    (ATTR_MODEL_CTX_WINDOW, u64ToU256BE v.contextWindowTokens),
    (ATTR_MODEL_MAX_OUTPUT, u64ToU256BE v.maxOutputTokens),
    (ATTR_MODEL_SAFETY_MARGIN, u64ToU256BE v.contextSafetyMarginTokens),
    (ATTR_MODEL_CHARS_PER_TOK, u64ToU256BE v.charsPerToken)
  ]
  match v.modelSecretVersion with
  | some s => rows := rows ++ [(ATTR_MODEL_SECRET_VER, genId32 (idBytes s))]
  | none => pure ()
  match v.reasoningEffort with
  | some eff =>
    let effH ← putUtf8Blob eff
    rows := rows ++ [(ATTR_MODEL_REASONING, effH)]
  | none => pure ()
  for p in sortDedupStrings predecessors do
    rows := rows ++ [(ATTR_META_SUPERSEDES, genId32 (idBytes p))]
  let newId ← stageIntrinsicEntity PROFILES_ROLE rows
  pure (bytesToHex newId)

private def stageConfigSnapshot (v : ConfigValue) (predecessors : List String) : IO String := do
  match validateConfigValue v with
  | .error e => throw (IO.userError e)
  | .ok () => pure ()
  let sysH ← putUtf8Blob v.systemPrompt
  let authH ← putUtf8Blob v.author
  let roleH ← putUtf8Blob v.authorRole
  let mut rows : List (ByteArray × ByteArray) := [
    (ATTR_META_TAG, genId32 KIND_LIVE_RECORD),
    (ATTR_META_TAG, genId32 KIND_CONFIG_ID),
    (ATTR_ACTIVE_PROFILE_ID, genId32 (idBytes v.activeProfile)),
    (ATTR_SYSTEM_PROMPT, sysH),
    (ATTR_COGNITION_SCOPE, genId32 (idBytes v.cognitionScope)),
    (ATTR_AUTHOR, authH),
    (ATTR_AUTHOR_ROLE, roleH),
    (ATTR_POLL_MS, u64ToU256BE v.pollMs)
  ]
  match v.persona with
  | some s => rows := rows ++ [(ATTR_PERSONA_ID, genId32 (idBytes s))]
  | none => pure ()
  match v.tavilySecretVersion with
  | some s => rows := rows ++ [(ATTR_TAVILY_SECRET_VER, genId32 (idBytes s))]
  | none => pure ()
  match v.exaSecretVersion with
  | some s => rows := rows ++ [(ATTR_EXA_SECRET_VER, genId32 (idBytes s))]
  | none => pure ()
  match v.execDefaultCwd with
  | some cwd =>
    let cwdH ← putUtf8Blob cwd
    rows := rows ++ [(ATTR_EXEC_DEFAULT_CWD, cwdH)]
  | none => pure ()
  match v.execSandboxProfile with
  | some s => rows := rows ++ [(ATTR_EXEC_SANDBOX_PROFILE, genId32 (idBytes s))]
  | none => pure ()
  for p in sortDedupStrings predecessors do
    rows := rows ++ [(ATTR_META_SUPERSEDES, genId32 (idBytes p))]
  let newId ← stageIntrinsicEntity PROFILES_ROLE rows
  pure (bytesToHex newId)

private def replaceProfileEntry
    (profiles : List (String × Resolution ProfileValue))
    (anchor : String)
    (res : Resolution ProfileValue) : List (String × Resolution ProfileValue) :=
  profiles.map fun (a, r) => if a == anchor then (a, res) else (a, r)

private def unwrapExcept (r : Except String α) : IO α :=
  match r with
  | .ok v => pure v
  | .error e => throw (IO.userError e)

private def requireProfilesRole : IO Unit := do
  if !(← isRolePresent PROFILES_ROLE) then
    throw (IO.userError "workspace collection role \"profiles\" is unconfigured")

private def requireSettledProfile (res : Resolution ProfileValue) (anchor : String) : IO ProfileValue := do
  match ← unwrapExcept (resolutionSettledValue s!"profile {anchor}" res) with
  | some p => pure p
  | none => throw (IO.userError s!"profile {anchor} has no snapshot")

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) MCP Tools (6/6 Pure-Pile Profiles Tools!)
-- ============================================================================

@[export erlkonig_profiles_v2_list]
def profilesV2List (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs []
  requireProfilesRole
  let cfg ← currentConfig
  let profs ← currentProfiles
  let lines := formatProfileResolutions cfg profs
  pure ((String.intercalate "\n" lines) ++ "\n").toUTF8

@[export erlkonig_profiles_v2_use]
def profilesV2Use (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["profile"]
  let raw ← match ← argStr? "profile" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `profile`")
  requireProfilesRole
  let profs ← currentProfiles
  let anchor ← match parseExactHexId? raw with
    | some idHex =>
      let res ← currentProfile idHex
      let _ ← requireSettledProfile res idHex
      pure idHex
    | none =>
      let needle := toLowerStr (trimStr raw)
      let mut matchedAnchors : List String := []
      for (a, res) in profs do
        let name? := match res with
          | .unique s => some s.value.name
          | .agreed (s :: _) => some s.value.name
          | _ => none
        match name? with
        | some nm =>
          if toLowerStr nm == needle then
            matchedAnchors := matchedAnchors ++ [a]
        | none => pure ()
      match matchedAnchors with
      | [] => throw (IO.userError s!"unknown profile \"{raw}\"")
      | [one] => pure one
      | _ => throw (IO.userError s!"profile name \"{raw}\" is ambiguous; use the full anchor id")
  let targetRes ← currentProfile anchor
  let _ ← requireSettledProfile targetRes anchor
  let cfgRes ← currentConfig
  let existing? ← unwrapExcept (resolutionSettledValue "Profiles config" cfgRes)
  match existing? with
  | some cfg =>
    if cfg.activeProfile == anchor then
      let out ← unwrapExcept (formatProfilesView cfgRes profs)
      return out.toUTF8
    let nextCfg := { cfg with activeProfile := anchor }
    let heads := resolutionHeadIds cfgRes
    let newId ← stageConfigSnapshot nextCfg heads
    let nextCfgRes : Resolution ConfigValue := .unique { id := newId, value := nextCfg, predecessors := sortDedupStrings heads }
    let out ← unwrapExcept (formatProfilesView nextCfgRes profs)
    pure out.toUTF8
  | none =>
    let nextCfg := defaultConfig anchor
    let newId ← stageConfigSnapshot nextCfg []
    let nextCfgRes : Resolution ConfigValue := .unique { id := newId, value := nextCfg, predecessors := [] }
    let out ← unwrapExcept (formatProfilesView nextCfgRes profs)
    pure out.toUTF8

private def requireU64Value (field : String) : IO Nat := do
  match ← argPathInt? ["value"] with
  | some i =>
    if i < 0 then
      throw (IO.userError s!"value for `{field}` must be a non-negative integer")
    pure i.toNat
  | none => throw (IO.userError s!"missing integer field `value` for `{field}`")

@[export erlkonig_profiles_v2_set]
def profilesV2Set (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["field", "value"]
  let field ← match ← argStr? "field" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `field`")
  requireProfilesRole
  let cfgRes ← currentConfig
  let cfg ← match ← unwrapExcept (resolutionSettledValue "Profiles config" cfgRes) with
    | some c => pure c
    | none => throw (IO.userError "Profiles has no active configuration; add a profile first")
  let profs ← currentProfiles
  let profRes ← currentProfile cfg.activeProfile
  let current ← requireSettledProfile profRes cfg.activeProfile
  let changed ← match field with
    | "model" =>
      let v ← match ← argStr? "value" with
        | some s => pure s
        | none => throw (IO.userError "missing string `value` for `model`")
      pure { current with model := v }
    | "base-url" =>
      let v ← match ← argStr? "value" with
        | some s => pure s
        | none => throw (IO.userError "missing string `value` for `base-url`")
      pure { current with baseUrl := v }
    | "reasoning-effort" =>
      let v ← match ← argStr? "value" with
        | some s => pure s
        | none => throw (IO.userError "missing string `value` for `reasoning-effort`")
      pure { current with reasoningEffort := some (trimStr v) }
    | "stream" =>
      let v ← match ← argBool? "value" with
        | some b => pure b
        | none => throw (IO.userError "missing boolean `value` for `stream`")
      pure { current with stream := v }
    | "context-window-tokens" =>
      let n ← requireU64Value field
      pure { current with contextWindowTokens := n }
    | "max-output-tokens" =>
      let n ← requireU64Value field
      pure { current with maxOutputTokens := n }
    | "prompt-safety-margin-tokens" =>
      let n ← requireU64Value field
      pure { current with contextSafetyMarginTokens := n }
    | "prompt-chars-per-token" =>
      let n ← requireU64Value field
      pure { current with charsPerToken := n }
    | other =>
      throw (IO.userError s!"unknown Profiles field `{other}`")
  if changed == current then
    let out ← unwrapExcept (formatProfilesView cfgRes profs)
    return out.toUTF8
  let heads := resolutionHeadIds profRes
  let newId ← stageProfileSnapshot changed heads
  let nextProfRes : Resolution ProfileValue :=
    .unique { id := newId, value := changed, predecessors := sortDedupStrings heads }
  let nextProfs := replaceProfileEntry profs cfg.activeProfile nextProfRes
  let out ← unwrapExcept (formatProfilesView cfgRes nextProfs)
  pure out.toUTF8

@[export erlkonig_profiles_v2_unset]
def profilesV2Unset (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["field"]
  let field ← match ← argStr? "field" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `field`")
  if field != "reasoning-effort" then
    throw (IO.userError s!"unsupported unset field `{field}`; expected `reasoning-effort`")
  requireProfilesRole
  let cfgRes ← currentConfig
  let cfg ← match ← unwrapExcept (resolutionSettledValue "Profiles config" cfgRes) with
    | some c => pure c
    | none => throw (IO.userError "Profiles has no active configuration; add a profile first")
  let profs ← currentProfiles
  let profRes ← currentProfile cfg.activeProfile
  let current ← requireSettledProfile profRes cfg.activeProfile
  let changed := { current with reasoningEffort := none }
  if changed == current then
    let out ← unwrapExcept (formatProfilesView cfgRes profs)
    return out.toUTF8
  let heads := resolutionHeadIds profRes
  let newId ← stageProfileSnapshot changed heads
  let nextProfRes : Resolution ProfileValue :=
    .unique { id := newId, value := changed, predecessors := sortDedupStrings heads }
  let nextProfs := replaceProfileEntry profs cfg.activeProfile nextProfRes
  let out ← unwrapExcept (formatProfilesView cfgRes nextProfs)
  pure out.toUTF8

@[export erlkonig_profiles_v2_secret_unset]
def profilesV2SecretUnset (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["role"]
  let roleStr ← match ← argStr? "role" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `role`")
  let roleLabel ← match roleStr with
    | "model" => pure "Model"
    | "tavily" => pure "Tavily"
    | "exa" => pure "Exa"
    | other => throw (IO.userError s!"unknown secret role `{other}`")
  requireProfilesRole
  let cfgRes ← currentConfig
  let cfg ← match ← unwrapExcept (resolutionSettledValue "Profiles config" cfgRes) with
    | some c => pure c
    | none => throw (IO.userError "Profiles has no active configuration; add a profile first")
  let profRes ← currentProfile cfg.activeProfile
  let prof ← requireSettledProfile profRes cfg.activeProfile
  match roleStr with
  | "model" =>
    if prof.modelSecretVersion.isNone then
      return (s!"{roleLabel} credential is already unset\n").toUTF8
    let changed := { prof with modelSecretVersion := none }
    let _ ← stageProfileSnapshot changed (resolutionHeadIds profRes)
    pure (s!"{roleLabel} credential unset\n").toUTF8
  | "tavily" =>
    if cfg.tavilySecretVersion.isNone then
      return (s!"{roleLabel} credential is already unset\n").toUTF8
    let changed := { cfg with tavilySecretVersion := none }
    let _ ← stageConfigSnapshot changed (resolutionHeadIds cfgRes)
    pure (s!"{roleLabel} credential unset\n").toUTF8
  | _ =>
    if cfg.exaSecretVersion.isNone then
      return (s!"{roleLabel} credential is already unset\n").toUTF8
    let changed := { cfg with exaSecretVersion := none }
    let _ ← stageConfigSnapshot changed (resolutionHeadIds cfgRes)
    pure (s!"{roleLabel} credential unset\n").toUTF8

@[export erlkonig_profiles_v2_reconcile]
def profilesV2Reconcile (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["snapshot"]
  let rawPrefix ← match ← argStr? "snapshot" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `snapshot`")
  requireProfilesRole
  let norm := toLowerStr (trimStr rawPrefix)
  if norm.isEmpty then
    throw (IO.userError "id prefix is empty")
  let cfgRows ← queryConfigRows
  let anchors ← allProfileAnchors
  let mut allIds : List String := cfgRows.map (·.idHex)
  let mut profRowMap : List (String × List RawProfileRow) := []
  for a in anchors do
    let r ← queryProfileRowsForAnchor a
    profRowMap := profRowMap ++ [(a, r)]
    allIds := allIds ++ r.map (·.idHex)
  let uniqueIds := sortDedupStrings allIds
  let matched := uniqueIds.filter fun id => id.startsWith norm
  let chosen ← match matched with
    | [] => throw (IO.userError s!"no id matches prefix '{norm}'")
    | [one] => pure one
    | _ => throw (IO.userError s!"multiple ids match prefix '{norm}'")

  let cfgSnaps ← if cfgRows.any (fun r => r.idHex == chosen) then
      configReadingsForId cfgRows chosen
    else
      pure []
  let mut profSnaps : List (Snap ProfileValue) := []
  for (_, rows) in profRowMap do
    if rows.any (fun r => r.idHex == chosen) then
      profSnaps := profSnaps ++ (← profileReadingsForId rows chosen)

  let cfgRes ← currentConfig
  let profs ← currentProfiles
  match cfgSnaps, profSnaps with
  | [], [] => throw (IO.userError s!"unknown Profiles snapshot {chosen}")
  | [snap], [] =>
    if resolutionIsUniqueValue cfgRes snap.value then
      let out ← unwrapExcept (formatProfilesView cfgRes profs)
      return out.toUTF8
    let heads := resolutionHeadIds cfgRes
    let newId ← stageConfigSnapshot snap.value heads
    let nextCfgRes : Resolution ConfigValue :=
      .unique { id := newId, value := snap.value, predecessors := sortDedupStrings heads }
    let out ← unwrapExcept (formatProfilesView nextCfgRes profs)
    pure out.toUTF8
  | [], [snap] =>
    let curProf ← currentProfile snap.value.anchor
    if resolutionIsUniqueValue curProf snap.value then
      let out ← unwrapExcept (formatProfilesView cfgRes profs)
      return out.toUTF8
    let heads := resolutionHeadIds curProf
    let newId ← stageProfileSnapshot snap.value heads
    let nextProfRes : Resolution ProfileValue :=
      .unique { id := newId, value := snap.value, predecessors := sortDedupStrings heads }
    let nextProfs := replaceProfileEntry profs snap.value.anchor nextProfRes
    let out ← unwrapExcept (formatProfilesView cfgRes nextProfs)
    pure out.toUTF8
  | cs, ps =>
    throw (IO.userError s!"Profiles snapshot {chosen} has {cs.length + ps.length} readings; choose a snapshot with one complete value")

end ProfilesV2
