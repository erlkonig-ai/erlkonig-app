import Atreides
import AtreidesHost
import Blake3
import RelationsCore
import TribleId

/-!
# Zero-JSON Lean 4 Alarm Faculty (ABI v2: `HostBytes`, `b246c8b1`)

Migrates all 4 pure-pile `Alarm` MCP tools (`alarm_show`, `alarm_ack`,
`alarm_resolve`, `alarm_note`) onto ABI v2 (`HostBytes` + Lean `Atreides` WCOJ)
over `ALARM_ROLE` ⋈ `RELATIONS_ROLE`, reusing `RelationsCore` for active-person
resolution and exact leap-second TAI-to-UTC formatting.

Leaves `alarm_raise` (Discord/colony/sound/lights side effects + follower spawn)
and `alarm_list` (launcher-configured `jp_discord_user` pending-ack detection)
on built-in Rust.

Zero `Lean.Data.Json`, zero `BEq ByteArray` (uses `TribleId.bytesEq` throughout
for Lean 4.15 / 4.37 portability), zero `sorry`.
-/

namespace AlarmV2

open Atreides
open AtreidesHost
open RelationsCore

-- ============================================================================
-- Role, Kind, Class, Rung, Via, and Attribute IDs (`schemas/alarm.rs`)
-- ============================================================================

def ALARM_ROLE : ByteArray := idBytes "16F26F0830541F6B8C8C080BB66758A4"

def KIND_ALARM          : ByteArray := idBytes "9E1AA740F7555FD47295C0F10E50753E"
def KIND_ACK            : ByteArray := idBytes "4E2A034FB34F5962FBAEBB2516A2434D"
def KIND_RESOLVE        : ByteArray := idBytes "BA6E1060E775C1FB982D2C5C668F7A6C"
def KIND_NOTE           : ByteArray := idBytes "D3CC6BF340AE35337D532369710D4C0D"
def KIND_STEP           : ByteArray := idBytes "83B784CC26C756591772C4BDE5C59F28"
def KIND_STEP_DELIVERED : ByteArray := idBytes "30CC8AC8BBC08D28FDA4DF152E824DFE"
def KIND_STEP_FAILED    : ByteArray := idBytes "438B08CE4F8B32C82872D186E76874B1"
def KIND_TEST           : ByteArray := idBytes "B481E6D1AF08C281354359E9859BF72C"
def KIND_FALSE_ALARM    : ByteArray := idBytes "622345A4D7BCD5584DE7E2C8D7AB071E"

def VIA_CLI_HEX           : String := "0acf79419247d63ed199602d7407838f"
def VIA_RELAYED_HEX       : String := "e9f88f3150934517ffc4ffc207c229f4"
def VIA_DISCORD_REPLY_HEX : String := "0b6ec3eaccab8b57e3316f4f6473f5cf"
def VIA_DISCORD_LINE_HEX  : String := "006d7f135067837d9d10bcb54303be22"
def VIA_VOICE_HEX         : String := "15ea7dff6e70293d2bc151833518222e"

-- Shared unanchored (`unsafe as`) attribute from `message::local::from`
def ATTR_MSG_FROM : ByteArray := idBytes "42C4DB210F7EAFAF38F179ADCB4A9D5B"

-- Anchored `quota::host` attribute (`schemas/quota.rs`)
def ATTR_QUOTA_HOST : ByteArray :=
  TribleId.anchoredAttrIdHex "905CE5FE9C7E6928F98B13DED7A26C71" TribleId.ENCODING_HANDLE_UTF8STRING

-- Language-neutral anchored `alarm::*` attributes (`schemas/alarm.rs`)
def ATTR_ALARM_OF : ByteArray :=
  TribleId.anchoredAttrIdHex "B5112C6E9E5B35390A83A9EBA15C7B08" TribleId.ENCODING_GENID
def ATTR_ALARM_DECAYS : ByteArray :=
  TribleId.anchoredAttrIdHex "5EC366D40F532BBBF6720F5CFE8A8A16" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_ALARM_EVIDENCE : ByteArray :=
  TribleId.anchoredAttrIdHex "6803150733FCCF4ED74C5DB5FD258F47" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_ALARM_INCIDENT : ByteArray :=
  TribleId.anchoredAttrIdHex "F03582ABE7F7DA524B8B6FDDF998A349" TribleId.ENCODING_HANDLE_UTF8STRING
