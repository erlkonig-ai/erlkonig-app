//! Native workspace grants; authority remains collection-local.
//!
//! Sharing publishes exact native grant evidence. Peer exchange and repair
//! deliver proofs and descriptors; recipient workspace enrollment stays local.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use triblespace::core::blob::Blob;
use triblespace::core::capability::keyed::{KeyedCapabilityProof, Principal};
use triblespace::core::capability::policy::{
    KIND_ADMISSION_POLICY_OPEN, capability_handle, resource_policy,
};
use triblespace::core::capability::{
    CapabilityHandle, CapabilityProof, CapabilityRequest, QuorumOutcome, capability_action,
    capability_delegate_action,
};
use triblespace::core::collection::successor::{self, RootStanding};
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, AdmissionPolicy, Collection, CollectionHandle,
    collection_action_is_admitted_by_descriptor, descriptor,
};
use triblespace::core::repo::memoryrepo::MemoryRepo;
use triblespace::core::repo::{
    BlobStoreGet, BlobStoreList, BlobStorePut, CapabilityProofRead, CapabilityProofStore,
    KeyedProofRead, KeyedProofStore, SnapshotSource, StorageFlush, transfer,
};
use triblespace::core::metadata;
use triblespace::core::signing::{PublicKey, SCHEME_ML_DSA_44, SigningPublicKey, SigningSignature};
use triblespace::prelude::*;

use crate::node_store::{ConfigView, NodeStore};
use crate::workspace::Workspace;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Access {
    ReadOnly,
    ReadWrite,
}

impl Access {
    fn write(self) -> bool {
        matches!(self, Self::ReadWrite)
    }
}

pub(crate) struct Enrolled {
    pub workspace: Workspace,
    pub source: Id,
    pub write: bool,
    pub delegate: bool,
    pub already_enrolled: bool,
    /// An enrolled workspace gained routes in a new revision.
    pub extended: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum ShareRecipient {
    Legacy(VerifyingKey),
    Keyed(Principal),
}

impl From<VerifyingKey> for ShareRecipient {
    fn from(value: VerifyingKey) -> Self {
        Self::Legacy(value)
    }
}

impl From<Principal> for ShareRecipient {
    fn from(value: Principal) -> Self {
        Self::Keyed(value)
    }
}

pub(crate) fn public_identity(value: &str) -> Result<VerifyingKey> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).context("recipient must be an exact public node ID")?;
    let key = VerifyingKey::from_bytes(&bytes).context("invalid recipient public node ID")?;
    AdmissionPolicy::quorum([key], 1, None)
        .context("recipient must be a canonical non-weak public node ID")?;
    Ok(key)
}

pub(crate) fn keyed_principal(value: &str) -> Result<Principal> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).context("recipient must be an exact public node ID")?;
    Ok(Principal::new(bytes))
}

/// Resident invocation support at one resource/action. Each alternative has
/// its own distinct trust roots. No invitation or vote counter is stored.
#[derive(Clone, Debug, Serialize)]
pub struct ActionAdmission {
    pub admitted: bool,
    alternatives: Vec<PolicySupport>,
}

