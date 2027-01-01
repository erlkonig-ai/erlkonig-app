//! Node-scoped configuration on the app's existing authenticated local MCP.
//! No workspace is needed to configure the first one. These adapters retain
//! the resident owner, not a second settings store or a client selection.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex};
#[cfg(test)]
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use faculties::mcp::{self, Bytes, Faculty, Tool};
use faculties::out::Out;
use faculties::schemas::config::config;
use serde::Deserialize;
use serde_json::{Value, json};
use triblespace::core::collection::CollectionHandle;
use triblespace::core::metadata;
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;

use crate::config::{NodeBinding, parse_handle};
use crate::node_schema as attrs;
use crate::node_store::{ConfigView, NodeSettings};
use crate::runtime::{ServiceControl, SharedNode};
use crate::workspace::{self, Discovery, Workspace};

mod audience;
mod coverage;
#[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
mod local_turns;
#[cfg(feature = "wake-compare")]
mod wake_compare;

const TOOLS: &[Tool] = &[
    #[cfg(feature = "wake-compare")]
    Tool {
        name: "config_local_wake_compare",
        description: "Pure read-only CPU comparison of one frozen workspace snapshot (Memory cover, Knowledge beliefs, Goals board, and optional completed text Archive moment) priced through the Mini and Nano chat codecs under equal journal allowance first, plus an optional separate hypothetical Nano allowance. Zero model execution, zero CUDA, zero writes. Returns Summary counts only unless include_private_recall=true. Distinguishes remaining_window_tokens from signed policy_headroom_tokens, labels recall counts as selected_journal_entries, and reports source_gaps independently.",
        input_schema: r#"{"type":"object","properties":{"workspace":{"type":"string"},"persona":{"type":"string"},"system_prompt":{"type":"string"},"memory_chars":{"type":"integer","minimum":0},"compare_nano_memory_chars":{"type":"integer","minimum":0},"mini_model":{"type":"object","properties":{"collection":{"type":"string"},"root":{"type":"string"},"pile":{"type":"string"}},"required":["collection","root"],"additionalProperties":false},"nano_model":{"type":"object","properties":{"collection":{"type":"string"},"root":{"type":"string"},"pile":{"type":"string"}},"required":["collection","root"],"additionalProperties":false},"about":{"type":"string"},"archive_tip":{"type":"string"},"resume_note":{"type":"string"},"context_window_tokens":{"type":"integer","minimum":1},"response_floor_tokens":{"type":"integer","minimum":0},"mini_initial_token_limit":{"type":"integer","minimum":0},"nano_initial_token_limit":{"type":"integer","minimum":0},"reasoning_effort":{"type":"string","enum":["none","low","high","max"]},"neutral_sealed_min_level":{"type":"integer","minimum":0},"writable":{"type":"boolean"},"delegate":{"type":"boolean"},"include_private_recall":{"type":"boolean"}},"required":["workspace","persona","system_prompt","memory_chars","mini_model","nano_model"],"additionalProperties":false}"#,
    },
    #[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
    Tool {
        name: "config_local_turns",
        description: "Read this node's recorded Mini timings, optional Drive wall-clock TAI start/end timestamps, and token counts for one exact Spawn run in a current workspace. Per linked session, returns Drive turn and model sample totals, up to 50 newest samples in descending Drive coordinate order (reverse to ascending before passing to drive::telemetry::inkling::measure_paired_interval_over), and explicit wall_coverage over the valid stamped subset of those returned samples (known=true when at least one valid stamped sample exists and valid end times are monotone non-decreasing, with unstamped_sample_count reporting omitted missing/conflicting/1970-sentinel rows and tail_open=true). Missing measurements are unavailable. Model-call time includes waits. No conversation text.",
        input_schema: r#"{"type":"object","properties":{"workspace":{"type":"string"},"run":{"type":"string"}},"required":["workspace","run"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_retry_services",
        description: "Request one retry of stopped node sync/maintenance with the current settings. No settings or workspace are changed. A fresh resource guard must pass before startup; requests are coalesced and already-running services are left alone. queued means requested, not running: inspect runtime in config_inspect for the outcome. No workspace required.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "config_pause_placement",
        description: "Stop or restart placing zooids on this node while sync and every other service keep running. paused=true ends each zooid this node runs, including the caller if it is one of them, archives their conversations, waits until every run has settled and then places nothing: no declaration, schedule, idle or peer-silence rule starts anyone. No declaration or setting changes; a local resident is marked retired until it returns, so messages to it can fail meanwhile. Returns each run it ended and whether its recorded end brings that zooid back (returns); check that none is false before relying on a resume. A local resident has no run and no returns here: it continues from its Archive. paused=false places zooids again. Calling it twice is safe and reports the same runs. The pause lives in this process only: a restarted node places zooids at once unless it is started without a zooid workspace. While paused, changes to the zooid workspace are refused. Call it from outside the zooids it ends, so that someone is left to resume.",
        input_schema: r#"{"type":"object","properties":{"paused":{"type":"boolean"}},"required":["paused"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_workspace_history",
        description: "Read this node's workspace revisions, including superseded and withdrawn states. Direct destinations show collection handles recorded on that revision, including conflicting choices. Follow supersedes within each config and match anchors across the retained legacy projection. A head can be withdrawn or conflicted. Use config_inspect for usable workspace IDs. No keys, grants or edits.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "config_inspect",
        description: "Inspect this running Erlkonig node's public identity, typed settings, workspace bundles and service runtime state. Runtime includes safe stop/retry reasons and cleanup failure codes, never raw local errors. No workspace required. Returns an opaque observation to pass unchanged on a configuration edit. Conflicted settings remain visible; no secrets, private keys, paths or raw Config facts are returned. Configuration is local administration, not a sharing grant or a global workspace switch.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "config_list_collections",
        description: "Discover existing local collection roots, names and independent READ/WRITE admission, READ-admitted derived collections (with backing record-backed vs proof-only, optional model metadata, and raw unverified local record_claims), unavailable breakdown, plus known faculty role names and existing Config mappings. No workspace required. This neither fetches remote data nor grants permission, and never exposes private descriptor fields beyond this node's READ authority. Use exact roots returned here for a requested bundle; do not infer authority from a name or handle.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "config_collection_audience",
        description: "Read-only local-snapshot policy and observed-subject census for one or more exact collection handles (blake3:<64-hex>), keyed by handle and tagged with observing_node_id. Uses the running owner's frozen snapshot and canonical admission paths (keyed ML-DSA-44 successor bindings and proofs, or legacy quorum bindings and proofs) with no separate pile open, network fetch, or writes. Gated on this node's own READ admission per handle so private descriptor fields are never exposed beyond local READ authority; unavailable, invalid, denied, and undecided descriptors stay explicit. Reports policy open scope, resolved quorum bindings, unresolved/malformed bindings, and observed_subjects (policy roots plus all resident proof delegates including intermediate hops) with separate invocation (read, keyed_write, transport_write on keyed; read, write on legacy) and per-binding delegation support (contributing_roots grouped per binding with aggregate verdict across alternatives, keeping met/unmet/undefined and missing dependency handles explicit). Local snapshot only (exhaustive=false): never claims a global audience across peers.",
        input_schema: r#"{"type":"object","properties":{"roots":{"type":"array","minItems":1,"items":{"type":"string","minLength":1}}},"required":["roots"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_create_workspace",
        description: "Create a named workspace in this node's one store with its existing identity. Pass destination as 'new' or an admitted source handle to use one collection for all workspace tools, including Memory, Archive and Secrets. Every reader has access to the whole collection. For a restricted project pass collection as 'new' for one fresh private source or an exact admitted root for one existing source. Project roles share that collection. This does not configure a resident home, private journal, archive, credentials or delivery receipts. READ access covers the entire collection. When minting a fresh destination or collection ('new'), pass optional quorum {roots, threshold} to bind a multi-root READ/WRITE quorum policy (including this node's own public identity; on keyed nodes every root's ML-DSA-44 public key blob must already be resident locally). Choose at most one of destination, collection and routes. Otherwise omit routes to create a fresh private collection bundle, or supply a nonempty complete list of existing local role/root choices from config_list_collections. After successful workspace publication, newly requested roots are separately selected for native sync. A selection failure does not roll back publication: reinspect before retrying. No sharing grant, key, path, secret or global workspace default is changed. Pass the observation from config_inspect; returns the exact workspace revision for ordinary faculty calls.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"label":{"type":"string"},"destination":{"type":"string","minLength":1},"collection":{"type":"string","minLength":1},"quorum":{"type":"object","properties":{"roots":{"type":"array","minItems":1,"items":{"type":"string","minLength":1}},"threshold":{"type":"integer","minimum":1}},"required":["roots","threshold"],"additionalProperties":false},"routes":{"type":"array","minItems":1,"items":{"type":"object","properties":{"role":{"type":"string"},"root":{"type":"string"}},"required":["role","root"],"additionalProperties":false}}},"required":["observation","label"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_edit_workspace",
        description: "Edit an exact current workspace revision, never a label or prefix. A direct workspace can be renamed while keeping its destination. It cannot be edited into a role bundle. add_private_role creates one fresh owner-private collection for a missing role, preserving existing routes. Cannot combine it with routes. Omitted label/routes are preserved; supplied routes replace the entire bundle with nonempty existing local role/root choices. After workspace publication, newly added roots are separately selected for native sync; a label-only edit preserves native unselection/conflicts. Selection failure does not roll back publication: reinspect before retrying. Old workspace IDs become unavailable, never redirected. Stale observations or conflicted revisions are rejected: inspect again and explicitly resolve the choice. No sharing permissions change.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"workspace":{"type":"string"},"add_private_role":{"type":"string","minLength":1},"label":{"type":"string"},"routes":{"type":"array","minItems":1,"items":{"type":"object","properties":{"role":{"type":"string"},"root":{"type":"string"}},"required":["role","root"],"additionalProperties":false}}},"required":["observation","workspace"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_enable_workspace_erp",
        description: "Enable bookkeeping on one exact current workspace. Creates one owner-private ERP collection tagged for this workspace and publishes its new revision with every existing route. The operation grants no recipient access. Inspect the new workspace revision before further calls. A workspace with an ERP route is refused.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"workspace":{"type":"string"}},"required":["observation","workspace"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_consolidate_workspace",
        description: "Consolidate an existing multi-collection workspace's non-protected project roles into one single collection. Dry-run by default (apply=false writes nothing). Preserves the workspace's exact role-ID set (including erp, faculty, and custom opaque roles) while keeping protected roles (Memory, Archive, Spawn, Secrets, OrientReceipts, Models, SwarmHealth, etc.) separate on their original handles and refusing any handle alias with a protected role across all current workspaces or with this node's health_reporting/sync_telemetry destinations. Pass target as 'new' (default) to mint a fresh collection private to this one node on apply (no prior audience grants are copied), or an exact blake3:<64-hex> collection handle admitted for both READ and WRITE by this node (for example a shared audience collection). Keyed nodes survey both keyed and legacy source commits; unswitched legacy nodes refuse sources containing keyed ML-DSA-44 commits. Refuses apply if any blocker is present, carries admitted pairs into the target, proves missing=0 and outstanding=0 plus admitted-reader materialization, warms attached faculty views, and publishes the updated workspace revision (note: if post-carry upkeep or publication fails after carrying, carried commits remain appended to the target even though the workspace revision stays unchanged). Requires the latest observation from config_inspect.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"workspace":{"type":"string"},"target":{"type":"string","minLength":1},"apply":{"type":"boolean","default":false}},"required":["observation","workspace"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_preflight_workspace_destination",
        description: "Read-only local evidence for a proposed workspace destination. Name an exact current source revision and existing collection handle, never a label or 'new'. Reports saved source routes, distinct source handles, the exact proposed destination, and this node's native READ/WRITE standing plus its local audience census at each root. Set include_coverage=true to also survey admitted (data, metadata) commit pairs across readable saved sources and destination-as-admitted-source, returning counts, canonical digests, missing pairs (S minus D), undecided/unavailable/unadmitted/invalid tallies, direct archive residency, and writer-only local_signer_outstanding without leaking data for unreadable roots. Across hosts, missing=0, zero undecided/unavailable/unresident archives and matching destination_admitted_digest establish (union S_h) subseteq D even with destination-only writes; live destination writes between host calls can shift the digest safely. No copying, publication, grants, selection or apply mode. Missing evidence stays explicit. No network acquisition; local_snapshot_only, exhaustive=false.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"source_workspace":{"type":"string"},"destination":{"type":"string"},"include_coverage":{"type":"boolean","default":false}},"required":["observation","source_workspace","destination"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_carry_workspace_sources",
        description: "Carry admitted (data, metadata) commit pairs from every saved role of one exact workspace into an explicit existing collection handle (including shared-audience destinations) without changing Config or switching workspace routes. Requires scope='all_workspace_roles' and an exact blake3:<64-hex> destination (never 'new'). Preview by default (apply=false writes nothing). Requires local READ on every source root and local READ+WRITE on destination, zero overlap with node Config/reporting roots, and zero aliasing with unrelated workspaces. Supports pre-switch staging (source_workspace only) and post-switch catch-up (original source_workspace plus its still-current direct successor_workspace carrying matching workspace_source_routes). Does not verify cross-node audience equivalence or remote writer completion.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"source_workspace":{"type":"string"},"successor_workspace":{"type":"string"},"destination":{"type":"string"},"scope":{"type":"string","enum":["all_workspace_roles"]},"apply":{"type":"boolean","default":false}},"required":["observation","source_workspace","destination","scope"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_link_legacy_goal_status",
        description: "One-off owner migration of goal status history written before the status DAG, in one exact workspace revision. Per goal, the status events without the DAG tag are ordered as the old last-write-wins register ordered them (raw created_at bytes, then event id) and each later one is linked to the one before it through metadata::supersedes. Events already in the DAG are never touched, a link already present is not written again, and a goal whose old states cannot be put in that order (a state with several times, a state that is not a status event with a word, or existing links that disagree) is reported and left untouched. Preview by default (apply=false writes nothing). Requires a complete Goals read. Reports goals, events, verified goals, links to write or written, links already held, and every unorderable goal with its reason.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"workspace":{"type":"string"},"apply":{"type":"boolean","default":false}},"required":["observation","workspace"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_import_external_collection",
        description: "Owner-mediated native import of one external read-only pile's collection into an existing destination collection admitted for both READ and WRITE by this node (e.g., importing Mistral 5 Nano from a standalone read-only model pile into D_private). Dry-run by default (apply=false writes nothing and drops the node lock while scanning). Opens source_pile strictly read-only and refuses if source_pile is this node's own pile. Walks the exact transitive 32-byte blob closure from every admitted (data, metadata) commit pair (matching triblespace held sets), validates every archive as CanonicalTribles and every blob by BLAKE3 integrity, copies all missing closure blobs and flushes BEFORE appending any signed commit record, proves missing_after=0, outstanding_after=0, and missing_blobs_after=0 on a fresh snapshot, and runs bounded Succinct+Rank9 warm-up. Returns canonical commit_pairs, commit_pairs_digest, closure_blob_count, closure_blob_bytes, and closure_blobs_digest so remote peers (such as Mac) can verify post-sync arrival via config_inspect_collection_closure without copying the external pile file. Trusted owner MCP only; Config is never modified.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"source_pile":{"type":"string","minLength":1},"source_collection":{"type":"string","minLength":1},"destination":{"type":"string","minLength":1},"apply":{"type":"boolean","default":false}},"required":["observation","source_pile","source_collection","destination"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_inspect_collection_closure",
        description: "Pure read-only local-snapshot check of a named set of (data, metadata) commit pairs inside one READ-admitted collection on this node (e.g., post-sync verification on Stars or Mac against a Sky config_import_external_collection receipt). Zero writes, zero network fetches, and never materializes unrelated commits in the collection. Because the 32-byte word scan walks only resident blobs, compare closure_blob_count, closure_blob_bytes, and closure_blobs_digest directly against the verified source import receipt (not merely missing_commit_pairs=[]). Also reports unresident/invalid archives, unreadable blobs, Rank9 index coverage strictly for the requested commits, and held-set readiness.",
        input_schema: r#"{"type":"object","properties":{"collection":{"type":"string","minLength":1},"commit_pairs":{"type":"array","minItems":1,"items":{"type":"object","properties":{"data":{"type":"string","minLength":1},"metadata":{"type":"string","minLength":1}},"required":["data","metadata"],"additionalProperties":false}}},"required":["collection","commit_pairs"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_switch_workspace_destination",
        description: "Switch an exact current saved-role workspace onto an agreed existing readable collection handle without copying data (works for both read/write and read-only peers). Requires scope='all_workspace_roles' and an exact blake3:<64-hex> destination (never 'new'). Preview by default (apply=false writes nothing). Blocks unless local READ is met on all saved source roots and destination, missing_in_destination_count is 0, source/destination unavailable and undecided counts are 0, unresident_destination_archives is 0, legacy_keyed counts are 0, and there is no Config/reporting overlap or unrelated workspace aliasing. On apply, drains affected local placement, preserves anchor and label, records immutable workspace_source_routes evidence for post-switch catch-up, and selects destination for sync without changing old root sync choices. Existing declaration rights and delivery profiles do not transfer; reprovision explicitly.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"source_workspace":{"type":"string"},"destination":{"type":"string"},"scope":{"type":"string","enum":["all_workspace_roles"]},"apply":{"type":"boolean","default":false}},"required":["observation","source_workspace","destination","scope"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_migrate_workspace",
        description: "Explicitly migrate every saved role of one exact workspace, including workspace-local Memory, Archive, Secrets, Models and receipts, into one fresh collection private to this node. Requires scope='all_workspace_roles'; never inferred from label. This deliberately selects all workspace tools, so it is distinct from restricted project consolidation. Preview by default, no writes. Blocks actual node Config/reporting roots, unrelated workspace aliases, non-owner-only policies, observed external grants and unresolved relevant evidence. Audience evidence is local_snapshot_only, exhaustive=false: owner-only policy and no external grants observed on this node, never global exclusivity. Initial apply preserves anchor/label, drains affected local placement, carries admitted data/metadata pairs, and publishes a direct successor with immutable original source evidence. Retain source_workspace and returned successor_workspace. For later catch-up supply both exact IDs: only the recorded original sources may be copied into that still-current successor's destination, after renewed audience/access checks. An empty pass does not prove remote writers finished. No sharing grants, existing native sync choices or host reporting destinations are changed; a newly minted destination is selected for sync and contains the copied records. Preserving an old root opt-out is not a per-record sync opt-out. Existing declaration rights and delivery profiles do not transfer: reprovision them explicitly for the new exact revision/root. Finish catch-up before renaming: a rename supersedes the exact migration successor. Roles absent from the current direct runtime projection are blocked. No live or cross-host rollout is implied. On post-carry failure data may already exist in the target; inspect before retrying.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"source_workspace":{"type":"string"},"successor_workspace":{"type":"string"},"scope":{"type":"string","enum":["all_workspace_roles"]},"apply":{"type":"boolean","default":false}},"required":["observation","source_workspace","scope"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_remove_workspace",
        description: "Withdraw exactly one current workspace revision, including an unavailable or conflicted revision shown by config_inspect. Other concurrent revisions remain visible; no winner is guessed. Collections, data, sharing authority, native sync selections, identity and services remain unchanged. Requires the latest observation from config_inspect.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"workspace":{"type":"string"}},"required":["observation","workspace"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_share_workspace",
        description: "Returns grant publication metadata. Native peer exchange delivers authority evidence and descriptors; the recipient discovers them with config_list_pending_shares and chooses its local workspace routes. Share an exact current workspace revision's resolved collection bundle with an exact recipient public node identity. access is read_only or read_write; delegate defaults false (invoke-only). Returns status admitted or pending for requested invocation, evaluated on this node after publication. collections shows READ and, if requested, WRITE separately. Each quorum alternative reports its configured roots, contributing_roots, have and threshold; other signers share the same collections with the same recipient to contribute. Repeat to inspect updated resident support. Grants alone neither enroll nor select collections locally. Only these roots/actions are granted: no old or future membership, settings, keys or global workspace selection. Before choosing delegate=true, explain and obtain the user's choice: the recipient may invite additional participants within these roots/actions without the original user choosing each one. Disclosed or copied data cannot be made unread. The issuer must be able to contribute to every requested restricted action; reader/writer access alone does not confer onward delegation. Requires the latest config_inspect observation.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"workspace":{"type":"string"},"recipient":{"type":"string"},"access":{"type":"string","enum":["read_only","read_write"]},"delegate":{"type":"boolean","default":false}},"required":["observation","workspace","recipient","access"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_list_pending_shares",
        description: "List collections that resident native grants name for this node and that no current local workspace routes, grouped by the issuing workspace anchor found in their descriptor tags, with the descriptor name, faculty role (only an unambiguous understood declaration on the descriptor; role_source is declared, or null when unresolved; display names never establish a role), issuer identities, the READ/WRITE/delegate actions the proof edges claim (claimed, claimed_access, claimed_delegate) and, separately, what native admission under the resident descriptor actually grants this node (admitted per root; admission reports locally supported roots and the threshold for each READ and WRITE policy alternative; admitted_access and admitted_any per group, which never restate a claim: a chain no policy admits reads claimed read_write with admitted_access none). local_workspace is none, enrolled (roots shown beside an enrolled workspace extend it) or changed_or_withdrawn. A granted root that another local workspace already routes stays listed with that workspace in routed_in and is routed here only when given to config_enroll_pending_share. A proof edge whose definition is not resident or does not decode contributes no claim and counts in definitions_pending. A collection whose descriptor is not yet resident is listed by handle as descriptor pending, with nothing inferred. A resident descriptor whose name blob has not arrived, or whose tags offer no single anchor, keeps its entry and says why in reason; skipped counts resident granted resources that are no collection descriptor. sync_memory_pending lists handles the running sync daemon holds grants for in memory only. Read-only: fetches, grants, imports and selects nothing. No workspace required. Choose explicit routes over admitted existing roots with config_create_workspace, or config_edit_workspace for an existing binding, whether grouped or ungrouped; an intentional subset is valid. The optional config_enroll_pending_share helper uses declared roles when that mapping fits the requested binding.",
        input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    },
    Tool {
        name: "config_enroll_pending_share",
        description: "After recipient-local consent, publish a local workspace over exactly the collections config_list_pending_shares showed for one workspace anchor and select those roots for native sync. roots is the consent unit: pass the collection handles the listing printed for that anchor; a root the listing disclosed as routed by another local workspace may be left out, but an empty roots list is refused: nothing to enroll. If a root arrived since the listing or a given root is not granted under the anchor, the call refuses, names the difference and asks for a fresh listing; the published routes are exactly the roots given (or their union with the enrolled workspace's routes), never the whole granted group. A first enrollment needs a nonempty local label. When a workspace with that anchor is already enrolled and the listing shows new roots beside it, passing those roots extends it with a new revision (union of routes, label preserved unless given); the identical already-routed set returns the same revision; a different label for an unchanged enrolled set is refused; a changed or withdrawn local workspace is never overwritten. Native grant exchange delivered the proofs and sync the descriptors. Imports no proofs, copies no keys, creates no replacement roots and sends no reply to the issuer. Publication completes first; selection follows and its failure does not roll back publication: reinspect before retrying. An anchor with no resident grant, or a collection without an unambiguous understood declared role, is refused. Explain additive non-expiring rights and that disclosed data cannot be made unread. Returns local publication only, with the claimed access, not admission. Requires the latest config_inspect observation.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"anchor":{"type":"string","minLength":32,"maxLength":32},"roots":{"type":"array","items":{"type":"string"},"minItems":1},"label":{"type":"string","minLength":1}},"required":["observation","anchor","roots"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_set_health_reporting",
        description: "Choose one existing source collection for this node's native swarm-health reports, or pass null to disable. Reporting is off by default. While sync runs, readers of the destination can see host, peer, collection and DHT observations across this node. Requires WRITE admission and the latest config_inspect observation. Does not create, grant or select a collection for sync.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"root":{"type":["string","null"]}},"required":["observation","root"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_set_sync_telemetry",
        description: "Choose where the node's sync worker publishes aggregate work and process measurements. Pass a destination with an existing writable source collection root and a printable worker label, or null to disable. Off by default. Use the latest config_inspect observation. Reporting grants no rights and selects no collections.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"destination":{"anyOf":[{"type":"null"},{"type":"object","properties":{"root":{"type":"string"},"worker":{"type":"string","minLength":1}},"required":["root","worker"],"additionalProperties":false}]}},"required":["observation","destination"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_set_settings",
        description: "Save the complete typed port, maintenance and relay settings after config_inspect. Explicitly supersedes observed settings forks; never guesses a winner. Native collection selection and participant discovery are independent; no peer bootstrap setting exists. relays are the relay URLs the node's sync endpoint homes on and is reached through: a list of http(s) URLs sets exactly those, an empty list turns relays off (direct paths only), null clears the choice back to the app default (https://bootstrap.erlkonig.ai), and leaving relays out keeps the observed relay setting. An invalid URL refuses the whole edit. mesh_seeds is an optional list of iroh-mesh seed invites (<64-hex-handle>@<ip:port>[,...]): a list sets those seeds, [] turns the peer-layer mesh off, and omitting keeps the observed mesh_seeds. Invalid invites refuse the whole edit. Maintenance, relay and mesh_seeds changes apply while running by restarting the sync session; a changed MCP port takes effect after restarting Erlkonig and refreshing client integration. Port 0 requests an ephemeral local port. No keys, tokens, arbitrary paths or collection capabilities are accepted.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"mcp_port":{"type":"integer","minimum":0,"maximum":65535},"maintenance_enabled":{"type":"boolean"},"relays":{"type":["array","null"],"items":{"type":"string"}},"mesh_seeds":{"type":"array","items":{"type":"string"}}},"required":["observation","mcp_port","maintenance_enabled"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_set_trusted_faculty_collection",
        description: "Explicitly trust or revoke one exact collection root in this node's private config to authorize native loaded-faculty execution on this host. Requires the latest config_inspect observation. When trusted=true, verifies that the exact collection descriptor is locally resident and READ-admitted to this node. When trusted=false, revokes immediately even if the descriptor is absent or conflicted, superseding all maximal trust heads for that root. Loaded handlers check host trust on every call, so granting or revoking takes effect live without restarting Erlkonig. Grants no sharing or collection admission.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"root":{"type":"string"},"trusted":{"type":"boolean"}},"required":["observation","root","trusted"],"additionalProperties":false}"#,
    },
    Tool {
        name: "config_set_maintenance",
        description: "Choose whether this node maintains one exact attached collection (an index such as Archive BM25), by its blake3:<64-hex> handle. maintained=false declines: the background maintenance worker and readers that would build or extend the index leave it alone on this node, which saves the disk space the index would take. The target stays registered and whatever is already built stays readable; nothing is deleted. maintained=true resumes upkeep. Every node maintains every target by default; a decline is a per-node deployment choice, for example a laptop with little free disk. Conflicting heads decline until one write settles them. Requires the latest config_inspect observation; config_inspect lists current declines under declined_maintenance.",
        input_schema: r#"{"type":"object","properties":{"observation":{"type":"string"},"target":{"type":"string"},"maintained":{"type":"boolean"}},"required":["observation","target","maintained"],"additionalProperties":false}"#,
    },
];

