import Atreides
import AtreidesHost
import TribleId

open Atreides
open AtreidesHost

/-!
# Relations Core Domain Model, Calendar Codec, and Kernel-Checked Proofs (Zero JSON)

Pure zero-JSON domain types, schema constants, snapshot-DAG head resolution,
settled identity equivalence (with contradiction & mixed-fork safety),
profile patch semantics, UTC Gregorian <-> `NsTAIInterval` calendar codec
(`parseWhen` / `formatWhen`), intrinsic core row builders, and kernel-checked
domain theorems (zero `sorry`, portable across Lean 4.15 and Lean 4.37).
-/

namespace RelationsCore

-- ============================================================================
-- Role, Kind, and Schema Attribute IDs (16 bytes each)
-- ============================================================================

def RELATIONS_ROLE : ByteArray := idBytes "a36ab53b3f9b4d52ac6bd473c1f8c4f1"

-- Entry & record kinds
def KIND_PERSON_ID              : ByteArray := idBytes "d8adde47121f4e7868017463ec860726"
def KIND_GROUP                  : ByteArray := idBytes "2cee877c6c996ce66b4572ce8863df04"
def KIND_COLONY                 : ByteArray := idBytes "5f55cc32689703641bc0f9bd08a6521d"
def KIND_PERSON_PROFILE         : ByteArray := idBytes "beff639d71f2af70bc01e0dbe99c0304"
def KIND_PERSON_LIFECYCLE       : ByteArray := idBytes "717dced8539a871037affc7893f6ff9f"
def KIND_GROUP_SNAPSHOT         : ByteArray := idBytes "a42e379e89d2f3a52eea7a40771b51bf"
def KIND_IDENTITY_VERDICT       : ByteArray := idBytes "4bead16c2fdbbdeb7ba37b464594e1ce"
def KIND_ORGANISATION           : ByteArray := idBytes "05af2d04b026ccc832b787fe43eb6301"
def KIND_ORGANISATION_PROFILE   : ByteArray := idBytes "143316ed50aed8c0b08be55d86d785fb"
def KIND_ORGANISATION_LIFECYCLE : ByteArray := idBytes "988c281689d3e96e8ceadbb3c2331bf9"
def KIND_TIE                    : ByteArray := idBytes "815ffaa5359e559f0bc3d6d34282fa4a"

-- Metadata attributes (`triblespace_core::metadata`)
def ATTR_META_TAG         : ByteArray := idBytes "91c50e9fbb1f73e892ebd5ffde46c251"
def ATTR_META_NAME        : ByteArray := idBytes "7fb28c0b48e1924687857310ee230414"
def ATTR_META_DESCRIPTION : ByteArray := idBytes "ae94660a55d2ee3c428d2bb299e02ec3"
def ATTR_META_CREATED_AT  : ByteArray := idBytes "9b1e79dfd065f643954141593cd8b9e0"
def ATTR_META_STARTED_AT  : ByteArray := idBytes "06973030aca83a7b2b4fc8bebb31f77a"
def ATTR_META_FINISHED_AT : ByteArray := idBytes "9b06aa4060ef9928a923fc7e6a6b6438"
def ATTR_META_SUPERSEDES  : ByteArray := idBytes "ea5308c6296520a185de4e5019f779fb"

-- Profile attributes (`unsafe as`)
def ATTR_PROFILE_OF            : ByteArray := idBytes "6bb0306aa13b62f7e5490aeb255430e3"
def ATTR_PROFILE_ALIAS         : ByteArray := idBytes "8663728605f1212e3b454d0e7f09fb76"
def ATTR_PROFILE_AFFINITY      : ByteArray := idBytes "96101f2e1a20978bebd12bb97d6e84f6"
def ATTR_PROFILE_TEAMS_USER_ID : ByteArray := idBytes "9dba8faef649e33919bc708f943f0c2d"
def ATTR_PROFILE_EMAIL         : ByteArray := idBytes "962f91429ce0432204b12e9a041e56a8"
def ATTR_PROFILE_PHONE         : ByteArray := idBytes "140a6aad3f1845694f33b00d97b9af40"
def ATTR_PROFILE_FIRST_NAME    : ByteArray := idBytes "f0ad0bbfac4c4c899637573dc965622e"
def ATTR_PROFILE_LAST_NAME     : ByteArray := idBytes "764dd765142b3f4725b614bd3b9118ec"
def ATTR_PROFILE_DISPLAY_NAME  : ByteArray := idBytes "dc0916cb5f640984efe359a33105ca9a"
def ATTR_PROFILE_COMPANY       : ByteArray := idBytes "e3d486bd7c9c088d908df1b9e1f4d925"
def ATTR_PROFILE_POSITION      : ByteArray := idBytes "173b771d35fee90b83f2731dd3c59ef8"
def ATTR_PROFILE_URL           : ByteArray := idBytes "5a71c103e026fc1ac01e35edac274a5c"

-- Lifecycle, Group, and Identity attributes (`unsafe as`)
def ATTR_LIFECYCLE_OF      : ByteArray := idBytes "36e4966da6704aa84c44a3e4e8deb70f"
def ATTR_LIFECYCLE_RETIRED : ByteArray := idBytes "639bd621c86b6b6c39f08d6e97026988"
def ATTR_GROUP_MEMBER      : ByteArray := idBytes "ef5b6f8429fa30d503ba8b8f3abd5fd9"
def ATTR_GROUP_SNAPSHOT_OF : ByteArray := idBytes "d944552b560826095bceafdaace6df66"
def ATTR_IDENTITY_LOW      : ByteArray := idBytes "31b34a0c3b2129da19ecef84961e92ec"
def ATTR_IDENTITY_HIGH     : ByteArray := idBytes "86b8ef9da613c443c27a1a9519222cbe"
def ATTR_IDENTITY_SAME     : ByteArray := idBytes "efbe40002918177dcbaaec2d20d223fd"
def ATTR_TIE_AUTHOR        : ByteArray := idBytes "838cc157ffdd37c6ac7cc5a472e43adb"

