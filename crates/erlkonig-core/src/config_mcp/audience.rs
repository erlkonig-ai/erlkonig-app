//! Read-only local-snapshot audience census for `config_collection_audience`.
//!
//! Uses the running owner's frozen snapshot and canonical admission paths
//! (`successor::ml_dsa_44_bindings`, `decide_authenticated_peer`,
//! `decide_keyed_writer`, `keyed_delegation_standing`, and legacy
//! `collection_action_is_admitted_by_descriptor` + `CapabilityProof`).
//!
//! Reports observed subjects from the local snapshot only; never makes global
//! exhaustiveness claims, never opens a second pile handle, and never exposes
//! descriptor policy fields beyond this node's local READ authority.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use ed25519_dalek::VerifyingKey;
use faculties::mcp;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use triblespace::core::blob::Blob;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::capability::keyed::Principal;
use triblespace::core::capability::policy::{
    KIND_ADMISSION_POLICY_OPEN, KIND_ADMISSION_POLICY_QUORUM, admission_invoke_threshold,
    admission_policy_root, capability_handle, resource_policy,
};
use triblespace::core::capability::{
    CapabilityHandle, CapabilityProof, CapabilityProofError, CapabilityResource, QuorumOutcome,
    capability_action, capability_delegate_action,
};
use triblespace::core::collection::successor::{
    self, AdmissionDependency, KeyedBindingDelegation, KIND_ML_DSA_44_QUORUM,
};
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, AdmissionPolicy, CollectionHandle,
    collection_action_is_admitted_by_descriptor, descriptor,
};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::{BlobStoreGet, BlobStoreList, CapabilityProofRead, KeyedProofRead};
use triblespace::prelude::*;

use crate::config::parse_handle;
use crate::node_keys;
use crate::node_store::ConfigView;

const SCOPE_NOTE: &str = "Evaluated over resident descriptors, capability definitions, keys, signatures, and proofs in this node's frozen snapshot only. Additional subjects may hold valid grants or keys on other peers that have not arrived here; open policies admit any authenticated peer without finite enumeration.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AudienceRequest {
    pub(super) roots: Vec<String>,
}

fn format_handle_raw(raw: [u8; 32]) -> String {
    format!("blake3:{}", hex::encode(raw))
}

fn format_action(action: Id) -> String {
    if action == ACTION_READ {
        "read".to_owned()
    } else if action == ACTION_WRITE {
        "write".to_owned()
    } else {
        format!("{action:X}")
    }
}

enum DefinitionState {
    Resolved(BTreeSet<Id>),
    Unavailable,
    Invalid,
}

impl DefinitionState {
    fn status_str(&self) -> &'static str {
        match self {
            Self::Resolved(_) => "resolved",
            Self::Unavailable => "unavailable",
            Self::Invalid => "invalid",
        }
    }

    fn actions_json(&self) -> Option<Vec<String>> {
        match self {
            Self::Resolved(actions) => Some(actions.iter().copied().map(format_action).collect()),
            Self::Unavailable | Self::Invalid => None,
        }
    }
}

fn inspect_definition(snapshot: &PileSnapshot, handle: CapabilityHandle) -> DefinitionState {
    let Ok(present) = snapshot.contains_blob(handle) else {
        return DefinitionState::Unavailable;
    };
    if !present {
        return DefinitionState::Unavailable;
    }
    let Ok(blob) = snapshot.get::<Blob<SimpleArchive>, _>(handle) else {
        return DefinitionState::Invalid;
    };
    if blob.get_handle() != handle {
        return DefinitionState::Invalid;
    }
    let Ok(facts) = TribleSet::try_from_blob(blob) else {
        return DefinitionState::Invalid;
    };
    let actions: BTreeSet<Id> =
        find!(action: Id, pattern!(&facts, [{ _?e @ capability_action: ?action }])).collect();
    DefinitionState::Resolved(actions)
}

fn keyed_dep_sort_key(dep: &AdmissionDependency) -> (&'static str, [u8; 32]) {
    match dep {
        AdmissionDependency::Descriptor(h) => ("descriptor", h.raw),
        AdmissionDependency::Definition(h) => ("definition", h.raw),
        AdmissionDependency::Key(h) => ("key", h.raw),
        AdmissionDependency::Signature(h) => ("signature", h.raw),
    }
}

