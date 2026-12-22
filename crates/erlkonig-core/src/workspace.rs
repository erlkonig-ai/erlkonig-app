//! Explicit query workspace bindings and user-triggered local discovery.
//!
//! Discovery projects names and admission from one read-only local snapshot.
//! It never opens a faculty, materializes collection contents, asks a peer,
//! registers descriptors, changes a pile, or starts maintenance/replication.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionRead, CollectionRecord, CollectionRecordSelector,
    descriptor,
};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::{
    BlobStoreGet, BlobStoreMeta, CapabilityProofRead, KeyedCommitRead, KeyedProofRead, StoreRead,
};
use triblespace::prelude::*;

use crate::config::NodeBinding;

/// Canonical WeMM/semantic mapping attributes read opportunistically from
/// derived descriptors without pulling model crates into `erlkonig-core`.
mod derived_model_attrs {
    use triblespace::prelude::blobencodings::SimpleArchive;
    use triblespace::prelude::inlineencodings::{GenId, Handle};
    use triblespace::prelude::*;

    attributes! {
        "CC07F0AFB3DCFD254A54A883E86E2617" as pub model_collection: Handle<SimpleArchive>;
        "3F46CDE630964D78D62DA32F4A8558C1" as pub model_root: GenId;
        "B3CC3C4ED14B1F099A3D47FCC876E51C" as pub wemm_kernel_profile: GenId;
    }
}

/// Names label roles; they never resolve a collection by themselves.
pub fn roles() -> Vec<(Id, &'static str)> {
    let mut roles = faculties::collection_names::table();
    roles.push((faculties_erp::bookkeeping::DEFAULT_SCOPE_ID, "erp"));
    roles.push((crate::loaded_faculty::FACULTY_SCOPE_ID, "faculty"));
    roles.push((
        crate::loaded_faculty::FACULTY_SELECTION_SCOPE_ID,
        "faculty-selection",
    ));
    roles
}

/// Resolve a role specifier: either a known role name (from [`roles`]) or an
/// explicit 32-hex open-world custom domain role ID (`b246c8b1`).
pub(crate) fn parse_role(spec: &str) -> Result<(Id, String)> {
    if let Some((role, name)) = roles().into_iter().find(|(_, name)| *name == spec) {
        return Ok((role, name.to_owned()));
    }
    if spec.len() == 32 && spec.bytes().all(|b| b.is_ascii_hexdigit()) {
        let role = Id::from_hex(spec).context("invalid 32-hex faculty role ID")?;
        let label = role_name(role)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{role:X}"));
        return Ok((role, label));
    }
    bail!(
        "unknown faculty role; pass a role name from config_list_collections or an exact 32-hex role ID"
    )
}

/// Report the names supported by the native workspace dispatcher.
pub(crate) fn role_name(role: Id) -> Option<&'static str> {
    if role == faculties_erp::bookkeeping::DEFAULT_SCOPE_ID {
        Some("erp")
    } else if role == crate::loaded_faculty::FACULTY_SCOPE_ID {
        Some("faculty")
    } else if role == crate::loaded_faculty::FACULTY_SELECTION_SCOPE_ID {
        Some("faculty-selection")
    } else {
        faculties::collection_names::name_for(role)
    }
}

/// One edit request / native-fact projection, not a catalog of the store.
/// `id` is the only request-facing ID. `anchor` exists for explicit UI edits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
    pub id: Id,
    pub anchor: Id,
    pub label: String,
    pub routes: BTreeMap<Id, CollectionHandle>,
}

/// Roles that carry personal history, resident state, credentials, model
/// weights, or node-level telemetry/receipts and must never be implicitly
/// folded into a shared single-collection project workspace.
pub(crate) fn is_protected_role(role: Id) -> bool {
    use faculties::schemas::{
        blockdag, cognition, config, headspace, memory, models, orient, spawn, swarm_health,
    };
    matches!(
        role,
        blockdag::DEFAULT_SCOPE_ID
            | cognition::DEFAULT_SCOPE_ID
            | config::DEFAULT_SCOPE_ID
            | headspace::DEFAULT_SCOPE_ID
            | memory::DEFAULT_SCOPE_ID
            | memory::DEFAULT_COMB_SCOPE_ID
            | models::COLLECTION_SCOPE_ID
            | orient::RECEIPTS_SCOPE_ID
            | spawn::DEFAULT_SCOPE_ID
            | swarm_health::DEFAULT_SCOPE_ID
            | faculties::secrets::DEFAULT_SCOPE_ID
    )
}