-- Anchored attributes (`as` — derived natively via `TribleId.anchoredAttrIdHex`)
def ATTR_SOURCE : ByteArray :=
  TribleId.anchoredAttrIdHex "686FD344CD64C3F9C981C4028B1B6B9E" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_TIE_SUBJECT : ByteArray :=
  TribleId.anchoredAttrIdHex "D7CA017BA6369F110379E1320B1AA61D" TribleId.ENCODING_GENID
def ATTR_TIE_RELATION : ByteArray :=
  TribleId.anchoredAttrIdHex "7278FD19BD137641D5D94FA86C4F6FF7" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_TIE_OBJECT : ByteArray :=
  TribleId.anchoredAttrIdHex "40346386D20D0A57678D3DD04D3303F0" TribleId.ENCODING_GENID
def ATTR_TIE_ROLE : ByteArray :=
  TribleId.anchoredAttrIdHex "A2EC40FBF0E4278A68D424B327E0D50A" TribleId.ENCODING_HANDLE_UTF8STRING

-- ============================================================================
-- Pure Domain Types
-- ============================================================================

inductive EntryKind where
  | person
  | organisation
  deriving BEq, DecidableEq, Repr

def EntryKind.anchorTag : EntryKind → ByteArray
  | .person => KIND_PERSON_ID
  | .organisation => KIND_ORGANISATION

def EntryKind.profileTag : EntryKind → ByteArray
  | .person => KIND_PERSON_PROFILE
  | .organisation => KIND_ORGANISATION_PROFILE

def EntryKind.lifecycleTag : EntryKind → ByteArray
  | .person => KIND_PERSON_LIFECYCLE
  | .organisation => KIND_ORGANISATION_LIFECYCLE

def EntryKind.noun : EntryKind → String
  | .person => "person"
  | .organisation => "organisation"

inductive PeopleFilter where
  | active
  | all
  | retired
  deriving BEq, DecidableEq, Repr

inductive ProfileField where
  | aliases
  | affinities
  | firstName
  | lastName
  | displayName
  | note
  | teamsUserIds
  | emails
  | phones
  | company
  | position
  | profileUrls
  deriving BEq, DecidableEq, Repr

def ProfileField.rustDebugName : ProfileField → String
  | .aliases => "Aliases"
  | .affinities => "Affinities"
  | .firstName => "FirstName"
  | .lastName => "LastName"
  | .displayName => "DisplayName"
  | .note => "Note"
  | .teamsUserIds => "TeamsUserIds"
  | .emails => "Emails"
  | .phones => "Phones"
  | .company => "Company"
  | .position => "Position"
  | .profileUrls => "ProfileUrls"

structure ProfileInput where
  label        : String := ""
  aliases      : List String := []
  affinities   : List String := []
  firstName    : Option String := none
  lastName     : Option String := none
  displayName  : Option String := none
  note         : Option String := none
  teamsUserIds : List String := []
  emails       : List String := []
  phones       : List String := []
  company      : Option String := none
  position     : Option String := none
  profileUrls  : List String := []
  deriving BEq, Repr

structure ProfilePatch where
  label        : Option String := none
  aliases      : Option (List String) := none
  affinities   : Option (List String) := none
  firstName    : Option String := none
  lastName     : Option String := none
  displayName  : Option String := none
  note         : Option String := none
  teamsUserIds : Option (List String) := none
  emails       : Option (List String) := none
  phones       : Option (List String) := none
  company      : Option String := none
  position     : Option String := none
  profileUrls  : Option (List String) := none
  clear        : List ProfileField := []
  deriving BEq, Repr

structure ProfileSnapshot where
  id           : String
  person       : String
  label        : ByteArray
  aliases      : List ByteArray
  affinities   : List ByteArray
  firstName    : Option ByteArray
  lastName     : Option ByteArray
  displayName  : Option ByteArray
  note         : Option ByteArray
  teamsUserIds : List ByteArray
  emails       : List ByteArray
  phones       : List ByteArray
  company      : Option ByteArray
  position     : Option ByteArray
  profileUrls  : List ByteArray
  predecessors : List String

structure LifecycleSnapshot where
  id           : String
  person       : String
  retired      : Bool
  predecessors : List String
  deriving BEq, Repr

structure GroupSnapshot where
  id           : String
  group        : String
  name         : ByteArray
  members      : List String
  predecessors : List String

structure IdentityVerdict where
  id           : String
  low          : String
  high         : String
  same         : Bool
  predecessors : List String
  deriving BEq, Repr

inductive Head where
  | missing
  | unique (id : String)
  | forked (ids : List String)
  deriving BEq, DecidableEq, Repr

inductive SelectorOutcome where
  | missing
  | unique (id : String)
  | ambiguous (ids : List String)
  | forked (forkedIds : List String) (settledIds : List String)
  | invalid (reason : String)
  deriving BEq, DecidableEq, Repr

inductive IdentityRelation where
  | same
  | distinct
  | unknown
  deriving BEq, DecidableEq, Repr

structure IdentityComponents where
  people             : List String
  parent             : List (String × String)
  distinctComponents : List (String × String)
  contradictions     : List String
  poisonedComponents : List String
  forkedPairs        : List (String × String)
  mixedForkedPairs   : List (String × String)

