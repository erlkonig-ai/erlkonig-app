//! Explicit local migration; Config itself retains the original source evidence.
use super::*;
use triblespace::core::capability::{CapabilityProof, CapabilityResource};
use triblespace::core::capability::policy::resource_policy;
use triblespace::core::repo::{CapabilityProofRead, KeyedProofRead};

pub(crate) struct DirectMigrationReport {
    pub source: Workspace,
    pub successor: Option<Id>,
    pub destination: Option<CollectionHandle>,
    pub blockers: Vec<String>,
    pub carry: Option<WorkspaceConsolidationReport>,
}

/// Entity identifiers are opaque. Compare the entire binding vocabulary to
/// the supported native owner-private form, independently of those identifiers.
fn binding_shape(facts: &TribleSet, id: Id) -> BTreeSet<Vec<u8>> {
    facts.iter().filter(|t| *t.e() == id)
        .map(|t| t.as_raw()[16..].to_vec()).collect()
}

fn owner_private(
    node: &NodeStore,
    snapshot: &PileSnapshot,
    root: CollectionHandle,
    proofs: &[CapabilityProof],
) -> Result<()> {
    anyhow::ensure!(node.writer.reads(snapshot, root, proofs)? == Some(true),
        "owner READ admission is denied or unresolved");
    let facts: TribleSet = snapshot.get(root)?;
    let resource = descriptor::entity(&facts)?;
    let bindings: BTreeSet<Id> = find!(binding: Id?,
        pattern!(&facts, [{ resource @ resource_policy: ?binding }]))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| anyhow::anyhow!("undecodable policy binding: {error:?}"))?;
    let expected = node.writer.private_bindings()?;
    let expected_shapes: BTreeSet<_> = expected.exports()
        .map(|id| binding_shape(expected.facts(), id)).collect();
    let actual_shapes: BTreeSet<_> = bindings.iter()
        .map(|id| binding_shape(&facts, *id)).collect();
    anyhow::ensure!(!bindings.is_empty() && actual_shapes == expected_shapes,
        "complete policy is not the supported owner-only READ/WRITE bindings");

    // A grant elsewhere may not have reached this node. This is deliberately
    // a local observation, not a proof of global exclusivity. Even unresolved
    // relevant evidence must be dealt with before this narrow migration.
    let resource = CapabilityResource::from(root);
    for proof in proofs.iter().filter(|proof| proof.resource() == resource) {
        let NodeWriter::Legacy(key) = &node.writer else {
            bail!("legacy delegation evidence on keyed owner-private source");
        };
        let owner = key.verifying_key();
        anyhow::ensure!(proof.root_key() == owner
            && proof.delegated_keys().all(|subject| subject == owner),
            "external delegation observed on this node");
        proof.verify_signatures()?;
        for definition in proof.capabilities() {
            let _: TribleSet = snapshot.get(definition)?;
        }
    }
    for proof in snapshot.keyed_proofs(resource)? {
        let NodeWriter::Keyed(key) = &node.writer else {
            bail!("keyed delegation evidence on legacy owner-private source");
        };
        anyhow::ensure!(proof.root() == key.handle()
            && proof.delegates().all(|subject| subject == key.handle()),
            "external delegation observed on this node");
        proof.verify_signatures(snapshot)?;
        for definition in proof.capabilities() {
            let _: TribleSet = snapshot.get(definition)?;
        }
    }
    Ok(())
}

fn pairs(facts: &TribleSet) -> Result<BTreeMap<Id, CollectionHandle>> {
    let mut result = BTreeMap::new();
    for (role, root) in find!((role: Id, root: CollectionHandle),
        pattern!(facts, [{ _?route @ config::anchor: ?role, config::selects: ?root }]))
    {
        if result.insert(role, root).is_some_and(|prior| prior != root) {
            bail!("source evidence has conflicting role roots");
        }
    }
    anyhow::ensure!(!result.is_empty(), "source evidence has no role roots");
    Ok(result)
}

/// Read history as history, never make an old revision current for dispatch.
fn original(view: &ConfigView, id: Id) -> Result<Workspace> {
    let facts = view.facts()?;
    anyhow::ensure!(exists!(pattern!(&facts, [{ id @ metadata::tag: attrs::WORKSPACE,
        attrs::enrolled: true }])), "original workspace revision is unavailable");
    anyhow::ensure!(!exists!(pattern!(&facts, [{ id @ attrs::enrolled: false }]))
        && !exists!(pattern!(&facts, [{ id @ attrs::managed_pile: _?old }])),
        "original workspace is withdrawn or uses a legacy external pile");
    let identities: BTreeSet<_> = find!((anchor: Id, label: faculties::schemas::compass::TextHandle),
        pattern!(&facts, [{ id @ config::anchor: ?anchor, metadata::name: ?label }])).collect();
    anyhow::ensure!(identities.len() == 1, "original workspace identity is ambiguous");
    let (anchor, label) = *identities.first().unwrap();
    let links: BTreeSet<Id> = find!(route: Id,
        pattern!(&facts, [{ id @ attrs::workspace_route: ?route }])).collect();
    let mut routes = TribleSet::new();
    for link in links {
        anyhow::ensure!(!exists!(pattern!(&facts, [{ link @ metadata::tag:
            faculties::schemas::workspace::PROJECT_DESTINATION }])),
            "migration source must be a saved role workspace");
        let selected: TribleSet = facts.iter().filter(|t| *t.e() == link).copied().collect();
        pairs(&selected)?; // No empty or unreadable source link silently disappears.
        routes += selected;
    }
    Ok(Workspace { id, anchor, label: view.text(label)?, routes: pairs(&routes)? })
}