impl ActionAdmission {
    /// A bare verdict without per-alternative support, for listing fixtures
    /// outside this crate. A listing value grants nothing: writes re-read
    /// admission from the pile.
    #[doc(hidden)]
    pub fn verdict(admitted: bool) -> Self {
        Self { admitted, alternatives: Vec::new() }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
enum PolicySupport {
    Open,
    Quorum {
        threshold: u32,
        have: usize,
        roots: Vec<String>,
        contributing_roots: Vec<String>,
    },
}

fn is_valid_ml_dsa_44_key(reader: &impl BlobStoreGet, principal: Principal) -> bool {
    let Ok(blob): Result<Blob<SigningPublicKey>, _> = reader.get(principal) else {
        return false;
    };
    if blob.get_handle() != principal {
        return false;
    }
    PublicKey::try_from_blob(blob)
        .ok()
        .is_some_and(|key| key.scheme() == SCHEME_ML_DSA_44.raw() && key.validate().is_ok())
}

fn definition_grants_action(
    reader: &impl BlobStoreGet,
    handle: CapabilityHandle,
    action: Id,
) -> bool {
    let Ok(facts): Result<TribleSet, _> = reader.get(handle) else {
        return false;
    };
    exists!(pattern!(&facts, [{ capability_action: action }]))
}

fn keyed_prefix_all_ml_dsa_44(
    reader: &impl BlobStoreGet,
    proof: &KeyedCapabilityProof,
    subject: Principal,
) -> bool {
    let Some(prefix) = proof.prefix_to(subject) else {
        return false;
    };
    is_valid_ml_dsa_44_key(reader, prefix.root())
        && prefix.delegates().all(|delegate| is_valid_ml_dsa_44_key(reader, delegate))
}

fn keyed_chain_matches_extension(
    candidate: &KeyedCapabilityProof,
    parent: &KeyedCapabilityProof,
    capability: CapabilityHandle,
    subject: Principal,
) -> bool {
    if candidate.root() != parent.root() || candidate.resource() != parent.resource() {
        return false;
    }
    let parent_edges: Vec<_> = parent.capabilities().zip(parent.delegates()).collect();
    let cand_edges: Vec<_> = candidate.capabilities().zip(candidate.delegates()).collect();
    cand_edges.len() == parent_edges.len() + 1
        && cand_edges[..parent_edges.len()] == parent_edges[..]
        && cand_edges[parent_edges.len()] == (capability, subject)
}

pub(crate) fn action_admission(
    reader: &impl BlobStoreGet,
    root: CollectionHandle,
    facts: &TribleSet,
    subject: VerifyingKey,
    action: Id,
    proofs: &[CapabilityProof],
) -> ActionAdmission {
    let representation = Some(blobencodings::SimpleArchive::id());
    let admission = collection_action_is_admitted_by_descriptor(
        reader, root, facts, representation, action, subject, proofs,
    );
    let admitted = matches!(admission, QuorumOutcome::Met);

    // A policy root supplies its own share. For every other contributor,
    // verify a signed prefix to this subject for this exact resource/action.
    let request = CapabilityRequest::new(root.into(), action);
    let mut support = BTreeSet::from([subject.to_bytes()]);
    for proof in proofs {
        let origin = proof.root_key();
        if !support.contains(origin.as_bytes())
            && proof.verify(reader, origin, subject, request).is_ok()
        {
            support.insert(origin.to_bytes());
        }
    }
    let alternatives = descriptor::admission_policies(reader, facts, action, representation)
        .map(|policy| match policy {
            AdmissionPolicy::Open => PolicySupport::Open,
            AdmissionPolicy::Quorum(quorum) => {
                let contributing_roots: Vec<_> = quorum
                    .roots()
                    .iter()
                    .filter(|key| support.contains(key.as_bytes()))
                    .map(|key| hex::encode(key.as_bytes()))
                    .collect();
                PolicySupport::Quorum {
                    threshold: quorum.invoke_threshold(),
                    have: contributing_roots.len(),
                    roots: quorum.roots().iter().map(|key| hex::encode(key.as_bytes())).collect(),
                    contributing_roots,
                }
            }
        })
        .collect();
    ActionAdmission { admitted, alternatives }
}

pub(crate) fn keyed_action_admission(
    reader: &impl BlobStoreGet,
    root: CollectionHandle,
    facts: &TribleSet,
    subject: Principal,
    action: Id,
    proofs: &[KeyedCapabilityProof],
) -> ActionAdmission {
    let outcome = if action == ACTION_WRITE {
        successor::decide_keyed_writer(reader, root, subject, proofs)
    } else {
        successor::decide_authenticated_peer(reader, root, subject, action, proofs)
    };
    let admitted = matches!(outcome, QuorumOutcome::Met);

    let request = CapabilityRequest::new(root.into(), action);
    let mut support = BTreeSet::new();
    if is_valid_ml_dsa_44_key(reader, subject) {
        support.insert(subject.raw);
    }
    for proof in proofs {
        let origin = proof.root();
        if !support.contains(&origin.raw)
            && keyed_prefix_all_ml_dsa_44(reader, proof, subject)
            && proof.verify(reader, origin, subject, request).is_ok()
        {
            support.insert(origin.raw);
        }
    }

    let mut alternatives = Vec::new();
    if let Ok(resource) = descriptor::entity(facts) {
        let open = find!(
            definition: CapabilityHandle,
            pattern!(facts, [
                { resource @ resource_policy: _?binding },
                { _?binding @ metadata::tag: KIND_ADMISSION_POLICY_OPEN, capability_handle: ?definition },
            ])
        )
        .any(|definition| definition_grants_action(reader, definition, action));
        if open {
            alternatives.push(PolicySupport::Open);
        }
    }

    let mut keyed_bindings = successor::ml_dsa_44_bindings(facts);
    keyed_bindings.sort_by(|a, b| {
        a.definition
            .raw
            .cmp(&b.definition.raw)
            .then(a.threshold.cmp(&b.threshold))
            .then(a.roots.cmp(&b.roots))
    });
    for binding in keyed_bindings {
        let Some(roots) = binding.roots else {
            continue;
        };
        if !definition_grants_action(reader, binding.definition, action) {
            continue;
        }
        let contributing: Vec<String> = roots
            .iter()
            .filter(|key| support.contains(&key.raw))
            .map(|key| hex::encode(key.raw))
            .collect();
        alternatives.push(PolicySupport::Quorum {
            threshold: binding.threshold,
            have: contributing.len(),
            roots: roots.iter().map(|key| hex::encode(key.raw)).collect(),
            contributing_roots: contributing,
        });
    }
    ActionAdmission { admitted, alternatives }
}

#[derive(Serialize)]
pub(crate) struct SharedCollection {
    root: String,
    read: ActionAdmission,
    #[serde(skip_serializing_if = "Option::is_none")]
    write: Option<ActionAdmission>,
}

impl SharedCollection {
    pub fn admitted(&self) -> bool {
        self.read.admitted && self.write.as_ref().is_none_or(|write| write.admitted)
    }
}

impl NodeStore {
    pub(crate) fn parse_share_recipient(&self, value: &str) -> Result<ShareRecipient> {
        match &self.writer {
            crate::node_keys::NodeWriter::Legacy(_) => Ok(ShareRecipient::Legacy(public_identity(value)?)),
            crate::node_keys::NodeWriter::Keyed(_) => Ok(ShareRecipient::Keyed(keyed_principal(value)?)),
        }
    }

    pub(crate) fn share_workspace(
        &mut self,
        expected: &ConfigView,
        revision: Id,
        recipient: impl Into<ShareRecipient>,
        access: Access,
        delegate: bool,
    ) -> Result<Vec<SharedCollection>> {
        if self.config_changed(expected)? {
            bail!("node configuration changed; inspect before sharing");
        }
        let (workspace, destination) = expected
            .saved_workspace(revision)?
            .context("workspace is no longer current; inspect before sharing")?;
        if destination.is_none() && workspace.routes.is_empty() {
            bail!("workspace has no collection routes to share");
        }
        match (self.writer.clone(), recipient.into()) {
            (crate::node_keys::NodeWriter::Legacy(issuer), ShareRecipient::Legacy(subject)) => {
                self.share_workspace_legacy(issuer, workspace, destination, subject, access, delegate)
            }
            (crate::node_keys::NodeWriter::Keyed(keyed), ShareRecipient::Keyed(subject)) => {
                self.share_workspace_keyed(keyed, workspace, destination, subject, access, delegate)
            }
            (crate::node_keys::NodeWriter::Keyed(_), ShareRecipient::Legacy(_)) => {
                bail!("switched node requires an ML-DSA-44 recipient key handle")
            }
            (crate::node_keys::NodeWriter::Legacy(_), ShareRecipient::Keyed(_)) => {
                bail!("legacy node requires an Ed25519 recipient public key")
            }
        }
    }

    fn share_workspace_legacy(
        &mut self,
        issuer: ed25519_dalek::SigningKey,
        workspace: Workspace,
        destination: Option<CollectionHandle>,
        subject: VerifyingKey,
        access: Access,
        delegate: bool,
    ) -> Result<Vec<SharedCollection>> {
        let source = self.pile.snapshot()?;
        let signer = issuer.verifying_key();
        let mut staging = MemoryRepo::default();
        let mut material = BTreeSet::new();
        let roots: BTreeSet<_> = workspace.routes.values().copied().chain(destination).collect();
        let actions = if access.write() {
            vec![ACTION_READ, ACTION_WRITE]
        } else {
            vec![ACTION_READ]
        };
        // Keep only prefixes this signer can extend over a requested collection.
        let mut parents_by_collection = BTreeMap::<_, Vec<_>>::new();
        for proof in source.proofs()? {
            let proof = proof?;
            let root = CollectionHandle::new(proof.resource().into_bytes());
            if roots.contains(&root) && proof.root_key() != signer {
                for prefix in proof.prefixes().filter(|prefix| prefix.subject() == signer) {
                    parents_by_collection.entry(root).or_default().push(prefix.to_proof());
                }
            }
        }
        for root in &roots {
            Collection::<blobencodings::SimpleArchive>::open(&source, *root)?;
            let facts: TribleSet = source.get(*root)?;
            for action in &actions {
                let policies: Vec<_> = descriptor::admission_policies(
                    &source, &facts, *action, Some(blobencodings::SimpleArchive::id()),
                ).collect();
                if policies.contains(&AdmissionPolicy::Open) {
                    continue;
                }
                let definition = entity! {
                    capability_action: *action,
                    capability_delegate_action*: delegate.then_some(*action),
                };
                let handle =
                    staging.put::<blobencodings::SimpleArchive, _>(definition.facts().clone())?;
                material.insert(handle.transmute());
                let mut contributed = false;
                if policies.iter().any(|policy| policy.has_root(signer)) {
                    let proof = CapabilityProof::new((*root).into(), &issuer, handle, subject);
                    staging.insert_proof(proof)?;
                    contributed = true;
                }
                // A configured root supplies only its own quorum share. It
                // may also hold independently rooted delegation paths needed
                // for the recipient to meet the native threshold.
                for parent in parents_by_collection.get(root).into_iter().flatten() {
                    if !policies.iter().any(|policy| policy.has_root(parent.root_key())) {
                        continue;
                    }
                    // Repeating a self-share must not append another identical
                    // edge to a path the signer has already issued to itself.
                    if subject == signer && parent.leaf_issuer() == signer
                        && parent.capabilities().last() == Some(handle)
                    {
                        continue;
                    }
                    let dependencies: Vec<_> = parent.blob_references().collect();
                    let mut resident = true;
                    for handle in &dependencies {
                        resident &= source.contains_blob(*handle)?;
                    }
                    if !resident {
                        continue;
                    }
                    for copied in transfer(&source, &mut staging, dependencies.iter().copied()) {
                        copied.context("load delegated grant definitions")?;
                    }
                    let Ok(child) = parent.delegate(&issuer, handle, subject) else {
                        continue;
                    };
                    let snapshot = staging.snapshot()?;
                    if child.validate_delegation(&snapshot).is_ok() {
                        staging.insert_proof(child)?;
                        contributed = true;
                    }
                }
                if !contributed {
                    bail!("issuer cannot contribute a native grant for every requested workspace collection and action");
                }
            }
        }
        for role in workspace.routes.keys() {
            crate::workspace::role_name(*role)
                .context("workspace has an unknown faculty role")?;
        }
        // No fallible permission validation remains. Proof records are
        // deterministic native values; repeat issue is a set no-op. This is not
        // a multi-record transaction: an I/O failure may retain earlier evidence.
        let authority = staging.snapshot()?;
        for copied in transfer(&authority, &mut self.pile, material) {
            copied.context("publish native grant admission material")?;
        }
        for proof in authority.proofs()? {
            self.pile.insert_proof(proof?)?;
        }
        self.pile.flush()?;
        let snapshot = self.pile.snapshot()?;
        let mut proofs_by_resource = BTreeMap::<_, Vec<_>>::new();
        for proof in snapshot.proofs()? {
            let proof = proof?;
            let resource = CollectionHandle::new(proof.resource().into_bytes());
            if roots.contains(&resource) && proof.delegated_keys().any(|key| key == subject) {
                proofs_by_resource.entry(resource).or_default().push(proof);
            }
        }
        roots.into_iter().map(|root| {
            let facts: TribleSet = snapshot.get(root)?;
            let proofs = proofs_by_resource.get(&root).map(Vec::as_slice).unwrap_or_default();
            let admission = |action| action_admission(&snapshot, root, &facts, subject, action, proofs);
            Ok(SharedCollection {
                root: format!("blake3:{}", hex::encode(root.raw)),
                read: admission(ACTION_READ),
                write: access.write().then(|| admission(ACTION_WRITE)),
            })
        }).collect()
    }

    fn share_workspace_keyed(
        &mut self,
        keyed: crate::node_keys::KeyedWriter,
        workspace: Workspace,
        destination: Option<CollectionHandle>,
        subject: Principal,
        access: Access,
        delegate: bool,
    ) -> Result<Vec<SharedCollection>> {
        let source = self.pile.snapshot()?;
        let signer_handle = keyed.handle();
        let recipient_key: Blob<SigningPublicKey> = source
            .get(subject)
            .with_context(|| {
                format!(
                    "recipient ML-DSA-44 public key blob is not resident: {}",
                    hex::encode(subject.raw)
                )
            })?;
        if recipient_key.get_handle() != subject {
            bail!(
                "recipient public key blob handle mismatch: {}",
                hex::encode(subject.raw)
            );
        }
        let parsed_recipient = PublicKey::try_from_blob(recipient_key.clone())
            .context("recipient public key blob is invalid")?;
        if parsed_recipient.scheme() != SCHEME_ML_DSA_44.raw() || parsed_recipient.validate().is_err() {
            bail!(
                "recipient must be a valid ML-DSA-44 public key: {}",
                hex::encode(subject.raw)
            );
        }

        let roots: BTreeSet<_> = workspace.routes.values().copied().chain(destination).collect();
        let actions = if access.write() {
            vec![ACTION_READ, ACTION_WRITE]
        } else {
            vec![ACTION_READ]
        };

        let mut staging = MemoryRepo::default();
        let mut material = BTreeSet::new();
        let signer_pk_handle = staging.put::<SigningPublicKey, _>(keyed.public_key().clone())?;
        material.insert(signer_pk_handle.transmute());
        staging.put::<SigningPublicKey, _>(recipient_key)?;
        let mut new_proofs: Vec<KeyedCapabilityProof> = Vec::new();
        let mut sig_blobs: Vec<Blob<SigningSignature>> = Vec::new();

        for root in &roots {
            Collection::<blobencodings::SimpleArchive>::open(&source, *root)?;
            let facts: TribleSet = source.get(*root)?;
            let existing_proofs = source.keyed_proofs((*root).into())?;
            let mut parent_prefixes = Vec::new();
            for proof in &existing_proofs {
                if proof.root() != signer_handle {
                    for prefix in proof.prefixes().filter(|p| p.subject() == signer_handle) {
                        parent_prefixes.push(prefix);
                    }
                }
            }
            let keyed_bindings = successor::ml_dsa_44_bindings(&facts);
            for action in &actions {
                let standing = successor::keyed_root_standing(&source, *root, signer_handle, *action);
                let is_root = match standing {
                    RootStanding::Root(_) => true,
                    RootStanding::NotRoot { open: true } => continue,
                    RootStanding::NotRoot { open: false } => false,
                    RootStanding::Undefined(missing) => {
                        bail!(
                            "cannot decide policy for blake3:{}: {} missing admission dependency blob(s)",
                            hex::encode(root.raw),
                            missing.len()
                        );
                    }
                };
                let matching_root_sets: Vec<&BTreeSet<Principal>> = keyed_bindings
                    .iter()
                    .filter(|kb| definition_grants_action(&source, kb.definition, *action))
                    .filter_map(|kb| kb.roots.as_ref())
                    .collect();

                let definition = entity! {
                    capability_action: *action,
                    capability_delegate_action*: delegate.then_some(*action),
                };
                let def_handle =
                    staging.put::<blobencodings::SimpleArchive, _>(definition.facts().clone())?;
                material.insert(def_handle.transmute());
                let mut contributed = false;

                if is_root {
                    let (existing_outcome, _) = successor::direct_root_grant(
                        &source,
                        *root,
                        signer_handle,
                        subject,
                        def_handle,
                        *action,
                        &existing_proofs,
                    );
                    if matches!(existing_outcome, QuorumOutcome::Met) {
                        contributed = true;
                    } else {
                        let (proof, sig) = KeyedCapabilityProof::new(
                            (*root).into(),
                            keyed.signer(),
                            def_handle,
                            subject,
                        )
                        .context("sign keyed root workspace grant")?;
                        sig_blobs.push(sig);
                        new_proofs.push(proof);
                        contributed = true;
                    }
                }

                // Extend independently rooted delegated paths the signer holds.
                let mut seen_parents = BTreeSet::new();
                for parent in &parent_prefixes {
                    if !seen_parents.insert(parent.as_bytes().to_vec()) {
                        continue;
                    }
                    if !matching_root_sets.iter().any(|roots| roots.contains(&parent.root())) {
                        continue;
                    }
                    let delegates: Vec<_> = parent.delegates().collect();
                    let last_issuer = if delegates.len() >= 2 {
                        delegates[delegates.len() - 2]
                    } else {
                        parent.root()
                    };
                    if subject == signer_handle
                        && last_issuer == signer_handle
                        && parent.capabilities().last() == Some(def_handle)
                    {
                        continue;
                    }
                    let dependencies: Vec<_> = parent.blob_references().collect();
                    let mut resident = true;
                    for dep in &dependencies {
                        resident &= source.contains_blob(*dep)?;
                    }
                    if !resident {
                        continue;
                    }
                    for copied in transfer(&source, &mut staging, dependencies.iter().copied()) {
                        copied.context("load delegated keyed grant material")?;
                    }
                    let staging_snap = staging.snapshot()?;
                    // Validate delegation rights & scheme before checking idempotency
                    // or signing so an invalid parent never masks a missing right.
                    let already_exists = existing_proofs.iter().any(|cand| {
                        keyed_chain_matches_extension(cand, parent, def_handle, subject)
                            && keyed_prefix_all_ml_dsa_44(&source, cand, subject)
                            && cand
                                .verify(
                                    &source,
                                    cand.root(),
                                    subject,
                                    CapabilityRequest::new((*root).into(), *action),
                                )
                                .is_ok()
                    });
                    if already_exists {
                        contributed = true;
                        continue;
                    }
                    let Ok((child, sig)) = parent.delegate_checked(
                        &staging_snap,
                        keyed.signer(),
                        def_handle,
                        subject,
                        SCHEME_ML_DSA_44,
                    ) else {
                        continue;
                    };
                    sig_blobs.push(sig);
                    new_proofs.push(child);
                    contributed = true;
                }

                if !contributed {
                    bail!("issuer cannot contribute a native grant for every requested workspace collection and action");
                }
            }
        }

        for role in workspace.routes.keys() {
            crate::workspace::role_name(*role)
                .context("workspace has an unknown faculty role")?;
        }

        let authority = staging.snapshot()?;
        for copied in transfer(&authority, &mut self.pile, material) {
            copied.context("publish native keyed grant material")?;
        }
        for sig in sig_blobs {
            self.pile
                .put::<SigningSignature, _>(sig)
                .context("publish keyed grant signature")?;
        }
        for proof in &new_proofs {
            self.pile
                .insert_keyed_proof(proof)
                .context("insert keyed workspace grant proof")?;
        }
        self.pile.flush()?;

        let snapshot = self.pile.snapshot()?;
        roots
            .into_iter()
            .map(|root| {
                let facts: TribleSet = snapshot.get(root)?;
                let proofs = snapshot.keyed_proofs(root.into())?;
                let admission =
                    |action| keyed_action_admission(&snapshot, root, &facts, subject, action, &proofs);
                Ok(SharedCollection {
                    root: format!("blake3:{}", hex::encode(root.raw)),
                    read: admission(ACTION_READ),
                    write: access.write().then(|| admission(ACTION_WRITE)),
                })
            })
            .collect()
    }
}