#[derive(Default)]
struct OffloadTracker {
    active: Mutex<usize>,
    idle: Condvar,
}

impl OffloadTracker {
    fn enter(self: &Arc<Self>) -> OffloadGuard {
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        *active += 1;
        OffloadGuard(Arc::clone(self))
    }

    fn wait_idle(&self) {
        let mut active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        while *active > 0 {
            active = self.idle.wait(active).unwrap_or_else(|error| error.into_inner());
        }
    }
}

struct OffloadGuard(Arc<OffloadTracker>);

impl Drop for OffloadGuard {
    fn drop(&mut self) {
        let mut active = self
            .0
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *active -= 1;
        if *active == 0 {
            self.0.idle.notify_all();
        }
    }
}

#[cfg(test)]
type OffloadScanHook = Arc<dyn Fn(&AtomicBool) + Send + Sync>;

pub(crate) struct ConfigMcp {
    binding: NodeBinding,
    node: SharedNode,
    mcp_url: String,
    startup_port: u16,
    services: ServiceControl,
    tool_list_changes: Option<faculties::mcp::notifications::ToolListChanges>,
    /// The owner's shared Storage over its running pile, for the few config
    /// tools that read or write a workspace's faculty collections. Never a
    /// second pile owner.
    storage: Option<faculties::storage::Storage>,
    offloads: Arc<OffloadTracker>,
    #[cfg(test)]
    on_offload_scan_enter: Option<OffloadScanHook>,
    #[cfg(test)]
    on_offload_post_scan_enter: Option<OffloadScanHook>,
}