impl Workspace {
    /// Activating a project never chooses a home for a resident, its
    /// credentials or its private history. Keep those destinations explicit.
    /// This is a creation default, not an access boundary within a root.
    pub(crate) fn use_collection(&mut self, root: CollectionHandle) {
        self.routes = faculties::collection_names::table()
            .into_iter()
            .filter(|(role, _)| !is_protected_role(*role))
            .map(|(role, _)| (role, root))
            .collect();
    }

    pub fn new(label: impl Into<String>) -> Self {
        let anchor = genid().id;
        Self {
            id: anchor,
            anchor,
            label: label.into(),
            routes: BTreeMap::new(),
        }
    }
}

/// Display row from one explicit discovery/probe, not persisted configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootChoice {
    pub handle: CollectionHandle,
    pub name: String,
    pub read: bool,
    pub write: bool,
}

impl RootChoice {
    pub fn description(&self) -> String {
        format!(
            "{} · READ {} · WRITE {} · blake3:{}",
            self.name,
            if self.read { "yes" } else { "no" },
            if self.write { "yes" } else { "no" },
            hex::encode(self.handle.raw)
        )
    }
}

/// Whether a discovered derived collection has at least one local record claim
/// naming it or appears only in local capability proofs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoveryBacking {
    RecordBacked,
    ProofOnly,
}

impl DiscoveryBacking {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecordBacked => "record-backed",
            Self::ProofOnly => "proof-only",
        }
    }
}

/// Raw local record counts naming a derived collection. These are unverified
/// claims present in the snapshot, never admitted membership.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DerivedRecordClaims {
    pub legacy_derives: usize,
    pub keyed_derives: usize,
    pub other_legacy: usize,
    pub other_keyed: usize,
}

impl DerivedRecordClaims {
    pub fn total(self) -> usize {
        self.legacy_derives + self.keyed_derives + self.other_legacy + self.other_keyed
    }
}

/// Optional model metadata extracted from a derived descriptor's mapping entity
/// when present (for example WeMM indexes); absent for mappings without it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DerivedModelInfo {
    pub collection: Option<CollectionHandle>,
    pub root: Option<Id>,
    pub kernel_profile: Option<Id>,
}

impl DerivedModelInfo {
    pub fn is_empty(&self) -> bool {
        self.collection.is_none() && self.root.is_none() && self.kernel_profile.is_none()
    }
}

/// One READ-admitted derived collection observed in a local snapshot.
/// Descriptors outside the caller's READ authority are never surfaced here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivedChoice {
    pub handle: CollectionHandle,
    pub source: CollectionHandle,
    pub representation: Id,
    pub mapping_algorithm: Option<Id>,
    pub model: DerivedModelInfo,
    pub backing: DiscoveryBacking,
    pub record_claims: DerivedRecordClaims,
    pub read: bool,
    pub write: bool,
}

/// Cause breakdown of `unavailable` entries returned beside `roots`.
/// Invariant: `derived_admitted + attached + missing_descriptor + other == unavailable.len()`.
/// Non-READ-admitted derived descriptors stay in `other` so no private
/// descriptor fields or kinds leak beyond the caller's READ authority.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UnavailableBreakdown {
    pub derived_admitted: usize,
    pub attached: usize,
    pub missing_descriptor: usize,
    pub other: usize,
}

/// Complete local collection inventory from one frozen snapshot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DiscoveryInventory {
    pub roots: Vec<RootChoice>,
    pub derived: Vec<DerivedChoice>,
    pub unavailable: Vec<String>,
    pub unavailable_breakdown: UnavailableBreakdown,
}

/// Keeps only the immutable source snapshot. Callers query it as needed.
/// Admission is the node's: its legacy key, or on a switched node its typed
/// key (and its retained key as the historical subject of legacy READ).
pub struct Discovery {
    snapshot: PileSnapshot,
    signer: faculties::storage::NodeId,
}

impl Discovery {
    pub(crate) fn from_snapshot(
        snapshot: PileSnapshot,
        signer: impl Into<faculties::storage::NodeId>,
    ) -> Self {
        Self { snapshot, signer: signer.into() }
    }