def ATTR_ALARM_RUNG : ByteArray :=
  TribleId.anchoredAttrIdHex "A03F0C6FC1970C9AC43412AA9F80DB27" TribleId.ENCODING_GENID
def ATTR_ALARM_VIA : ByteArray :=
  TribleId.anchoredAttrIdHex "9227ABCD0C61D429BFF8E114CAAD24CB" TribleId.ENCODING_GENID

def SECOND_NS : Int := 1000000000

-- ============================================================================
-- Pure Domain Tables, Formatting, Validation, and Kernel-Checked Theorems
-- ============================================================================

def className? (idHex : String) : Option String :=
  match idHex with
  | "f30baa9ae12e21bdc9c0a49b4dc890f5" => some "data-loss"
  | "2feac5443995b3cf5bea937c30b8c99e" => some "recovery-window"
  | "4bac7221e2b42150b7dd9dcb7e5c9ecb" => some "hung-host"
  | "19902f164719ef63d47ca331879e133a" => some "security"
  | _ => none

def rungName? (idHex : String) : Option String :=
  match idHex with
  | "f4e6fcc62a5c14921d44dbd2a508c545" => some "colony"
  | "94ae05554d4c2470a9625d0f7fc58112" => some "discord-mention"
  | "2445fe1a93253b871e512173c73aaebd" => some "discord-voice"
  | "ca5596b34c32da4dee63b076ff8d6e27" => some "mac-notify"
  | "22998fe7ffb6159eeb87e03abac5d3f5" => some "mac-sound"
  | "a814c945124580bfec2315e1b8143b86" => some "reachy-shout"
  | "f867bb343ce049f3bea072687589cea9" => some "hue-alert"
  | "3be15bb9d7e0c8954050b924399e12ff" => some "final-discord"
  | "58d8a3b2eb98be2a24bd7eb17a4dfcb5" => some "final-colony"
  | _ => none

def viaName? (idHex : String) : Option String :=
  match idHex with
  | "0acf79419247d63ed199602d7407838f" => some "cli"
  | "e9f88f3150934517ffc4ffc207c229f4" => some "relayed"
  | "0b6ec3eaccab8b57e3316f4f6473f5cf" => some "discord-reply"
  | "006d7f135067837d9d10bcb54303be22" => some "discord-line"
  | "15ea7dff6e70293d2bc151833518222e" => some "voice"
  | _ => none

def parseAckVia (raw : Option String) : Except String (String × String) :=
  match raw with
  | none => .ok (VIA_CLI_HEX, "cli")
  | some "cli" => .ok (VIA_CLI_HEX, "cli")
  | some "relayed" => .ok (VIA_RELAYED_HEX, "relayed")
  | some other => .error s!"via \"{other}\" is not cli or relayed"

def validateAckEvidence (viaHex : String) (evidence : Option String) : Except String (Option String) :=
  let cleaned := match evidence with
    | none => none
    | some s =>
      let t := trimStr s
      if t.isEmpty then none else some t
  if viaHex == VIA_RELAYED_HEX && cleaned.isNone then
    .error "a relayed ack needs --evidence: JP's words, and where he said them"
  else
    .ok cleaned

def stepOutcomeLabel (delivered failed : Bool) : String :=
  match delivered, failed with
  | true, false => "delivered"
  | false, true => "FAILED"
  | true, true => "delivered+FAILED"
  | false, false => "outcome unknown"

def short8 (hex32 : String) : String :=
  charsToStr (hex32.toList.take 8)

def renderRecordedLine (what recordHex alarmHex : String) (wasClosed : Bool) : String :=
  if wasClosed then
    s!"{what} {short8 recordHex} recorded on alarm {short8 alarmHex} (it was already closed)"
  else
    s!"{what} {short8 recordHex} recorded on alarm {short8 alarmHex}"

def alarmIsClosedPure (hasAck hasResolve : Bool) : Bool :=
  hasAck || hasResolve

private def pad2 (n : Nat) : String :=
  let s := toString n
  if s.length == 1 then "0" ++ s else s