fn keyed_outcome_json(outcome: QuorumOutcome<AdmissionDependency>) -> Value {
    match outcome {
        QuorumOutcome::Met => json!({"outcome": "met"}),
        QuorumOutcome::Unmet => json!({"outcome": "unmet"}),
        QuorumOutcome::Undefined(deps) => {
            let mut sorted: Vec<(&'static str, [u8; 32])> =
                deps.iter().map(keyed_dep_sort_key).collect();
            sorted.sort_unstable();
            sorted.dedup();
            let missing: Vec<Value> = sorted
                .into_iter()
                .map(|(kind, raw)| json!({"kind": kind, "handle": format_handle_raw(raw)}))
                .collect();
            json!({"outcome": "undefined", "missing": missing})
        }
    }
}

fn legacy_outcome_json(outcome: QuorumOutcome<CapabilityHandle>) -> Value {
    match outcome {
        QuorumOutcome::Met => json!({"outcome": "met"}),
        QuorumOutcome::Unmet => json!({"outcome": "unmet"}),
        QuorumOutcome::Undefined(handles) => {
            let mut sorted: Vec<[u8; 32]> = handles.into_iter().map(|h| h.raw).collect();
            sorted.sort_unstable();
            sorted.dedup();
            let missing: Vec<Value> = sorted
                .into_iter()
                .map(|raw| json!({"kind": "definition", "handle": format_handle_raw(raw)}))
                .collect();
            json!({"outcome": "undefined", "missing": missing})
        }
    }
}

fn keyed_delegation_json(standing: successor::KeyedDelegationStanding) -> Value {
    let mut alts: Vec<KeyedBindingDelegation> = standing.alternatives;
    alts.sort_by(|a, b| {
        a.definition
            .raw
            .cmp(&b.definition.raw)
            .then(a.threshold.cmp(&b.threshold))
            .then(a.roots.cmp(&b.roots))
    });
    let alternatives: Vec<Value> = alts
        .into_iter()
        .map(|alt| {
            let mut entry = keyed_outcome_json(alt.outcome);
            let obj = entry.as_object_mut().expect("outcome json object");
            obj.insert(
                "definition".into(),
                json!(format_handle_raw(alt.definition.raw)),
            );
            obj.insert("threshold".into(), json!(alt.threshold));
            obj.insert(
                "roots".into(),
                match alt.roots {
                    Some(roots) => json!(
                        roots
                            .into_iter()
                            .map(|r| hex::encode(r.raw))
                            .collect::<Vec<_>>()
                    ),
                    None => Value::Null,
                },
            );
            obj.insert(
                "contributing_roots".into(),
                json!(
                    alt.contributing_roots
                        .into_iter()
                        .map(|r| hex::encode(r.raw))
                        .collect::<Vec<_>>()
                ),
            );
            entry
        })
        .collect();
    let mut out = keyed_outcome_json(standing.outcome);
    out.as_object_mut()
        .expect("outcome json object")
        .insert("alternatives".into(), json!(alternatives));
    out
}

pub(super) fn inspect_collections(
    view: &ConfigView,
    signer: faculties::storage::NodeId,
    observing_node_id: String,
    args: AudienceRequest,
) -> Result<Value> {
    if args.roots.is_empty() {
        return Err(mcp::invalid_arguments(
            "roots must contain at least one exact blake3:<64-hex> collection handle",
        ));
    }
    let mut requested = BTreeSet::new();
    for raw in &args.roots {
        requested.insert(parse_handle(raw)?);
    }

    let snapshot = view.observed.snapshot();
    let legacy_proofs: Vec<CapabilityProof> = snapshot
        .proofs()
        .context("read resident legacy capability proofs")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("decode resident legacy capability proofs")?;

    let mut collections = Map::new();
    for handle in requested {
        let key = format_handle_raw(handle.raw);
        let entry = inspect_one(snapshot, &signer, handle, &legacy_proofs)?;
        collections.insert(key, entry);
    }

    Ok(json!({
        "observing_node_id": observing_node_id,
        "scope": "local_snapshot_only",
        "exhaustive": false,
        "note": SCOPE_NOTE,
        "collections": Value::Object(collections),
    }))
}

// Own invocation is meaningful even when the node is not an enumerated policy
// root or delegate (for example an open policy). Do not infer it from that census.
fn local_standing(
    snapshot: &PileSnapshot,
    signer: &faculties::storage::NodeId,
    handle: CollectionHandle,
    facts: &TribleSet,
    legacy_proofs: &[CapabilityProof],
) -> Result<Value> {
    use faculties::storage::NodeId;
    let legacy = |key, action| legacy_outcome_json(collection_action_is_admitted_by_descriptor(
        snapshot, handle, facts, None, action, key, legacy_proofs));
    match signer {
        NodeId::Legacy(key) => Ok(json!({
            "read":legacy(*key, ACTION_READ), "write":legacy(*key, ACTION_WRITE),
            "read_subject":hex::encode(key.as_bytes()),
            "write_subject":hex::encode(key.as_bytes()), "write_kind":"legacy",
        })),
        NodeId::Keyed { public, place } => {
            let subject = public.get_handle();
            let proofs = snapshot.keyed_proofs(CapabilityResource::from(handle))?;
            let (read, read_subject) = if successor::links_ml_dsa_44_quorum(facts) {
                (keyed_outcome_json(successor::decide_authenticated_peer(
                    snapshot, handle, subject, ACTION_READ, &proofs)), Some(hex::encode(subject.raw)))
            } else if let Some(key) = place {
                (legacy(*key, ACTION_READ), Some(hex::encode(key.as_bytes())))
            } else {
                (json!({"outcome":"unmet"}), None)
            };
            Ok(json!({"read":read, "read_subject":read_subject,
                "write":keyed_outcome_json(successor::decide_keyed_writer(
                    snapshot, handle, subject, &proofs)),
                "write_subject":hex::encode(subject.raw), "write_kind":"keyed",
            }))
        }
    }
}

fn inspect_one(
    snapshot: &PileSnapshot,
    signer: &faculties::storage::NodeId,
    handle: CollectionHandle,
    legacy_proofs: &[CapabilityProof],
) -> Result<Value> {
    if !snapshot
        .contains_blob(handle)
        .context("check descriptor residency")?
    {
        return Ok(json!({
            "status": "descriptor_unavailable",
            "descriptor_resident": false,
            "local_node": {"read":{"outcome":"not_evaluated"}, "write":{"outcome":"not_evaluated"}},
        }));
    }

    let Ok(facts) = snapshot.get::<TribleSet, SimpleArchive>(handle) else {
        return Ok(json!({
            "status": "descriptor_invalid",
            "descriptor_resident": true,
            "local_node": {"read":{"outcome":"not_evaluated"}, "write":{"outcome":"not_evaluated"}},
        }));
    };
    let Ok(resource) = descriptor::entity(&facts) else {
        return Ok(json!({
            "status": "descriptor_invalid",
            "descriptor_resident": true,
            "local_node": {"read":{"outcome":"not_evaluated"}, "write":{"outcome":"not_evaluated"}},
        }));
    };

    let standing = local_standing(snapshot, signer, handle, &facts, legacy_proofs)?;
    match node_keys::reads(signer, snapshot, handle, legacy_proofs) {
        Ok(Some(true)) => {}
        Ok(None) => {
            return Ok(json!({
                "status": "read_undecided",
                "local_node": standing,
                "descriptor_resident": true,
            }));
        }
        Ok(Some(false)) | Err(_) => {
            return Ok(json!({
                "status": "read_denied",
                "local_node": standing,
                "descriptor_resident": true,
            }));
        }
    }

    let name = descriptor::name(&facts)
        .ok()
        .flatten()
        .and_then(|name_handle| snapshot.get::<View<str>, _>(name_handle).ok())
        .map(|s| s.to_string());

    let mut entry = if successor::links_ml_dsa_44_quorum(&facts) {
        inspect_keyed(snapshot, handle, &facts, resource, name)?
    } else {
        inspect_legacy(snapshot, handle, &facts, resource, name, legacy_proofs)?
    };
    entry["local_node"] = standing;
    Ok(entry)
}

fn inspect_keyed(
    snapshot: &PileSnapshot,
    handle: CollectionHandle,
    facts: &TribleSet,
    resource: Id,
    name: Option<String>,
) -> Result<Value> {
    let keyed_proofs = snapshot
        .keyed_proofs(CapabilityResource::from(handle))
        .context("read resident keyed capability proofs")?;

    let mut open_read = false;
    let mut open_transport_write = false;
    let mut quorum_bindings: Vec<Value> = Vec::new();
    let mut unresolved_bindings: Vec<Value> = Vec::new();
    let mut policy_roots: BTreeSet<Principal> = BTreeSet::new();

    // Canonical ML-DSA-44 quorum bindings from `successor::ml_dsa_44_bindings`.
    let mut keyed_bindings = successor::ml_dsa_44_bindings(facts);
    keyed_bindings.sort_by(|a, b| {
        a.definition
            .raw
            .cmp(&b.definition.raw)
            .then(a.threshold.cmp(&b.threshold))
            .then(a.roots.cmp(&b.roots))
    });
    for kb in keyed_bindings {
        let def_state = inspect_definition(snapshot, kb.definition);
        let def_str = format_handle_raw(kb.definition.raw);
        match kb.roots {
            Some(roots) => {
                policy_roots.extend(roots.iter().copied());
                let mut entry = json!({
                    "definition": def_str,
                    "definition_status": def_state.status_str(),
                    "threshold": kb.threshold,
                    "roots": roots.iter().map(|r| hex::encode(r.raw)).collect::<Vec<_>>(),
                });
                if let Some(actions) = def_state.actions_json() {
                    entry.as_object_mut().unwrap().insert("actions".into(), json!(actions));
                } else {
                    unresolved_bindings.push(json!({
                        "reason": match def_state {
                            DefinitionState::Unavailable => "unavailable_definition",
                            DefinitionState::Invalid => "invalid_definition",
                            DefinitionState::Resolved(_) => unreachable!(),
                        },
                        "binding_kind": "ml_dsa_44_quorum",
                        "definition": def_str,
                        "threshold": kb.threshold,
                        "root_count": roots.len(),
                    }));
                }
                quorum_bindings.push(entry);
            }
            None => {
                let mut entry = json!({
                    "reason": "invalid_threshold",
                    "binding_kind": "ml_dsa_44_quorum",
                    "definition": def_str,
                    "definition_status": def_state.status_str(),
                    "threshold": kb.threshold,
                    "roots": Value::Null,
                });
                if let Some(actions) = def_state.actions_json() {
                    entry.as_object_mut().unwrap().insert("actions".into(), json!(actions));
                }
                unresolved_bindings.push(entry);
            }
        }
    }

    // Inspect every linked `resource_policy` entity so OPEN bindings and
    // malformed/other bindings are never silently dropped.
    let linked_bindings: BTreeSet<Id> = find!(
        binding: Id,
        pattern!(facts, [{ resource @ resource_policy: ?binding }])
    )
    .collect();
    for binding in linked_bindings {
        let tags: BTreeSet<Id> =
            find!(tag: Id, pattern!(facts, [{ binding @ metadata::tag: ?tag }])).collect();
        let defs: BTreeSet<CapabilityHandle> = find!(
            def: CapabilityHandle,
            pattern!(facts, [{ binding @ capability_handle: ?def }])
        )
        .collect();
        let thresholds: BTreeSet<u32> = find!(
            threshold: u32,
            pattern!(facts, [{ binding @ admission_invoke_threshold: ?threshold }])
        )
        .collect();

        let is_open = tags.contains(&KIND_ADMISSION_POLICY_OPEN);
        let is_keyed = tags.contains(&KIND_ML_DSA_44_QUORUM);

        if is_open {
            if defs.is_empty() {
                unresolved_bindings.push(json!({
                    "reason": "unrecognized_or_malformed",
                    "binding_id": format!("{binding:X}"),
                    "binding_kind": "open",
                    "detail": "open binding missing capability_handle",
                }));
            } else {
                for &def in &defs {
                    match inspect_definition(snapshot, def) {
                        DefinitionState::Resolved(actions) => {
                            open_read |= actions.contains(&ACTION_READ);
                            open_transport_write |= actions.contains(&ACTION_WRITE);
                        }
                        DefinitionState::Unavailable => {
                            unresolved_bindings.push(json!({
                                "reason": "unavailable_definition",
                                "binding_kind": "open",
                                "binding_id": format!("{binding:X}"),
                                "definition": format_handle_raw(def.raw),
                            }));
                        }
                        DefinitionState::Invalid => {
                            unresolved_bindings.push(json!({
                                "reason": "invalid_definition",
                                "binding_kind": "open",
                                "binding_id": format!("{binding:X}"),
                                "definition": format_handle_raw(def.raw),
                            }));
                        }
                    }
                }
            }
        }

        if is_keyed && (defs.is_empty() || thresholds.is_empty()) {
            unresolved_bindings.push(json!({
                "reason": "unrecognized_or_malformed",
                "binding_id": format!("{binding:X}"),
                "binding_kind": "ml_dsa_44_quorum",
                "detail": "ml-dsa-44 quorum binding missing capability_handle or admission_invoke_threshold",
            }));
        }

        if !is_open && !is_keyed {
            unresolved_bindings.push(json!({
                "reason": "unrecognized_or_malformed",
                "binding_id": format!("{binding:X}"),
                "tags": tags.iter().map(|t| format!("{t:X}")).collect::<Vec<_>>(),
                "definitions": defs.iter().map(|d| format_handle_raw(d.raw)).collect::<Vec<_>>(),
            }));
        }
        if tags.contains(&KIND_ADMISSION_POLICY_QUORUM) {
            unresolved_bindings.push(json!({
                "reason": "ignored_legacy_quorum_on_keyed",
                "binding_id": format!("{binding:X}"),
                "definitions": defs.iter().map(|d| format_handle_raw(d.raw)).collect::<Vec<_>>(),
            }));
        }
    }

    unresolved_bindings.sort_by(|a, b| a.to_string().cmp(&b.to_string()));

    let mut proof_delegates: BTreeSet<Principal> = BTreeSet::new();
    for proof in &keyed_proofs {
        proof_delegates.extend(proof.delegates());
    }
    let candidates: BTreeSet<Principal> = policy_roots
        .union(&proof_delegates)
        .copied()
        .collect();

    let mut observed_subjects = Map::new();
    for subject in &candidates {
        let read = successor::decide_authenticated_peer(
            snapshot,
            handle,
            *subject,
            ACTION_READ,
            &keyed_proofs,
        );
        let keyed_write =
            successor::decide_keyed_writer(snapshot, handle, *subject, &keyed_proofs);
        let transport_write = successor::decide_authenticated_peer(
            snapshot,
            handle,
            *subject,
            ACTION_WRITE,
            &keyed_proofs,
        );
        let del_read = successor::keyed_delegation_standing(
            snapshot,
            handle,
            *subject,
            ACTION_READ,
            &keyed_proofs,
        );
        let del_write = successor::keyed_delegation_standing(
            snapshot,
            handle,
            *subject,
            ACTION_WRITE,
            &keyed_proofs,
        );

        observed_subjects.insert(
            hex::encode(subject.raw),
            json!({
                "observed_as": {
                    "policy_root": policy_roots.contains(subject),
                    "proof_delegate": proof_delegates.contains(subject),
                },
                "invocation": {
                    "read": keyed_outcome_json(read),
                    "keyed_write": keyed_outcome_json(keyed_write),
                    "transport_write": keyed_outcome_json(transport_write),
                },
                "delegation": {
                    "read": keyed_delegation_json(del_read),
                    "write": keyed_delegation_json(del_write),
                },
            }),
        );
    }

    Ok(json!({
        "status": "ok",
        "descriptor_resident": true,
        "kind": "keyed",
        "name": name,
        "proof_count": keyed_proofs.len(),
        "observed_subject_count": observed_subjects.len(),
        "policy": {
            "open": {
                "read": open_read,
                "transport_write": open_transport_write,
                "keyed_write": false,
            },
            "quorum_bindings": quorum_bindings,
            "unresolved_bindings": unresolved_bindings,
        },
        "observed_subjects": Value::Object(observed_subjects),
    }))
}

struct LegacyQuorumEntry {
    definition: CapabilityHandle,
    threshold: u32,
    quorum: Option<triblespace::core::collection::ValidatedQuorum>,
}

fn legacy_delegation_standing(
    snapshot: &PileSnapshot,
    entries: &[LegacyQuorumEntry],
    subject: VerifyingKey,
    action: Id,
    proofs: &[CapabilityProof],
) -> Value {
    let mut alt_entries: Vec<(
        [u8; 32],
        u32,
        Option<Vec<String>>,
        Value,
        QuorumOutcome<CapabilityHandle>,
    )> = Vec::new();

    for entry in entries {
        let def_state = inspect_definition(snapshot, entry.definition);
        let (alt_roots_json, alt_contribs, alt_outcome) = match (&entry.quorum, &def_state) {
            (None, DefinitionState::Resolved(actions)) if actions.contains(&action) => {
                (None, Vec::new(), QuorumOutcome::Unmet)
            }
            (None, DefinitionState::Unavailable) => (None, Vec::new(), QuorumOutcome::Unmet),
            (None, _) => continue,
            (Some(_), DefinitionState::Resolved(actions)) if !actions.contains(&action) => continue,
            (Some(_), DefinitionState::Invalid) => continue,
            (Some(quorum), DefinitionState::Unavailable) => {
                let roots: Vec<String> = quorum
                    .roots()
                    .iter()
                    .map(|k| hex::encode(k.to_bytes()))
                    .collect();
                (
                    Some(roots),
                    Vec::new(),
                    QuorumOutcome::Undefined(vec![entry.definition]),
                )
            }
            (Some(quorum), DefinitionState::Resolved(_)) => {
                let roots: Vec<String> = quorum
                    .roots()
                    .iter()
                    .map(|k| hex::encode(k.to_bytes()))
                    .collect();
                let mut contributing: BTreeSet<[u8; 32]> = BTreeSet::new();
                if quorum.roots().contains(&subject) {
                    contributing.insert(subject.to_bytes());
                }
                let mut pending: Vec<([u8; 32], CapabilityHandle)> = Vec::new();
                for proof in proofs {
                    let root = proof.root_key();
                    let root_bytes = root.to_bytes();
                    if !quorum.roots().contains(&root) || contributing.contains(&root_bytes) {
                        continue;
                    }
                    for prefix in proof.prefixes() {
                        if prefix.subject() != subject {
                            continue;
                        }
                        match prefix.to_proof().validate_delegation(snapshot) {
                            Ok(()) => {
                                let Some(leaf_cap) = prefix.capabilities().last() else {
                                    continue;
                                };
                                if let Ok(leaf_def) =
                                    snapshot.get::<TribleSet, SimpleArchive>(leaf_cap)
                                {
                                    if exists!(pattern!(&leaf_def, [{
                                        _?e @ capability_delegate_action: action
                                    }])) {
                                        contributing.insert(root_bytes);
                                        break;
                                    }
                                }
                            }
                            Err(CapabilityProofError::UnavailableDefinition {
                                handle: missing_def,
                                ..
                            }) => {
                                pending.push((root_bytes, missing_def));
                            }
                            Err(_) => {}
                        }
                    }
                }
                let outcome = if contributing.len() as u32 >= quorum.invoke_threshold() {
                    QuorumOutcome::Met
                } else {
                    let mut missing = Vec::new();
                    for (r, h) in pending {
                        if !contributing.contains(&r) && !missing.contains(&h) {
                            missing.push(h);
                        }
                    }
                    if missing.is_empty() {
                        QuorumOutcome::Unmet
                    } else {
                        QuorumOutcome::Undefined(missing)
                    }
                };
                let contribs: Vec<String> = contributing.into_iter().map(hex::encode).collect();
                (Some(roots), contribs, outcome)
            }
        };

        let mut alt_json = legacy_outcome_json(alt_outcome.clone());
        let obj = alt_json.as_object_mut().expect("outcome json object");
        obj.insert(
            "definition".into(),
            json!(format_handle_raw(entry.definition.raw)),
        );
        obj.insert("threshold".into(), json!(entry.threshold));
        obj.insert(
            "roots".into(),
            match &alt_roots_json {
                Some(r) => json!(r),
                None => Value::Null,
            },
        );
        obj.insert("contributing_roots".into(), json!(alt_contribs));
        alt_entries.push((
            entry.definition.raw,
            entry.threshold,
            alt_roots_json,
            alt_json,
            alt_outcome,
        ));
    }

    alt_entries.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let aggregate = QuorumOutcome::any(alt_entries.iter().map(|e| e.4.clone()));
    let alternatives: Vec<Value> = alt_entries.into_iter().map(|e| e.3).collect();
    let mut out = legacy_outcome_json(aggregate);
    out.as_object_mut()
        .expect("outcome json object")
        .insert("alternatives".into(), json!(alternatives));
    out
}

fn inspect_legacy(
    snapshot: &PileSnapshot,
    handle: CollectionHandle,
    facts: &TribleSet,
    resource: Id,
    name: Option<String>,
    all_legacy_proofs: &[CapabilityProof],
) -> Result<Value> {
    let resource_key = CapabilityResource::from(handle);
    let res_proofs: Vec<CapabilityProof> = all_legacy_proofs
        .iter()
        .filter(|p| p.resource() == resource_key)
        .cloned()
        .collect();

    let mut open_read = false;
    let mut open_write = false;
    let mut quorum_bindings: Vec<Value> = Vec::new();
    let mut unresolved_bindings: Vec<Value> = Vec::new();
    let mut legacy_quorum_entries: Vec<LegacyQuorumEntry> = Vec::new();
    let mut policy_roots: BTreeSet<[u8; 32]> = BTreeSet::new();

    let linked_bindings: BTreeSet<Id> = find!(
        binding: Id,
        pattern!(facts, [{ resource @ resource_policy: ?binding }])
    )
    .collect();

    for binding in linked_bindings {
        let tags: BTreeSet<Id> =
            find!(tag: Id, pattern!(facts, [{ binding @ metadata::tag: ?tag }])).collect();
        let defs: BTreeSet<CapabilityHandle> = find!(
            def: CapabilityHandle,
            pattern!(facts, [{ binding @ capability_handle: ?def }])
        )
        .collect();
        let thresholds: BTreeSet<u32> = find!(
            threshold: u32,
            pattern!(facts, [{ binding @ admission_invoke_threshold: ?threshold }])
        )
        .collect();

        let is_open = tags.contains(&KIND_ADMISSION_POLICY_OPEN);
        let is_quorum = tags.contains(&KIND_ADMISSION_POLICY_QUORUM);

        if is_open {
            if defs.is_empty() {
                unresolved_bindings.push(json!({
                    "reason": "unrecognized_or_malformed",
                    "binding_id": format!("{binding:X}"),
                    "binding_kind": "open",
                    "detail": "open binding missing capability_handle",
                }));
            } else {
                for &def in &defs {
                    match inspect_definition(snapshot, def) {
                        DefinitionState::Resolved(actions) => {
                            open_read |= actions.contains(&ACTION_READ);
                            open_write |= actions.contains(&ACTION_WRITE);
                        }
                        DefinitionState::Unavailable => {
                            unresolved_bindings.push(json!({
                                "reason": "unavailable_definition",
                                "binding_kind": "open",
                                "binding_id": format!("{binding:X}"),
                                "definition": format_handle_raw(def.raw),
                            }));
                        }
                        DefinitionState::Invalid => {
                            unresolved_bindings.push(json!({
                                "reason": "invalid_definition",
                                "binding_kind": "open",
                                "binding_id": format!("{binding:X}"),
                                "definition": format_handle_raw(def.raw),
                            }));
                        }
                    }
                }
            }
        }

        if is_quorum {
            if defs.is_empty() || thresholds.is_empty() {
                unresolved_bindings.push(json!({
                    "reason": "unrecognized_or_malformed",
                    "binding_id": format!("{binding:X}"),
                    "binding_kind": "legacy_quorum",
                    "detail": "legacy quorum binding missing capability_handle or admission_invoke_threshold",
                }));
            } else {
                let raw_roots: Vec<VerifyingKey> = find!(
                    root: VerifyingKey,
                    pattern!(facts, [{ binding @ admission_policy_root: ?root }])
                )
                .collect();
                let mut valid_roots = Vec::new();
                let mut invalid_root_count = 0usize;
                for root in raw_roots {
                    if AdmissionPolicy::quorum([root], 1, None).is_ok() {
                        valid_roots.push(root);
                    } else {
                        invalid_root_count += 1;
                    }
                }
                if invalid_root_count > 0 {
                    unresolved_bindings.push(json!({
                        "reason": "invalid_root",
                        "binding_id": format!("{binding:X}"),
                        "binding_kind": "legacy_quorum",
                        "invalid_root_count": invalid_root_count,
                    }));
                }
                for &def in &defs {
                    let def_state = inspect_definition(snapshot, def);
                    let def_str = format_handle_raw(def.raw);
                    for &threshold in &thresholds {
                        match AdmissionPolicy::quorum(valid_roots.iter().copied(), threshold, None)
                        {
                            Ok(AdmissionPolicy::Quorum(quorum)) => {
                                for r in quorum.roots() {
                                    policy_roots.insert(r.to_bytes());
                                }
                                let mut entry = json!({
                                    "definition": def_str,
                                    "definition_status": def_state.status_str(),
                                    "threshold": quorum.invoke_threshold(),
                                    "roots": quorum
                                        .roots()
                                        .iter()
                                        .map(|r| hex::encode(r.to_bytes()))
                                        .collect::<Vec<_>>(),
                                });
                                if let Some(actions) = def_state.actions_json() {
                                    entry
                                        .as_object_mut()
                                        .unwrap()
                                        .insert("actions".into(), json!(actions));
                                } else {
                                    unresolved_bindings.push(json!({
                                        "reason": match def_state {
                                            DefinitionState::Unavailable => "unavailable_definition",
                                            DefinitionState::Invalid => "invalid_definition",
                                            DefinitionState::Resolved(_) => unreachable!(),
                                        },
                                        "binding_kind": "legacy_quorum",
                                        "definition": def_str,
                                        "threshold": threshold,
                                        "root_count": quorum.roots().len(),
                                    }));
                                }
                                quorum_bindings.push(entry);
                                legacy_quorum_entries.push(LegacyQuorumEntry {
                                    definition: def,
                                    threshold,
                                    quorum: Some(quorum),
                                });
                            }
                            Ok(AdmissionPolicy::Open) => unreachable!(),
                            Err(_) => {
                                let mut entry = json!({
                                    "reason": "invalid_threshold",
                                    "binding_kind": "legacy_quorum",
                                    "definition": def_str,
                                    "definition_status": def_state.status_str(),
                                    "threshold": threshold,
                                    "roots": Value::Null,
                                });
                                if let Some(actions) = def_state.actions_json() {
                                    entry
                                        .as_object_mut()
                                        .unwrap()
                                        .insert("actions".into(), json!(actions));
                                }
                                unresolved_bindings.push(entry);
                                legacy_quorum_entries.push(LegacyQuorumEntry {
                                    definition: def,
                                    threshold,
                                    quorum: None,
                                });
                            }
                        }
                    }
                }
            }
        }

        if !is_open && !is_quorum {
            unresolved_bindings.push(json!({
                "reason": "unrecognized_or_malformed",
                "binding_id": format!("{binding:X}"),
                "tags": tags.iter().map(|t| format!("{t:X}")).collect::<Vec<_>>(),
                "definitions": defs.iter().map(|d| format_handle_raw(d.raw)).collect::<Vec<_>>(),
            }));
        }
    }

    quorum_bindings.sort_by(|a, b| a.to_string().cmp(&b.to_string()));
    unresolved_bindings.sort_by(|a, b| a.to_string().cmp(&b.to_string()));

    let mut proof_delegates: BTreeSet<[u8; 32]> = BTreeSet::new();
    for proof in &res_proofs {
        for delegate in proof.delegated_keys() {
            proof_delegates.insert(delegate.to_bytes());
        }
    }
    let candidates: BTreeSet<[u8; 32]> = policy_roots
        .union(&proof_delegates)
        .copied()
        .collect();

    let mut observed_subjects = Map::new();
    for subject_bytes in &candidates {
        let Ok(subject) = VerifyingKey::from_bytes(subject_bytes) else {
            continue;
        };
        let read = collection_action_is_admitted_by_descriptor(
            snapshot,
            handle,
            facts,
            None,
            ACTION_READ,
            subject,
            &res_proofs,
        );
        let write = collection_action_is_admitted_by_descriptor(
            snapshot,
            handle,
            facts,
            None,
            ACTION_WRITE,
            subject,
            &res_proofs,
        );
        let del_read = legacy_delegation_standing(
            snapshot,
            &legacy_quorum_entries,
            subject,
            ACTION_READ,
            &res_proofs,
        );
        let del_write = legacy_delegation_standing(
            snapshot,
            &legacy_quorum_entries,
            subject,
            ACTION_WRITE,
            &res_proofs,
        );

        observed_subjects.insert(
            hex::encode(subject_bytes),
            json!({
                "observed_as": {
                    "policy_root": policy_roots.contains(subject_bytes),
                    "proof_delegate": proof_delegates.contains(subject_bytes),
                },
                "invocation": {
                    "read": legacy_outcome_json(read),
                    "write": legacy_outcome_json(write),
                },
                "delegation": {
                    "read": del_read,
                    "write": del_write,
                },
            }),
        );
    }

    Ok(json!({
        "status": "ok",
        "descriptor_resident": true,
        "kind": "legacy",
        "name": name,
        "proof_count": res_proofs.len(),
        "observed_subject_count": observed_subjects.len(),
        "policy": {
            "open": {
                "read": open_read,
                "write": open_write,
            },
            "quorum_bindings": quorum_bindings,
            "unresolved_bindings": unresolved_bindings,
        },
        "observed_subjects": Value::Object(observed_subjects),
    }))
}