impl NodeStore {
    pub(crate) fn migrate_workspace(
        &mut self,
        expected: &ConfigView,
        source_id: Id,
        successor_id: Option<Id>,
        apply: bool,
    ) -> Result<DirectMigrationReport> {
        anyhow::ensure!(!self.config_changed(expected)?,
            "node configuration changed since inspection; call config_inspect");
        let source = original(expected, source_id)?;
        let facts = expected.facts()?;
        let destination = if let Some(successor) = successor_id {
            let (current, direct) = expected.saved_workspace(successor)?
                .context("migration successor is no longer current")?;
            anyhow::ensure!(current.anchor == source.anchor, "unrelated migration successor");
            let parents: BTreeSet<Id> = find!(parent: Id,
                pattern!(&facts, [{ successor @ metadata::supersedes: ?parent }])).collect();
            anyhow::ensure!(parents == BTreeSet::from([source_id]),
                "successor does not replace exactly the original revision");
            let captured: BTreeSet<Inline<inlineencodings::Handle<blobencodings::SimpleArchive>>> =
                find!(evidence: Inline<inlineencodings::Handle<blobencodings::SimpleArchive>>,
                    pattern!(&facts, [{ successor @ attrs::workspace_source_routes: ?evidence }])).collect();
            anyhow::ensure!(captured.len() == 1, "successor has no unique migration source evidence");
            let recorded: TribleSet = expected.observed.snapshot().get(*captured.first().unwrap())?;
            anyhow::ensure!(pairs(&recorded)? == source.routes,
                "original source routes changed since migration; nothing carried");
            Some(direct.context("migration successor is not a direct destination")?)
        } else {
            let (current, direct) = expected.saved_workspace(source_id)?
                .context("source workspace is no longer current; name its migration successor for catch-up")?;
            anyhow::ensure!(direct.is_none() && current == source,
                "initial migration requires an exact current role workspace");
            None
        };
        let roots: BTreeSet<_> = source.routes.values().copied().chain(destination).collect();
        let mut blockers = Vec::new();
        let supported: BTreeSet<_> = crate::workspace::roles().into_iter().map(|(role,_)| role).collect();
        for role in source.routes.keys().filter(|role| !supported.contains(*role)) {
            blockers.push(format!("role {role:X} is not exposed by the direct runtime projection"));
        }
        let mut host_roots = BTreeSet::from([self.config.handle(), self.metrics.handle(),
            faculties::config::handle(self.writer.place())]);
        host_roots.extend(expected.health_destination()?);
        host_roots.extend(expected.sync_telemetry()?.map(|d| d.root));
        for root in roots.intersection(&host_roots) {
            blockers.push(format!("node Config or reporting overlap: blake3:{}", hex::encode(root.raw)));
        }
        for revision in expected.workspace_ids()? {
            let (other, direct) = expected.saved_workspace(revision)?
                .context("a current workspace cannot be interpreted")?;
            if other.anchor != source.anchor {
                for root in other.routes.values().copied().chain(direct) {
                    if roots.contains(&root) {
                        blockers.push(format!("unrelated workspace {revision:X} aliases blake3:{}", hex::encode(root.raw)));
                    }
                }
            }
        }
        let snapshot = self.pile.snapshot()?;
        let proofs: Vec<_> = snapshot.proofs()?.collect::<std::result::Result<_, _>>()?;
        for root in &roots {
            if let Err(error) = owner_private(self, &snapshot, *root, &proofs) {
                blockers.push(format!("blake3:{}: {error:#}", hex::encode(root.raw)));
            }
        }
        drop(snapshot);
        blockers.sort();
        blockers.dedup();
        if !blockers.is_empty() {
            anyhow::ensure!(!apply, "migration blocked: {}", blockers.join("; "));
            return Ok(DirectMigrationReport { source, successor: successor_id, destination,
                blockers, carry: None });
        }
        let mut carry = self.carry_workspace_sources(expected, &source,
            source.routes.iter().map(|(&role, &root)| (role, root)).collect(),
            Vec::new(), destination, apply)?;
        let mut successor = successor_id;
        if apply && successor.is_none() {
            let mut selected = source.clone();
            selected.routes.clear();
            let root = carry.target.context("applied migration has no destination")?;
            let id = self.publish_selection_with_sources(expected, &selected, Some(root),
                Default::default(), Some(&source)).with_context(|| format!(
                    "carried data remains in blake3:{}; publication failed, inspect before retrying",
                    hex::encode(root.raw)))?;
            carry.workspace_after = Some(id);
            successor = Some(id);
        }
        Ok(DirectMigrationReport { source, successor, destination: carry.target,
            blockers: carry.blockers.clone(), carry: Some(carry) })
    }
}