private def pad4 (n : Nat) : String :=
  let s := toString n
  if s.length ≥ 4 then s
  else charsToStr (List.replicate (4 - s.length) '0') ++ s

/-- Format TAI nanoseconds as UTC `YYYY-MM-DD HH:MM:SSZ`, matching
    `faculties/src/alarm/render.rs:utc`. -/
def formatAlarmUtc (taiNs : Int) : String :=
  let (y, mo, d, hh, mm, ss, _) := taiNsToGregorianUtc taiNs
  let yStr := if y < 0 then "-" ++ pad4 (-y).toNat else pad4 y.toNat
  s!"{yStr}-{pad2 mo}-{pad2 d} {pad2 hh}:{pad2 mm}:{pad2 ss}Z"

/-- Truncating integer division toward zero (`Rust i128 / SECOND`). -/
def offsetSeconds (stepNs raisedNs : Int) : Int :=
  (stepNs - raisedNs) / SECOND_NS

-- ============================================================================
-- Kernel-Checked Theorems (Portable Lean 4.15 & 4.37, Axiom-Clean)
-- ============================================================================

theorem parseAckVia_default :
    parseAckVia none = .ok (VIA_CLI_HEX, "cli") := rfl

theorem parseAckVia_relayed :
    parseAckVia (some "relayed") = .ok (VIA_RELAYED_HEX, "relayed") := rfl

theorem parseAckVia_invalid_rejected :
    parseAckVia (some "pigeon") = .error "via \"pigeon\" is not cli or relayed" := rfl

theorem validateAckEvidence_relayed_requires_text :
    validateAckEvidence VIA_RELAYED_HEX none =
      .error "a relayed ack needs --evidence: JP's words, and where he said them" := rfl

theorem validateAckEvidence_cli_allows_none :
    validateAckEvidence VIA_CLI_HEX none = .ok none := rfl

theorem alarmIsClosedPure_monotone_ack (r : Bool) :
    alarmIsClosedPure true r = true := rfl

theorem alarmIsClosedPure_monotone_resolve (a : Bool) :
    alarmIsClosedPure a true = true := by
  cases a <;> rfl

theorem stepOutcomeLabel_delivered :
    stepOutcomeLabel true false = "delivered" := rfl

theorem stepOutcomeLabel_both :
    stepOutcomeLabel true true = "delivered+FAILED" := rfl

theorem renderRecordedLine_open (what rec alarm : String) :
    renderRecordedLine what rec alarm false =
      s!"{what} {short8 rec} recorded on alarm {short8 alarm}" := rfl

theorem renderRecordedLine_already_closed (what rec alarm : String) :
    renderRecordedLine what rec alarm true =
      s!"{what} {short8 rec} recorded on alarm {short8 alarm} (it was already closed)" := rfl

theorem viaName_cli_roundtrip :
    viaName? VIA_CLI_HEX = some "cli" := rfl

-- ============================================================================
-- Host Query Helpers (`ALARM_ROLE` and `RELATIONS_ROLE`)
-- ============================================================================

private def queryAttrVals (role16 : ByteArray) (eHex : String) (attr16 : ByteArray) : IO (List ByteArray) := do
  let vVal : VarId := 0
  let rows ← solveBatchedIO (leafPattern role16 (.const (genId32 (idBytes eHex))) (.const (genId32 attr16)) (.var vVal))
  pure (rows.filterMap fun r => r.get? vVal)

private def queryAttrIds (role16 : ByteArray) (eHex : String) (attr16 : ByteArray) : IO (List String) := do
  let vals ← queryAttrVals role16 eHex attr16
  pure (sortDedupStrings (vals.filterMap fun v => (decodeGenId16? v).map bytesToHex))

private def readTextOrMissing (handle : ByteArray) : IO String := do
  match ← getUtf8Blob? handle with
  | some s => pure s
  | none => pure "(text not here yet)"

private def readTextsSorted (role16 : ByteArray) (eHex : String) (attr16 : ByteArray) : IO (List String) := do
  let vals ← queryAttrVals role16 eHex attr16
  let sorted := sortDedupBytes vals
  let mut out : List String := []
  for h in sorted do
    out := out ++ [← readTextOrMissing h]
  pure out