    /// Explicit picker action only. The key is loaded, never created, and the
    /// data file is opened read-only, so even a future accidental write fails.
    pub fn open(node: &NodeBinding) -> Result<Self> {
        let signer = crate::node_keys::NodeWriter::load(&node.key)
            .context("load selected workspace signing key")?;
        if signer.place().to_bytes() != node.signer {
            bail!("node signing identity changed; restart only after an explicit identity handoff");
        }
        let snapshot = crate::node_store::read_only_snapshot_as(&node.pile, signer.host())
            .context("freeze local workspace discovery")?;
        Ok(Self { snapshot, signer: signer.id() })
    }

    /// The pinned legacy public key: the node's key, or its placement name.
    pub fn signer(&self) -> [u8; 32] {
        self.signer.place().map_or([0; 32], |key| key.to_bytes())
    }

    fn all_candidates(&self) -> Result<Vec<CollectionHandle>> {
        let mut list = candidates(&self.snapshot, [])?;
        // Saved roles keep empty descriptor-only roots discoverable on both
        // legacy and switched nodes.
        if let Ok(facts) = crate::node_keys::config_facts(&self.signer, &self.snapshot) {
            list.extend(find!(root: CollectionHandle, pattern!(&facts, [
                { _?workspace @ metadata::tag: crate::node_schema::WORKSPACE,
                    crate::node_schema::workspace_route: _?route },
                { _?route @ faculties::schemas::config::config::selects: ?root },
            ])));
        }
        list.sort_unstable();
        list.dedup();
        Ok(list)
    }

    /// Record roots, invitation resources and exact saved workspace routes.
    /// Unavailable/unrecognized roots do not become empty candidates.
    pub fn roots(&self) -> Result<(Vec<RootChoice>, Vec<String>)> {
        let mut roots = Vec::new();
        let mut unavailable = Vec::new();
        for handle in self.all_candidates()? {
            match self.probe(handle) {
                Ok(root) => roots.push(root),
                Err(error) => {
                    unavailable.push(format!("blake3:{}: {error:#}", hex::encode(handle.raw)))
                }
            }
        }
        roots.sort_by(|a, b| a.name.cmp(&b.name).then(a.handle.cmp(&b.handle)));
        roots.dedup_by_key(|root| root.handle);
        Ok((roots, unavailable))
    }

    /// Named roots plus READ-admitted derived collections and an explicit
    /// breakdown of `unavailable` entries, all from one frozen snapshot.
    /// Descriptors outside this signer's READ authority stay in `other` with
    /// zero private descriptor fields exposed.
    pub fn inventory(&self) -> Result<DiscoveryInventory> {
        let mut out = DiscoveryInventory::default();
        let record_backed: BTreeSet<CollectionHandle> = self
            .snapshot
            .named_collections()
            .into_iter()
            .collect();
        let legacy_proofs = self
            .snapshot
            .proofs()?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for handle in self.all_candidates()? {
            match self.probe(handle) {
                Ok(root) => out.roots.push(root),
                Err(error) => {
                    out.unavailable
                        .push(format!("blake3:{}: {error:#}", hex::encode(handle.raw)));
                    let Ok(facts) = self
                        .snapshot
                        .get::<TribleSet, blobencodings::SimpleArchive>(handle)
                    else {
                        if self.snapshot.metadata(handle).ok().flatten().is_none() {
                            out.unavailable_breakdown.missing_descriptor += 1;
                        } else {
                            out.unavailable_breakdown.other += 1;
                        }
                        continue;
                    };
                    if descriptor::parents(&facts).is_ok_and(|parents| !parents.is_empty()) {
                        out.unavailable_breakdown.attached += 1;
                        continue;
                    }
                    let Ok(Some(source)) = descriptor::source(&facts) else {
                        out.unavailable_breakdown.other += 1;
                        continue;
                    };
                    let Ok(representation) = descriptor::representation(&facts) else {
                        out.unavailable_breakdown.other += 1;
                        continue;
                    };
                    let read = crate::node_keys::reads(
                        &self.signer,
                        &self.snapshot,
                        handle,
                        &legacy_proofs,
                    )
                    .ok()
                    .flatten()
                        == Some(true);
                    if !read {
                        out.unavailable_breakdown.other += 1;
                        continue;
                    }
                    out.unavailable_breakdown.derived_admitted += 1;
                    let write = crate::node_keys::writes_handle(
                        &self.signer,
                        &self.snapshot,
                        handle,
                        &facts,
                        &legacy_proofs,
                    )
                    .unwrap_or(false);
                    let mapping_algorithm = descriptor::mapping_algorithm(&facts).ok().flatten();
                    let model = extract_derived_model(&facts);
                    let backing = if record_backed.contains(&handle) {
                        DiscoveryBacking::RecordBacked
                    } else {
                        DiscoveryBacking::ProofOnly
                    };
                    let record_claims = count_derived_claims(&self.snapshot, handle)?;
                    out.derived.push(DerivedChoice {
                        handle,
                        source,
                        representation,
                        mapping_algorithm,
                        model,
                        backing,
                        record_claims,
                        read: true,
                        write,
                    });
                }
            }
        }
        out.roots
            .sort_by(|a, b| a.name.cmp(&b.name).then(a.handle.cmp(&b.handle)));
        out.roots.dedup_by_key(|root| root.handle);
        out.derived
            .sort_by(|a, b| a.source.cmp(&b.source).then(a.handle.cmp(&b.handle)));
        out.derived.dedup_by_key(|entry| entry.handle);
        Ok(out)
    }