structure TieClaim where
  id       : String
  subject  : String
  relation : ByteArray
  object   : String

-- ============================================================================
-- Basic List / String Helpers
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
  let sorted := sortBy bytesLe xs
  dedupSorted sorted

def minBytes? : List ByteArray → Option ByteArray
  | [] => none
  | x :: xs => some (xs.foldl (fun acc cur => if bytesLe cur acc then cur else acc) x)

def lookupKey (s : String) : String :=
  toLowerStr (trimStr s)

def hasNulByte (s : String) : Bool :=
  s.toList.any fun c => c.toNat == 0

def isAsciiHexChar (c : Char) : Bool :=
  ('0' ≤ c && c ≤ '9') || ('a' ≤ c && c ≤ 'f') || ('A' ≤ c && c ≤ 'F')

def isAllHex (s : String) : Bool :=
  !s.isEmpty && s.toList.all isAsciiHexChar

def parseExactNonZeroHexId (raw : String) : Option String :=
  let norm := toLowerStr (trimStr raw)
  if norm.length == 32 && isAllHex norm && norm != "00000000000000000000000000000000" then
    some norm
  else
    none

-- ============================================================================
-- Validation, Patching, Head & Selector Resolution
-- ============================================================================

def requiredText (value field : String) : Except String String :=
  let trimmed := trimStr value
  if trimmed.isEmpty then .error s!"{field} is empty"
  else if hasNulByte trimmed then .error s!"{field} contains a NUL byte"
  else .ok trimmed

def optionalText (value : Option String) (field : String) : Except String (Option String) :=
  match value with
  | none => .ok none
  | some v => (requiredText v field).map some

def textSet (values : List String) (field : String) : Except String (List String) := do
  let mut out : List String := []
  for v in values do
    let t ← requiredText v field
    out := out ++ [t]
  pure (sortDedupStrings out)

def sourceSet (values : List String) : Except String (List String) := do
  for v in values do
    if hasNulByte v then
      throw "source contains a NUL byte"
  pure (sortDedupStrings values)

def applyScalarPatch (clears : List ProfileField) (field : ProfileField)
    (cur : Option String) (rep : Option String) : Except String (Option String) :=
  let cleared := clears.any (· == field)
  if cleared && rep.isSome then
    .error s!"clearing {field.rustDebugName} conflicts with its replacement"
  else if cleared then
    .ok none
  else
    match rep with
    | some v => .ok (some v)
    | none => .ok cur

def applyRepeatedPatch (clears : List ProfileField) (field : ProfileField)
    (cur : List String) (rep : Option (List String)) : Except String (List String) :=
  let cleared := clears.any (· == field)
  if cleared && rep.isSome then
    .error s!"clearing {field.rustDebugName} conflicts with its replacement"
  else if cleared then
    .ok []
  else
    match rep with
    | some vs => .ok vs
    | none => .ok cur

def applyProfilePatch (input : ProfileInput) (patch : ProfilePatch) :
    Except String (ProfileInput × Bool) := do
  let label := match patch.label with | some l => l | none => input.label
  let aliases      ← applyRepeatedPatch patch.clear .aliases      input.aliases      patch.aliases
  let affinities   ← applyRepeatedPatch patch.clear .affinities   input.affinities   patch.affinities
  let firstName    ← applyScalarPatch   patch.clear .firstName    input.firstName    patch.firstName
  let lastName     ← applyScalarPatch   patch.clear .lastName     input.lastName     patch.lastName
  let displayName  ← applyScalarPatch   patch.clear .displayName  input.displayName  patch.displayName
  let note         ← applyScalarPatch   patch.clear .note         input.note         patch.note
  let teamsUserIds ← applyRepeatedPatch patch.clear .teamsUserIds input.teamsUserIds patch.teamsUserIds
  let emails       ← applyRepeatedPatch patch.clear .emails       input.emails       patch.emails
  let phones       ← applyRepeatedPatch patch.clear .phones       input.phones       patch.phones
  let company      ← applyScalarPatch   patch.clear .company      input.company      patch.company
  let position     ← applyScalarPatch   patch.clear .position     input.position     patch.position
  let profileUrls  ← applyRepeatedPatch patch.clear .profileUrls  input.profileUrls  patch.profileUrls
  let updated : ProfileInput := {
    label := label
    aliases := aliases
    affinities := affinities
    firstName := firstName
    lastName := lastName
    displayName := displayName
    note := note
    teamsUserIds := teamsUserIds
    emails := emails
    phones := phones
    company := company
    position := position
    profileUrls := profileUrls
  }
  pure (updated, !(updated == input))

def headFrom (ids superseded : List String) : Head :=
  let uniqueIds := sortDedupStrings ids
  let heads := uniqueIds.filter fun id => !superseded.any (· == id)
  match heads with
  | [] => .missing
  | [one] => .unique one
  | many => .forked many

def canonicalPair (first second : String) : Except String (String × String) :=
  if first == second then
    .error "identity pair endpoints are equal"
  else if first < second then
    .ok (first, second)
  else
    .ok (second, first)

def selectorOutcome (settled forked retired : List String) : SelectorOutcome :=
  let forkedS := sortDedupStrings forked
  let settledS := sortDedupStrings settled
  let retiredS := sortDedupStrings retired
  if !forkedS.isEmpty then
    .forked forkedS settledS
  else
    match settledS with
    | [] =>
      if !retiredS.isEmpty then
        .invalid s!"the only match is retired and therefore not addressable: {joinSep ", " retiredS} (`relations unretire` to restore it)"
      else
        .missing
    | [one] => .unique one
    | many => .ambiguous many