private def querySupersedesAll (role16 : ByteArray) : IO (List (String × String)) := do
  let vS : VarId := 0
  let vP : VarId := 1
  let rows ← solveBatchedIO (leafPattern role16 (.var vS) (.const (genId32 ATTR_META_SUPERSEDES)) (.var vP))
  let mut out : List (String × String) := []
  for r in rows do
    match r.get? vS, r.get? vP with
    | some sV, some pV =>
      match decodeGenId16? sV, decodeGenId16? pV with
      | some s16, some p16 => out := (bytesToHex s16, bytesToHex p16) :: out
      | _, _ => pure ()
    | _, _ => pure ()
  pure out

private def headForTrack (role16 kind16 ofAttr16 : ByteArray) (targetHex : String)
    (supEdges : List (String × String)) : IO Head := do
  let vS : VarId := 0
  let rows ← solveBatchedIO (andIO [
    leafPattern role16 (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kind16)),
    leafPattern role16 (.var vS) (.const (genId32 ofAttr16)) (.const (genId32 (idBytes targetHex)))
  ])
  let ids := sortDedupStrings (rows.filterMap fun r =>
    match r.get? vS with
    | some v => (decodeGenId16? v).map bytesToHex
    | none => none)
  let sup := supEdges.filterMap fun (s, p) =>
    if ids.contains s && ids.contains p then some p else none
  pure (headFrom ids sup)

/-- Current Relations label for `personHex`, or `personHex` on missing/forked/unread
    (`faculties/src/alarm/operations.rs:person_label`). -/
private def personLabel (personHex : String) (relSup : List (String × String)) : IO String := do
  match ← headForTrack RELATIONS_ROLE KIND_PERSON_PROFILE ATTR_PROFILE_OF personHex relSup with
  | .unique snapHex =>
    let nameHs ← queryAttrVals RELATIONS_ROLE snapHex ATTR_META_NAME
    match minBytes? nameHs with
    | some h =>
      match ← getUtf8Blob? h with
      | some s => pure s
      | none => pure personHex
    | none => pure personHex
  | _ => pure personHex

/-- Resolve an active (non-retired) Relations person by exact id, unique prefix,
    settled label, or settled alias (`faculties/src/alarm/operations.rs:resolve_active`). -/
private def resolveActivePerson (selector : String) : IO String := do
  let rawTrim := trimStr selector
  if rawTrim.isEmpty then
    throw (IO.userError "from must name who acts")
  let vP : VarId := 0
  let anchorRows ← solveBatchedIO (leafPattern RELATIONS_ROLE (.var vP) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_PERSON_ID)))
  let anchors := sortDedupStrings (anchorRows.filterMap fun r =>
    match r.get? vP with
    | some v => (decodeGenId16? v).map bytesToHex
    | none => none)
  let supEdges ← querySupersedesAll RELATIONS_ROLE
  let norm := lookupKey selector
  let (isIdQuery, idMatches) := idCandidates norm anchors
  let mut settled : List String := []
  let mut forked : List String := []
  let mut retired : List String := []
  let checkCandidate (personHex : String) (matchedByName : Bool) : IO (Option (Nat × String)) := do
    -- Lifecycle check: settled retired?
    let lcHead ← headForTrack RELATIONS_ROLE KIND_PERSON_LIFECYCLE ATTR_LIFECYCLE_OF personHex supEdges
    let isRetired ← match lcHead with
      | .missing => pure false
      | .unique lcHex =>
        let flags ← queryAttrVals RELATIONS_ROLE lcHex ATTR_LIFECYCLE_RETIRED
        pure (flags.any fun f => decodeBool32? f == some true)
      | .forked _ => pure false
    let isLcForked := match lcHead with | .forked _ => true | _ => false
    if matchedByName then
      if isLcForked then return some (1, personHex)
      if isRetired then return some (2, personHex)
      return some (0, personHex)
    -- Name/alias match against current profile snapshot
    let profHead ← headForTrack RELATIONS_ROLE KIND_PERSON_PROFILE ATTR_PROFILE_OF personHex supEdges
    match profHead with
    | .missing => pure none
    | .forked _ => pure none
    | .unique snapHex =>
      let mut names : List String := []
      for h in ← queryAttrVals RELATIONS_ROLE snapHex ATTR_META_NAME do
        match ← getUtf8Blob? h with
        | some s => names := lookupKey s :: names
        | none => pure ()
      for h in ← queryAttrVals RELATIONS_ROLE snapHex ATTR_PROFILE_ALIAS do
        match ← getUtf8Blob? h with
        | some s => names := lookupKey s :: names
        | none => pure ()
      if names.contains norm then
        if isLcForked then return some (1, personHex)
        if isRetired then return some (2, personHex)
        return some (0, personHex)
      else
        pure none
  if isIdQuery && !idMatches.isEmpty then
    for a in idMatches do
      match ← checkCandidate a true with
      | some (0, p) => settled := settled ++ [p]
      | some (1, p) => forked := forked ++ [p]
      | some (2, p) => retired := retired ++ [p]
      | _ => pure ()
  else
    for a in anchors do
      match ← checkCandidate a false with
      | some (0, p) => settled := settled ++ [p]
      | some (1, p) => forked := forked ++ [p]
      | some (2, p) => retired := retired ++ [p]
      | _ => pure ()
  let outcome := selectorOutcome (sortDedupStrings settled) (sortDedupStrings forked) (sortDedupStrings retired)
  match outcome.requireUnique "active person" selector with
  | .ok p => pure p
  | .error e => throw (IO.userError e)

