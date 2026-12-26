//! Local workspace enrollment from natively exchanged grants.
//!
//! Native grant exchange delivers a proof naming this node when a peer
//! holding it connects. A landed proof is resident in the pile; its
//! descriptor becomes resident once sync or repair fetched it. This module
//! projects those resident proofs and descriptors into an enrollment prompt
//! and publishes a local workspace over exactly the selected granted roots.
//! Listing and enrollment fetch, grant and import nothing.
//!
//! A descriptor carries the issuing workspace's anchor among its tags and,
//! since 2026-10-13, the faculty role it was created for. Older descriptors
//! declare no role and need explicit routes. Display names never establish
//! a faculty role. Unknown declarations are ignored; distinct understood
//! declarations leave the automatic role unresolved.
//!
//! The reader is open world. A proof may name a resource that is no
//! collection at all; a descriptor may arrive before the name blob it
//! references, or carry tags this module does not model. None of that is an
//! error of the listing: what cannot be read degrades one entry, with the
//! reason, and what is no collection is skipped and counted.
//!
//! Claims and admission are reported apart. What a proof's edges say they
//! grant is a claim; whether this node is admitted under the resident
//! descriptor is what it can do. A chain nobody's policy admits claims as
//! loudly as a good one, so no claim is ever presented as effective.
//!
//! Enrollment acts on exactly the roots the listing showed. The caller hands
//! them back; if the grant group has changed since, the call refuses and
//! names the difference. Roots that arrive later under an enrolled anchor
//! are shown beside the enrolled workspace and extend it with a new revision.
//! What gets published is exactly the roots given (first publication) or
//! the union of the existing routes and the roots given (extension), never
//! the whole granted group: a root already routed by another local
//! workspace is disclosed in the listing and routed here only when given.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::{Context, Result, bail};
use faculties::schemas::config::config;
use triblespace::core::capability::{capability_action, capability_delegate_action};
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, Collection, CollectionHandle, descriptor, records,
};
use triblespace::core::metadata;
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::capability::CapabilityHandle;
use triblespace::core::capability::keyed::KeyedCapabilityProof;
use triblespace::core::collection::successor;
use triblespace::core::repo::{
    BlobStoreGet, BlobStoreList, CapabilityProofRead, KeyedProofRead, SnapshotSource,
};
use triblespace::prelude::*;

use crate::node_schema as attrs;
use crate::node_store::{ConfigView, NodeStore};
use crate::workspace::Workspace;
use crate::workspace_sharing::{
    ActionAdmission, Enrolled, action_admission, keyed_action_admission,
};

/// Hex of a collection handle, as the listing prints it.
fn handle_hex(root: &CollectionHandle) -> String {
    format!("blake3:{}", hex::encode(root.raw))
}

/// One collection some resident proof grants to this node. A projection of
/// one snapshot, recomputed per request; nothing here is persisted.
#[derive(Clone, Debug)]
pub struct GrantedCollection {
    pub root: CollectionHandle,
    pub descriptor_resident: bool,
    pub name: Option<String>,
    /// The name blob a resident descriptor references, resident or not.
    pub name_blob: Option<Inline<inlineencodings::Handle<blobencodings::UTF8String>>>,
    /// Why `name` or `anchor` is missing from a resident descriptor.
    pub reason: Option<String>,
    /// The single non-kind tag of the descriptor, when there is exactly one.
    pub anchor: Option<Id>,
    /// The sole understood declared role, if unambiguous.
    pub role: Option<Id>,
    /// Keys that signed the edge naming this node, as public identities.
    pub issuers: BTreeSet<[u8; 32]>,
    /// Actions the resident definitions of those edges claim. A claim says
    /// nothing about admission; `admitted` does.
    pub claimed_read: bool,
    pub claimed_write: bool,
    pub claimed_delegate: bool,
    /// Edges naming this node whose definition blob is not resident.
    pub definitions_pending: usize,
    /// Native READ/WRITE admission under the resident descriptor, when it
    /// could be evaluated.
    pub admission: Option<(ActionAdmission, ActionAdmission)>,
    /// Current local workspaces routing this root.
    pub routed_in: Vec<LocalRoute>,
}

/// One current local workspace routing a granted root.
#[derive(Clone, Copy, Debug)]
pub struct LocalRoute {
    pub workspace: Id,
    pub anchor: Id,
}