impl Drop for ConfigMcp {
    fn drop(&mut self) {
        // Ensure every cancelled or finishing off-worker import/closure scan
        // drops its `SharedPile` clone and `PileSnapshot` before `Runtime::finish`
        // closes the owner pile.
        self.offloads.wait_idle();
    }
}

impl ConfigMcp {
    pub(crate) fn new(
        binding: NodeBinding,
        node: SharedNode,
        mcp_url: String,
        startup_port: u16,
        services: ServiceControl,
    ) -> Self {
        Self {
            binding,
            node,
            mcp_url,
            startup_port,
            services,
            tool_list_changes: None,
            storage: None,
            offloads: Arc::new(OffloadTracker::default()),
            #[cfg(test)]
            on_offload_scan_enter: None,
            #[cfg(test)]
            on_offload_post_scan_enter: None,
        }
    }

    /// Serve workspace-scoped tools through the owner's shared Storage.
    pub(crate) fn with_storage(mut self, storage: faculties::storage::Storage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub(crate) fn with_tool_list_changes(
        mut self,
        changes: faculties::mcp::notifications::ToolListChanges,
    ) -> Self {
        self.tool_list_changes = Some(changes);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_offload_scan_hook(mut self, hook: OffloadScanHook) -> Self {
        self.on_offload_scan_enter = Some(hook);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_offload_post_scan_hook(mut self, hook: OffloadScanHook) -> Self {
        self.on_offload_post_scan_enter = Some(hook);
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    role: String,
    root: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Quorum {
    roots: Vec<String>,
    threshold: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    destination: Option<String>,
    collection: Option<String>,
    quorum: Option<Quorum>,
    observation: String,
    label: String,
    routes: Option<Vec<Route>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    add_private_role: Option<String>,
    observation: String,
    workspace: String,
    label: Option<String>,
    routes: Option<Vec<Route>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRevision {
    observation: String,
    workspace: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PausePlacement {
    paused: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HealthReporting {
    observation: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TelemetryTarget {
    root: String,
    worker: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncTelemetry {
    observation: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    destination: Option<TelemetryTarget>,
}

fn telemetry_json(target: Option<&crate::sync_telemetry::Destination>) -> Value {
    json!({"destination":target.map(|t| json!({
        "root":format!("blake3:{}", hex::encode(t.root.raw)), "worker":t.worker
    }))})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    observation: String,
    mcp_port: u16,
    maintenance_enabled: bool,
    /// Absent keeps the observed relays; `null` clears them to the app
    /// default; a list (possibly empty) states them explicitly.
    #[serde(default, deserialize_with = "present")]
    relays: Option<Option<Vec<String>>>,
    /// Absent keeps the observed `mesh_seeds`; `[]` turns the mesh off;
    /// a list of `<64-hex-handle>@<ip:port>[,...]` invites enables it.
    #[serde(default)]
    mesh_seeds: Option<Vec<String>>,
}

/// Distinguish a present `null` from an absent field.
fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportExternalCollection {
    observation: String,
    source_pile: String,
    source_collection: String,
    destination: String,
    #[serde(default)]
    apply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitPairArg {
    data: String,
    metadata: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectCollectionClosure {
    collection: String,
    commit_pairs: Vec<CommitPairArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustedFacultyCollection {
    observation: String,
    root: String,
    trusted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Maintenance {
    observation: String,
    target: String,
    maintained: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Consolidate {
    observation: String,
    workspace: String,
    target: Option<String>,
    #[serde(default)]
    apply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkLegacyGoalStatus {
    observation: String,
    workspace: String,
    #[serde(default)]
    apply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CarryWorkspaceSources {
    observation: String,
    source_workspace: String,
    successor_workspace: Option<String>,
    destination: String,
    scope: String,
    #[serde(default)]
    apply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SwitchWorkspaceDestination {
    observation: String,
    source_workspace: String,
    destination: String,
    scope: String,
    #[serde(default)]
    apply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrateWorkspace {
    observation: String,
    source_workspace: String,
    successor_workspace: Option<String>,
    scope: String,
    #[serde(default)]
    apply: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Share {
    observation: String,
    workspace: String,
    recipient: String,
    access: crate::workspace_sharing::Access,
    #[serde(default)]
    delegate: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollPending {
    observation: String,
    anchor: String,
    roots: Vec<String>,
    label: Option<String>,
}

fn current(view: &ConfigView, observation: &str) -> Result<()> {
    if view.observation()? != observation {
        bail!("node configuration changed since inspection; call config_inspect before saving");
    }
    Ok(())
}

fn revision(value: &str) -> Result<Id> {
    if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(mcp::invalid_arguments(
            "workspace must be an exact 32-hex revision ID",
        ));
    }
    Id::from_hex(value).context("invalid workspace revision")
}

fn anchor(value: &str) -> Result<Id> {
    if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(mcp::invalid_arguments(
            "anchor must be an exact 32-hex workspace anchor from config_list_pending_shares",
        ));
    }
    Id::from_hex(value).context("invalid workspace anchor")
}

fn granted_json(value: &crate::workspace_grants::GrantedCollection) -> Value {
    json!({
        "root": format!("blake3:{}", hex::encode(value.root.raw)),
        "descriptor": if value.descriptor_resident { "resident" } else { "pending" },
        "name": value.name,
        "reason": value.reason,
        "role": value.role.and_then(workspace::role_name),
        "role_id": value.role.map(|role| format!("{role:X}")),
        "role_source": value.role.map(|_| "declared"),
        "issuers": value.issuers.iter().map(hex::encode).collect::<Vec<_>>(),
        "routed_in": value.routed_in.iter().map(|route| format!("{:X}", route.workspace)).collect::<Vec<_>>(),
        "claimed": {"read": value.claimed_read, "write": value.claimed_write, "delegate": value.claimed_delegate,
            "definitions_pending": value.definitions_pending},
        "admission": value.admission.as_ref().map(|(read, write)| json!({"read": read, "write": write})),
        "admitted": value.admitted().map(|(read, write)| json!({"read": read, "write": write})),
    })
}

fn enrolled_json(accepted: &crate::workspace_sharing::Enrolled) -> Value {
    json!({"workspace":workspace_json(&accepted.workspace),
        "source_workspace":format!("{:X}",accepted.source),
        "access":if accepted.write { "read_write" } else { "read_only" },
        "delegate":accepted.delegate, "already_enrolled":accepted.already_enrolled, "extended":accepted.extended,
        "publication":"local_workspace", "sync_complete":false, "native_admission":"requires_native_acquired_evidence",
        "payloads":"not transferred by enrollment; selected roots use existing enabled node sync"})
}

fn routes(discovery: &Discovery, values: Vec<Route>) -> Result<BTreeMap<Id, CollectionHandle>> {
    if values.is_empty() {
        bail!("choose at least one collection role");
    }
    let mut routes = BTreeMap::new();
    for value in values {
        let (role, _) = workspace::parse_role(&value.role)?;
        let root = parse_handle(&value.root)?;
        discovery.select(role, root)?;
        if routes.insert(role, root).is_some() {
            bail!("specify each faculty role once");
        }
    }
    Ok(routes)
}

fn role_json(role: Id, root: CollectionHandle) -> Value {
    json!({
        "role": workspace::role_name(role),
        "role_id": format!("{role:X}"), "root": format!("blake3:{}", hex::encode(root.raw)),
    })
}

pub(crate) fn workspace_json(workspace: &Workspace) -> Value {
    json!({
        "workspace": format!("{:X}", workspace.id), "label": workspace.label,
        "roles": workspace.routes.iter().map(|(role, root)| role_json(*role, *root)).collect::<Vec<_>>(),
    })
}

/// Inspect the register directly. Resolving a workspace for dispatch deliberately
/// excludes both withdrawn revisions and the history we need here.
pub(crate) fn workspace_history(view: &ConfigView, legacy: CollectionHandle) -> Result<Value> {
    fn revisions(view: &ConfigView, facts: &TribleSet) -> Vec<Value> {
        let order = ObservationOrder::new(facts, metadata::supersedes.id());
        let states = find!((state: Id, anchor: Id), pattern!(facts, [{
            ?state @ metadata::tag: attrs::WORKSPACE, config::anchor: ?anchor
        }])).collect::<BTreeSet<_>>();
        let heads = find!(id: Id, and!(
            pattern!(facts, [{ ?id @ metadata::tag: attrs::WORKSPACE }]),
            maximal(id, &order),
        )).collect::<BTreeSet<_>>();
        states.into_iter().map(|(state, anchor)| {
            let parents = find!(parent: Id, pattern!(facts, [
                { state @ metadata::supersedes: ?parent }
            ])).map(|id| format!("{id:X}")).collect::<BTreeSet<_>>();
            let labels = find!(name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(facts, [{ state @ metadata::name: ?name }]))
                .map(|name| view.text(name).ok()).collect::<Vec<_>>();
            let roles = find!((role: Id, root: CollectionHandle), pattern!(facts, [
                { state @ attrs::workspace_route: _?route },
                { _?route @ config::anchor: ?role, config::selects: ?root },
            ])).collect::<BTreeSet<_>>();
            // History includes old and conflicting destinations. The current
            // revision resolver would hide exactly those observations.
            let destinations = find!(root: CollectionHandle, pattern!(facts, [
                { state @ attrs::workspace_route: _?route },
                { _?route @ metadata::tag: faculties::schemas::workspace::PROJECT_DESTINATION,
                    config::selects: ?root },
            ])).map(|root| format!("blake3:{}", hex::encode(root.raw))).collect::<BTreeSet<_>>();
            json!({
                "revision": format!("{state:X}"), "anchor": format!("{anchor:X}"),
                "head": heads.contains(&state),
                "supersedes": parents, "labels": labels, "destinations": destinations,
                "enrolled": exists!(pattern!(facts, [{ state @ attrs::enrolled: true }])),
                "withdrawn": exists!(pattern!(facts, [{ state @ attrs::enrolled: false }])),
                "roles": roles.into_iter().map(|(role, root)| role_json(role, root)).collect::<Vec<_>>(),
            })
        }).collect()
    }

    let facts = view.facts()?;
    let mut result = json!({"active_config": revisions(view, &facts)});
    // The projection retained the old anchor, but began a separate DAG.
    // Only consult this node's own legacy config on the same frozen snapshot.
    if legacy != view.observed.cover().collection().handle()
        && exists!(pattern!(&facts, [{ _?e @ attrs::projected_from_config: legacy }]))
    {
        let old = crate::config_projection::view_at(view.observed.snapshot(), legacy)?
            .context("retained configuration unavailable")?;
        result["legacy_config"] = json!(revisions(&old, &old.facts()?));
    }
    Ok(result)
}

fn media_worker_state_label(state: &faculties::discord::live::MediaWorkerState) -> &'static str {
    match state {
        faculties::discord::live::MediaWorkerState::Disabled => "disabled",
        faculties::discord::live::MediaWorkerState::Loading => "loading",
        faculties::discord::live::MediaWorkerState::Ready { .. } => "ready",
        faculties::discord::live::MediaWorkerState::Failed { .. } => "failed",
    }
}

fn settings_json(value: &NodeSettings) -> Value {
    let urls = |relays: Vec<_>| relays.iter().map(ToString::to_string).collect::<Vec<_>>();
    json!({"mcp_port":value.mcp_port,
        "maintenance_enabled":value.maintenance_enabled,
        // null: unset, the app default applies; []: relays off.
        "relays":value.relays.as_ref().map(|relays| urls(relays.iter().cloned().collect())),
        "effective_relays":urls(value.effective_relays()),
        "mesh_seeds":value.mesh_seeds.iter().cloned().collect::<Vec<_>>()})
}

fn sanitize_config_error(error: anyhow::Error) -> anyhow::Error {
    // Native error chains may contain Config payload or text handles.
    // A handle is a bearer READ capability, not harmless diagnostics.
    // Preserve protocol argument classification, but not store causes.
    if error.is::<mcp::InvalidArguments>() {
        error
    } else {
        anyhow::anyhow!(error.to_string())
    }
}

fn format_external_import_report(
    report: crate::node_store::external_import::ExternalImportReport,
) -> Value {
    let handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
    let ready = report.blockers.is_empty();
    json!({
        "applied": report.applied,
        "ready_to_apply": ready,
        "config_unchanged": true,
        "blockers": report.blockers,
        "source_collection": handle(report.source_collection),
        "destination": handle(report.destination),
        "admitted_pairs": report.admitted_pairs,
        "carried_net_new": report.carried_net_new,
        "already_in_target": report.already_in_target,
        "unadmitted_skipped": report.unadmitted_skipped,
        "source_invalid_signatures": report.source_invalid_signatures,
        "source_unavailable": report.source_unavailable,
        "source_undecided": report.source_undecided,
        "unresident_source_archives": report.unresident_source_archives,
        "invalid_source_archives": report.invalid_source_archives,
        "unreadable_source_blobs": report.unreadable_source_blobs,
        "target_unavailable": report.target_unavailable,
        "target_undecided": report.target_undecided,
        "target_signer_undecided": report.target_signer_undecided,
        "target_unresident_archives": report.target_unresident_archives,
        "closure_blob_count": report.closure_blob_count,
        "closure_blob_bytes": report.closure_blob_bytes,
        "already_resident_blobs": report.already_resident_blobs,
        "missing_in_destination_blobs": report.missing_in_destination_blobs,
        "missing_in_destination_bytes": report.missing_in_destination_bytes,
        "copied_blob_count": report.copied_blob_count,
        "copied_blob_bytes": report.copied_blob_bytes,
        "commit_pairs_digest": report.commit_pairs_digest,
        "closure_blobs_digest": report.closure_blobs_digest,
        "commit_pairs": report
            .commit_pairs
            .into_iter()
            .map(|(data, metadata)| json!({
                "data": handle(data.into()),
                "metadata": handle(metadata),
            }))
            .collect::<Vec<_>>(),
        "commit_pairs_truncated": report.commit_pairs_truncated,
        "missing_after": report.missing_after,
        "outstanding_after": report.outstanding_after,
        "missing_blobs_after": report.missing_blobs_after,
        "attached_views_settled": report.attached_views_settled,
    })
}

fn format_closure_inspection_report(
    report: crate::node_store::external_import::CollectionClosureInspection,
) -> Value {
    let handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
    json!({
        "collection": handle(report.collection),
        "requested_pairs": report.requested_pairs,
        "admitted_pairs": report.admitted_pairs,
        "missing_commit_pairs": report
            .missing_commit_pairs
            .into_iter()
            .map(|(data, metadata)| json!({
                "data": handle(data.into()),
                "metadata": handle(metadata),
            }))
            .collect::<Vec<_>>(),
        "collection_unavailable": report.collection_unavailable,
        "collection_undecided": report.collection_undecided,
        "unresident_archives": report.unresident_archives,
        "invalid_archives": report.invalid_archives,
        "unreadable_blobs": report.unreadable_blobs,
        "closure_blob_count": report.closure_blob_count,
        "closure_blob_bytes": report.closure_blob_bytes,
        "commit_pairs_digest": report.commit_pairs_digest,
        "closure_blobs_digest": report.closure_blobs_digest,
        "rank9_available": report.rank9_available,
        "indexed_requested_commits": report.indexed_requested_commits,
        "uncovered_requested_commits": report.uncovered_requested_commits,
        "held_set_ready": report.held_set_ready,
        "held_set_missing_closure_blobs": report.held_set_missing_closure_blobs,
        "local_snapshot_only": true,
    })
}

impl Faculty for ConfigMcp {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn prepare_pending(&self, name: &str, arguments: Bytes) -> Result<Option<mcp::PendingWork<'_>>> {
        self.prepare_offload(name, arguments)
            .map_err(sanitize_config_error)
    }

    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        self.execute(name, arguments, out)
            .map_err(sanitize_config_error)
    }
}

impl ConfigMcp {
    fn prepare_offload(&self, name: &str, arguments: Bytes) -> Result<Option<mcp::PendingWork<'_>>> {
        match name {
            "config_import_external_collection" => {
                let args: ImportExternalCollection = mcp::decode_arguments(arguments)?;
                let (view, dest_snap, mut shared_pile, owner_meta, signer) = {
                    let mut guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    let view = node.config().context(
                        "node configuration is unavailable; native data recovery is required",
                    )?;
                    current(&view, &args.observation)?;
                    let dest_snap = node.pile.snapshot()?;
                    let shared_pile = node.pile.clone();
                    let owner_meta = node.backing_file_metadata()?;
                    let signer = node.writer.id();
                    (view, dest_snap, shared_pile, owner_meta, signer)
                };
                let source_collection = parse_handle(&args.source_collection)?;
                let destination = parse_handle(&args.destination)?;
                let source_pile = std::path::PathBuf::from(args.source_pile);
                let apply = args.apply;
                let node_for_commit = Arc::clone(&self.node);
                let offload_guard = self.offloads.enter();
                #[cfg(test)]
                let scan_hook = self.on_offload_scan_enter.clone();
                #[cfg(test)]
                let post_scan_hook = self.on_offload_post_scan_enter.clone();
                let slot: Arc<
                    Mutex<Option<crate::node_store::external_import::ExternalImportReport>>,
                > = Arc::new(Mutex::new(None));
                let slot_for_wait = Arc::clone(&slot);
                Ok(Some(mcp::PendingWork {
                    wait: Box::new(move |cancelled| {
                        let _guard = offload_guard;
                        #[cfg(test)]
                        if let Some(hook) = scan_hook {
                            hook(cancelled);
                        }
                        let run = (|| -> Result<()> {
                            let prepared =
                                crate::node_store::external_import::prepare_external_import_cancellable(
                                    &dest_snap,
                                    &owner_meta,
                                    &signer,
                                    &source_pile,
                                    source_collection,
                                    destination,
                                    cancelled,
                                )?;
                            let report = if apply {
                                let staged = crate::node_store::external_import::stage_missing_closure_blobs_cancellable(
                                    &mut shared_pile,
                                    &prepared,
                                    cancelled,
                                )?;
                                #[cfg(test)]
                                if let Some(ref hook) = post_scan_hook {
                                    hook(cancelled);
                                }
                                let live_snap = shared_pile.snapshot()?;
                                let live_net_new =
                                    crate::node_store::external_import::precheck_live_destination_cancellable(
                                        &live_snap,
                                        &prepared,
                                        &signer,
                                        cancelled,
                                    )?;
                                drop(live_snap);
                                let (carried_count, post_snap, writer) = {
                                    let mut guard = node_for_commit
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner());
                                    let node = guard.as_mut().context("node store is closed")?;
                                    node.commit_prepared_external_import(
                                        &view,
                                        &prepared,
                                        &live_net_new,
                                        staged,
                                        cancelled,
                                    )?
                                };
                                #[cfg(test)]
                                if let Some(ref hook) = post_scan_hook {
                                    hook(cancelled);
                                }
                                crate::node_store::external_import::finalize_external_import_cancellable(
                                    &mut shared_pile,
                                    &writer,
                                    post_snap,
                                    prepared,
                                    staged,
                                    carried_count,
                                    cancelled,
                                )?
                            } else {
                                prepared.into_dry_run_report()
                            };
                            *slot_for_wait
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = Some(report);
                            Ok(())
                        })();
                        run.map_err(sanitize_config_error)
                    }),
                    finish: Box::new(move |out| {
                        let run = (|| -> Result<()> {
                            let report = slot
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take()
                                .context("external import offloaded work produced no result")?;
                            out.text(serde_json::to_string(&format_external_import_report(report))?)
                        })();
                        run.map_err(sanitize_config_error)
                    }),
                }))
            }
            "config_inspect_collection_closure" => {
                let args: InspectCollectionClosure = mcp::decode_arguments(arguments)?;
                let collection = parse_handle(&args.collection)?;
                let mut pairs = BTreeSet::new();
                for pair in &args.commit_pairs {
                    pairs.insert((parse_handle(&pair.data)?.into(), parse_handle(&pair.metadata)?));
                }
                let (snapshot, signer) = {
                    let mut guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    let _view = node.config().context(
                        "node configuration is unavailable; native data recovery is required",
                    )?;
                    let snapshot = node.pile.snapshot()?;
                    let signer = node.writer.id();
                    (snapshot, signer)
                };
                let offload_guard = self.offloads.enter();
                #[cfg(test)]
                let scan_hook = self.on_offload_scan_enter.clone();
                let slot: Arc<
                    Mutex<Option<crate::node_store::external_import::CollectionClosureInspection>>,
                > = Arc::new(Mutex::new(None));
                let slot_for_wait = Arc::clone(&slot);
                Ok(Some(mcp::PendingWork {
                    wait: Box::new(move |cancelled| {
                        let _guard = offload_guard;
                        #[cfg(test)]
                        if let Some(hook) = scan_hook {
                            hook(cancelled);
                        }
                        let run = (|| -> Result<()> {
                            let report =
                                crate::node_store::external_import::inspect_collection_closure_cancellable(
                                    &snapshot,
                                    signer,
                                    collection,
                                    &pairs,
                                    cancelled,
                                )?;
                            *slot_for_wait
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = Some(report);
                            Ok(())
                        })();
                        run.map_err(sanitize_config_error)
                    }),
                    finish: Box::new(move |out| {
                        let run = (|| -> Result<()> {
                            let report = slot
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take()
                                .context("closure inspection offloaded work produced no result")?;
                            out.text(serde_json::to_string(&format_closure_inspection_report(
                                report,
                            ))?)
                        })();
                        run.map_err(sanitize_config_error)
                    }),
                }))
            }
            _ => Ok(None),
        }
    }

    fn execute(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        let mut guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
        let node = guard.as_mut().context("node store is closed")?;
        let view = node
            .config()
            .context("node configuration is unavailable; native data recovery is required")?;
        let result = match name {
            #[cfg(feature = "wake-compare")]
            "config_local_wake_compare" => {
                let owner_meta = node.backing_file_metadata()?;
                drop(guard);
                wake_compare::inspect(
                    &view,
                    mcp::decode_arguments(arguments)?,
                    &owner_meta,
                )?
            }
            #[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
            "config_local_turns" => {
                let signer = node.writer.id();
                drop(guard);
                local_turns::inspect(&view, mcp::decode_arguments(arguments)?, signer)?
            }
            "config_retry_services" => {
                let _: Empty = mcp::decode_arguments(arguments)?;
                let _ = view.settings()?;
                json!({"queued":self.services.retry()?, "settings_changed":false})
            }
            "config_pause_placement" => {
                let args: PausePlacement = mcp::decode_arguments(arguments)?;
                drop(view);
                drop(guard);
                if args.paused {
                    json!({"paused":true, "stopped":self.services.pause_placement()?})
                } else {
                    json!({"paused":false, "resumed":self.services.resume_placement()?})
                }
            }
            "config_workspace_history" => {
                let _: Empty = mcp::decode_arguments(arguments)?;
                let place = node.writer.place();
                drop(guard);
                workspace_history(&view, faculties::config::handle(place))
                    .context("cannot read workspace history")?
            }
            "config_collection_audience" => {
                let args: audience::AudienceRequest = mcp::decode_arguments(arguments)?;
                let signer = node.writer.id();
                let observing_node_id = node.writer.node_id();
                drop(guard);
                audience::inspect_collections(&view, signer, observing_node_id, args)?
            }
            "config_inspect" => {
                let _: Empty = mcp::decode_arguments(arguments)?;
                let mut workspaces = Vec::new();
                let mut unavailable = Vec::new();
                for id in view.workspace_ids()? {
                    match view.saved_workspace(id) {
                        Ok(Some((value, destination))) => {
                            let mut entry = workspace_json(&value);
                            if let Some(root) = destination {
                                entry["destination"] = json!(format!("blake3:{}", hex::encode(root.raw)));
                            }
                            workspaces.push(entry);
                        }
                        other => unavailable.push(json!({"workspace":format!("{id:X}"),
                            "reason": match other { Err(error) => error.to_string(),
                                _ => "workspace was removed or superseded".to_owned() }})),
                    }
                }
                // Typed inspection of the observed forks, not a raw fact dump.
                let facts = view.facts()?;
                let order = ObservationOrder::new(&facts, metadata::supersedes.id());
                let revisions = find!(state: Id, and!(
                    pattern!(&facts, [{ ?state @ config::anchor: attrs::NODE_SETTINGS }]),
                    maximal(state, &order),
                )).map(|state| json!({
                    "revision":format!("{state:X}"),
                    "mcp_ports":find!(port: u16, pattern!(&facts,[{state @ attrs::mcp_port: ?port}])).collect::<Vec<_>>(),
                    "maintenance_enabled":find!(value: bool, pattern!(&facts,[{state @ attrs::maintenance_enabled: ?value}])).collect::<Vec<_>>(),
                    "relays":find!(url: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                        pattern!(&facts,[{state @ attrs::relay: ?url}]))
                        .map(|url| view.text(url).unwrap_or_else(|_| "(relay text not resident)".to_owned()))
                        .collect::<Vec<_>>(),
                    "relays_explicit":exists!(pattern!(&facts,[{state @ attrs::relays_explicit: true}])),
                    "mesh_seeds":find!(invite: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                        pattern!(&facts,[{state @ attrs::mesh_seed: ?invite}]))
                        .map(|invite| view.text(invite).unwrap_or_else(|_| "(mesh seed text not resident)".to_owned()))
                        .collect::<Vec<_>>(),
                })).collect::<Vec<_>>();
                let health_reporting = match view.health_destination() {
                    Ok(root) => json!({"root":root.map(|root| format!("blake3:{}", hex::encode(root.raw)))}),
                    Err(error) => json!({"problem":error.to_string()}),
                };
                let sync_telemetry = match view.sync_telemetry() {
                    Ok(target) => telemetry_json(target.as_ref()),
                    Err(error) => json!({"problem":error.to_string()}),
                };
                let (settings, problem) = match view.settings() {
                    Ok(value) => (settings_json(&value), None),
                    Err(error) => (Value::Null, Some(error.to_string())),
                };
                let (trusted_faculties, conflicted_faculties) =
                    view.trusted_faculty_collection_status()?;
                let format_roots = |roots: &BTreeSet<CollectionHandle>| {
                    roots
                        .iter()
                        .map(|root| format!("blake3:{}", hex::encode(root.raw)))
                        .collect::<Vec<_>>()
                };
                let paused = self.services.placement_paused();
                let status = self.services.status.lock().unwrap_or_else(|e| e.into_inner());
                // The active identity: H on a switched node. The retained
                // key appears only as its placement name.
                let mut inspected = json!({"node_id":node.writer.node_id(), "owner_pid":std::process::id(), "observation":view.observation()?,
                    "health_reporting":health_reporting, "sync_telemetry":sync_telemetry,
                    "trusted_faculty_collections":format_roots(&trusted_faculties),
                    "trusted_faculty_collection_conflicts":format_roots(&conflicted_faculties),
                    "declined_maintenance":format_roots(
                        &triblespace::core::collection::selection::declined_maintenance(&view.facts()?)),
                    "settings":settings, "settings_problem":problem, "settings_revisions":revisions,
                    "mcp_url":self.mcp_url,
                    // Raw session errors can include paths or capability handles.
                    // Keep their details in the local UI, not MCP inspection.
                    "runtime":{"services":status.node.services,
                        "sync_running":status.node.sync_running,
                        "sync_off_secs":status.node.sync_off_secs,
                        "sync_alert_active":status.node.sync_alert_active,
                        "maintenance_running":status.node.maintenance_running,
                        "stop_reason":status.node.stop_reason,
                        "retry_stop_reason":status.node.retry_stop_reason,
                        "session_failed":status.node.problem.is_some(),
                        "health_reporting_failed":status.health_reporting_problem.is_some(),
                        "sync_telemetry_failed":status.sync_telemetry_problem.is_some(),
                        "zooid_placement_paused":paused,
                        "zooid_placement_failed":status.zooid_placement_problem.is_some() && !paused,
                        "zooid_placement_provision_lost":status.zooid_placement_provision_lost,
                        "zooid_placement_lost_runs":status.zooid_placement_lost_runs,
                        "discord_live_running":status.discord_live_running,
                        "discord_live_failed":status.discord_live_problem.is_some(),
                        "discord_live_restarts":status.discord_live_restarts,
                        "discord_speech_state":media_worker_state_label(&status.discord_media.speech),
                        "discord_hearing_state":media_worker_state_label(&status.discord_media.hearing),
                        "periodic_tools":status.periodic_tools,
                        "organ_power":self.services.organ_power(),
                        "cleanup_failures":status.node.cleanup_failures,
                        "retry_pending":status.node.retry_pending,
                        "retry_available":status.config_problem.is_none()
                            && status.node.services == crate::status::ServiceState::Stopped},
                    "port_restart_required":view.settings().is_ok_and(|value| value.mcp_port != self.startup_port),
                    "workspaces":workspaces, "unavailable":unavailable});
                let room = json!({
                        "room_hearing_running":status.room_hearing_running,
                        "room_hearing_state":if status.room_hearing_state.is_empty() { "disabled" } else { &status.room_hearing_state },
                        "room_hearing_utterances":status.room_hearing_utterances,
                        "room_hearing_wakes":status.room_hearing_wakes,
                        "room_hearing_reconnects":status.room_hearing_reconnects,
                        "room_hearing_problem":status.room_hearing_problem,
                        "room_voice":status.room_voice,
                        "gaze_reflex_running":status.gaze_reflex_running,
                        "gaze_reflex_state":if status.gaze_reflex_state.is_empty() { "disabled" } else { &status.gaze_reflex_state },
                        "gaze_reflex_ticks":status.gaze_reflex_ticks,
                        "gaze_reflex_gotos":status.gaze_reflex_gotos,
                        "gaze_reflex_holds_attn":status.gaze_reflex_holds_attn,
                        "gaze_reflex_holds_static":status.gaze_reflex_holds_static,
                        "gaze_reflex_declined_frames":status.gaze_reflex_declined_frames,
                        "gaze_reflex_reconnects":status.gaze_reflex_reconnects,
                        "gaze_reflex_problem":status.gaze_reflex_problem
                });
                inspected["runtime"].as_object_mut().expect("runtime object")
                    .extend(room.as_object().expect("room object").clone());
                if node.writer.keyed().is_some() {
                    inspected["place"] = json!(hex::encode(self.binding.signer));
                }
                inspected
            }
            "config_list_collections" => {
                let _: Empty = mcp::decode_arguments(arguments)?;
                let discovery = Discovery::from_snapshot(
                    view.observed.snapshot().clone(),
                    node.writer.id(),
                );
                let inventory = discovery.inventory()?;
                let facts = view.facts()?;
                let roles = workspace::roles().into_iter().map(|(role, name)| {
                    let configured = match faculties::config::configured_in(&facts, role) {
                        Ok(root) => json!({"root":root.map(|root| format!("blake3:{}",hex::encode(root.raw)))}),
                        Err(error) => json!({"problem":error.to_string()}),
                    };
                    json!({"role":name, "role_id":format!("{role:X}"), "configured":configured})
                }).collect::<Vec<_>>();
                let derived = inventory.derived.into_iter().map(|entry| {
                    let mut item = json!({
                        "handle": format!("blake3:{}", hex::encode(entry.handle.raw)),
                        "source": format!("blake3:{}", hex::encode(entry.source.raw)),
                        "representation": format!("{:X}", entry.representation),
                        "backing": entry.backing.as_str(),
                        "record_claims": {
                            "legacy_derives": entry.record_claims.legacy_derives,
                            "keyed_derives": entry.record_claims.keyed_derives,
                            "other_legacy": entry.record_claims.other_legacy,
                            "other_keyed": entry.record_claims.other_keyed,
                            "total": entry.record_claims.total(),
                        },
                        "read": entry.read,
                        "write": entry.write,
                    });
                    if let Some(algorithm) = entry.mapping_algorithm {
                        item["mapping_algorithm"] = json!(format!("{algorithm:X}"));
                    }
                    if !entry.model.is_empty() {
                        let mut model = serde_json::Map::new();
                        if let Some(collection) = entry.model.collection {
                            model.insert(
                                "collection".into(),
                                json!(format!("blake3:{}", hex::encode(collection.raw))),
                            );
                        }
                        if let Some(root) = entry.model.root {
                            model.insert("root".into(), json!(format!("{root:X}")));
                        }
                        if let Some(profile) = entry.model.kernel_profile {
                            model.insert("kernel_profile".into(), json!(format!("{profile:X}")));
                        }
                        item["model"] = serde_json::Value::Object(model);
                    }
                    item
                }).collect::<Vec<_>>();
                json!({
                    "roles": roles,
                    "collections": inventory.roots.into_iter().map(|root| json!({
                        "root": format!("blake3:{}", hex::encode(root.handle.raw)),
                        "name": root.name,
                        "read": root.read,
                        "write": root.write,
                    })).collect::<Vec<_>>(),
                    "derived": derived,
                    "unavailable_count": inventory.unavailable.len(),
                    "unavailable_breakdown": {
                        "derived_admitted": inventory.unavailable_breakdown.derived_admitted,
                        "attached": inventory.unavailable_breakdown.attached,
                        "missing_descriptor": inventory.unavailable_breakdown.missing_descriptor,
                        "other": inventory.unavailable_breakdown.other,
                    },
                })
            }
            "config_create_workspace" => {
                let args: Create = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let direct = args.destination.is_some();
                if direct && args.collection.is_some() {
                    bail!("choose either a direct destination or a restricted project collection");
                }
                let quorum = args
                    .quorum
                    .as_ref()
                    .map(|q| (q.roots.as_slice(), q.threshold));
                let id = if let Some(source) = args.destination.or(args.collection) {
                    if args.routes.is_some() {
                        bail!("choose either one collection or explicit routes");
                    }
                    let root = match source.as_str() {
                        "new" => None,
                        handle => Some(parse_handle(handle)?),
                    };
                    if root.is_some() && quorum.is_some() {
                        bail!("quorum policy applies only when minting a new destination or collection ('new')");
                    }
                    if direct {
                        node.create_direct_workspace_with_quorum(&view, &args.label, root, quorum)?
                    } else {
                        node.create_project_with_quorum(&view, &args.label, root, quorum)?
                    }
                } else if let Some(choices) = args.routes {
                    if quorum.is_some() {
                        bail!("quorum policy applies only when minting a new destination or collection ('new')");
                    }
                    let discovery = Discovery::from_snapshot(
                        view.observed.snapshot().clone(),
                        node.writer.id(),
                    );
                    let mut value = Workspace::new(args.label.trim());
                    value.routes = routes(&discovery, choices)?;
                    node.put_workspace(&view, &value)?
                } else {
                    if quorum.is_some() {
                        bail!("quorum policy applies only when minting a new destination or collection ('new')");
                    }
                    node.create_workspace(&view, &args.label)?
                };
                json!({"workspace":format!("{id:X}")})
            }
            "config_edit_workspace" | "config_enable_workspace_erp" => {
                let args: Edit = if name == "config_enable_workspace_erp" {
                    let args: WorkspaceRevision = mcp::decode_arguments(arguments)?;
                    Edit {
                        observation: args.observation,
                        workspace: args.workspace,
                        label: None,
                        routes: None,
                        add_private_role: Some("erp".into()),
                    }
                } else {
                    mcp::decode_arguments(arguments)?
                };
                current(&view, &args.observation)?;
                let (mut value, destination) = view
                    .saved_workspace(revision(&args.workspace)?)?
                    .context("workspace is no longer current; call config_inspect")?;
                if destination.is_some() && (args.routes.is_some() || args.add_private_role.is_some()) {
                    bail!("a direct workspace has one destination and no editable role routes");
                }
                if args.add_private_role.is_some() && args.routes.is_some() {
                    bail!("choose either add_private_role or complete replacement routes");
                }
                if args.label.is_none() && args.routes.is_none() && args.add_private_role.is_none() {
                    bail!("supply a label, complete replacement routes or add_private_role");
                }
                if let Some(label) = args.label {
                    value.label = label.trim().to_owned();
                }
                if value.label.trim().is_empty() {
                    bail!("workspace name is required");
                }
                if let Some(choices) = args.routes {
                    let discovery = Discovery::from_snapshot(
                        view.observed.snapshot().clone(),
                        node.writer.id(),
                    );
                    value.routes = routes(&discovery, choices)?;
                }
                let staging = match args.add_private_role {
                    Some(role) => node.add_private_role(&mut value, &role)?,
                    None => Default::default(),
                };
                let drain_target = match self.services.provisioned_zooid_workspace() {
                    Some(provisioned) if view.anchor_supersedes(value.anchor, provisioned)? => {
                        Some(provisioned)
                    }
                    _ => None,
                };
                let id = if let Some(target) = drain_target {
                    drop(view);
                    drop(guard);
                    let drain_guard = self
                        .services
                        .drain_placement_for(target, crate::runtime::placement::DrainMode::Shutdown)?;
                    guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    let view = node
                        .config()
                        .context("node configuration is unavailable; native data recovery is required")?;
                    current(&view, &args.observation)?;
                    let id = node.publish_selection(&view, &value, destination, staging)?;
                    if let Some(drain_guard) = drain_guard {
                        drain_guard.commit();
                    }
                    id
                } else {
                    node.publish_selection(&view, &value, destination, staging)?
                };
                json!({"workspace":format!("{id:X}")})
            }
            "config_consolidate_workspace" => {
                let args: Consolidate = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let target_rev = revision(&args.workspace)?;
                let ws_preview = view
                    .workspace(target_rev)?
                    .context("workspace is no longer current; call config_inspect")?;
                let target_handle = match args.target.as_deref() {
                    None | Some("new") => None,
                    Some(raw) => Some(parse_handle(raw)?),
                };
                let drain_target = if args.apply {
                    match self.services.provisioned_zooid_workspace() {
                        Some(provisioned)
                            if view.anchor_supersedes(ws_preview.anchor, provisioned)? =>
                        {
                            Some(provisioned)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let report = if let Some(drain_id) = drain_target {
                    let preflight =
                        node.consolidate_workspace(&view, target_rev, target_handle, false)?;
                    if !preflight.blockers.is_empty() {
                        bail!(
                            "cannot consolidate workspace {:?}: {}",
                            ws_preview.label,
                            preflight.blockers.join("; ")
                        );
                    }
                    drop(view);
                    drop(guard);
                    let drain_guard = self.services.drain_placement_for(
                        drain_id,
                        crate::runtime::placement::DrainMode::Shutdown,
                    )?;
                    guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    let view = node.config().context(
                        "node configuration is unavailable; native data recovery is required",
                    )?;
                    current(&view, &args.observation)?;
                    let report = node.consolidate_workspace(
                        &view,
                        target_rev,
                        target_handle,
                        args.apply,
                    )?;
                    if let Some(drain_guard) = drain_guard {
                        drain_guard.commit();
                    }
                    report
                } else {
                    node.consolidate_workspace(&view, target_rev, target_handle, args.apply)?
                };
                let format_handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
                json!({
                    "applied": report.applied,
                    "ready_to_apply": report.blockers.is_empty(),
                    "blockers": report.blockers,
                    "workspace_before": format!("{:X}", report.workspace_before),
                    "workspace_after": report.workspace_after.map(|id| format!("{id:X}")),
                    "target": report.target.map(format_handle),
                    "target_mode": report.target_mode,
                    "eligible_roles": report.eligible_roles.iter().map(|&(r, h)| role_json(r, h)).collect::<Vec<_>>(),
                    "kept_separate_roles": report.kept_separate_roles.iter().map(|&(r, h)| role_json(r, h)).collect::<Vec<_>>(),
                    "distinct_sources": report.distinct_sources.iter().copied().map(format_handle).collect::<Vec<_>>(),
                    "admitted_pairs": report.admitted_pairs,
                    "carried_net_new": report.carried_net_new,
                    "already_in_target": report.already_in_target,
                    "unadmitted_skipped": report.unadmitted_skipped,
                    "source_unavailable": report.source_unavailable,
                    "source_undecided": report.source_undecided,
                    "target_undecided": report.target_undecided,
                    "unresident_commit_archives": report.unresident_commit_archives,
                    "target_unavailable": report.target_unavailable,
                    "target_unresident_archives": report.target_unresident_archives,
                    "missing_after": report.missing_after,
                    "outstanding_after": report.outstanding_after,
                    "attached_views_settled": report.attached_views_settled,
                })
            }
            "config_preflight_workspace_destination" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Preflight {
                    observation: String,
                    source_workspace: String,
                    destination: String,
                    #[serde(default)]
                    include_coverage: bool,
                }
                let args: Preflight = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let source_id = revision(&args.source_workspace)?;
                let (source, direct) = view.saved_workspace(source_id)?
                    .context("source workspace is not an exact current revision")?;
                let destination = parse_handle(&args.destination)?;
                let handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
                let sources: std::collections::BTreeSet<_> =
                    source.routes.values().copied().chain(direct).collect();
                let roots = sources.iter().copied().chain([destination])
                    .map(handle).collect();
                let signer = node.writer.id();
                let observing_node_id = node.writer.node_id();
                drop(guard);
                let audience = audience::inspect_collections(&view, signer.clone(), observing_node_id,
                    audience::AudienceRequest { roots })?;
                let mut not_established = vec![
                    "cross-node destination agreement",
                    "audience equivalence",
                    "global privacy",
                    "remote writer completion",
                    "permission to migrate",
                ];
                let coverage = if args.include_coverage {
                    not_established.push("live destination writes between host calls can shift destination_admitted_digest safely");
                    not_established.push("nested payload blob residency and attached faculty index visibility (verify with an ordinary tool read and check for unread warnings)");
                    Some(coverage::inspect_coverage(&view, &signer, &sources, destination, &audience)?)
                } else {
                    None
                };
                let mut out = json!({
                    "observation":args.observation,
                    "source_workspace":format!("{source_id:X}"),
                    "source_routes":source.routes.iter().map(|(&r,&h)| role_json(r,h)).collect::<Vec<_>>(),
                    "source_destination":direct.map(handle),
                    "source_roots":sources.into_iter().map(handle).collect::<Vec<_>>(),
                    "destination":handle(destination),
                    "applied":false,
                    "audience":audience,
                    "not_established":not_established,
                });
                if let Some(coverage) = coverage {
                    out["coverage"] = coverage;
                }
                out
            }
            "config_link_legacy_goal_status" => {
                let args: LinkLegacyGoalStatus = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let id = revision(&args.workspace)?;
                // The exact revision, projected as the runtime reads it (a
                // single shared destination routes every role to it).
                let workspace = view
                    .runtime_workspace(id)?
                    .context("workspace is not an exact current revision")?;
                let signer = node.writer.id();
                drop(guard);
                let storage = self
                    .storage
                    .clone()
                    .context("this owner serves no workspace storage to config tools")?
                    .with_workspace(workspace, signer);
                let goals = faculties::goals::Goals::with_storage(storage);
                let report = if args.apply {
                    goals.link_legacy_status()?
                } else {
                    goals.preview_legacy_status_links()?
                };
                json!({
                    "observation": args.observation,
                    "workspace": format!("{id:X}"),
                    "applied": args.apply,
                    "goals": report.goals,
                    "events": report.events,
                    "verified": report.verified,
                    "links": report.written,
                    "held": report.held,
                    "unorderable": report.unorderable.iter().map(|(goal, reason)| {
                        json!({"goal": format!("{goal:x}"), "reason": reason})
                    }).collect::<Vec<_>>(),
                })
            }
            "config_carry_workspace_sources" => {
                let args: CarryWorkspaceSources = mcp::decode_arguments(arguments)?;
                anyhow::ensure!(
                    args.scope == "all_workspace_roles",
                    "explicit all_workspace_roles scope is required"
                );
                current(&view, &args.observation)?;
                let source = revision(&args.source_workspace)?;
                let successor = args
                    .successor_workspace
                    .as_deref()
                    .map(revision)
                    .transpose()?;
                let destination = parse_handle(&args.destination)?;
                let report = node.carry_workspace_to_destination(
                    &view,
                    source,
                    successor,
                    destination,
                    args.apply,
                )?;
                let handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
                let ready = report.blockers.is_empty();
                json!({
                    "applied": args.apply,
                    "ready_to_apply": ready,
                    "config_unchanged": true,
                    "blockers": report.blockers,
                    "source_workspace": format!("{:X}", report.source.id),
                    "successor_workspace": report.successor.map(|id| format!("{id:X}")),
                    "destination": report.destination.map(handle),
                    "source_routes": report.source.routes.iter().map(|(&r,&h)| role_json(r,h)).collect::<Vec<_>>(),
                    "audience_scope": "local_snapshot_only",
                    "exhaustive": false,
                    "carry": report.carry.map(|c| json!({
                        "distinct_sources": c.distinct_sources.into_iter().map(handle).collect::<Vec<_>>(),
                        "admitted_pairs": c.admitted_pairs,
                        "carried_net_new": c.carried_net_new,
                        "already_in_target": c.already_in_target,
                        "unadmitted_skipped": c.unadmitted_skipped,
                        "source_unavailable": c.source_unavailable,
                        "source_undecided": c.source_undecided,
                        "target_undecided": c.target_undecided,
                        "unresident_commit_archives": c.unresident_commit_archives,
                        "target_unavailable": c.target_unavailable,
                        "target_unresident_archives": c.target_unresident_archives,
                        "missing_after": c.missing_after,
                        "outstanding_after": c.outstanding_after,
                        "attached_views_settled": c.attached_views_settled,
                    })),
                })
            }
            "config_import_external_collection" => {
                let args: ImportExternalCollection = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let source_collection = parse_handle(&args.source_collection)?;
                let destination = parse_handle(&args.destination)?;
                let dest_snap = node.pile.snapshot()?;
                let mut shared_pile = node.pile.clone();
                let owner_meta = node.backing_file_metadata()?;
                let signer = node.writer.id();
                // Drop the node mutex during external read-only scan, 32-byte
                // blob-closure walk, and multi-gigabyte blob staging so concurrent
                // config reads stay responsive.
                drop(guard);
                let prepared = crate::node_store::external_import::prepare_external_import(
                    &dest_snap,
                    &owner_meta,
                    &signer,
                    std::path::Path::new(&args.source_pile),
                    source_collection,
                    destination,
                )?;
                let report = if args.apply {
                    let staged = crate::node_store::external_import::stage_missing_closure_blobs(
                        &mut shared_pile,
                        &prepared,
                    )?;
                    let mut guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    node.apply_external_import(&view, prepared, staged)?
                } else {
                    prepared.into_dry_run_report()
                };
                format_external_import_report(report)
            }
            "config_inspect_collection_closure" => {
                let args: InspectCollectionClosure = mcp::decode_arguments(arguments)?;
                let collection = parse_handle(&args.collection)?;
                let mut pairs = BTreeSet::new();
                for pair in &args.commit_pairs {
                    pairs.insert((parse_handle(&pair.data)?.into(), parse_handle(&pair.metadata)?));
                }
                let snapshot = node.pile.snapshot()?;
                let signer = node.writer.id();
                drop(guard);
                let report = crate::node_store::external_import::inspect_collection_closure(
                    &snapshot, signer, collection, &pairs,
                )?;
                format_closure_inspection_report(report)
            }
            "config_switch_workspace_destination" => {
                let args: SwitchWorkspaceDestination = mcp::decode_arguments(arguments)?;
                anyhow::ensure!(
                    args.scope == "all_workspace_roles",
                    "explicit all_workspace_roles scope is required"
                );
                current(&view, &args.observation)?;
                let source_id = revision(&args.source_workspace)?;
                let destination = parse_handle(&args.destination)?;
                let handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
                let compute_coverage = |view: &ConfigView, node: &crate::node_store::NodeStore| -> Result<(Value, Value, Vec<String>)> {
                    let (saved, direct) = view
                        .saved_workspace(source_id)?
                        .context("source workspace is not an exact current revision")?;
                    anyhow::ensure!(
                        direct.is_none(),
                        "source workspace is already a direct destination"
                    );
                    let sources: BTreeSet<_> = saved.routes.values().copied().collect();
                    let roots = sources
                        .iter()
                        .copied()
                        .chain([destination])
                        .map(handle)
                        .collect();
                    let signer = node.writer.id();
                    let observing_node_id = node.writer.node_id();
                    let audience = audience::inspect_collections(
                        view,
                        signer.clone(),
                        observing_node_id,
                        audience::AudienceRequest { roots },
                    )?;
                    let cov = coverage::inspect_coverage(
                        view,
                        &signer,
                        &sources,
                        destination,
                        &audience,
                    )?;
                    let mut blockers = Vec::new();
                    if cov["destination_readable"].as_bool() != Some(true) {
                        blockers.push(format!(
                            "destination {} is not locally readable",
                            handle(destination)
                        ));
                    }
                    if let Some(unreadable) = cov["unreadable_source_roots"].as_array() {
                        for root in unreadable {
                            if let Some(s) = root.as_str() {
                                blockers.push(format!("source {s} is not locally readable"));
                            }
                        }
                    }
                    if cov["complete_for_local_sources"].as_bool() == Some(true) {
                        for (field, label) in [
                            ("missing_in_destination_count", "admitted source pair(s) missing in destination"),
                            ("source_unavailable", "keyed source commit(s) awaiting detached key/signature blobs"),
                            ("source_undecided", "source pair(s) with undecided writer admission"),
                            ("destination_unavailable", "keyed destination commit(s) awaiting detached key/signature blobs"),
                            ("destination_undecided", "destination pair(s) with undecided writer admission"),
                            ("unresident_destination_archives", "admitted destination commit archive blob(s) not resident locally"),
                            ("legacy_keyed_sources", "source collection(s) hold keyed commits invisible to an unswitched legacy node"),
                            ("legacy_keyed_destination", "destination holds keyed commits invisible to an unswitched legacy node"),
                        ] {
                            let count = cov[field].as_u64().unwrap_or(1);
                            if count > 0 {
                                blockers.push(format!("{count} {label}"));
                            }
                        }
                    }
                    Ok((audience, cov, blockers))
                };
                let (audience, cov, cov_blockers) = compute_coverage(&view, node)?;
                let preflight = node.switch_workspace_destination(
                    &view,
                    source_id,
                    destination,
                    cov_blockers,
                    false,
                )?;
                let (report, final_audience, final_cov) = if !args.apply {
                    (preflight, audience, cov)
                } else {
                    anyhow::ensure!(
                        preflight.blockers.is_empty(),
                        "workspace switch blocked: {}",
                        preflight.blockers.join("; ")
                    );
                    let drain = match self.services.provisioned_zooid_workspace() {
                        Some(id) if view.anchor_supersedes(preflight.source.anchor, id)? => Some(id),
                        _ => None,
                    };
                    if let Some(id) = drain {
                        drop(view);
                        drop(guard);
                        let drained = self.services.drain_placement_for(
                            id,
                            crate::runtime::placement::DrainMode::Shutdown,
                        )?;
                        guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                        let node = guard.as_mut().context("node store is closed")?;
                        let view = node.config()?;
                        current(&view, &args.observation)?;
                        let (aud2, cov2, cb2) = compute_coverage(&view, node)?;
                        let report = node.switch_workspace_destination(
                            &view,
                            source_id,
                            destination,
                            cb2,
                            true,
                        )?;
                        if let Some(drained) = drained {
                            drained.commit();
                        }
                        (report, aud2, cov2)
                    } else {
                        let (aud2, cov2, cb2) = compute_coverage(&view, node)?;
                        let report = node.switch_workspace_destination(
                            &view,
                            source_id,
                            destination,
                            cb2,
                            true,
                        )?;
                        (report, aud2, cov2)
                    }
                };
                let ready = report.blockers.is_empty();
                json!({
                    "applied": args.apply,
                    "ready_to_apply": ready,
                    "blockers": report.blockers,
                    "source_workspace": format!("{:X}", report.source.id),
                    "successor_workspace": report.successor.map(|id| format!("{id:X}")),
                    "destination": report.destination.map(handle),
                    "requires_explicit_reprovisioning": true,
                    "finish_catch_up_before_rename": true,
                    "source_routes": report.source.routes.iter().map(|(&r,&h)| role_json(r,h)).collect::<Vec<_>>(),
                    "audience": final_audience,
                    "coverage": final_cov,
                })
            }
            "config_migrate_workspace" => {
                let args: MigrateWorkspace = mcp::decode_arguments(arguments)?;
                anyhow::ensure!(args.scope == "all_workspace_roles", "explicit all_workspace_roles scope is required");
                current(&view, &args.observation)?;
                let source = revision(&args.source_workspace)?;
                let successor = args.successor_workspace.as_deref().map(revision).transpose()?;
                let preflight = node.migrate_workspace(&view, source, successor, false)?;
                let report = if !args.apply {
                    preflight
                } else {
                    anyhow::ensure!(preflight.blockers.is_empty(),
                        "migration blocked: {}", preflight.blockers.join("; "));
                    let drain = if successor.is_none() {
                        match self.services.provisioned_zooid_workspace() {
                            Some(id) if view.anchor_supersedes(preflight.source.anchor, id)? => Some(id),
                            _ => None,
                        }
                    } else { None };
                    if let Some(id) = drain {
                        drop(view);
                        drop(guard);
                        let drained = self.services.drain_placement_for(id,
                            crate::runtime::placement::DrainMode::Shutdown)?;
                        guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                        let node = guard.as_mut().context("node store is closed")?;
                        let view = node.config()?;
                        current(&view, &args.observation)?;
                        let report = node.migrate_workspace(&view, source, successor, true)?;
                        if let Some(drained) = drained { drained.commit(); }
                        report
                    } else {
                        node.migrate_workspace(&view, source, successor, true)?
                    }
                };
                let handle = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
                let ready = report.blockers.is_empty();
                json!({
                    "applied": args.apply,
                    "ready_to_apply": ready,
                    "blockers": report.blockers,
                    "source_workspace": format!("{:X}", report.source.id),
                    "successor_workspace": report.successor.map(|id| format!("{id:X}")),
                    "destination": report.destination.map(handle),
                    "requires_explicit_reprovisioning": true,
                    "finish_catch_up_before_rename": true,
                    "source_routes": report.source.routes.iter().map(|(&r,&h)| role_json(r,h)).collect::<Vec<_>>(),
                    "protected_roles_included": report.source.routes.iter()
                        .filter(|(r,_)| workspace::is_protected_role(**r))
                        .map(|(&r,&h)| role_json(r,h)).collect::<Vec<_>>(),
                    "audience_scope": "local_snapshot_only", "exhaustive": false,
                    "audience_check": if ready { "owner-only policy, no external grants observed on this node" }
                        else { "migration requirements not established; see blockers" },
                    "carry": report.carry.map(|c| json!({
                        "distinct_sources":c.distinct_sources.into_iter().map(handle).collect::<Vec<_>>(),
                        "admitted_pairs":c.admitted_pairs, "carried_net_new":c.carried_net_new,
                        "already_in_target":c.already_in_target, "unadmitted_skipped":c.unadmitted_skipped,
                        "missing_after":c.missing_after, "outstanding_after":c.outstanding_after,
                        "attached_views_settled":c.attached_views_settled,
                    })),
                })
            }
            "config_remove_workspace" => {
                let args: WorkspaceRevision = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let target_rev = revision(&args.workspace)?;
                let is_current = view.workspace_ids()?.contains(&target_rev);
                let drain_target = if is_current
                    && self.services.provisioned_zooid_workspace() == Some(target_rev)
                {
                    Some(target_rev)
                } else {
                    None
                };
                let id = if let Some(target) = drain_target {
                    drop(view);
                    drop(guard);
                    let drain_guard = self
                        .services
                        .drain_placement_for(target, crate::runtime::placement::DrainMode::Cancel)?;
                    guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    let view = node
                        .config()
                        .context("node configuration is unavailable; native data recovery is required")?;
                    current(&view, &args.observation)?;
                    let id = node.remove_workspace_revision(&view, target_rev)?;
                    if let Some(drain_guard) = drain_guard {
                        drain_guard.commit();
                    }
                    id
                } else {
                    node.remove_workspace_revision(&view, target_rev)?
                };
                json!({"withdrawal":format!("{id:X}"), "data_retained":true})
            }
            "config_share_workspace" => {
                let args: Share = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let workspace = revision(&args.workspace)?;
                let recipient = node.parse_share_recipient(&args.recipient)?;
                let collections = node.share_workspace(
                    &view, workspace, recipient, args.access, args.delegate,
                )?;
                let admitted = collections.iter().all(|collection| collection.admitted());
                json!({"workspace":args.workspace, "recipient":args.recipient,
                    "delegate":args.delegate, "status":if admitted { "admitted" } else { "pending" },
                    "collections":collections,
                    "issuer_routing_hint":hex::encode(node.writer.place().to_bytes()),
                    "publication":"local_native_grants", "sync_complete":false})
            }
            "config_list_pending_shares" => {
                let _: Empty = mcp::decode_arguments(arguments)?;
                let listing = node.pending_shares(&view, false)?;
                let (shares, ungrouped) = (&listing.shares, &listing.ungrouped);
                let listed: std::collections::BTreeSet<String> = shares.iter()
                    .flat_map(|share| share.collections.iter())
                    .chain(ungrouped.iter())
                    .map(|row| format!("blake3:{}", hex::encode(row.root.raw)))
                    .collect();
                let status = self.services.status.lock().unwrap_or_else(|e| e.into_inner());
                let sync_memory_pending = status.node.grants_waiting.iter()
                    .filter(|root| !listed.contains(*root)).cloned().collect::<Vec<_>>();
                drop(status);
                json!({"node_id":node.writer.node_id(),
                    "shares":shares.iter().map(|share| {
                        let mut issuers = std::collections::BTreeSet::new();
                        for row in &share.collections { issuers.extend(row.issuers.iter().map(hex::encode)); }
                        let enrollable = !matches!(share.local, crate::workspace_grants::LocalWorkspace::ChangedOrWithdrawn)
                            && share.collections.iter().all(|row| row.role.is_some());
                        json!({"anchor":format!("{:X}", share.anchor), "label":share.label,
                            "issuers":issuers,
                            "claimed_access":if share.collections.iter().all(|row| row.claimed_write) { "read_write" } else { "read_only" },
                            "claimed_delegate":share.collections.iter().all(|row| row.claimed_delegate),
                            "admitted_access":share.admitted_access(),
                            "admitted_any":share.admitted_any(),
                            "local_workspace":share.local.as_str(),
                            "enrollable":enrollable,
                            "collections":share.collections.iter().map(granted_json).collect::<Vec<_>>()})
                    }).collect::<Vec<_>>(),
                    "ungrouped":ungrouped.iter().map(granted_json).collect::<Vec<_>>(),
                    "skipped":listing.skipped,
                    "sync_memory_pending":sync_memory_pending,
                    "read_only":true, "fetched":"nothing", "enrollment":"not_changed_by_listing"})
            }
            "config_enroll_pending_share" => {
                let args: EnrollPending = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let anchor_id = anchor(&args.anchor)?;
                let roots = args.roots.iter().map(|root| parse_handle(root)).collect::<Result<BTreeSet<_>>>()?;
                let drain_target = match self.services.provisioned_zooid_workspace() {
                    Some(provisioned) => {
                        let replaces = node.pending_share_replaces_revision(
                            &view,
                            anchor_id,
                            &roots,
                            args.label.as_deref(),
                        )?;
                        (replaces == Some(provisioned)).then_some(provisioned)
                    }
                    None => None,
                };
                let accepted = if let Some(target) = drain_target {
                    drop(view);
                    drop(guard);
                    let drain_guard = self
                        .services
                        .drain_placement_for(target, crate::runtime::placement::DrainMode::Shutdown)?;
                    guard = self.node.lock().unwrap_or_else(|error| error.into_inner());
                    let node = guard.as_mut().context("node store is closed")?;
                    let view = node
                        .config()
                        .context("node configuration is unavailable; native data recovery is required")?;
                    current(&view, &args.observation)?;
                    let accepted = node.enroll_pending_share(&view, anchor_id, &roots, args.label.as_deref())?;
                    if let Some(drain_guard) = drain_guard {
                        drain_guard.commit();
                    }
                    accepted
                } else {
                    node.enroll_pending_share(&view, anchor_id, &roots, args.label.as_deref())?
                };
                enrolled_json(&accepted)
            }
            "config_set_health_reporting" => {
                let args: HealthReporting = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let root = args.root.as_deref().map(parse_handle).transpose()?;
                node.set_health_destination(&view, root)?;
                json!({"root":root.map(|value| format!("blake3:{}", hex::encode(value.raw)))})
            }
            "config_set_sync_telemetry" => {
                let args: SyncTelemetry = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let target = match args.destination {
                    Some(target) => Some(crate::sync_telemetry::Destination {
                        root: parse_handle(&target.root)?,
                        worker: target.worker,
                    }),
                    None => None,
                };
                node.set_sync_telemetry(&view, target.as_ref())?;
                telemetry_json(target.as_ref())
            }
            "config_set_settings" => {
                let args: Settings = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let relays = match args.relays {
                    None => view.current_relays()?,
                    Some(None) => None,
                    Some(Some(urls)) => Some(
                        urls.iter()
                            .map(|url| crate::node_store::parse_relay(url))
                            .collect::<Result<BTreeSet<_>>>()?,
                    ),
                };
                let mesh_seeds = match args.mesh_seeds {
                    None => view.current_mesh_seeds()?,
                    Some(invites) => invites
                        .iter()
                        .map(|invite| {
                            crate::node_store::parse_mesh_seed(invite).map(|parsed| parsed.to_string())
                        })
                        .collect::<Result<BTreeSet<_>>>()?,
                };
                let value = NodeSettings {
                    mcp_port: args.mcp_port,
                    maintenance_enabled: args.maintenance_enabled,
                    relays,
                    mesh_seeds,
                };
                let id = node.put_settings(&view, &value)?;
                json!({"revision":format!("{id:X}"), "settings":settings_json(&value),
                    "mcp_url":self.mcp_url, "port_restart_required":value.mcp_port != self.startup_port,
                    "port_activation":"The running endpoint is unchanged. MCP port changes require app restart; the app then reinstalls installed plugins for the new port, and the client must be reloaded. An old-port profile cannot reconnect. Cowork requires a refreshed archive."})
            }
            "config_set_trusted_faculty_collection" => {
                let args: TrustedFacultyCollection = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let root = parse_handle(&args.root)?;
                if args.trusted {
                    let discovery = Discovery::from_snapshot(
                        view.observed.snapshot().clone(),
                        node.writer.id(),
                    );
                    let probed = discovery.probe(root)?;
                    if !probed.read {
                        bail!("selected signer lacks READ admission to this collection root");
                    }
                }
                let id = node.set_trusted_faculty_collection(&view, root, args.trusted)?;
                let updated = node.config()?;
                let (trusted, conflicted) = updated.trusted_faculty_collection_status()?;
                let format_roots = |roots: &BTreeSet<CollectionHandle>| {
                    roots
                        .iter()
                        .map(|h| format!("blake3:{}", hex::encode(h.raw)))
                        .collect::<Vec<_>>()
                };
                json!({
                    "revision": format!("{id:X}"),
                    "root": format!("blake3:{}", hex::encode(root.raw)),
                    "trusted": args.trusted,
                    "trusted_faculty_collections": format_roots(&trusted),
                    "trusted_faculty_collection_conflicts": format_roots(&conflicted),
                })
            }
            "config_set_maintenance" => {
                let args: Maintenance = mcp::decode_arguments(arguments)?;
                current(&view, &args.observation)?;
                let target = parse_handle(&args.target)?;
                node.set_maintenance_selection(&view, target, args.maintained)?;
                let declined =
                    triblespace::core::collection::selection::declined_maintenance(&node.config()?.facts()?);
                json!({
                    "target": format!("blake3:{}", hex::encode(target.raw)),
                    "maintained": args.maintained,
                    "declined_maintenance": declined
                        .iter()
                        .map(|h| format!("blake3:{}", hex::encode(h.raw)))
                        .collect::<Vec<_>>(),
                })
            }
            _ => bail!("unknown node configuration tool {name:?}"),
        };
        out.text(serde_json::to_string(&result)?)?;
        if matches!(
            name,
            "config_create_workspace"
                | "config_edit_workspace"
                | "config_enable_workspace_erp"
                | "config_consolidate_workspace"
                | "config_switch_workspace_destination"
                | "config_migrate_workspace"
                | "config_remove_workspace"
                | "config_enroll_pending_share"
                | "config_set_trusted_faculty_collection"
        ) && let Some(changes) = &self.tool_list_changes
        {
            if !matches!(
                name,
                "config_consolidate_workspace"
                    | "config_switch_workspace_destination"
                    | "config_migrate_workspace"
            )
                || result.get("applied").and_then(Value::as_bool) == Some(true)
            {
                changes.notify_node();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