private def resolveAlarmId (selector : String) : IO String := do
  let norm := toLowerStr (trimStr selector)
  if norm.isEmpty then
    throw (IO.userError s!"no alarm matches \"{selector}\": id prefix is empty")
  let vA : VarId := 0
  let rows ← solveBatchedIO (leafPattern ALARM_ROLE (.var vA) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_ALARM)))
  let candidates := sortDedupStrings (rows.filterMap fun r =>
    match r.get? vA with
    | some v => (decodeGenId16? v).map bytesToHex
    | none => none)
  let matched := candidates.filter fun id => id.startsWith norm
  match matched with
  | [] => throw (IO.userError s!"no alarm matches \"{selector}\"")
  | [one] => pure one
  | _ => throw (IO.userError s!"no alarm matches \"{selector}\": multiple ids match prefix '{norm}'")

private def alarmIsClosedIO (alarmHex : String) : IO Bool := do
  let vR : VarId := 0
  let acks ← solveBatchedIO (andIO [
    leafPattern ALARM_ROLE (.var vR) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_ACK)),
    leafPattern ALARM_ROLE (.var vR) (.const (genId32 ATTR_ALARM_OF)) (.const (genId32 (idBytes alarmHex)))
  ])
  if !acks.isEmpty then return true
  let resolves ← solveBatchedIO (andIO [
    leafPattern ALARM_ROLE (.var vR) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_RESOLVE)),
    leafPattern ALARM_ROLE (.var vR) (.const (genId32 ATTR_ALARM_OF)) (.const (genId32 (idBytes alarmHex)))
  ])
  pure (!resolves.isEmpty)

private def requireRoles : IO Unit := do
  if !(← isRolePresent ALARM_ROLE) then
    throw (IO.userError "workspace collection role \"alarm\" is unconfigured")
  if !(← isRolePresent RELATIONS_ROLE) then
    throw (IO.userError "workspace collection role \"relations\" is unconfigured")

-- ============================================================================
-- Exported ABI v2 (`HostBytes`) MCP Tools (4 Pure-Pile Alarm Tools!)
-- ============================================================================