impl GrantedCollection {
    pub fn admitted(&self) -> Option<(bool, bool)> {
        self.admission.as_ref().map(|(read, write)| (read.admitted, write.admitted))
    }

    /// Routed by a current local workspace carrying `anchor`.
    fn routed_under(&self, anchor: Option<Id>) -> bool {
        self.routed_in.iter().any(|route| Some(route.anchor) == anchor)
    }
}

/// The local workspace state for one anchor.
#[derive(Clone, Debug)]
pub enum LocalWorkspace {
    /// No local revision exists.
    None,
    /// One current local workspace, every route of it granted; roots shown
    /// beside it extend it.
    Enrolled(Workspace),
    /// A local revision exists but is withdrawn, in conflict, or routes a
    /// root the grant does not cover; enrollment will not overwrite it.
    ChangedOrWithdrawn,
}

impl LocalWorkspace {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Enrolled(_) => "enrolled",
            Self::ChangedOrWithdrawn => "changed_or_withdrawn",
        }
    }
}

/// Granted collections sharing one issuing workspace anchor.
#[derive(Clone, Debug)]
pub struct PendingShare {
    pub anchor: Id,
    pub label: Option<String>,
    pub collections: Vec<GrantedCollection>,
    pub local: LocalWorkspace,
}

impl PendingShare {
    /// What admission under the resident descriptors grants this node across
    /// the group. Never derived from claims; a root whose admission could
    /// not be evaluated counts as not admitted.
    pub(crate) fn admitted_access(&self) -> &'static str {
        let admitted = || self.collections.iter().map(|row| row.admitted().unwrap_or((false, false)));
        if admitted().all(|(read, write)| read && write) {
            "read_write"
        } else if admitted().all(|(read, _)| read) {
            "read_only"
        } else if admitted().any(|(read, _)| read) {
            "partial"
        } else {
            "none"
        }
    }

    /// At least one root admits this node as a reader.
    pub(crate) fn admitted_any(&self) -> bool {
        self.collections.iter().any(|row| row.admitted().is_some_and(|(read, _)| read))
    }
}

/// One listing: grouped shares, roots without a single anchor, and the
/// number of granted resources that are no collection descriptor.
#[derive(Clone, Debug)]
pub struct PendingListing {
    pub shares: Vec<PendingShare>,
    pub ungrouped: Vec<GrantedCollection>,
    pub skipped: usize,
}

/// Kind tags a descriptor blob carries that are not a workspace anchor.
const KNOWN_KINDS: [Id; 2] = [
    records::KIND_COLLECTION_DESCRIPTOR,
    records::KIND_COLLECTION_MAPPING,
];

fn note(reason: &mut Option<String>, text: String) {
    match reason {
        Some(existing) if existing.contains(&text) => {}
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&text);
        }
        None => *reason = Some(text),
    }
}

/// Presentation only: shorten a name using its already-declared role.
/// This label never participates in role resolution.
fn label_of(name: &str, role: Option<Id>) -> String {
    role.and_then(crate::workspace::role_name)
        .and_then(|suffix| name.strip_suffix(suffix))
        .and_then(|stem| stem.strip_suffix(" · "))
        .unwrap_or(name)
        .to_owned()
}

/// The local workspace state for `anchor`, given the roots granted under it.
fn local_workspace(
    expected: &ConfigView,
    facts: &TribleSet,
    anchor: Id,
    granted: &BTreeSet<CollectionHandle>,
) -> Result<LocalWorkspace> {
    let order = ObservationOrder::new(facts, metadata::supersedes.id());
    let current: Vec<Id> = find!(id: Id, and!(
        pattern!(facts, [{ ?id @ metadata::tag: attrs::WORKSPACE, config::anchor: anchor }]),
        maximal(id, &order),
    ))
    .collect();
    if current.is_empty() {
        return Ok(LocalWorkspace::None);
    }
    if let [revision] = current[..] {
        if let Some(workspace) = expected.workspace(revision)? {
            if workspace.routes.values().all(|root| granted.contains(root)) {
                return Ok(LocalWorkspace::Enrolled(workspace));
            }
        }
    }
    Ok(LocalWorkspace::ChangedOrWithdrawn)
}