    /// Probe an exact descriptor already present locally; no full blob scan,
    /// hydration or name-based inference. READ and WRITE remain independent.
    pub fn probe(&self, handle: CollectionHandle) -> Result<RootChoice> {
        let collection = Collection::<blobencodings::SimpleArchive>::open(&self.snapshot, handle)
            .context("root descriptor unavailable or unsupported")?;
        let facts: TribleSet = self.snapshot.get(handle).context("read root descriptor")?;
        let name_handle = descriptor::name(&facts)?.context("descriptor is not a named root")?;
        let name: View<str> = self
            .snapshot
            .get(name_handle)
            .context("read descriptor name")?;
        let (read, write) = match &self.signer {
            faculties::storage::NodeId::Legacy(key) => (
                collection
                    .reader_is_admitted(&self.snapshot, *key)
                    .context("check local READ evidence")?,
                collection
                    .writer_is_admitted(&self.snapshot, *key)
                    .context("check local WRITE evidence")?,
            ),
            keyed => {
                use triblespace::core::repo::CapabilityProofRead;
                let proofs = self
                    .snapshot
                    .proofs()?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                (
                    crate::node_keys::reads(keyed, &self.snapshot, handle, &proofs)
                        .context("check local READ evidence")?
                        .unwrap_or(false),
                    crate::node_keys::writes(keyed, &self.snapshot, collection)
                        .context("check local WRITE evidence")?,
                )
            }
        };
        Ok(RootChoice {
            handle,
            name: name.to_string(),
            read,
            write,
        })
    }

    /// A picker selection must name a root usable by this signer. Role IDs are
    /// open-world so user-defined loaded faculties can route custom domain
    /// collections without hardcoding them in Rust (`b246c8b1`). This does not
    /// confer missing permissions.
    pub fn select(&self, _role: Id, handle: CollectionHandle) -> Result<RootChoice> {
        self.select_root(handle)
    }

    pub(crate) fn select_root(&self, handle: CollectionHandle) -> Result<RootChoice> {
        let root = self.probe(handle)?;
        if !root.read && !root.write {
            bail!("selected signer has neither READ nor WRITE admission to this exact root");
        }
        Ok(root)
    }
}

fn extract_derived_model(facts: &TribleSet) -> DerivedModelInfo {
    let Ok(Some(mapping)) = descriptor::mapping(facts) else {
        return DerivedModelInfo::default();
    };
    let collection = find!(
        (v: CollectionHandle),
        pattern!(facts, [{ mapping @ derived_model_attrs::model_collection: ?v }])
    )
    .map(|(v,)| v)
    .min();
    let root = find!(
        (v: Id),
        pattern!(facts, [{ mapping @ derived_model_attrs::model_root: ?v }])
    )
    .map(|(v,)| v)
    .min();
    let kernel_profile = find!(
        (v: Id),
        pattern!(facts, [{ mapping @ derived_model_attrs::wemm_kernel_profile: ?v }])
    )
    .map(|(v,)| v)
    .min();
    DerivedModelInfo {
        collection,
        root,
        kernel_profile,
    }
}