@[export erlkonig_alarm_v2_ack]
def alarmV2Ack (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "from", "via", "evidence"]
  let rawId ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let rawFrom ← match ← argStr? "from" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `from`")
  let fromTrim := trimStr rawFrom
  if fromTrim.isEmpty then
    throw (IO.userError "from must name who acts")
  let rawVia ← argStr? "via"
  let (viaHex, viaStr) ← match parseAckVia rawVia with
    | .ok pair => pure pair
    | .error e => throw (IO.userError e)
  let rawEvidence ← argStr? "evidence"
  let evidence? ← match validateAckEvidence viaHex rawEvidence with
    | .ok ev => pure ev
    | .error e => throw (IO.userError e)
  requireRoles

  let alarmHex ← resolveAlarmId rawId
  let byHex ← resolveActivePerson fromTrim
  let wasClosed ← alarmIsClosedIO alarmHex
  let nowTai ← nowTaiInterval
  let mut rows : List (ByteArray × ByteArray) := [
    (ATTR_META_TAG, genId32 KIND_ACK),
    (ATTR_ALARM_OF, genId32 (idBytes alarmHex)),
    (ATTR_MSG_FROM, genId32 (idBytes byHex)),
    (ATTR_ALARM_VIA, genId32 (idBytes viaHex)),
    (ATTR_META_CREATED_AT, nowTai)
  ]
  match evidence? with
  | some text =>
    let h ← putUtf8Blob text
    rows := rows ++ [(ATTR_META_DESCRIPTION, h)]
  | none => pure ()
  let recId16 ← stageIntrinsicEntity ALARM_ROLE rows
  let viaNameH ← putUtf8Blob viaStr
  stageRootedFacts ALARM_ROLE (idBytes viaHex) [(ATTR_META_NAME, viaNameH)]
  pure (renderRecordedLine "ack" (bytesToHex recId16) alarmHex wasClosed ++ "\n").toUTF8

@[export erlkonig_alarm_v2_resolve]
def alarmV2Resolve (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "from", "reason", "false_alarm"]
  let rawId ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let rawFrom ← match ← argStr? "from" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `from`")
  let fromTrim := trimStr rawFrom
  if fromTrim.isEmpty then
    throw (IO.userError "from must name who acts")
  let rawReason ← match ← argStr? "reason" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `reason`")
  let reasonTrim := trimStr rawReason
  if reasonTrim.isEmpty then
    throw (IO.userError "resolve reason is empty")
  let falseAlarm := (← argBool? "false_alarm").getD false
  requireRoles

  let alarmHex ← resolveAlarmId rawId
  let byHex ← resolveActivePerson fromTrim
  let wasClosed ← alarmIsClosedIO alarmHex
  let nowTai ← nowTaiInterval
  let reasonH ← putUtf8Blob reasonTrim
  let mut rows : List (ByteArray × ByteArray) := [
    (ATTR_META_TAG, genId32 KIND_RESOLVE),
    (ATTR_ALARM_OF, genId32 (idBytes alarmHex)),
    (ATTR_MSG_FROM, genId32 (idBytes byHex)),
    (ATTR_META_CREATED_AT, nowTai),
    (ATTR_META_DESCRIPTION, reasonH)
  ]
  if falseAlarm then
    rows := rows ++ [(ATTR_META_TAG, genId32 KIND_FALSE_ALARM)]
  let recId16 ← stageIntrinsicEntity ALARM_ROLE rows
  pure (renderRecordedLine "resolve" (bytesToHex recId16) alarmHex wasClosed ++ "\n").toUTF8