def SelectorOutcome.candidates : SelectorOutcome → List String
  | .unique id => [id]
  | .ambiguous ids => ids
  | .forked f s => sortDedupStrings (f ++ s)
  | .missing | .invalid _ => []

def SelectorOutcome.requireUnique (outcome : SelectorOutcome) (kind input : String) :
    Except String String :=
  match outcome with
  | .unique id => .ok id
  | .missing => .error s!"no {kind} matches '{input}'"
  | .ambiguous ids => .error s!"multiple {kind}s match '{input}': {joinSep ", " ids}"
  | .forked f s =>
    let base := s!"cannot resolve {kind} '{input}': unreconciled {kind} state on {joinSep ", " f}"
    if s.isEmpty then .error base
    else .error s!"{base} (also matched, but not selectable while the fork stands: {joinSep ", " s})"
  | .invalid reason => .error s!"invalid {kind} selector '{input}': {reason}"

def idCandidates (normalized : String) (anchors : List String) : Bool × List String :=
  if !normalized.isEmpty && isAllHex normalized then
    if normalized.length == 32 then
      (true, sortDedupStrings (anchors.filter (· == normalized)))
    else if normalized.length < 32 then
      (false, sortDedupStrings (anchors.filter fun a => a.startsWith normalized))
    else
      (false, [])
  else
    (false, [])

def resolveHeadSelector (raw : String) (heads : List String) (label : String) :
    Except String String :=
  let norm := toLowerStr (trimStr raw)
  if norm.isEmpty || !isAllHex norm || norm.length > 32 then
    .error s!"invalid {label} head selector '{norm}'"
  else
    let matched := (sortDedupStrings heads).filter fun id => id.startsWith norm
    match matched with
    | [] => .error s!"'{norm}' is not a current {label} head"
    | [one] => .ok one
    | _ => .error s!"'{norm}' matches multiple current {label} heads"

-- ============================================================================
-- Settled Identity Equivalence (Union-Find + Contradiction & Fork Safety)
-- ============================================================================

private def assocLookup (m : List (String × String)) (k : String) : Option String :=
  match m.find? (fun p => p.1 == k) with
  | some p => some p.2
  | none => none

private def assocSet (m : List (String × String)) (k v : String) : List (String × String) :=
  match m with
  | [] => [(k, v)]
  | (k0, v0) :: rest =>
    if k0 == k then (k, v) :: rest
    else (k0, v0) :: assocSet rest k v

private def findRootFuel : Nat → List (String × String) → String → String
  | 0, _, id => id
  | n + 1, parent, id =>
    match assocLookup parent id with
    | none => id
    | some next => if next == id then id else findRootFuel n parent next

def findRoot (parent : List (String × String)) (id : String) : String :=
  findRootFuel (parent.length + 1) parent id

def unionRoots (parent : List (String × String)) (a b : String) : List (String × String) :=
  let ra := findRoot parent a
  let rb := findRoot parent b
  if ra == rb then parent
  else if ra < rb then assocSet parent rb ra
  else assocSet parent ra rb

def buildIdentityComponents
    (people : List String)
    (samePairs distinctPairs forkedPairs mixedForkedPairs : List (String × String)) :
    IdentityComponents := Id.run do
  let peopleS := sortDedupStrings people
  let mut parent : List (String × String) := peopleS.map fun p => (p, p)
  for (lo, hi) in samePairs do
    parent := unionRoots parent lo hi
  let mut contradictions : List String := []
  let mut distinctComps : List (String × String) := []
  for (lo, hi) in distinctPairs do
    let rl := findRoot parent lo
    let rh := findRoot parent hi
    if rl == rh then
      contradictions := rl :: contradictions
    else if rl < rh then
      distinctComps := (rl, rh) :: distinctComps
    else
      distinctComps := (rh, rl) :: distinctComps
  let mut poisoned : List String := []
  for (lo, hi) in mixedForkedPairs do
    let rl := findRoot parent lo
    let rh := findRoot parent hi
    if rl == rh then
      poisoned := rl :: poisoned
  pure {
    people := peopleS
    parent := parent
    distinctComponents := distinctComps
    contradictions := sortDedupStrings contradictions
    poisonedComponents := sortDedupStrings poisoned
    forkedPairs := forkedPairs
    mixedForkedPairs := mixedForkedPairs
  }

def identityRelation (comps : IdentityComponents) (first second : String) :
    Except String IdentityRelation := do
  let r1 := findRoot comps.parent first
  let r2 := findRoot comps.parent second
  if comps.contradictions.any (· == r1) || comps.contradictions.any (· == r2) ||
     comps.poisonedComponents.any (· == r1) || comps.poisonedComponents.any (· == r2) then
    throw "identity comparison touches a contradictory or unsettled component"
  if r1 == r2 then
    return .same
  let pairRoots := if r1 < r2 then (r1, r2) else (r2, r1)
  let mixedMatch := comps.mixedForkedPairs.any fun (lo, hi) =>
    let rl := findRoot comps.parent lo
    let rh := findRoot comps.parent hi
    let pr := if rl < rh then (rl, rh) else (rh, rl)
    pr == pairRoots
  if mixedMatch then
    throw "identity comparison is unsettled by a forked pair verdict"
  if comps.distinctComponents.any (· == pairRoots) then
    return .distinct
  else
    return .unknown

def identityEquivalent (comps : IdentityComponents) (first second : String) : Except String Bool :=
  (identityRelation comps first second).map (· == .same)

-- ============================================================================
-- Intrinsic Core Row Builders (Canonical TribleSpace Shapes)
-- ============================================================================