impl NodeStore {
    /// Every collection a resident proof grants to this node, annotated from
    /// its resident descriptor, and the count of granted resources that are
    /// resident but no collection descriptor. Reads one snapshot; fetches
    /// nothing.
    pub(crate) fn granted_collections(
        &mut self,
        expected: &ConfigView,
    ) -> Result<(Vec<GrantedCollection>, usize)> {
        // Legacy grants name the legacy key (retained public half on switched
        // nodes); keyed ML-DSA-44 grants name the node's typed key handle.
        let me = self.writer.place();
        let me_keyed = self.writer.keyed().map(|keyed| keyed.handle());
        let mut local_routes: BTreeMap<CollectionHandle, Vec<LocalRoute>> = BTreeMap::new();
        for revision in expected.workspace_ids()? {
            if let Ok(Some((workspace, destination))) = expected.saved_workspace(revision) {
                for root in workspace.routes.values().copied().chain(destination) {
                    local_routes.entry(root).or_default().push(LocalRoute {
                        workspace: workspace.id,
                        anchor: workspace.anchor,
                    });
                }
            }
        }
        self.pile.refresh().context("refresh node pile")?;
        let snapshot = self.pile.snapshot()?;
        let record_claimed_edge = |row: &mut GrantedCollection,
                                   issuer: [u8; 32],
                                   capability: CapabilityHandle|
         -> Result<()> {
            row.issuers.insert(issuer);
            // A definition that is not resident, or does not decode
            // as facts, is unavailable for this edge: no claim is
            // read from it, and nothing else is affected.
            let definition: Option<TribleSet> = if snapshot.contains_blob(capability)? {
                snapshot.get(capability).ok()
            } else {
                None
            };
            match definition {
                Some(definition) => {
                    row.claimed_read |=
                        exists!(pattern!(&definition, [{ capability_action: ACTION_READ }]));
                    row.claimed_write |=
                        exists!(pattern!(&definition, [{ capability_action: ACTION_WRITE }]));
                    row.claimed_delegate |=
                        exists!(pattern!(&definition, [{ capability_delegate_action: _?action }]));
                }
                None => {
                    row.definitions_pending += 1;
                    if snapshot.contains_blob(capability)? {
                        note(&mut row.reason, "a capability definition does not decode".to_owned());
                    }
                }
            }
            Ok(())
        };
        // One row per granted root; proofs naming this node contribute the
        // edge that names it: its issuer and its definition's actions.
        let mut rows: BTreeMap<
            CollectionHandle,
            (
                GrantedCollection,
                Vec<triblespace::core::capability::CapabilityProof>,
                Vec<KeyedCapabilityProof>,
            ),
        > = BTreeMap::new();
        let blank_row = |root: CollectionHandle| GrantedCollection {
            root,
            descriptor_resident: false,
            name: None,
            name_blob: None,
            reason: None,
            anchor: None,
            role: None,
            issuers: BTreeSet::new(),
            claimed_read: false,
            claimed_write: false,
            claimed_delegate: false,
            definitions_pending: 0,
            admission: None,
            routed_in: local_routes.get(&root).cloned().unwrap_or_default(),
        };
        for proof in snapshot.proofs()? {
            let proof = proof?;
            let root = CollectionHandle::new(proof.resource().into_bytes());
            if !proof.delegated_keys().any(|key| key == me) {
                continue;
            }
            let (row, legacy_proofs, _) = rows
                .entry(root)
                .or_insert_with(|| (blank_row(root), Vec::new(), Vec::new()));
            let mut issuer = proof.root_key();
            for (delegate, capability) in proof.delegated_keys().zip(proof.capabilities()) {
                if delegate == me {
                    record_claimed_edge(row, issuer.to_bytes(), capability)?;
                }
                issuer = delegate;
            }
            legacy_proofs.push(proof);
        }
        if let Some(me_keyed) = me_keyed {
            for resource in snapshot.keyed_proof_resources()? {
                let root = CollectionHandle::new(resource.into_bytes());
                for proof in snapshot.keyed_proofs(resource)? {
                    if !proof.delegates().any(|key| key == me_keyed) {
                        continue;
                    }
                    let (row, _, keyed_proofs) = rows
                        .entry(root)
                        .or_insert_with(|| (blank_row(root), Vec::new(), Vec::new()));
                    let mut issuer = proof.root();
                    for (delegate, capability) in proof.delegates().zip(proof.capabilities()) {
                        if delegate == me_keyed {
                            record_claimed_edge(row, issuer.raw, capability)?;
                        }
                        issuer = delegate;
                    }
                    keyed_proofs.push(proof);
                }
            }
        }
        let mut skipped = 0;
        let known_roles: HashSet<Id> = crate::workspace::roles()
            .into_iter().map(|(role, _)| role).collect();
        let mut collections = Vec::with_capacity(rows.len());
        for (root, (mut row, legacy_proofs, keyed_proofs)) in rows {
            if !snapshot.contains_blob(root)? {
                collections.push(row);
                continue;
            }
            // A resident resource is a collection only when it decodes as
            // facts holding one descriptor entity. Anything else is some
            // other resource a proof may name; it is no share and is skipped.
            let facts: Result<TribleSet, _> = snapshot.get(root);
            let Ok(facts) = facts else {
                skipped += 1;
                continue;
            };
            let Ok(entity) = descriptor::entity(&facts) else {
                skipped += 1;
                continue;
            };
            row.descriptor_resident = true;
            row.name_blob = descriptor::name(&facts).ok().flatten();
            match row.name_blob {
                Some(name) if snapshot.contains_blob(name)? => {
                    let name: Result<View<str>, _> = snapshot.get(name);
                    match name {
                        Ok(name) => row.name = Some(name.to_string()),
                        Err(_) => note(&mut row.reason, "name unreadable".to_owned()),
                    }
                }
                Some(_) => note(&mut row.reason, "name pending".to_owned()),
                None => {}
            }
            let anchors: BTreeSet<Id> = find!(tag: Id, pattern!(&facts, [{ entity @ metadata::tag: ?tag }]))
                .filter(|tag| !KNOWN_KINDS.contains(tag))
                .collect();
            match anchors.len() {
                1 => row.anchor = anchors.into_iter().next(),
                0 => note(&mut row.reason, "descriptor carries no candidate anchor".to_owned()),
                n => note(&mut row.reason, format!("descriptor carries {n} candidate anchors")),
            }
            for route in &row.routed_in {
                if Some(route.anchor) != row.anchor {
                    note(&mut row.reason, format!("routed in local workspace {:X}", route.workspace));
                }
            }
            let declared: BTreeSet<Id> = find!(role: Id, and!(
                known_roles.has(role),
                pattern!(&facts, [{ entity @ attrs::collection_role: ?role }]),
            )).collect();
            row.role = match declared.into_iter().collect::<Vec<_>>()[..] {
                [role] => Some(role),
                _ => None,
            };
            if Collection::<blobencodings::SimpleArchive>::open(&snapshot, root).is_ok() {
                row.admission = Some(match me_keyed {
                    Some(subject) if successor::links_ml_dsa_44_quorum(&facts) => (
                        keyed_action_admission(&snapshot, root, &facts, subject, ACTION_READ, &keyed_proofs),
                        keyed_action_admission(&snapshot, root, &facts, subject, ACTION_WRITE, &keyed_proofs),
                    ),
                    _ => (
                        action_admission(&snapshot, root, &facts, me, ACTION_READ, &legacy_proofs),
                        action_admission(&snapshot, root, &facts, me, ACTION_WRITE, &legacy_proofs),
                    ),
                });
            }
            collections.push(row);
        }
        Ok((collections, skipped))
    }