@[export erlkonig_alarm_v2_note]
def alarmV2Note (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id", "from", "text"]
  let rawId ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  let rawFrom ← match ← argStr? "from" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `from`")
  let fromTrim := trimStr rawFrom
  if fromTrim.isEmpty then
    throw (IO.userError "from must name who acts")
  let rawText ← match ← argStr? "text" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `text`")
  let textTrim := trimStr rawText
  if textTrim.isEmpty then
    throw (IO.userError "note is empty")
  requireRoles

  let alarmHex ← resolveAlarmId rawId
  let byHex ← resolveActivePerson fromTrim
  let wasClosed ← alarmIsClosedIO alarmHex
  let nowTai ← nowTaiInterval
  let textH ← putUtf8Blob textTrim
  let rows : List (ByteArray × ByteArray) := [
    (ATTR_META_TAG, genId32 KIND_NOTE),
    (ATTR_ALARM_OF, genId32 (idBytes alarmHex)),
    (ATTR_MSG_FROM, genId32 (idBytes byHex)),
    (ATTR_META_CREATED_AT, nowTai),
    (ATTR_META_DESCRIPTION, textH)
  ]
  let recId16 ← stageIntrinsicEntity ALARM_ROLE rows
  pure (renderRecordedLine "note" (bytesToHex recId16) alarmHex wasClosed ++ "\n").toUTF8

private structure StepView where
  stepHex   : String
  startedNs : Int
  rung      : String
  delivered : Bool
  failed    : Bool
  host      : List String
  error     : List String

private structure EventView where
  atNs : Int
  kind : String
  byLbl : String
  via  : Option String
  text : Option String

@[export erlkonig_alarm_v2_show]
def alarmV2Show (_input : ByteArray) : IO ByteArray := do
  checkAllowedArgs ["id"]
  let rawId ← match ← argStr? "id" with
    | some s => pure s
    | none => throw (IO.userError "missing required string field `id`")
  requireRoles

  let alarmHex ← resolveAlarmId rawId
  let relSup ← querySupersedesAll RELATIONS_ROLE

  -- Subject fields (`operations.rs:subject_of`)
  let createdVals ← queryAttrVals ALARM_ROLE alarmHex ATTR_META_CREATED_AT
  let validCreated := createdVals.filter isValidTaiInterval32
  let raisedNs ← match validCreated with
    | [] => throw (IO.userError s!"alarm {alarmHex} has no dated raise here")
    | v :: vs =>
      pure (vs.foldl (fun acc x => min acc (taiOrderedLowerNs x)) (taiOrderedLowerNs v))

  let raisers ← queryAttrIds ALARM_ROLE alarmHex ATTR_MSG_FROM
  let raiserHex := match raisers with | r :: _ => r | [] => alarmHex
  let raiserLabel ← personLabel raiserHex relSup

  let tagIds ← queryAttrIds ALARM_ROLE alarmHex ATTR_META_TAG
  let classStr := joinSep " / " (tagIds.filterMap className?)
  let isTest := tagIds.contains (bytesToHex KIND_TEST)
  let hostStr := joinSep " / " (← readTextsSorted ALARM_ROLE alarmHex ATTR_QUOTA_HOST)
  let whatStr := joinSep " / " (← readTextsSorted ALARM_ROLE alarmHex ATTR_META_DESCRIPTION)
  let decaysStr := joinSep " / " (← readTextsSorted ALARM_ROLE alarmHex ATTR_ALARM_DECAYS)
  let evidenceStr := joinSep " / " (← readTextsSorted ALARM_ROLE alarmHex ATTR_ALARM_EVIDENCE)
  let incidentList ← readTextsSorted ALARM_ROLE alarmHex ATTR_ALARM_INCIDENT
  let isOpen := !(← alarmIsClosedIO alarmHex)

  -- Steps (`alarm.rs:steps` + `operations.rs:show_from`)
  let vS : VarId := 0
  let vRung : VarId := 1
  let vStart : VarId := 2
  let stepRows ← solveBatchedIO (andIO [
    leafPattern ALARM_ROLE (.var vS) (.const (genId32 ATTR_META_TAG)) (.const (genId32 KIND_STEP)),
    leafPattern ALARM_ROLE (.var vS) (.const (genId32 ATTR_ALARM_OF)) (.const (genId32 (idBytes alarmHex))),
    leafPattern ALARM_ROLE (.var vS) (.const (genId32 ATTR_ALARM_RUNG)) (.var vRung),
    leafPattern ALARM_ROLE (.var vS) (.const (genId32 ATTR_META_STARTED_AT)) (.var vStart)
  ])
  let mut stepsList : List StepView := []
  for r in stepRows do
    match r.get? vS, r.get? vRung, r.get? vStart with
    | some sV, some rV, some stV =>
      if isValidTaiInterval32 stV then
        match decodeGenId16? sV, decodeGenId16? rV with
        | some s16, some r16 =>
          let sHex := bytesToHex s16
          let rHex := bytesToHex r16
          let sTags ← queryAttrIds ALARM_ROLE sHex ATTR_META_TAG
          let deliv := sTags.contains (bytesToHex KIND_STEP_DELIVERED)
          let fail := sTags.contains (bytesToHex KIND_STEP_FAILED)
          let sHost ← readTextsSorted ALARM_ROLE sHex ATTR_QUOTA_HOST
          let sErr ← if fail then readTextsSorted ALARM_ROLE sHex ATTR_META_DESCRIPTION else pure []
          stepsList := stepsList ++ [{
            stepHex := sHex,
            startedNs := taiOrderedLowerNs stV,
            rung := (rungName? rHex).getD rHex,
            delivered := deliv,
            failed := fail,
            host := sHost,
            error := sErr
          }]
        | _, _ => pure ()
    | _, _, _ => pure ()
  let sortedSteps := sortBy (fun a b =>
    if a.startedNs == b.startedNs then decide (a.stepHex ≤ b.stepHex)
    else decide (a.startedNs < b.startedNs)) stepsList

  -- Events (acks, resolves, notes)
  let mut eventsList : List EventView := []
  for (kindLabel, kindTag) in [("ack", KIND_ACK), ("resolve", KIND_RESOLVE), ("note", KIND_NOTE)] do
    let vRec : VarId := 0
    let vBy : VarId := 1
    let vAt : VarId := 2
    let evRows ← solveBatchedIO (andIO [
      leafPattern ALARM_ROLE (.var vRec) (.const (genId32 ATTR_META_TAG)) (.const (genId32 kindTag)),
      leafPattern ALARM_ROLE (.var vRec) (.const (genId32 ATTR_ALARM_OF)) (.const (genId32 (idBytes alarmHex))),
      leafPattern ALARM_ROLE (.var vRec) (.const (genId32 ATTR_MSG_FROM)) (.var vBy),
      leafPattern ALARM_ROLE (.var vRec) (.const (genId32 ATTR_META_CREATED_AT)) (.var vAt)
    ])
    for r in evRows do
      match r.get? vRec, r.get? vBy, r.get? vAt with
      | some recV, some byV, some atV =>
        if isValidTaiInterval32 atV then
          match decodeGenId16? recV, decodeGenId16? byV with
          | some rec16, some by16 =>
            let recHex := bytesToHex rec16
            let byHex := bytesToHex by16
            let recTags ← queryAttrIds ALARM_ROLE recHex ATTR_META_TAG
            let isFalse := recTags.contains (bytesToHex KIND_FALSE_ALARM)
            let viaIds ← queryAttrIds ALARM_ROLE recHex ATTR_ALARM_VIA
            let viaNames := sortDedupStrings (viaIds.map fun vh => (viaName? vh).getD vh)
            let via? := viaNames.head?
            let descTexts ← readTextsSorted ALARM_ROLE recHex ATTR_META_DESCRIPTION
            let text? := if descTexts.isEmpty then none else some (joinSep " / " descTexts)
            eventsList := eventsList ++ [{
              atNs := taiOrderedLowerNs atV,
              kind := if isFalse then "false-alarm resolve" else kindLabel,
              byLbl := ← personLabel byHex relSup,
              via := via?,
              text := text?
            }]
          | _, _ => pure ()
      | _, _, _ => pure ()
  let sortedEvents := sortBy (fun a b =>
    if a.atNs == b.atNs then decide (a.kind ≤ b.kind)
    else decide (a.atNs < b.atNs)) eventsList

  -- Render exact `alarm/render.rs:show` output
  let testPrefix := if isTest then "TEST " else ""
  let stateStr := if isOpen then "OPEN" else "closed"
  let mut lines : List String := [
    s!"alarm {alarmHex} {testPrefix}{stateStr}",
    s!"  class    {classStr}",
    s!"  raised   {formatAlarmUtc raisedNs} by {raiserLabel} on {hostStr}",
    s!"  what     {whatStr}",
    s!"  decays   {decaysStr}",
    s!"  evidence {evidenceStr}"
  ]
  if !incidentList.isEmpty then
    lines := lines ++ [s!"  incident {joinSep " / " incidentList}"]
  for s in sortedSteps do
    let hostPart := if s.host.isEmpty then "" else s!" on {joinSep "," s.host}"
    let errPart := if s.error.isEmpty then "" else s!": {joinSep " / " s.error}"
    lines := lines ++ [
      s!"  step t+{offsetSeconds s.startedNs raisedNs}s {s.rung} {stepOutcomeLabel s.delivered s.failed}{hostPart}{errPart}"
    ]
  for ev in sortedEvents do
    let viaPart := match ev.via with | some v => s!" via {v}" | none => ""
    let textPart := match ev.text with | some t => s!": {t}" | none => ""
    lines := lines ++ [
      s!"  {formatAlarmUtc ev.atNs} {ev.kind} by {ev.byLbl}{viaPart}{textPart}"
    ]
  pure ((String.intercalate "\n" lines) ++ "\n").toUTF8

end AlarmV2