def profileCoreRows (kind : EntryKind) (personHex : String) (labelH : ByteArray)
    (aliases affinities : List ByteArray)
    (firstName lastName displayName note : Option ByteArray)
    (teamsUserIds emails phones : List ByteArray)
    (company position : Option ByteArray)
    (profileUrls : List ByteArray)
    (predecessors : List String) : List (ByteArray × ByteArray) :=
  let optRow (attr : ByteArray) (v : Option ByteArray) :=
    match v with | some h => [(attr, h)] | none => []
  [ (ATTR_META_TAG, genId32 kind.profileTag)
  , (ATTR_PROFILE_OF, genId32 (idBytes personHex))
  , (ATTR_META_NAME, labelH)
  ] ++
  ((sortDedupBytes aliases).map fun h => (ATTR_PROFILE_ALIAS, h)) ++
  ((sortDedupBytes affinities).map fun h => (ATTR_PROFILE_AFFINITY, h)) ++
  optRow ATTR_PROFILE_FIRST_NAME firstName ++
  optRow ATTR_PROFILE_LAST_NAME lastName ++
  optRow ATTR_PROFILE_DISPLAY_NAME displayName ++
  optRow ATTR_META_DESCRIPTION note ++
  ((sortDedupBytes teamsUserIds).map fun h => (ATTR_PROFILE_TEAMS_USER_ID, h)) ++
  ((sortDedupBytes emails).map fun h => (ATTR_PROFILE_EMAIL, h)) ++
  ((sortDedupBytes phones).map fun h => (ATTR_PROFILE_PHONE, h)) ++
  optRow ATTR_PROFILE_COMPANY company ++
  optRow ATTR_PROFILE_POSITION position ++
  ((sortDedupBytes profileUrls).map fun h => (ATTR_PROFILE_URL, h)) ++
  ((sortDedupStrings predecessors).map fun p => (ATTR_META_SUPERSEDES, genId32 (idBytes p)))

def lifecycleCoreRows (kind : EntryKind) (personHex : String) (retired : Bool)
    (predecessors : List String) : List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 kind.lifecycleTag)
  , (ATTR_LIFECYCLE_OF, genId32 (idBytes personHex))
  , (ATTR_LIFECYCLE_RETIRED, encodeBool32 retired)
  ] ++
  ((sortDedupStrings predecessors).map fun p => (ATTR_META_SUPERSEDES, genId32 (idBytes p)))

def groupCoreRows (groupHex : String) (nameH : ByteArray) (members predecessors : List String) :
    List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_GROUP_SNAPSHOT)
  , (ATTR_GROUP_SNAPSHOT_OF, genId32 (idBytes groupHex))
  , (ATTR_META_NAME, nameH)
  ] ++
  ((sortDedupStrings members).map fun m => (ATTR_GROUP_MEMBER, genId32 (idBytes m))) ++
  ((sortDedupStrings predecessors).map fun p => (ATTR_META_SUPERSEDES, genId32 (idBytes p)))

def identityCoreRows (lowHex highHex : String) (same : Bool) (predecessors : List String) :
    List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_IDENTITY_VERDICT)
  , (ATTR_IDENTITY_LOW, genId32 (idBytes lowHex))
  , (ATTR_IDENTITY_HIGH, genId32 (idBytes highHex))
  , (ATTR_IDENTITY_SAME, encodeBool32 same)
  ] ++
  ((sortDedupStrings predecessors).map fun p => (ATTR_META_SUPERSEDES, genId32 (idBytes p)))

def tieCoreRows (subjectHex : String) (relationH : ByteArray) (objectHex : String)
    (roleH : Option ByteArray) : List (ByteArray × ByteArray) :=
  [ (ATTR_META_TAG, genId32 KIND_TIE)
  , (ATTR_TIE_SUBJECT, genId32 (idBytes subjectHex))
  , (ATTR_TIE_RELATION, relationH)
  , (ATTR_TIE_OBJECT, genId32 (idBytes objectHex))
  ] ++
  (match roleH with | some rh => [(ATTR_TIE_ROLE, rh)] | none => [])

-- ============================================================================
-- UTC Gregorian <-> `NsTAIInterval` Codec (Matching `hifitime` + `relations::parse_when`)
-- ============================================================================

def isLeapYear (y : Int) : Bool :=
  (Int.emod y 4 == 0 && Int.emod y 100 != 0) || Int.emod y 400 == 0

def daysInMonth (y : Int) (m : Nat) : Nat :=
  match m with
  | 1 | 3 | 5 | 7 | 8 | 10 | 12 => 31
  | 4 | 6 | 9 | 11 => 30
  | 2 => if isLeapYear y then 29 else 28
  | _ => 0