    /// Granted collections grouped by their issuing workspace anchor. With
    /// `all`, roots already routed by the anchor's own local workspace are
    /// included (enrollment compares the whole group); without, those are
    /// left out. A root routed by a local workspace of another anchor stays
    /// in its group, disclosed through `routed_in`; an ungrouped root routed
    /// anywhere is left out.
    pub(crate) fn pending_shares(
        &mut self,
        expected: &ConfigView,
        all: bool,
    ) -> Result<PendingListing> {
        let facts = expected.facts()?;
        let mut groups: BTreeMap<Id, PendingShare> = BTreeMap::new();
        let mut ungrouped = Vec::new();
        let (collections, skipped) = self.granted_collections(expected)?;
        // Every granted root of an anchor, routed locally or not: the local
        // workspace state is judged against the whole grant, while the
        // listing shows only what is not routed yet.
        let mut granted_by_anchor: BTreeMap<Id, BTreeSet<CollectionHandle>> = BTreeMap::new();
        for row in collections {
            if let Some(anchor) = row.anchor {
                granted_by_anchor.entry(anchor).or_default().insert(row.root);
            }
            let hidden = match row.anchor {
                Some(_) => row.routed_under(row.anchor),
                None => !row.routed_in.is_empty(),
            };
            if hidden && !all {
                continue;
            }
            let Some(anchor) = row.anchor else {
                ungrouped.push(row);
                continue;
            };
            let share = groups.entry(anchor).or_insert_with(|| PendingShare {
                anchor,
                label: None,
                collections: Vec::new(),
                local: LocalWorkspace::None,
            });
            if share.label.is_none() {
                share.label = row
                    .name
                    .as_deref()
                    .map(|name| label_of(name, row.role));
            }
            share.collections.push(row);
        }
        for share in groups.values_mut() {
            let granted = &granted_by_anchor[&share.anchor];
            share.local = local_workspace(expected, &facts, share.anchor, granted)?;
        }
        Ok(PendingListing {
            shares: groups.into_values().collect(),
            ungrouped,
            skipped,
        })
    }