fn count_derived_claims(
    snapshot: &PileSnapshot,
    handle: CollectionHandle,
) -> Result<DerivedRecordClaims> {
    let mut claims = DerivedRecordClaims::default();
    let selectors = BTreeSet::from([CollectionRecordSelector::Collection(handle)]);
    for record in snapshot.select_records(&selectors)? {
        match record {
            CollectionRecord::Derive(_) => claims.legacy_derives += 1,
            _ => claims.other_legacy += 1,
        }
    }
    claims.keyed_derives = snapshot.keyed_derives(handle)?.len();
    claims.other_keyed = snapshot.keyed_commits(handle)?.len()
        + snapshot.keyed_attaches(handle)?.len()
        + snapshot.keyed_merges(handle)?.len();
    Ok(claims)
}

/// Discovery starts from record handles (legacy + keyed foundations/mappings),
/// explicit saved roots, and resources mentioned by legacy or keyed proofs.
/// A proof or record claim is only a candidate, never an admission grant.
pub fn candidates<S: StoreRead + KeyedProofRead + KeyedCommitRead>(
    snapshot: &S,
    extra: impl IntoIterator<Item = CollectionHandle>,
) -> Result<Vec<CollectionHandle>> {
    let mut values = snapshot.collections()?;
    values.extend(snapshot.keyed_foundation_collections()?);
    values.extend(extra);
    for proof in snapshot.proofs()? {
        values.push(CollectionHandle::new(proof?.resource().into_bytes()));
    }
    for resource in snapshot.keyed_proof_resources()? {
        values.push(CollectionHandle::new(resource.into_bytes()));
    }
    values.sort_unstable();
    values.dedup();
    Ok(values)
}

/// Disposable projection of one frozen snapshot into an activation request.
/// It is recomputed on new snapshot evidence, not a store mirror.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AllAccessible {
    pub sync: Vec<CollectionHandle>,
    pub maintenance: Vec<CollectionHandle>,
    pub pending: Vec<String>,
    pub denied: Vec<CollectionHandle>,
}

/// Sync follows the native selection relation, not admitted record/proof roots
/// or the grouping used by a particular MCP request. Conflicted states select
/// nothing; manual selections outside saved bundles remain authoritative.
pub fn selected_sync_roots<S: StoreRead>(
    snapshot: &S,
    signer: impl Into<faculties::storage::NodeId>,
) -> Result<Vec<CollectionHandle>> {
    use triblespace::core::collection::selection::{self, Selection};
    let facts = crate::node_keys::config_facts(&signer.into(), snapshot)?;
    Ok(find!(root: CollectionHandle,
        pattern!(&facts, [{ _?state @ selection::sync_collection: ?root }]))
        .filter(|root| selection::sync_selection(&facts, *root) == Selection::Selected)
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect())
}

impl AllAccessible {
    pub fn discover<S: StoreRead + KeyedProofRead + KeyedCommitRead>(
        snapshot: &S,
        signer: impl Into<faculties::storage::NodeId>,
        extra: impl IntoIterator<Item = CollectionHandle>,
    ) -> Result<Self> {
        let signer = signer.into();
        let proofs = snapshot
            .proofs()?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut selected = Self::default();
        for handle in candidates(snapshot, extra)? {
            let result = (|| -> Result<Option<bool>> {
                let facts: TribleSet = snapshot.get(handle).context("descriptor unavailable")?;
                // Attachments have no READ/WRITE policy. Parent admission below
                // determines which host-local maintenance to schedule.
                if !descriptor::parents(&facts)?.is_empty() {
                    return Ok(None);
                }
                match crate::node_keys::reads(&signer, snapshot, handle, &proofs)? {
                    Some(admitted) => Ok(Some(admitted)),
                    None => bail!("invitation capability metadata pending"),
                }
            })();
            match result {
                Ok(Some(true)) => selected.sync.push(handle),
                Ok(Some(false)) => selected.denied.push(handle),
                Ok(None) => {}
                Err(error) => selected
                    .pending
                    .push(format!("blake3:{}: {error:#}", hex::encode(handle.raw))),
            }
        }
        // Maintenance demand is resolved separately from current workspace
        // routes and installed mappings by runtime::workspace_upkeep.
        Ok(selected)
    }
}

#[cfg(test)]
mod tests;