/-- Days since 1970-01-01 (Howard Hinnant's civil calendar algorithm). -/
def unixDaysFromCivil (y0 : Int) (m d : Nat) : Int :=
  let y := if m ≤ 2 then y0 - 1 else y0
  let era := Int.ediv (if y ≥ 0 then y else y - 399) 400
  let yoe := (y - era * 400).toNat
  let mp := if m > 2 then m - 3 else m + 9
  let doy := (153 * mp + 2) / 5 + d - 1
  let doe := yoe * 365 + yoe / 4 - yoe / 100 + doy
  era * 146097 + Int.ofNat doe - 719468

/-- Inverse of `unixDaysFromCivil`: `(year, month, day)`. -/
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
  let year := if m ≤ 2 then y + 1 else y
  (year, m, d)

/-- IERS leap second table: `(utc_seconds_since_1900, tai_minus_utc_seconds)`.
    Matches `hifitime` for UTC epochs from 1972-01-01 onward (0 s before 1972). -/
private def leapTable : List (Int × Int) :=
  let mk (y : Int) (m d : Nat) (offs : Int) : Int × Int :=
    ((unixDaysFromCivil y m d + 25567) * 86400, offs)
  [ mk 2017 1 1 37, mk 2015 7 1 36, mk 2012 7 1 35, mk 2009 1 1 34
  , mk 2006 1 1 33, mk 1999 1 1 32, mk 1997 7 1 31, mk 1996 1 1 30
  , mk 1994 7 1 29, mk 1993 7 1 28, mk 1992 7 1 27, mk 1991 1 1 26
  , mk 1990 1 1 25, mk 1988 1 1 24, mk 1985 7 1 23, mk 1983 7 1 22
  , mk 1982 7 1 21, mk 1981 7 1 20, mk 1980 1 1 19, mk 1979 1 1 18
  , mk 1978 1 1 17, mk 1977 1 1 16, mk 1976 1 1 15, mk 1975 1 1 14
  , mk 1974 1 1 13, mk 1973 1 1 12, mk 1972 7 1 11, mk 1972 1 1 10
  ]

def taiMinusUtcForUtcSecs (utcSecs1900 : Int) : Int :=
  match leapTable.find? (fun p => utcSecs1900 ≥ p.1) with
  | some p => p.2
  | none => 0

def taiMinusUtcForTaiSecs (taiSecs1900 : Int) : Int :=
  match leapTable.find? (fun p => taiSecs1900 ≥ p.1 + p.2) with
  | some p => p.2
  | none => 0

def gregorianUtcToTaiNs (y : Int) (m d h mi s : Nat) : Except String Int := do
  if m < 1 || m > 12 then throw "invalid month"
  let dim := daysInMonth y m
  if d < 1 || d > dim then throw "invalid day"
  if h > 23 || mi > 59 || s > 59 then throw "invalid time"
  let days1900 := unixDaysFromCivil y m d + 25567
  let utcSecs1900 := days1900 * 86400 + Int.ofNat (h * 3600 + mi * 60 + s)
  let leap := taiMinusUtcForUtcSecs utcSecs1900
  pure ((utcSecs1900 + leap) * 1000000000)

def taiNsToGregorianUtc (taiNs : Int) : Int × Nat × Nat × Nat × Nat × Nat × Nat :=
  let nsPerSec : Int := 1000000000
  let taiSecs := Int.ediv taiNs nsPerSec
  let subNs := (Int.emod taiNs nsPerSec).toNat
  let leap := taiMinusUtcForTaiSecs taiSecs
  let utcSecs := taiSecs - leap
  let days1900 := Int.ediv utcSecs 86400
  let remSecs := (Int.emod utcSecs 86400).toNat
  let (y, m, d) := civilFromUnixDays (days1900 - 25567)
  let h := remSecs / 3600
  let mi := (remSecs % 3600) / 60
  let s := remSecs % 60
  (y, m, d, h, mi, s, subNs)

private def pushOffsetI128BE (buf : ByteArray) (v : Int) : ByteArray := Id.run do
  let shifted : Nat := (v + ((Nat.pow 2 127 : Nat) : Int)).toNat
  let mut bytes : List UInt8 := []
  let mut cur := shifted
  for _ in [0:16] do
    bytes := UInt8.ofNat (cur % 256) :: bytes
    cur := cur / 256
  let mut out := buf
  for b in bytes do
    out := out.push b
  pure out

def encodeTaiInterval32 (fromNs toNs : Int) : ByteArray :=
  pushOffsetI128BE (pushOffsetI128BE ByteArray.empty fromNs) toNs

def taiOrderedUpperNs (raw32 : ByteArray) : Int := Id.run do
  if raw32.size < 32 then
    return 0
  let mut acc : Nat := 0
  for i in [16:32] do
    acc := acc * 256 + (raw32.get! i).toNat
  (acc : Int) - ((Nat.pow 2 127 : Nat) : Int)

private def parseNatStrict (s : String) : Option Nat :=
  if s.isEmpty || !s.toList.all (fun c => '0' ≤ c && c ≤ '9') then none
  else s.toNat?

private def parseIntStrict (s : String) : Option Int :=
  match s.toList with
  | '-' :: rest =>
    (parseNatStrict (charsToStr rest)).map fun n => -(Int.ofNat n)
  | _ => (parseNatStrict s).map Int.ofNat

private def splitOnChar (s : String) (sep : Char) : List String :=
  s.splitOn (charsToStr [sep])

private def splitOnceStr (s sep : String) : Option (String × String) :=
  match s.splitOn sep with
  | [] | [_] => none
  | first :: rest => some (first, joinSep sep rest)

private def parseInstant (raw : String) : Except String Int := do
  let t0 := trimStr raw
  let t1 := if t0.endsWith "Z" then charsToStr (t0.toList.dropLast) else t0
  let invalid := s!"invalid time \"{raw}\"; expected YYYY-MM-DDTHH:MM[:SS] in UTC"
  let (datePart, timePart) ←
    match splitOnceStr t1 "T" with
    | some p => pure p
    | none =>
      match splitOnceStr t1 " " with
      | some p => pure p
      | none => throw invalid
  let dParts := splitOnChar datePart '-'
  let tParts := splitOnChar timePart ':'
  if dParts.length != 3 || tParts.length < 2 || tParts.length > 3 then
    throw invalid
  let year ← match parseIntStrict (dParts.getD 0 "") with | some v => pure v | none => throw invalid
  let month ← match parseNatStrict (dParts.getD 1 "") with | some v => pure v | none => throw invalid
  let day ← match parseNatStrict (dParts.getD 2 "") with | some v => pure v | none => throw invalid
  let hour ← match parseNatStrict (tParts.getD 0 "") with | some v => pure v | none => throw invalid
  let minute ← match parseNatStrict (tParts.getD 1 "") with | some v => pure v | none => throw invalid
  let second ←
    if tParts.length == 3 then
      match parseNatStrict (tParts.getD 2 "") with | some v => pure v | none => throw invalid
    else pure 0
  match gregorianUtcToTaiNs year month day hour minute second with
  | .ok ns => pure ns
  | .error _ => throw invalid

private def nextDayUtc (y : Int) (m d : Nat) : Int × Nat × Nat :=
  civilFromUnixDays (unixDaysFromCivil y m d + 1)

private def parsePeriod (raw : String) : Except String (Int × Int) := do
  let text := trimStr raw
  let invalid := s!"invalid time \"{raw}\"; expected YYYY, YYYY-MM, YYYY-MM-DD or YYYY-MM-DDTHH:MM[:SS] (UTC)"
  if text.toList.any (fun c => c == 'T' || c == ' ') then
    let inst ← match parseInstant text with | .ok v => pure v | .error _ => throw invalid
    return (inst, inst)
  let parts := splitOnChar text '-'
  let year ← match parseIntStrict (parts.getD 0 "") with | some v => pure v | none => throw invalid
  match parts with
  | [_] =>
    let s ← match gregorianUtcToTaiNs year 1 1 0 0 0 with | .ok v => pure v | .error _ => throw invalid
    let e ← match gregorianUtcToTaiNs (year + 1) 1 1 0 0 0 with | .ok v => pure v | .error _ => throw invalid
    pure (s, e - 1)
  | [_, mStr] =>
    let m ← match parseNatStrict mStr with | some v => pure v | none => throw invalid
    if m < 1 || m > 12 then throw invalid
    let (ny, nm) := if m == 12 then (year + 1, 1) else (year, m + 1)
    let s ← match gregorianUtcToTaiNs year m 1 0 0 0 with | .ok v => pure v | .error _ => throw invalid
    let e ← match gregorianUtcToTaiNs ny nm 1 0 0 0 with | .ok v => pure v | .error _ => throw invalid
    pure (s, e - 1)
  | [_, mStr, dStr] =>
    let m ← match parseNatStrict mStr with | some v => pure v | none => throw invalid
    let d ← match parseNatStrict dStr with | some v => pure v | none => throw invalid
    let s ← match gregorianUtcToTaiNs year m d 0 0 0 with | .ok v => pure v | .error _ => throw invalid
    let (ny, nm, nd) := nextDayUtc year m d
    let e ← match gregorianUtcToTaiNs ny nm nd 0 0 0 with | .ok v => pure v | .error _ => throw invalid
    pure (s, e - 1)
  | _ => throw invalid

def parseWhen (raw : String) : Except String ByteArray := do
  let (fromNs, toNs) ←
    match splitOnceStr raw ".." with
    | some (a, b) =>
      let (fa, _) ← parsePeriod a
      let (_, tb) ← parsePeriod b
      pure (fa, tb)
    | none => parsePeriod raw
  if toNs < fromNs then
    throw s!"time \"{raw}\" ends before it starts"
  pure (encodeTaiInterval32 fromNs toNs)

private def padNat (width n : Nat) : String :=
  let s := toString n
  if s.length >= width then s
  else charsToStr (List.replicate (width - s.length) '0') ++ s

private def padYear (y : Int) : String :=
  if y < 0 then "-" ++ padNat 4 (-y).toNat
  else padNat 4 y.toNat

private def formatInstantUtc (taiNs : Int) : String :=
  let (y, m, d, h, mi, s, _) := taiNsToGregorianUtc taiNs
  if s == 0 then
    s!"{padYear y}-{padNat 2 m}-{padNat 2 d}T{padNat 2 h}:{padNat 2 mi}Z"
  else
    s!"{padYear y}-{padNat 2 m}-{padNat 2 d}T{padNat 2 h}:{padNat 2 mi}:{padNat 2 s}Z"

def formatWhen (raw32 : ByteArray) : String :=
  if !isValidTaiInterval32 raw32 then "?"
  else
    let fromNs := taiOrderedLowerNs raw32
    let toNs := taiOrderedUpperNs raw32
    let (y, m, d, h, mi, s, subNs) := taiNsToGregorianUtc fromNs
    if h == 0 && mi == 0 && s == 0 && subNs == 0 then
      let matchesNext (ny : Int) (nm nd : Nat) : Bool :=
        match gregorianUtcToTaiNs ny nm nd 0 0 0 with
        | .ok nextNs => nextNs - 1 == toNs
        | .error _ => false
      if m == 1 && d == 1 && matchesNext (y + 1) 1 1 then
        padYear y
      else
        let (ny, nm) := if m == 12 then (y + 1, 1) else (y, m + 1)
        if d == 1 && matchesNext ny nm 1 then
          s!"{padYear y}-{padNat 2 m}"
        else
          let (dy, dm, dd) := nextDayUtc y m d
          if matchesNext dy dm dd then
            s!"{padYear y}-{padNat 2 m}-{padNat 2 d}"
          else if fromNs == toNs then
            formatInstantUtc fromNs
          else
            s!"{formatInstantUtc fromNs}..{formatInstantUtc toNs}"
    else if fromNs == toNs then
      formatInstantUtc fromNs
    else
      s!"{formatInstantUtc fromNs}..{formatInstantUtc toNs}"

-- ============================================================================
-- Pure Render Helpers
-- ============================================================================

def renderProfileLines (idHex : String) (input : ProfileInput) : List String :=
  let pushMany (lbl : String) (vs : List String) : List String :=
    vs.map fun v => s!"{lbl}: {v}"
  let pushOpt (lbl : String) (v : Option String) : List String :=
    match v with | some s => [s!"{lbl}: {s}"] | none => []
  [s!"profile: {idHex}", s!"label: {input.label}"] ++
  pushMany "alias" input.aliases ++
  pushMany "affinity" input.affinities ++
  pushOpt "first_name" input.firstName ++
  pushOpt "last_name" input.lastName ++
  pushOpt "display_name" input.displayName ++
  pushOpt "company" input.company ++
  pushOpt "position" input.position ++
  pushMany "teams_user_id" input.teamsUserIds ++
  pushMany "email" input.emails ++
  pushMany "phone" input.phones ++
  pushMany "profile_url" input.profileUrls ++
  (match input.note with | some n => [s!"note:\n{n}"] | none => [])

-- ============================================================================
-- Kernel-Checked Domain Theorems (Zero `sorry`, Portable Lean 4.15 & 4.37)
-- ============================================================================

theorem entryKind_nouns_distinct :
    EntryKind.person.noun ≠ EntryKind.organisation.noun := by
  decide

theorem headFrom_nil (sup : List String) :
    headFrom [] sup = .missing := by
  simp [headFrom, sortDedupStrings, sortBy, dedupSorted]

theorem headFrom_singleton_unsuperseded (id : String) :
    headFrom [id] [] = .unique id := by
  simp [headFrom, sortDedupStrings, sortBy, insertBy, dedupSorted]

theorem headFrom_singleton_superseded (id : String) :
    headFrom [id] [id] = .missing := by
  simp [headFrom, sortDedupStrings, sortBy, insertBy, dedupSorted]

theorem selectorOutcome_forked_blocks_settled (f : String) (fs settled retired : List String) :
    ∃ fOut sOut, selectorOutcome settled (f :: fs) retired = .forked fOut sOut := by
  cases h : sortDedupStrings (f :: fs) with
  | nil =>
    exfalso
    have hne : (sortDedupStrings (f :: fs)).length > 0 := by
      -- sortBy preserves non-emptiness and dedupSorted preserves non-emptiness
      have hsb : ∀ (xs : List String), xs ≠ [] → sortBy (fun a b => decide (a ≤ b)) xs ≠ [] := by
        intro xs hxs
        cases xs with
        | nil => contradiction
        | cons x rest =>
          simp only [sortBy]
          cases sortBy (fun a b => decide (a ≤ b)) rest with
          | nil => simp [insertBy]
          | cons y ys =>
            simp only [insertBy]
            split <;> simp
      have hdd : ∀ (xs : List String), xs ≠ [] → dedupSorted xs ≠ [] := by
        intro xs hxs
        induction xs with
        | nil => contradiction
        | cons x rest ih =>
          cases rest with
          | nil => simp [dedupSorted]
          | cons y ys =>
            simp only [dedupSorted]
            split
            · exact ih (by simp)
            · simp
      have h1 := hdd _ (hsb (f :: fs) (by simp))
      rw [← sortDedupStrings] at h1
      cases h2 : sortDedupStrings (f :: fs) with
      | nil => exact absurd h2 h1
      | cons _ _ => simp
    rw [h] at hne
    simp at hne
  | cons x xs =>
    refine ⟨x :: xs, sortDedupStrings settled, ?_⟩
    simp [selectorOutcome, h]

theorem selectorOutcome_unique_when_unforked (id : String) (retired : List String) :
    selectorOutcome [id] [] retired = .unique id := by
  simp [selectorOutcome, sortDedupStrings, sortBy, insertBy, dedupSorted]

theorem canonicalPair_self_error (id : String) :
    canonicalPair id id = .error "identity pair endpoints are equal" := by
  simp [canonicalPair]

theorem applyScalarPatch_conflict (field : ProfileField) (cur : Option String) (rep : String) :
    applyScalarPatch [field] field cur (some rep) =
      .error s!"clearing {field.rustDebugName} conflicts with its replacement" := by
  cases field <;> rfl

theorem applyRepeatedPatch_conflict (field : ProfileField) (cur rep : List String) :
    applyRepeatedPatch [field] field cur (some rep) =
      .error s!"clearing {field.rustDebugName} conflicts with its replacement" := by
  cases field <;> rfl

theorem applyScalarPatch_clear_clears (field : ProfileField) (cur : Option String) :
    applyScalarPatch [field] field cur none = .ok none := by
  cases field <;> rfl

theorem applyRepeatedPatch_clear_empties (field : ProfileField) (cur : List String) :
    applyRepeatedPatch [field] field cur none = .ok [] := by
  cases field <;> rfl

theorem lifecycleCoreRows_length (kind : EntryKind) (person : String) (retired : Bool) :
    (lifecycleCoreRows kind person retired []).length = 3 := by
  simp [lifecycleCoreRows, sortDedupStrings, sortBy, dedupSorted]

theorem identityCoreRows_length (lo hi : String) (same : Bool) :
    (identityCoreRows lo hi same []).length = 4 := by
  simp [identityCoreRows, sortDedupStrings, sortBy, dedupSorted]

theorem tieCoreRows_optional_role (subj obj : String) (relH roleH : ByteArray) :
    (tieCoreRows subj relH obj none).length = 4 ∧
    (tieCoreRows subj relH obj (some roleH)).length = 5 := by
  simp [tieCoreRows]

theorem daysInMonth_feb_leap_vs_common :
    daysInMonth 2024 2 = 29 ∧ daysInMonth 2025 2 = 28 ∧ daysInMonth 1900 2 = 28 ∧ daysInMonth 2000 2 = 29 := by
  decide

end RelationsCore