    /// Publish a local workspace over exactly the granted roots of one
    /// anchor and select them. No proof,
    /// descriptor or key is imported, copied or created.
    ///
    /// `roots` are the handles the listing showed for the anchor. An empty
    /// list refuses: there is nothing to enroll (the MCP schema says
    /// minItems 1; this is where it is enforced). Every shown root that no
    /// local workspace routes must be given (a root that arrived since the
    /// listing refuses, naming it); a root the listing disclosed as routed
    /// by another local workspace may be left out; a root not granted under
    /// the anchor refuses, naming it. The published routes are exactly the
    /// roots given, or their union with the enrolled workspace's routes. A
    /// label is required for a first enrollment and preserved otherwise
    /// unless given.
    /// Validate a pending share enrollment without writing, returning the
    /// existing enrolled workspace revision that would be superseded if any.
    pub(crate) fn pending_share_replaces_revision(
        &mut self,
        expected: &ConfigView,
        anchor: Id,
        roots: &BTreeSet<CollectionHandle>,
        label: Option<&str>,
    ) -> Result<Option<Id>> {
        if roots.is_empty() {
            bail!(
                "no roots given: nothing to enroll; call config_list_pending_shares and pass exactly the roots it shows for this anchor"
            );
        }
        let label = label.map(str::trim).filter(|label| !label.is_empty());
        if self.config_changed(expected)? {
            bail!("node configuration changed; inspect before enrolling");
        }
        let share = self
            .pending_shares(expected, true)?
            .shares
            .into_iter()
            .find(|share| share.anchor == anchor)
            .context("no resident grant names a collection with this workspace anchor; call config_list_pending_shares")?;
        let granted: BTreeSet<CollectionHandle> =
            share.collections.iter().map(|row| row.root).collect();
        let required: BTreeSet<CollectionHandle> = share
            .collections
            .iter()
            .filter(|row| row.routed_in.is_empty())
            .map(|row| row.root)
            .collect();
        let hexes = |roots: Vec<&CollectionHandle>| {
            roots
                .into_iter()
                .map(handle_hex)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut difference = Vec::new();
        let arrived: Vec<_> = required.difference(roots).collect();
        if !arrived.is_empty() {
            difference.push(format!("granted now but not given: {}", hexes(arrived)));
        }
        let gone: Vec<_> = roots.difference(&granted).collect();
        if !gone.is_empty() {
            difference.push(format!(
                "given but not granted under this anchor: {}",
                hexes(gone)
            ));
        }
        if !difference.is_empty() {
            bail!(
                "the roots granted under this anchor differ from the roots given ({}); call config_list_pending_shares again and enroll exactly what it shows",
                difference.join("; ")
            );
        }
        let mut selected = BTreeMap::new();
        for collection in share
            .collections
            .iter()
            .filter(|row| roots.contains(&row.root))
        {
            let role = collection.role.with_context(|| {
                format!(
                    "granted collection blake3:{} declares no unambiguous understood faculty role; enroll it with explicit routes",
                    hex::encode(collection.root.raw)
                )
            })?;
            if selected.insert(role, collection.root).is_some() {
                bail!("this share grants two collections for one faculty role; enroll it with explicit routes");
            }
        }
        match share.local {
            LocalWorkspace::None => {
                let _ = label.context("local workspace label is required")?;
                Ok(None)
            }
            LocalWorkspace::ChangedOrWithdrawn => {
                bail!("this share's local workspace was changed or withdrawn; enrollment will not overwrite it")
            }
            LocalWorkspace::Enrolled(existing) => {
                let mut union = existing.routes.clone();
                for (role, root) in &selected {
                    if union.insert(*role, *root).is_some_and(|routed| routed != *root) {
                        bail!("this share grants two collections for one faculty role; enroll it with explicit routes");
                    }
                }
                if union == existing.routes {
                    if label.is_some_and(|label| label != existing.label) {
                        bail!("this share is already enrolled under another label; enrollment will not rename it");
                    }
                    return Ok(None);
                }
                Ok(Some(existing.id))
            }
        }
    }

    pub(crate) fn enroll_pending_share(
        &mut self,
        expected: &ConfigView,
        anchor: Id,
        roots: &BTreeSet<CollectionHandle>,
        label: Option<&str>,
    ) -> Result<Enrolled> {
        if roots.is_empty() {
            bail!(
                "no roots given: nothing to enroll; call config_list_pending_shares and pass exactly the roots it shows for this anchor"
            );
        }
        let label = label.map(str::trim).filter(|label| !label.is_empty());
        if self.config_changed(expected)? {
            bail!("node configuration changed; inspect before enrolling");
        }
        let share = self
            .pending_shares(expected, true)?
            .shares
            .into_iter()
            .find(|share| share.anchor == anchor)
            .context("no resident grant names a collection with this workspace anchor; call config_list_pending_shares")?;
        let granted: BTreeSet<CollectionHandle> = share.collections.iter().map(|row| row.root).collect();
        let required: BTreeSet<CollectionHandle> = share
            .collections
            .iter()
            .filter(|row| row.routed_in.is_empty())
            .map(|row| row.root)
            .collect();
        let hexes = |roots: Vec<&CollectionHandle>| roots.into_iter().map(handle_hex).collect::<Vec<_>>().join(", ");
        let mut difference = Vec::new();
        let arrived: Vec<_> = required.difference(roots).collect();
        if !arrived.is_empty() {
            difference.push(format!("granted now but not given: {}", hexes(arrived)));
        }
        let gone: Vec<_> = roots.difference(&granted).collect();
        if !gone.is_empty() {
            difference.push(format!("given but not granted under this anchor: {}", hexes(gone)));
        }
        if !difference.is_empty() {
            bail!(
                "the roots granted under this anchor differ from the roots given ({}); call config_list_pending_shares again and enroll exactly what it shows",
                difference.join("; ")
            );
        }
        let mut workspace = Workspace {
            id: anchor,
            anchor,
            label: String::new(),
            routes: BTreeMap::new(),
        };
        let mut write = true;
        let mut delegate = true;
        for collection in share.collections.iter().filter(|row| roots.contains(&row.root)) {
            let role = collection.role.with_context(|| {
                format!(
                    "granted collection blake3:{} declares no unambiguous understood faculty role; enroll it with explicit routes",
                    hex::encode(collection.root.raw)
                )
            })?;
            if workspace.routes.insert(role, collection.root).is_some() {
                bail!("this share grants two collections for one faculty role; enroll it with explicit routes");
            }
            write &= collection.claimed_write;
            delegate &= collection.claimed_delegate;
        }
        let existing = match share.local {
            LocalWorkspace::None => None,
            LocalWorkspace::Enrolled(existing) => Some(existing),
            LocalWorkspace::ChangedOrWithdrawn => {
                bail!("this share's local workspace was changed or withdrawn; enrollment will not overwrite it")
            }
        };
        let extended = match existing {
            None => {
                workspace.label = label.context("local workspace label is required")?.to_owned();
                false
            }
            Some(existing) => {
                let mut union = existing.routes.clone();
                for (role, root) in &workspace.routes {
                    if union.insert(*role, *root).is_some_and(|routed| routed != *root) {
                        bail!("this share grants two collections for one faculty role; enroll it with explicit routes");
                    }
                }
                if union == existing.routes {
                    if label.is_some_and(|label| label != existing.label) {
                        bail!("this share is already enrolled under another label; enrollment will not rename it");
                    }
                    return Ok(Enrolled {
                        workspace: existing,
                        source: anchor,
                        write,
                        delegate,
                        already_enrolled: true,
                        extended: false,
                    });
                }
                workspace.routes = union;
                workspace.label = label.map(str::to_owned).unwrap_or(existing.label);
                true
            }
        };
        workspace.id = self.put_workspace(expected, &workspace)?;
        Ok(Enrolled {
            workspace,
            source: anchor,
            write,
            delegate,
            already_enrolled: false,
            extended,
        })
    }
}
