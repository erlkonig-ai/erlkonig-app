//! Typed configuration and observations in the single node pile.
//!
//! Only the bootstrap pile/key paths live outside the pile. Configuration is
//! read from the existing Faculty private `config` collection. The store keeps
//! an immutable collection observation for invalidation, not a configuration
//! cache or an inventory of other piles. Nothing here discovers, opens, creates
//! or takes ownership of a second pile or identity.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use ed25519_dalek::VerifyingKey;
use faculties::schemas::config::config;
use iroh_base::RelayUrl;
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionSnapshot, CollectionSnapshotExt, CollectionStoreExt, descriptor,
};
use triblespace::core::metadata::{self, MetaDescribe};
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::repo::pile::{Pile, PileFile, PileSnapshot};
use triblespace::core::repo::{
    BlobStoreGet, SnapshotSource, StorageClose, StorageFlush, StoreChanges, StoreDependencies,
    StoreSnapshot,
};
use triblespace::prelude::*;

use crate::node_keys::NodeWriter;
use crate::node_schema as attrs;
use crate::workspace::Workspace;

mod direct_migration;
pub(crate) mod external_import;

/// Structured dry-run / apply audit receipt for [`NodeStore::consolidate_workspace`].
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceConsolidationReport {
    pub(crate) applied: bool,
    pub(crate) workspace_before: Id,
    pub(crate) workspace_after: Option<Id>,
    pub(crate) target: Option<CollectionHandle>,
    pub(crate) target_mode: &'static str,
    pub(crate) eligible_roles: Vec<(Id, CollectionHandle)>,
    pub(crate) kept_separate_roles: Vec<(Id, CollectionHandle)>,
    pub(crate) distinct_sources: Vec<CollectionHandle>,
    pub(crate) admitted_pairs: usize,
    pub(crate) carried_net_new: usize,
    pub(crate) already_in_target: usize,
    pub(crate) unadmitted_skipped: usize,
    pub(crate) source_unavailable: usize,
    pub(crate) source_undecided: usize,
    pub(crate) target_undecided: usize,
    pub(crate) unresident_commit_archives: usize,
    pub(crate) target_unavailable: usize,
    pub(crate) target_unresident_archives: usize,
    pub(crate) missing_after: Option<usize>,
    pub(crate) outstanding_after: Option<usize>,
    pub(crate) attached_views_settled: Option<bool>,
    pub(crate) blockers: Vec<String>,
}

pub(crate) fn run_attached_view_upkeep(
    pile: &mut faculties::storage::SharedPile,
    writer: &NodeWriter,
    mut driver: trible::maintenance::Driver<
        PileSnapshot,
        ((), faculties::maintenance::CpuMappings),
    >,
    max_ticks: usize,
    require_settled: bool,
    target_hex: &str,
    upkeep_note: &str,
) -> Result<bool> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .with_context(|| {
            format!("build temporary runtime for consolidation view upkeep ({upkeep_note})")
        })?;
    runtime.block_on(async {
        for _ in 0..max_ticks {
            let pass = match writer {
                NodeWriter::Keyed(keyed) => driver
                    .tick_keyed(pile, keyed.signer(), &mut |_| {})
                    .await
                    .with_context(|| {
                        format!(
                            "attached view upkeep tick failed for consolidated target blake3:{target_hex} ({upkeep_note})"
                        )
                    })?,
                NodeWriter::Legacy(signing_key) => driver
                    .tick(pile, signing_key, &mut |_| {})
                    .await
                    .with_context(|| {
                        format!(
                            "attached view upkeep tick failed for consolidated target blake3:{target_hex} ({upkeep_note})"
                        )
                    })?,
            };
            match pass {
                Some(pass) if pass.failures > 0 => {
                    bail!(
                        "attached view upkeep for consolidated target blake3:{target_hex} reported {} failure(s) ({upkeep_note})",
                        pass.failures
                    );
                }
                Some(_) => continue,
                None => return Ok(true),
            }
        }
        if require_settled {
            bail!(
                "attached view upkeep for consolidated target blake3:{target_hex} did not settle ({upkeep_note})"
            );
        }
        Ok(false)
    })
}

/// The relays the shipped app's sync endpoint homes on while a node leaves
/// its relays unset. An app choice: triblespace-net compiles in no operator.
pub const DEFAULT_RELAYS: &[&str] = &["https://bootstrap.erlkonig.ai"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeSettings {
    pub mcp_port: u16,
    pub maintenance_enabled: bool,
    /// Relays for the sync endpoint. `None` leaves them unset, so
    /// [`DEFAULT_RELAYS`] applies; `Some` states them explicitly, and an
    /// empty set turns relays off (tests, offline nodes).
    pub relays: Option<BTreeSet<RelayUrl>>,
    /// Peer-layer `iroh-mesh` seed invites (`<64-hex-handle>@<ip:port>[,...]`).
    /// Empty (the default) leaves the mesh off.
    pub mesh_seeds: BTreeSet<String>,
}

impl Default for NodeSettings {
    fn default() -> Self {
        Self {
            mcp_port: 41773,
            maintenance_enabled: true,
            relays: None,
            mesh_seeds: BTreeSet::new(),
        }
    }
}

impl NodeSettings {
    /// The relays the sync endpoint uses under these settings.
    pub fn effective_relays(&self) -> Vec<RelayUrl> {
        match &self.relays {
            Some(relays) => relays.iter().cloned().collect(),
            None => DEFAULT_RELAYS
                .iter()
                .map(|url| parse_relay(url).expect("the app default relay is a valid relay URL"))
                .collect(),
        }
    }

    /// Whether a running sync session can keep these settings' predecessor:
    /// maintenance and relays shape the session, so a change to either
    /// recycles it. The MCP port applies after restart and is not compared.
    /// The peer-layer mesh configuration derived from [`Self::mesh_seeds`].
    /// Empty `mesh_seeds` returns `None` (mesh off).
    pub fn effective_mesh(&self) -> Option<triblespace_net::peer::MeshPeerConfig> {
        if self.mesh_seeds.is_empty() {
            return None;
        }
        let seeds = self
            .mesh_seeds
            .iter()
            .map(|invite| parse_mesh_seed(invite).expect("stored mesh seed is a valid invite"))
            .collect();
        Some(triblespace_net::peer::MeshPeerConfig::with_seeds(seeds))
    }

    pub fn same_session(&self, next: &NodeSettings) -> bool {
        self.maintenance_enabled == next.maintenance_enabled
            && self.effective_relays() == next.effective_relays()
            && self.mesh_seeds == next.mesh_seeds
    }
}

/// A short human description of the relay setting, for reports.
pub(crate) fn relays_label(value: &NodeSettings) -> String {
    match &value.relays {
        None => "default".to_owned(),
        Some(relays) if relays.is_empty() => "off".to_owned(),
        Some(relays) => relays
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Parse one `iroh-mesh` seed invite (`<64-hex-handle>@<ip:port>[,...]`).
pub fn parse_mesh_seed(text: &str) -> Result<triblespace_net::peer::MeshInvite> {
    text.trim()
        .parse()
        .map_err(|error| anyhow::anyhow!("mesh seed {text:?} is not a valid invite: {error}"))
}

/// Parse one relay URL as written by an operator: an absolute http(s) URL
/// with a host, as iroh's [`RelayUrl`] understands it.
pub fn parse_relay(text: &str) -> Result<RelayUrl> {
    let url: RelayUrl = text
        .trim()
        .parse()
        .map_err(|error| anyhow::anyhow!("relay {text:?} is not a valid URL: {error}"))?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none_or(str::is_empty) {
        bail!("relay {text:?} must be an http or https URL with a host");
    }
    Ok(url)
}

/// One settings revision superseding `previous`. Relays travel as one
/// `relay` fact per URL; `relays_explicit` marks a stated (possibly empty)
/// list, and is absent when relays are left to the app default.
pub(crate) fn settings_entity(value: &NodeSettings, previous: Vec<Id>) -> Fragment {
    let relays: Vec<String> = value
        .relays
        .iter()
        .flatten()
        .map(ToString::to_string)
        .collect();
    let mesh_seeds: Vec<String> = value.mesh_seeds.iter().cloned().collect();
    entity! {
        config::anchor: attrs::NODE_SETTINGS,
        attrs::mcp_port: value.mcp_port,
        attrs::maintenance_enabled: value.maintenance_enabled,
        attrs::relays_explicit?: value.relays.as_ref().map(|_| true),
        attrs::relay*: relays,
        attrs::mesh_seed*: mesh_seeds,
        metadata::supersedes*: previous,
    }
}

pub(crate) fn with_close_error(error: anyhow::Error, close: Result<()>) -> anyhow::Error {
    match close {
        Ok(()) => error,
        Err(close) => error.context(format!("cleanup also failed: {close:#}")),
    }
}

pub(crate) fn read_only_snapshot(path: &Path, signer: VerifyingKey) -> Result<PileSnapshot> {
    read_only_snapshot_as(path, faculties::storage::Host::Legacy(signer))
}

/// [`read_only_snapshot`] as `host`: a legacy key; a switched node's H and
/// retained key, whose fold believes H's keyed ATTACHes and the retained
/// key's MERGEs and ATTACHes on legacy collections only; or a typed-only H.
pub(crate) fn read_only_snapshot_as(path: &Path, host: faculties::storage::Host) -> Result<PileSnapshot> {
    let file = PileFile::open_read_only(path)
        .with_context(|| format!("open pile read-only {}", path.display()))?;
    let mut pile = match host {
        faculties::storage::Host::Legacy(signer) => Pile::with_host(file, Some(signer)),
        faculties::storage::Host::Keyed(handle) => Pile::with_keyed_host(file, handle),
        faculties::storage::Host::Switched { place, handle } => {
            Pile::with_switched_hosts(file, place, handle)
        }
    };
    let snapshot = pile.snapshot().map_err(anyhow::Error::from);
    let closed = pile.close().context("close read-only pile");
    match (snapshot, closed) {
        (Ok(snapshot), Ok(())) => Ok(snapshot),
        (Ok(_), Err(close)) => Err(close),
        (Err(error), closed) => Err(with_close_error(error, closed)),
    }
}

pub(crate) fn reporting_revisions(facts: &TribleSet, anchor: Id) -> Vec<Id> {
    let order = ObservationOrder::new(facts, metadata::supersedes.id());
    find!(revision: Id, and!(
        pattern!(facts, [{ ?revision @ config::anchor: anchor }]),
        maximal(revision, &order),
    ))
    .collect()
}

pub(crate) fn report_destination(
    snapshot: &PileSnapshot,
    handle: CollectionHandle,
    writer: &NodeWriter,
) -> Result<Collection<blobencodings::SimpleArchive>> {
    let collection =
        Collection::open(snapshot, handle).context("open native reporting destination")?;
    let facts: TribleSet = snapshot.get(handle)?;
    if descriptor::source(&facts)?.is_some() {
        bail!("reporting destination must be a source collection");
    }
    if !writer.writes(snapshot, collection)? {
        bail!("node key lacks WRITE admission to the reporting destination");
    }
    Ok(collection)
}

/// A frozen native observation. Query results are computed where requested.
#[derive(Clone)]
pub struct ConfigView {
    pub(crate) observed: CollectionSnapshot<PileSnapshot, blobencodings::SimpleArchive>,
    // Exact read interests, including failed text reads, never copied values.
    text_reads: Arc<Mutex<StoreDependencies>>,
}

impl ConfigView {
    /// Descriptor-only bundle members are discovery seeds, not permissions.
    pub fn workspace_roots(&self) -> Result<Vec<CollectionHandle>> {
        let facts = self.facts()?;
        Ok(find!(root: CollectionHandle, pattern!(&facts, [
            { _?workspace @ metadata::tag: attrs::WORKSPACE, attrs::workspace_route: _?route },
            { _?route @ config::selects: ?root },
        ]))
        .collect())
    }

    /// Current understood role bindings for the node's maintenance owner.
    /// Recomputed from persisted workspace revisions, not a separate registry.
    pub(crate) fn maintenance_routes(&self) -> Result<Vec<(Id, CollectionHandle)>> {
        let mut routes = Vec::new();
        for revision in self.workspace_ids()? {
            // Match enrolled_roots: an unsupported/conflicting binding is
            // reported by Config inspection, not guessed by maintenance.
            if let Ok(Some(workspace)) = self.runtime_workspace(revision) {
                routes.extend(workspace.routes);
            }
        }
        routes.sort_unstable();
        routes.dedup();
        Ok(routes)
    }

    pub(crate) fn text_dependencies(&self) -> StoreDependencies {
        self.text_reads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn from_snapshot(
        snapshot: PileSnapshot,
        collection: Collection<blobencodings::SimpleArchive>,
    ) -> Result<Self> {
        Ok(Self {
            observed: snapshot.collection_acquiring(collection)?,
            text_reads: Default::default(),
        })
    }
    pub(crate) fn text(
        &self,
        handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
    ) -> Result<String> {
        self.text_reads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .blobs
            .insert(Inline::new(handle.raw));
        let text: View<str> = self
            .observed
            .snapshot()
            .get(handle)
            .context("read configuration text")?;
        Ok(text.to_string())
    }

    pub(crate) fn is_current(&self, snapshot: &PileSnapshot) -> bool {
        self.observed.is_current(snapshot)
            && snapshot.changes_for(
                self.observed.snapshot(),
                &self
                    .text_reads
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
            ) == StoreChanges::NONE
    }

    /// Native facts are exposed for typed inspection, not serialized config.
    pub fn facts(&self) -> Result<TribleSet> {
        self.observed
            .view()
            .context("read node configuration facts")
    }

    /// A transport precondition, not a blob handle or an authority. Native
    /// foundations stay private; no per-client settings cache is retained.
    pub(crate) fn observation(&self) -> Result<String> {
        let mut hash = blake3::Hasher::new_derive_key("Erlkonig Config observation v1");
        let support = self.observed.support()?;
        hash.update(&support.collection().handle().raw);
        for member in support.members() {
            hash.update(&member.raw);
        }
        // Labels are outside the Config archive. Include their readability so
        // an observation made while a blob was missing cannot edit the newly
        // readable workspace. Hash only; never export these bearer handles.
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let names = find!((state: Id, name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>), and!(
            or!(
                pattern!(&facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                    attrs::enrolled: true, metadata::name: ?name }]),
                pattern!(&facts, [{ ?state @ config::anchor: attrs::SYNC_TELEMETRY,
                    triblespace_net::telemetry::attrs::worker: ?name }]),
            ),
            maximal(state, &order),
        )).map(|(_, name)| name).collect::<std::collections::BTreeSet<_>>();
        for name in names {
            hash.update(&name.raw);
            hash.update(&[u8::from(self.text(name).is_ok())]);
        }
        Ok(hash.finalize().to_hex().to_string())
    }

    /// Keep the local configuration endpoint available when other settings
    /// conflict. Only an agreed current port is selected; an uninterpretable
    /// port uses the well-known recovery port without choosing a settings fork.
    pub(crate) fn mcp_port(&self) -> Result<u16> {
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let mut ports = std::collections::BTreeSet::new();
        for state in find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ config::anchor: attrs::NODE_SETTINGS }]),
            maximal(state, &order),
        )) {
            let values: Vec<_> = find!(port: u16,
                pattern!(&facts, [{ state @ attrs::mcp_port: ?port }])).collect();
            if values.is_empty() {
                return Ok(NodeSettings::default().mcp_port);
            }
            ports.extend(values);
        }
        Ok(if ports.len() == 1 { *ports.first().unwrap() } else { NodeSettings::default().mcp_port })
    }

    pub fn settings(&self) -> Result<NodeSettings> {
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let states: Vec<Id> = find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ config::anchor: attrs::NODE_SETTINGS }]),
            maximal(state, &order),
        ))
        .collect();
        if states.is_empty() {
            if exists!(pattern!(&facts, [{ _?state @ config::anchor: attrs::NODE_SETTINGS }])) {
                bail!("node settings have no interpretable current revision");
            }
            return Ok(NodeSettings::default());
        }
        let mut candidates = Vec::new();
        for state in states {
            let before = candidates.len();
            let relays = self.relays_in(&facts, state)?;
            let mesh_seeds = self.mesh_seeds_in(&facts, state)?;
            for (mcp_port, maintenance_enabled) in find!(
                (port: u16, maintain: bool),
                pattern!(&facts, [{ state @ attrs::mcp_port: ?port,
                    attrs::maintenance_enabled: ?maintain }])
            ) {
                candidates.push(NodeSettings {
                    mcp_port,
                    maintenance_enabled,
                    relays: relays.clone(),
                    mesh_seeds: mesh_seeds.clone(),
                });
            }
            if candidates.len() == before {
                bail!(
                    "node settings revision {state:X} is incomplete; explicit settings migration or reconciliation required"
                );
            }
        }
        let first = candidates.first().context("no understood node settings")?;
        if candidates.iter().any(|value| value != first) {
            bail!(
                "node settings have conflicting current configurations; explicitly reconcile before activation"
            );
        }
        Ok(first.clone())
    }

    /// The relays one settings revision states: `None` when it leaves them
    /// unset. Every `relay` fact counts (open world); one that is not a
    /// relay URL makes the revision uninterpretable rather than skipped.
    fn relays_in(&self, facts: &TribleSet, state: Id) -> Result<Option<BTreeSet<RelayUrl>>> {
        let urls: Vec<_> = find!(
            url: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ state @ attrs::relay: ?url }])
        )
        .collect();
        let explicit = exists!(pattern!(facts, [{ state @ attrs::relays_explicit: true }]));
        if urls.is_empty() && !explicit {
            return Ok(None);
        }
        let mut relays = BTreeSet::new();
        for url in urls {
            // The outer context alone reaches MCP readers; it never names the
            // text handle.
            let text = self.text(url).with_context(|| {
                format!("node settings revision {state:X} names a relay whose text is not resident")
            })?;
            let relay = parse_relay(&text)
                .map_err(|error| anyhow::anyhow!("node settings revision {state:X}: {error}"))?;
            relays.insert(relay);
        }
        Ok(Some(relays))
    }

    /// The relay setting all current settings revisions agree on, for an
    /// edit that keeps relays as observed while it reconciles other fields.
    pub(crate) fn current_relays(&self) -> Result<Option<BTreeSet<RelayUrl>>> {
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let mut seen = Vec::new();
        for state in find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ config::anchor: attrs::NODE_SETTINGS }]),
            maximal(state, &order),
        )) {
            let relays = self.relays_in(&facts, state)?;
            if !seen.contains(&relays) {
                seen.push(relays);
            }
        }
        match seen.len() {
            0 => Ok(None),
            1 => Ok(seen.pop().unwrap()),
            _ => bail!(
                "current node settings revisions disagree on relays; pass relays explicitly (null for the app default)"
            ),
        }
    }

    fn mesh_seeds_in(&self, facts: &TribleSet, state: Id) -> Result<BTreeSet<String>> {
        let mut seeds = BTreeSet::new();
        for handle in find!(
            invite: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ state @ attrs::mesh_seed: ?invite }])
        ) {
            let text = self
                .text(handle)
                .with_context(|| format!("settings revision {state:X} mesh_seed text missing"))?;
            let invite = parse_mesh_seed(&text)
                .with_context(|| format!("settings revision {state:X} has an invalid mesh_seed"))?;
            seeds.insert(invite.to_string());
        }
        Ok(seeds)
    }

    /// The `mesh_seeds` setting all current settings revisions agree on, for an
    /// edit that keeps `mesh_seeds` as observed while reconciling other fields.
    pub(crate) fn current_mesh_seeds(&self) -> Result<BTreeSet<String>> {
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let mut seen = Vec::new();
        for state in find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ config::anchor: attrs::NODE_SETTINGS }]),
            maximal(state, &order),
        )) {
            let seeds = self.mesh_seeds_in(&facts, state)?;
            if !seen.contains(&seeds) {
                seen.push(seeds);
            }
        }
        match seen.len() {
            0 => Ok(BTreeSet::new()),
            1 => Ok(seen.pop().unwrap()),
            _ => bail!(
                "current node settings revisions disagree on mesh_seeds; pass mesh_seeds explicitly ([] to turn mesh off)"
            ),
        }
    }

    /// Exact collection handles explicitly trusted by this host (in its private
    /// `config` collection) to authorize native loaded-faculty execution, plus
    /// any handles whose maximal trust observations conflict (excluded from
    /// `trusted`, i.e. fail closed, while remaining visible for inspection).
    pub fn trusted_faculty_collection_status(
        &self,
    ) -> Result<(
        std::collections::BTreeSet<CollectionHandle>,
        std::collections::BTreeSet<CollectionHandle>,
    )> {
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let mut by_handle: BTreeMap<CollectionHandle, Vec<bool>> = BTreeMap::new();
        for (_state, handle, enrolled) in find!(
            (state: Id, handle: CollectionHandle, enrolled: bool),
            and!(
                pattern!(&facts, [{ ?state @
                    metadata::tag: attrs::TRUSTED_FACULTY_COLLECTION,
                    attrs::trusted_faculty_collection: ?handle,
                    attrs::enrolled: ?enrolled,
                }]),
                maximal(state, &order),
            )
        ) {
            by_handle.entry(handle).or_default().push(enrolled);
        }
        let mut trusted = std::collections::BTreeSet::new();
        let mut conflicted = std::collections::BTreeSet::new();
        for (handle, flags) in by_handle {
            let has_true = flags.iter().any(|flag| *flag);
            let has_false = flags.iter().any(|flag| !*flag);
            if has_true && has_false {
                conflicted.insert(handle);
            } else if has_true {
                trusted.insert(handle);
            }
        }
        Ok((trusted, conflicted))
    }

    /// Exact collection handles explicitly trusted by this host (in its private
    /// `config` collection) to authorize native loaded-faculty execution.
    /// Conflicting maximal heads for one handle fail closed (excluded).
    pub fn trusted_faculty_collections(
        &self,
    ) -> Result<std::collections::BTreeSet<CollectionHandle>> {
        Ok(self.trusted_faculty_collection_status()?.0)
    }

    /// Exact current revision IDs, never a global or per-session selection.
    /// Resolving each ID remains fallible: unknown/conflicting settings are
    /// visible as unavailable rather than falling back to another workspace.
    pub fn workspace_ids(&self) -> Result<Vec<Id>> {
        Ok(faculties::workspace::revision_ids(&self.facts()?))
    }

    /// Resolve once on a frozen Config observation. Downstream requests keep
    /// using the exact revision and therefore cannot be retargeted mid-call.
    pub fn select_workspace(&self, selector: &str) -> Result<Workspace> {
        self.runtime_workspace(self.workspace_pin(selector)?)?.context("workspace revision is unavailable")
    }

    pub(crate) fn workspace_pin(&self, selector: &str) -> Result<Id> {
        anyhow::ensure!(!selector.trim().is_empty(), "workspace selector is empty");
        let facts = self.facts()?;
        let label = faculties::schemas::compass::text_handle(selector);
        // Include former names and withdrawn anchors. Reusing an old label
        // must never redirect a previously configured writer.
        let anchors = find!(anchor: Id, pattern!(&facts, [{
            _?revision @ metadata::tag: attrs::WORKSPACE, metadata::name: label,
            config::anchor: ?anchor
        }])).collect::<std::collections::BTreeSet<_>>();
        if let Some(id) = Id::from_hex(selector) {
            anyhow::ensure!(anchors.is_empty(), "workspace ID collides with a label");
            return Ok(id);
        }
        let &anchor = anchors.first().context("unknown workspace name")?;
        anyhow::ensure!(anchors.len() == 1,
            "workspace name is ambiguous across anchors; choose an exact revision");
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let heads = find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                config::anchor: anchor }]), maximal(state, &order),
        )).collect::<Vec<_>>();
        let &[head] = heads.as_slice() else {
            bail!("workspace has no unique current head");
        };
        anyhow::ensure!(exists!(pattern!(&facts, [{ head @ attrs::enrolled: true }])),
            "workspace is no longer enrolled");
        Ok(head)
    }

    /// Resolve the requested revision at the point of use. Editing
    /// a workspace or changing its managed path/key withdraws old authority;
    /// an obsolete ID never redirects to a replacement revision.
    /// This only queries node facts; it does not open the managed pile/key.
    pub(crate) fn anchor_supersedes(&self, anchor: Id, revision: Id) -> Result<bool> {
        let facts = self.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        Ok(find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                config::anchor: anchor }]),
            state.is(revision.to_inline()),
            maximal(state, &order),
        ))
        .next()
        .is_some())
    }

    /// Bridge one directly selected destination to the existing native adapters.
    /// The role vocabulary belongs to the running tools, never to the saved revision.
    /// Use only for runtime selection. Config edits and migration need the saved shape.
    pub fn runtime_workspace(&self, id: Id) -> Result<Option<Workspace>> {
        Ok(self.saved_workspace(id)?.map(|(mut workspace, destination)| {
            if let Some(root) = destination {
                workspace.routes = crate::workspace::roles().into_iter()
                    .map(|(role, _)| (role, root)).collect();
            }
            workspace
        }))
    }

    /// Keep a direct destination separate from explicitly saved role bindings.
    pub(crate) fn saved_workspace(&self, id: Id) -> Result<Option<(Workspace, Option<CollectionHandle>)>> {
        let facts = self.facts()?;
        let Some(root) = faculties::workspace::project_destination(&facts, id)? else {
            return Ok(faculties::workspace::resolve_revision(&facts, id, |label| self.text(label))?
                .map(|workspace| (workspace, None)));
        };
        // project_destination already checked that this observation has exactly
        // one current identity and one unambiguous destination.
        let (anchor, label) = find!((anchor: Id, label: faculties::schemas::compass::TextHandle),
            pattern!(&facts, [{ id @ config::anchor: ?anchor, metadata::name: ?label }]))
            .next().context("missing workspace identity")?;
        Ok(Some((Workspace {
            id,
            anchor,
            label: self.text(label)?,
            routes: BTreeMap::new(),
        }, Some(root))))
    }

    pub fn workspace(&self, revision: Id) -> Result<Option<Workspace>> {
        self.workspace_revision(revision)
    }

    /// The app and its pinned faculty sessions resolve the same revision.
    /// Keep label reads on this observation so dependency tracking sees them.
    pub fn workspace_revision(&self, revision: Id) -> Result<Option<Workspace>> {
        faculties::workspace::resolve_revision(&self.facts()?, revision, |label| self.text(label))
    }
}

pub struct NodeStore {
    pub(crate) pile: faculties::storage::SharedPile,
    owns_pile: bool,
    /// What the node writes as: its legacy key, or on a switched node its
    /// typed key, whose configuration is the keyed successor.
    pub(crate) writer: NodeWriter,
    pub(crate) config: Collection<blobencodings::SimpleArchive>,
    pub(crate) metrics: Collection<blobencodings::SimpleArchive>,
    host_models_collection: Option<CollectionHandle>,
    last_config: Option<ConfigView>,
}

impl NodeStore {
    /// Open only an already-prepared node pile. The passed writer is the
    /// bootstrap key, not an ambient environment variable or a managed key.
    /// A switched node's pile is opened as its keyed host H.
    pub fn open(path: &Path, writer: impl Into<NodeWriter>) -> Result<Self> {
        let writer = writer.into();
        let pile = writer.open_pile(path)?;
        Self::from_pile(pile, writer)
    }

    /// [`Self::open`] as the writer the node key directory holding `key`
    /// holds ([`NodeWriter::load`]).
    pub fn open_node(path: &Path, key: &Path) -> Result<Self> {
        Self::open(path, NodeWriter::load(key)?)
    }

    pub(crate) fn from_pile(pile: Pile, writer: impl Into<NodeWriter>) -> Result<Self> {
        Self::from_pile_owned(faculties::storage::SharedPile::new(pile), true, writer.into())
    }

    pub(crate) fn from_shared_pile(
        pile: faculties::storage::SharedPile,
        writer: NodeWriter,
    ) -> Result<Self> {
        Self::from_pile_owned(pile, false, writer)
    }

    fn from_pile_owned(
        mut pile: faculties::storage::SharedPile,
        owns_pile: bool,
        writer: NodeWriter,
    ) -> Result<Self> {
        let opened = (|| -> Result<_> {
            let config = match &writer {
                NodeWriter::Legacy(signer) => {
                    let config = faculties::collection_names::open(
                        &mut pile,
                        faculties::schemas::config::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                    )?;
                    debug_assert_eq!(
                        config.handle(),
                        faculties::config::handle(signer.verifying_key())
                    );
                    config
                }
                // The keyed successor of the configuration: READ and WRITE
                // bound to the node's own typed key alone. Never the legacy
                // config, which stays readable for history only.
                NodeWriter::Keyed(keyed) => {
                    use triblespace::core::collection::selection::keyed_config_descriptor;
                    let descriptor = keyed_config_descriptor(keyed.public_key())
                        .map_err(|error| anyhow::anyhow!("keyed configuration: {error}"))?;
                    let config = pile
                        .register_collection::<blobencodings::SimpleArchive>(descriptor)
                        .map_err(|error| {
                            anyhow::anyhow!("register the keyed configuration: {error:?}")
                        })?;
                    debug_assert_eq!(config.handle(), writer.config_handle()?);
                    config
                }
            };
            let metrics = writer.private_collection(&mut pile, "erlkonig-metrics")?;
            Ok((config, metrics))
        })();
        let (config, metrics) = match opened {
            Ok(collections) => collections,
            Err(error) => {
                let closed = if owns_pile {
                    pile.close().context("close node pile")
                } else {
                    Ok(())
                };
                return Err(with_close_error(error, closed));
            }
        };
        Ok(Self {
            pile,
            owns_pile,
            writer,
            config,
            metrics,
            host_models_collection: None,
            last_config: None,
        })
    }

    /// Set a host-local in-memory `models` collection handle attached to
    /// host `Storage` instances (never persisted to Config, never injected
    /// into `Workspace.routes`, and never carried into workspace destinations).
    pub(crate) fn set_host_models_collection(&mut self, root: Option<CollectionHandle>) {
        self.host_models_collection = root;
    }

    pub(crate) fn host_models_collection(&self) -> Option<CollectionHandle> {
        self.host_models_collection
    }

    pub fn config(&mut self) -> Result<ConfigView> {
        self.pile.refresh().context("refresh node pile")?;
        let snapshot = self.pile.snapshot()?;
        let view = ConfigView {
            observed: snapshot.collection_acquiring(self.config)?,
            text_reads: Default::default(),
        };
        // Demand the native facts now, so an unavailable observation never
        // looks like an empty-but-valid configuration to the controller.
        view.facts()?;
        Ok(view)
    }

    pub fn config_changed(&mut self, view: &ConfigView) -> Result<bool> {
        if view.observed.cover().collection().handle() != self.config.handle() {
            bail!("configuration observation belongs to a different node");
        }
        self.pile.refresh().context("refresh node pile")?;
        let snapshot = self.pile.snapshot()?;
        if view.is_current(&snapshot) {
            return Ok(false);
        }
        // A keyed collection watches all blob arrivals for late signatures.
        // Draining a resident writes unrelated blobs between the two edit
        // checks. Only a blob-only invalidation may be a false alarm here.
        let before = view.observed.snapshot();
        if !matches!(self.writer, NodeWriter::Keyed(_))
            || snapshot.changes_for(before, &view.text_dependencies()) != StoreChanges::NONE
        {
            return Ok(true);
        }
        let mut evidence = StoreDependencies::default();
        evidence.records.insert(
            triblespace::core::collection::CollectionRecordSelector::Collection(self.config.handle()),
        );
        evidence.capability_proofs = true;
        if snapshot.changes_for(before, &evidence) != StoreChanges::BLOBS {
            return Ok(true);
        }
        // Re-evaluate admission and require the same authorized foundations
        // and readable facts. Any acquisition error still aborts the edit.
        let current = ConfigView::from_snapshot(snapshot, self.config)?;
        Ok(current.observed.cover() != view.observed.cover() || current.facts()? != view.facts()?)
    }

    pub fn poll_config(&mut self) -> Result<Option<ConfigView>> {
        // Any failed observation clears the last successful delivery. After
        // recovery even unchanged settings must be presented again, because
        // the controller stopped services when configuration became unknown.
        let previous = self.last_config.take();
        self.pile.refresh().context("refresh node pile")?;
        let snapshot = self.pile.snapshot()?;
        if previous
            .as_ref()
            .is_some_and(|view| view.is_current(&snapshot))
        {
            self.last_config = previous;
            return Ok(None);
        }
        let view = ConfigView {
            observed: snapshot.collection_acquiring(self.config)?,
            text_reads: Default::default(),
        };
        view.facts()?;
        self.last_config = Some(view.clone());
        Ok(Some(view))
    }

    pub fn put_mcp_port(&mut self, expected: &ConfigView, port: u16) -> Result<Id> {
        let mut value = expected.settings()?;
        value.mcp_port = port;
        self.put_settings(expected, &value)
    }

    /// A stale-view guard, not CAS: racing writers remain concurrent heads.
    pub fn put_settings(&mut self, expected: &ConfigView, value: &NodeSettings) -> Result<Id> {
        if self.config_changed(expected)? {
            bail!("node configuration changed since this edit was opened; reload before saving");
        }
        let facts = expected.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let previous: Vec<Id> = find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ config::anchor: attrs::NODE_SETTINGS }]),
            maximal(state, &order),
        ))
        .collect();
        let fragment = settings_entity(value, previous);
        let id = fragment.root().expect("settings entity has a root");
        self.writer.commit(&mut self.pile, self.config, fragment)?;
        self.pile.flush()?;
        Ok(id)
    }

    /// Select or decline maintenance of one attached collection on this node.
    /// Declining leaves the target registered and readable; this node simply
    /// stops building and extending it. Re-selecting resumes upkeep.
    pub fn set_maintenance_selection(
        &mut self,
        expected: &ConfigView,
        target: CollectionHandle,
        maintained: bool,
    ) -> Result<()> {
        use triblespace::core::collection::selection;
        if self.config_changed(expected)? {
            bail!("node configuration changed since this edit was opened; reload before saving");
        }
        match &self.writer.clone() {
            NodeWriter::Legacy(signer) => {
                selection::write_maintenance_selection(
                    &mut self.pile, self.config, signer, target, maintained,
                )?;
            }
            NodeWriter::Keyed(keyed) => {
                self.require_config_write()?;
                selection::write_keyed_maintenance_selection(
                    &mut self.pile, self.config, keyed.signer(), target, maintained,
                )
                .map_err(|error| anyhow::anyhow!("write maintenance selection: {error:?}"))?;
            }
        }
        self.pile.flush()?;
        Ok(())
    }

    /// Explicitly trust or revoke one collection handle in this host's private
    /// `config` collection for authorizing native loaded-faculty execution.
    pub fn set_trusted_faculty_collection(
        &mut self,
        expected: &ConfigView,
        collection: CollectionHandle,
        trusted: bool,
    ) -> Result<Id> {
        if self.config_changed(expected)? {
            bail!("node configuration changed since this edit was opened; reload before saving");
        }
        let facts = expected.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let previous: Vec<Id> = find!(
            state: Id,
            and!(
                pattern!(&facts, [{ ?state @
                    metadata::tag: attrs::TRUSTED_FACULTY_COLLECTION,
                    attrs::trusted_faculty_collection: collection,
                }]),
                maximal(state, &order),
            )
        )
        .collect();
        let fragment = entity! {
            metadata::tag: attrs::TRUSTED_FACULTY_COLLECTION,
            attrs::trusted_faculty_collection: collection,
            attrs::enrolled: trusted,
            metadata::supersedes*: previous,
        };
        let id = fragment
            .root()
            .expect("trusted faculty collection entity has a root");
        self.writer.commit(&mut self.pile, self.config, fragment)?;
        self.pile.flush()?;
        Ok(id)
    }

    /// Save only after explicit UI action. The exact binding and routes are
    /// facts in this revision; no managed-pile settings are changed here.
    /// Create a usable private bundle only on Save. All descriptors are built
    /// in memory and travel in the one configuration publication; cancellation
    /// and validation failures append nothing. Label edits never rename roots.
    pub fn create_workspace(&mut self, expected: &ConfigView, label: &str) -> Result<Id> {
        let mut workspace = Workspace::new(label.trim());
        let mut staging = triblespace::core::repo::memoryrepo::MemoryStore::default();
        for (role, name) in faculties::collection_names::table() {
            use triblespace::core::capability::policy;
            use triblespace::core::collection::records as descriptor;
            // The opaque bundle tag gives equally named bundles separate
            // identity; the readable name need not carry a protocol ID.
            let collection: Collection<blobencodings::SimpleArchive> = staging.register_collection(entity! {
                metadata::tag*: [descriptor::KIND_COLLECTION_DESCRIPTOR, workspace.anchor],
                descriptor::collection_name: format!("{} · {}", label.trim(), name),
                attrs::collection_role: role,
                policy::resource_policy*: self.writer.private_bindings()?,
                descriptor::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            })?;
            workspace.routes.insert(role, collection.handle());
        }
        self.publish_workspace(expected, &workspace, staging)
    }

    /// One fresh or already admitted source for a project. Publish only the
    /// local binding and selection; an existing grant is never widened.
    pub(crate) fn create_project(
        &mut self,
        expected: &ConfigView,
        label: &str,
        collection: Option<CollectionHandle>,
    ) -> Result<Id> {
        self.create_project_with_quorum(expected, label, collection, None)
    }

    pub(crate) fn create_project_with_quorum(
        &mut self,
        expected: &ConfigView,
        label: &str,
        collection: Option<CollectionHandle>,
        quorum: Option<(&[String], u32)>,
    ) -> Result<Id> {
        let (mut workspace, root, staging) =
            self.project_source(expected, label, collection, quorum)?;
        workspace.routes = faculties::collection_names::table()
            .into_iter()
            .filter(|(role, _)| !crate::workspace::is_protected_role(*role))
            .map(|(role, _)| (role, root))
            .collect();
        self.publish_workspace(expected, &workspace, staging)
    }

    pub(crate) fn create_direct_workspace(
        &mut self,
        expected: &ConfigView,
        label: &str,
        collection: Option<CollectionHandle>,
    ) -> Result<Id> {
        self.create_direct_workspace_with_quorum(expected, label, collection, None)
    }

    pub(crate) fn create_direct_workspace_with_quorum(
        &mut self,
        expected: &ConfigView,
        label: &str,
        collection: Option<CollectionHandle>,
        quorum: Option<(&[String], u32)>,
    ) -> Result<Id> {
        let (workspace, root, staging) =
            self.project_source(expected, label, collection, quorum)?;
        self.publish_selection(expected, &workspace, Some(root), staging)
    }

    fn project_source(
        &self,
        expected: &ConfigView,
        label: &str,
        collection: Option<CollectionHandle>,
        quorum: Option<(&[String], u32)>,
    ) -> Result<(Workspace, CollectionHandle, triblespace::core::repo::memoryrepo::MemoryStore)> {
        use triblespace::core::capability::policy;
        use triblespace::core::collection::records;

        let workspace = Workspace::new(label.trim());
        let mut staging = triblespace::core::repo::memoryrepo::MemoryStore::default();
        let root = if let Some(handle) = collection {
            if quorum.is_some() {
                bail!("quorum policy applies only when minting a new destination or collection ('new')");
            }
            let discovery = crate::workspace::Discovery::from_snapshot(
                expected.observed.snapshot().clone(),
                self.writer.id(),
            );
            discovery.select_root(handle)?.handle
        } else {
            let bindings = match quorum {
                Some((roots, threshold)) => {
                    self.writer
                        .quorum_bindings(expected.observed.snapshot(), roots, threshold)?
                }
                None => self.writer.private_bindings()?,
            };
            let source: Collection<blobencodings::SimpleArchive> = staging.register_collection(entity! {
                metadata::tag*: [records::KIND_COLLECTION_DESCRIPTOR, workspace.anchor],
                records::collection_name: workspace.label.as_str(),
                policy::resource_policy*: bindings,
                records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            })?;
            source.handle()
        };
        Ok((workspace, root, staging))
    }

    /// Consolidate all non-protected project roles of an existing workspace
    /// into one single collection (`target = None` mints a fresh private
    /// collection on `apply`; `Some(h)` carries into an already admitted
    /// writable collection).
    ///
    /// Safety invariants:
    /// - Preserves the exact role-ID set of the workspace (including `erp`,
    ///   `faculty`, `faculty-selection`, and opaque custom 32-hex roles); only
    ///   eligible non-protected role destinations change.
    /// - Keeps protected roles (`Memory`, `Archive`, `Spawn`, `Secrets`,
    ///   `OrientReceipts`, `Models`, `SwarmHealth`, etc.) untouched on their
    ///   original handles and refuses if ANY eligible source handle or explicit
    ///   target handle aliases a protected role in this or any other current
    ///   workspace, or aliases this node's configured `health_reporting` or
    ///   `sync_telemetry` destination.
    /// - When `apply == false` (dry-run), writes zero bytes to `self.pile`.
    /// - Checks `config_changed(expected)` before writing any bytes.
    /// - Refuses `apply == true` on any blocker (incomplete source signatures,
    ///   undecided source/target claims, unreadable source policy, unresident
    ///   direct commit archives, unadmitted target writer).
    /// - After carrying, re-surveys and proves `missing == 0`,
    ///   `outstanding == 0`, and admitted-reader readability before publishing
    ///   the updated workspace revision.
    pub(crate) fn consolidate_workspace(
        &mut self,
        expected: &ConfigView,
        revision: Id,
        target: Option<CollectionHandle>,
        apply: bool,
    ) -> Result<WorkspaceConsolidationReport> {
        if self.config_changed(expected)? {
            bail!("node configuration changed since inspection; call config_inspect before consolidating");
        }
        let workspace = expected
            .workspace(revision)?
            .context("workspace is no longer current; call config_inspect")?;

        // Collect all handles assigned to protected roles across EVERY current
        // workspace on this node, plus the node's own direct telemetry/health
        // reporting destinations, so neither a same-workspace nor cross-workspace
        // handle alias can fold private history, model weights, or node telemetry
        // into a shared project collection.
        let mut protected_roots = BTreeSet::new();
        for current_rev in expected.workspace_ids()? {
            let (current_ws, destination) = expected.saved_workspace(current_rev)?.with_context(|| {
                format!(
                    "current workspace {current_rev:X} cannot be interpreted; resolve before consolidating"
                )
            })?;
            // A direct destination can hold any domain, including protected
            // history. A restricted consolidation must not fold it in merely
            // because it has no saved role anchors.
            protected_roots.extend(destination);
            for (&role, &root) in &current_ws.routes {
                if crate::workspace::is_protected_role(role) {
                    protected_roots.insert(root);
                }
            }
        }
        if let Some(health_root) = expected
            .health_destination()
            .context("node health reporting destination cannot be interpreted; resolve before consolidating")?
        {
            protected_roots.insert(health_root);
        }
        if let Some(telemetry) = expected
            .sync_telemetry()
            .context("node sync telemetry destination cannot be interpreted; resolve before consolidating")?
        {
            protected_roots.insert(telemetry.root);
        }

        let mut eligible_roles: Vec<(Id, CollectionHandle)> = Vec::new();
        let mut kept_separate_roles: Vec<(Id, CollectionHandle)> = Vec::new();
        for (&role, &root) in &workspace.routes {
            if crate::workspace::is_protected_role(role) {
                kept_separate_roles.push((role, root));
            } else {
                if protected_roots.contains(&root) {
                    let role_label = crate::workspace::role_name(role)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{role:X}"));
                    bail!(
                        "refusing to consolidate workspace {:?}: eligible role {role_label} \
                         aliases protected collection blake3:{}; separate that route first",
                        workspace.label,
                        hex::encode(root.raw)
                    );
                }
                eligible_roles.push((role, root));
            }
        }
        if eligible_roles.is_empty() {
            bail!(
                "workspace {:?} has no eligible non-protected project roles to consolidate",
                workspace.label
            );
        }
        if let Some(target_handle) = target
            && protected_roots.contains(&target_handle)
        {
            bail!(
                "refusing to consolidate workspace {:?} into protected collection blake3:{}",
                workspace.label,
                hex::encode(target_handle.raw)
            );
        }

        let mut report = self.carry_workspace_sources(
            expected, &workspace, eligible_roles, kept_separate_roles, target, apply,
        )?;
        if apply {
            let root = report.target.context("applied carry has no destination")?;
            let mut updated = workspace;
            for &(role, _) in &report.eligible_roles {
                updated.routes.insert(role, root);
            }
            report.workspace_after = Some(self.publish_workspace(expected, &updated, Default::default())
                .with_context(|| format!(
                    "publish consolidated workspace revision ({} carried commit(s) were already appended to target blake3:{}; reinspect before retrying)",
                    report.carried_net_new, hex::encode(root.raw)
                ))?);
        }
        Ok(report)
    }

    /// Carry from a previously selected source set. Keep publication separate:
    /// the last pass after switching writers still needs the old sources.
    pub(crate) fn carry_workspace_sources(
        &mut self,
        expected: &ConfigView,
        workspace: &Workspace,
        eligible_roles: Vec<(Id, CollectionHandle)>,
        kept_separate_roles: Vec<(Id, CollectionHandle)>,
        target: Option<CollectionHandle>,
        apply: bool,
    ) -> Result<WorkspaceConsolidationReport> {
        use triblespace::core::capability::policy;
        use triblespace::core::collection::migration::{self, Scope};
        use triblespace::core::collection::records;

        let revision = workspace.id;
        let distinct_sources: Vec<CollectionHandle> = eligible_roles
            .iter()
            .map(|(_, root)| *root)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let snapshot = self.pile.snapshot()?;
        if let Some(target_handle) = target {
            let discovery =
                crate::workspace::Discovery::from_snapshot(snapshot.clone(), self.writer.id());
            let choice = discovery.select_root(target_handle)?;
            if !choice.read {
                bail!(
                    "this node is not admitted to READ target collection blake3:{}; refusing before carry",
                    hex::encode(target_handle.raw)
                );
            }
            let target_col =
                Collection::<blobencodings::SimpleArchive>::open(&snapshot, target_handle)
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "target collection blake3:{} is not an openable SimpleArchive collection: {error:?}",
                            hex::encode(target_handle.raw)
                        )
                    })?;
            if !self.writer.writes(&snapshot, target_col)? {
                bail!(
                    "this node's writer is not admitted to WRITE target collection blake3:{}",
                    hex::encode(target_handle.raw)
                );
            }
        }

        // Survey against the explicit target or a synthetic empty handle so dry-run
        // (and preflight validation on apply) writes zero bytes to the pile.
        let survey_target = target.unwrap_or_else(|| CollectionHandle::new([0; 32]));
        let mut legacy_keyed_sources = 0usize;
        let survey = match &self.writer {
            NodeWriter::Keyed(keyed) => migration::survey_keyed(
                &snapshot,
                &distinct_sources,
                survey_target,
                Some(keyed.handle()),
            )
            .map_err(|error| anyhow::anyhow!("survey keyed sources: {error}"))?,
            NodeWriter::Legacy(signing_key) => {
                use triblespace::core::repo::KeyedCommitRead;
                for &src in &distinct_sources {
                    if !snapshot
                        .keyed_commits(src)
                        .map_err(|error| anyhow::anyhow!("inspect keyed source commits: {error:?}"))?
                        .is_empty()
                    {
                        legacy_keyed_sources += 1;
                    }
                }
                migration::survey(
                    &snapshot,
                    &distinct_sources,
                    survey_target,
                    Some(signing_key.verifying_key()),
                )
                .map_err(|error| anyhow::anyhow!("survey legacy sources: {error:?}"))?
            }
        };

        let admitted_pairs = survey.carried(Scope::Admitted);
        // Existing content counts under any author, even when this signer
        // would still append a claim for it.
        let already_in_target = admitted_pairs.iter().filter(|pair| survey.holds(pair)).count();
        let net_new = survey.net_new(Scope::Admitted);
        let unadmitted_skipped = survey.unadmitted().len();
        let source_unavailable = survey.source_unavailable();
        let source_undecided = survey.source_undecided().len();
        let target_undecided = survey.undecided(Scope::Admitted).len();
        let unreadable_sources: Vec<CollectionHandle> = survey
            .sources()
            .iter()
            .filter(|s| !s.policy_readable())
            .map(|s| s.handle())
            .collect();
        let unresident_commit_archives = migration::unresident(&snapshot, &net_new)
            .map_err(|error| anyhow::anyhow!("check direct commit archive residency: {error:?}"))?;

        // Check existing commits already in `target` BEFORE appending a single
        // commit, so a commit-before-blob race on the destination refuses cleanly
        // without leaving partial carries or failing only at post-carry validation.
        let (target_unavailable, target_existing_undecided, target_unresident_archives) =
            if let Some(target_handle) = target {
                let mut sentinel_byte = 0u8;
                let sentinel = loop {
                    let candidate = CollectionHandle::new([sentinel_byte; 32]);
                    if candidate != target_handle {
                        break candidate;
                    }
                    sentinel_byte = sentinel_byte.wrapping_add(1);
                };
                let target_survey = match &self.writer {
                    NodeWriter::Keyed(_) => migration::survey_keyed(
                        &snapshot,
                        &[target_handle],
                        sentinel,
                        None,
                    )
                    .map_err(|error| anyhow::anyhow!("survey existing keyed target: {error}"))?,
                    NodeWriter::Legacy(_) => migration::survey(
                        &snapshot,
                        &[target_handle],
                        sentinel,
                        None,
                    )
                    .map_err(|error| anyhow::anyhow!("survey existing legacy target: {error:?}"))?,
                };
                let dest_admitted = target_survey.carried(Scope::Admitted);
                let dest_unresident = migration::unresident(&snapshot, &dest_admitted)
                    .map_err(|error| {
                        anyhow::anyhow!("check existing target commit archive residency: {error:?}")
                    })?;
                (
                    target_survey.source_unavailable(),
                    target_survey.source_undecided().len(),
                    dest_unresident,
                )
            } else {
                (0, 0, 0)
            };

        let mut blockers = Vec::new();
        if legacy_keyed_sources > 0 {
            blockers.push(format!(
                "{legacy_keyed_sources} source collection(s) hold keyed ML-DSA-44 commits that an unswitched legacy node cannot carry; switch this node before consolidating"
            ));
        }
        if !unreadable_sources.is_empty() {
            blockers.push(format!(
                "{} source collection(s) have an unreadable WRITE policy",
                unreadable_sources.len()
            ));
        }
        if source_unavailable > 0 {
            blockers.push(format!(
                "{source_unavailable} keyed source commit(s) await detached key/signature blobs"
            ));
        }
        if source_undecided > 0 {
            blockers.push(format!(
                "{source_undecided} keyed source pair(s) have undecided writer admission"
            ));
        }
        if target_undecided > 0 {
            blockers.push(format!(
                "{target_undecided} target claim(s) by this signer await detached key/signature blobs"
            ));
        }
        if unresident_commit_archives > 0 {
            blockers.push(format!(
                "{unresident_commit_archives} direct commit archive blob(s) to carry are not resident locally"
            ));
        }
        if target_unavailable > 0 {
            blockers.push(format!(
                "{target_unavailable} existing target commit(s) await detached key/signature blobs"
            ));
        }
        if target_existing_undecided > 0 {
            blockers.push(format!(
                "{target_existing_undecided} existing target pair(s) have undecided writer admission"
            ));
        }
        if target_unresident_archives > 0 {
            blockers.push(format!(
                "{target_unresident_archives} existing target commit archive blob(s) are not resident locally"
            ));
        }
        drop(snapshot);

        if !apply {
            return Ok(WorkspaceConsolidationReport {
                applied: false,
                workspace_before: revision,
                workspace_after: None,
                target,
                target_mode: if target.is_some() { "existing" } else { "new" },
                eligible_roles,
                kept_separate_roles,
                distinct_sources,
                admitted_pairs: admitted_pairs.len(),
                carried_net_new: net_new.len(),
                already_in_target,
                unadmitted_skipped,
                source_unavailable,
                source_undecided,
                target_undecided,
                unresident_commit_archives,
                target_unavailable,
                target_unresident_archives,
                missing_after: None,
                outstanding_after: None,
                attached_views_settled: None,
                blockers,
            });
        }

        if !blockers.is_empty() {
            bail!(
                "cannot consolidate workspace {:?}: {}",
                workspace.label,
                blockers.join("; ")
            );
        }
        if self.config_changed(expected)? {
            bail!("node configuration changed before carry; call config_inspect and retry");
        }

        // Mint fresh target collection only after every preflight check passed.
        let final_target = match target {
            Some(handle) => handle,
            None => {
                let descriptor_id = genid();
                let created: Collection<blobencodings::SimpleArchive> =
                    self.pile.register_collection(entity! {
                        &descriptor_id @
                        metadata::tag*: [records::KIND_COLLECTION_DESCRIPTOR, workspace.anchor],
                        records::collection_name: workspace.label.as_str(),
                        policy::resource_policy*: self.writer.private_bindings()?,
                        records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
                    })?;
                created.handle()
            }
        };

        let carried_count = match &self.writer {
            NodeWriter::Keyed(keyed) => {
                use triblespace::core::collection::records::KeyedCommit;
                use triblespace::core::repo::{BlobStorePut, KeyedCommitStore};
                use triblespace::core::signing::{SigningPublicKey, SigningSignature};

                if !net_new.is_empty() {
                    self.pile
                        .put::<SigningPublicKey, _>(keyed.signer().public_key())
                        .map_err(|error| {
                            anyhow::anyhow!("store keyed carry public key: {error:?}")
                        })?;
                    for &(data, metadata) in &net_new {
                        let (commit, _, signature) =
                            KeyedCommit::sign(keyed.signer(), final_target, data, metadata)
                                .map_err(|error| {
                                    anyhow::anyhow!("sign keyed carry claim: {error}")
                                })?;
                        self.pile
                            .put::<SigningSignature, _>(signature)
                            .map_err(|error| {
                                anyhow::anyhow!("store keyed carry signature: {error:?}")
                            })?;
                        self.pile
                            .insert_keyed_commit(&commit)
                            .map_err(|error| {
                                anyhow::anyhow!("insert keyed carry claim: {error:?}")
                            })?;
                    }
                }
                net_new.len()
            }
            NodeWriter::Legacy(signing_key) => {
                migration::carry(&mut self.pile, final_target, signing_key, &net_new)
                    .map_err(|error| anyhow::anyhow!("carry legacy commits into target: {error:?}"))?
            }
        };
        let target_hex = hex::encode(final_target.raw);
        let carried_prefix = format!(
            "{carried_count} carried commit(s) were already appended to target blake3:{target_hex}"
        );
        let pre_publish_note = format!("{carried_prefix}; workspace revision left unchanged");
        self.pile
            .flush()
            .with_context(|| format!("flush carried commits ({pre_publish_note})"))?;

        // Post-carry completeness proof BEFORE touching workspace config:
        // verify missing(Admitted) == 0, outstanding(Admitted) == 0, AND that
        // the target reads cleanly through an admitted Collection view.
        let post_snap = self
            .pile
            .snapshot()
            .with_context(|| format!("post-carry snapshot failed ({pre_publish_note})"))?;
        let post_survey = match &self.writer {
            NodeWriter::Keyed(keyed) => migration::survey_keyed(
                &post_snap,
                &distinct_sources,
                final_target,
                Some(keyed.handle()),
            )
            .map_err(|error| {
                anyhow::anyhow!("post-carry keyed survey failed ({pre_publish_note}): {error}")
            })?,
            NodeWriter::Legacy(signing_key) => migration::survey(
                &post_snap,
                &distinct_sources,
                final_target,
                Some(signing_key.verifying_key()),
            )
            .map_err(|error| {
                anyhow::anyhow!("post-carry legacy survey failed ({pre_publish_note}): {error:?}")
            })?,
        };
        // A newly arrived claim can still be waiting for its evidence. Such
        // a claim would be invisible in the admitted-pair difference alone.
        if post_survey.source_unavailable() != 0
            || !post_survey.source_undecided().is_empty()
            || post_survey.sources().iter().any(|source| !source.policy_readable())
        {
            bail!("source evidence incomplete after carry ({pre_publish_note})");
        }
        let missing_after = post_survey.missing(Scope::Admitted).len();
        let outstanding_after = post_survey.outstanding(Scope::Admitted).len();
        if missing_after != 0 || outstanding_after != 0 {
            bail!(
                "post-carry completeness proof failed for target blake3:{target_hex}: missing={missing_after}, \
                 outstanding={outstanding_after} ({pre_publish_note})"
            );
        }
        let final_target_col =
            Collection::<blobencodings::SimpleArchive>::open(&post_snap, final_target)
                .map_err(|error| {
                    anyhow::anyhow!(
                        "consolidated target blake3:{target_hex} could not be opened as SimpleArchive ({pre_publish_note}): {error:?}"
                    )
                })?;
        let (store, _support, cover) = post_snap
            .collection_acquiring(final_target_col)
            .with_context(|| {
                format!(
                    "admitted reader could not open consolidated target blake3:{target_hex} ({pre_publish_note})"
                )
            })?
            .into_parts()
            .with_context(|| {
                format!(
                    "admitted reader could not acquire consolidated target cover blake3:{target_hex} ({pre_publish_note})"
                )
            })?;
        for member in cover.members() {
            let _: View<triblespace::core::blob::encodings::simplearchive::CanonicalTribles> = store
                .get(member)
                .with_context(|| {
                    format!(
                        "admitted reader could not validate consolidated target archive blake3:{} in blake3:{target_hex} ({pre_publish_note})",
                        hex::encode(member.raw)
                    )
                })?;
        }
        drop(store);
        drop(post_snap);

        // Warm all attached faculty views (Succinct, Rank9, Goals LWW status
        // register, Knowledge Latest + BM25, etc.) on the consolidated target
        // BEFORE publishing the new workspace revision so every faculty read
        // sees 100% of the carried content immediately with zero lag.
        let mut attached_targets = Vec::new();
        for &(role, _) in &eligible_roles {
            attached_targets.extend(
                faculties::maintenance::workspace::register(
                    &mut self.pile,
                    role,
                    final_target_col,
                )
                .with_context(|| {
                    format!(
                        "register attached views for consolidated target blake3:{target_hex} ({pre_publish_note})"
                    )
                })?,
            );
        }
        let config_facts = self.writer.config_facts(&self.pile.snapshot()?)?;
        crate::runtime::retain_maintained(&config_facts, &mut attached_targets);
        attached_targets.sort_unstable();
        attached_targets.dedup();
        let attached_views_settled = if attached_targets.is_empty() {
            true
        } else {
            let driver = crate::runtime::maintenance_driver(
                attached_targets
                    .into_iter()
                    .map(trible::maintenance::Target::Handle),
            )
            .with_context(|| {
                format!(
                    "build attached view upkeep driver for consolidated target blake3:{target_hex} ({pre_publish_note})"
                )
            })?;
            // Explicit shared destinations (`target.is_some()`, e.g. multi-host
            // `D_private`) carry and switch in separate steps while live node
            // maintenance owns ongoing index catch-up; run a bounded warm-up
            // (4 ticks covers Succinct -> Rank9 on small/pre-warmed targets)
            // without failing carry on partial progress when failures == 0.
            let max_ticks = if target.is_some() { 4 } else { 32 };
            let require_settled = target.is_none();
            let upkeep_target_hex = target_hex.clone();
            let upkeep_note = pre_publish_note.clone();
            let run_upkeep = move |pile: &mut faculties::storage::SharedPile,
                                   writer: &NodeWriter|
                  -> Result<bool> {
                run_attached_view_upkeep(
                    pile,
                    writer,
                    driver,
                    max_ticks,
                    require_settled,
                    &upkeep_target_hex,
                    &upkeep_note,
                )
            };
            let settled = if tokio::runtime::Handle::try_current().is_ok() {
                let pile = &mut self.pile;
                let writer = &self.writer;
                std::thread::scope(|scope| {
                    scope
                        .spawn(move || run_upkeep(pile, writer))
                        .join()
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "consolidation view upkeep thread panicked ({pre_publish_note})"
                            )
                        })?
                })?
            } else {
                run_upkeep(&mut self.pile, &self.writer)?
            };
            self.pile
                .flush()
                .with_context(|| format!("flush consolidated attached views ({pre_publish_note})"))?;
            settled
        };

        Ok(WorkspaceConsolidationReport {
            applied: true,
            workspace_before: revision,
            workspace_after: None,
            target: Some(final_target),
            target_mode: if target.is_some() { "existing" } else { "new" },
            eligible_roles,
            kept_separate_roles,
            distinct_sources,
            admitted_pairs: admitted_pairs.len(),
            carried_net_new: carried_count,
            already_in_target,
            unadmitted_skipped,
            source_unavailable,
            source_undecided,
            target_undecided,
            unresident_commit_archives,
            target_unavailable,
            target_unresident_archives,
            missing_after: Some(missing_after),
            outstanding_after: Some(outstanding_after),
            attached_views_settled: Some(attached_views_settled),
            blockers,
        })
    }

    /// Descriptor-only discovery seeds from the current configuration.
    pub fn workspace_roots(&mut self) -> Result<Vec<CollectionHandle>> {
        self.config()?.workspace_roots()
    }

    /// Current understood saved bundles, including accepted enrollments.
    /// Neither historical routes nor arbitrary admitted grants are selected.
    pub fn enrolled_roots(&mut self) -> Result<Vec<CollectionHandle>> {
        let view = self.config()?;
        let mut roots = std::collections::BTreeSet::new();
        for revision in view.workspace_ids()? {
            if let Ok(Some(workspace)) = view.runtime_workspace(revision) {
                roots.extend(workspace.routes.values().copied());
            }
        }
        Ok(roots.into_iter().collect())
    }

    pub(crate) fn maintenance_routes(&mut self) -> Result<Vec<(Id, CollectionHandle)>> {
        self.config()?.maintenance_routes()
    }

    /// Bootstrap legacy bundles only where no native choice exists. A manual
    /// unselection or concurrent native fork is never implicitly overwritten.
    ///
    /// A switched node does nothing here: its keyed configuration selects
    /// only what an explicit action or the cutover's projection selected, so
    /// an enrolled root left Unset stays Unset (the cold-config trap).
    pub fn initialize_workspace_sync(&mut self) -> Result<usize> {
        use triblespace::core::collection::selection::{self, Selection};
        let NodeWriter::Legacy(signer) = &self.writer else {
            return Ok(0);
        };
        let signer = signer.clone();
        let roots = self.enrolled_roots()?;
        // One read of the config per call, not per root: this runs on every
        // controller poll under the node lock, and writing one root's
        // selection never changes another root's.
        let facts = selection::config_facts(&self.pile.snapshot()?, signer.verifying_key())?;
        let mut written = 0;
        for root in roots {
            if selection::sync_selection(&facts, root) == Selection::Unset {
                selection::write_sync_selection(&mut self.pile, self.config, &signer, root, true)?;
                written += 1;
            }
        }
        if written > 0 { self.pile.flush()?; }
        Ok(written)
    }

    /// An explicit bundle action selects its newly requested roots AFTER the
    /// workspace commit. Failure does not roll back that earlier publication.
    ///
    /// On a switched node only an Unset root is selected: an explicit
    /// Unselected in the keyed configuration is never overridden.
    fn select_requested_roots(&mut self, roots: impl IntoIterator<Item = CollectionHandle>) -> Result<()> {
        use triblespace::core::collection::selection::{self, Selection};
        for root in roots.into_iter().collect::<std::collections::BTreeSet<_>>() {
            let facts = self.writer.config_facts(&self.pile.snapshot()?)?;
            let current = selection::sync_selection(&facts, root);
            match &self.writer.clone() {
                NodeWriter::Legacy(signer) => {
                    if current != Selection::Selected {
                        selection::write_sync_selection(&mut self.pile, self.config, signer, root, true)?;
                    }
                }
                NodeWriter::Keyed(keyed) => {
                    if current == Selection::Unset {
                        self.require_config_write()?;
                        selection::write_keyed_sync_selection(
                            &mut self.pile, self.config, keyed.signer(), root, true,
                        )
                        .map_err(|error| anyhow::anyhow!("select {root:?} in the keyed configuration: {error:?}"))?;
                    }
                }
            }
        }
        self.pile.flush()?;
        Ok(())
    }

    /// The keyed configuration's WRITE, decided for H before a core helper
    /// appends a keyed register state (they append without deciding).
    fn require_config_write(&mut self) -> Result<()> {
        let snapshot = self.pile.snapshot()?;
        if !self.writer.writes(&snapshot, self.config)? {
            bail!("the node's typed key is not admitted to WRITE its keyed configuration; nothing was appended");
        }
        Ok(())
    }

    /// The daemon publishes reachable local addresses, not bootstrap peers.
    /// Rebinding supersedes old hints; an unchanged observation appends nothing.
    pub(crate) fn record_sync_addresses(&mut self, bound: &[std::net::SocketAddr]) -> Result<bool> {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        use triblespace::core::collection::selection;
        let addresses = bound.iter().map(|socket| {
            let ip = match socket.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
                ip => ip,
            };
            SocketAddr::new(ip, socket.port())
        }).collect::<std::collections::BTreeSet<_>>();
        let facts = self.writer.config_facts(&self.pile.snapshot()?)?;
        match self.writer.clone() {
            NodeWriter::Legacy(signer) => {
                let endpoint = signer.verifying_key();
                if selection::sync_addresses(&facts, endpoint) == addresses { return Ok(false); }
                selection::write_sync_addresses(&mut self.pile, self.config, &signer, endpoint, addresses)?;
            }
            // The keyed register is anchored by the endpoint's handle H.
            NodeWriter::Keyed(keyed) => {
                if selection::keyed_sync_addresses(&facts, keyed.handle()) == addresses { return Ok(false); }
                self.require_config_write()?;
                selection::write_keyed_sync_addresses(
                    &mut self.pile, self.config, keyed.signer(), keyed.handle(), addresses,
                )
                .map_err(|error| anyhow::anyhow!("record sync addresses in the keyed configuration: {error:?}"))?;
            }
        }
        self.pile.flush()?;
        Ok(true)
    }

    /// Prepare one fresh private root before draining the provisioned workspace.
    /// The caller publishes its descriptor and the revised routes together.
    pub(crate) fn add_private_role(
        &self,
        workspace: &mut Workspace,
        name: &str,
    ) -> Result<triblespace::core::repo::memoryrepo::MemoryStore> {
        let (role, name) = crate::workspace::parse_role(name)?;
        if workspace.routes.contains_key(&role) {
            bail!("workspace already has a {name} route; inspect the current binding");
        }
        let mut staging = triblespace::core::repo::memoryrepo::MemoryStore::default();
        use triblespace::core::capability::policy;
        use triblespace::core::collection::records as descriptor;
        // A fresh descriptor entity prevents reusing an older root or its
        // grants when the same workspace opts in after a route was removed.
        let descriptor_id = genid();
        let collection: Collection<blobencodings::SimpleArchive> = staging.register_collection(entity! {
            &descriptor_id @
            metadata::tag*: [descriptor::KIND_COLLECTION_DESCRIPTOR, workspace.anchor],
            descriptor::collection_name: format!("{} · {name}", workspace.label),
            attrs::collection_role: role,
            policy::resource_policy*: self.writer.private_bindings()?,
            descriptor::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
        })?;
        let root = collection.handle();
        workspace.routes.insert(role, root);
        Ok(staging)
    }

    pub fn put_workspace(&mut self, expected: &ConfigView, value: &Workspace) -> Result<Id> {
        self.publish_workspace(expected, value, Default::default())
    }

    pub(crate) fn publish_workspace(
        &mut self,
        expected: &ConfigView,
        value: &Workspace,
        staging: triblespace::core::repo::memoryrepo::MemoryStore,
    ) -> Result<Id> {
        self.publish_selection(expected, value, None, staging)
    }

    pub(crate) fn publish_selection(
        &mut self,
        expected: &ConfigView,
        value: &Workspace,
        destination: Option<CollectionHandle>,
        staging: triblespace::core::repo::memoryrepo::MemoryStore,
    ) -> Result<Id> {
        self.publish_selection_with_sources(expected, value, destination, staging, None)
    }

    fn publish_selection_with_sources(
        &mut self,
        expected: &ConfigView,
        value: &Workspace,
        destination: Option<CollectionHandle>,
        staging: triblespace::core::repo::memoryrepo::MemoryStore,
        source: Option<&Workspace>,
    ) -> Result<Id> {
        anyhow::ensure!(destination.is_none() || value.routes.is_empty(),
            "a direct workspace cannot also have role routes");
        if self.config_changed(expected)? {
            bail!("node configuration changed since this edit was opened; reload before saving");
        }
        if value.label.trim().is_empty() {
            bail!("workspace name is required");
        }
        let facts = expected.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let previous: Vec<Id> = find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                config::anchor: value.anchor }]), maximal(state, &order),
        ))
        .collect();
        let mut previous_roots = std::collections::BTreeSet::new();
        for revision in &previous {
            if let Ok(Some((workspace, direct))) = expected.saved_workspace(*revision) {
                previous_roots.extend(direct);
                previous_roots.extend(workspace.routes.values().copied());
            }
        }
        // A route has one destination. Group its role anchors so a project
        // backed by one collection stores its handle only once. The existing
        // readers already join every anchor of a route to its selection.
        let mut destinations = BTreeMap::<_, Vec<Id>>::new();
        for (&role, &root) in &value.routes {
            destinations.entry(root).or_default().push(role);
        }
        let requested_roots = destinations.keys().copied().chain(destination)
            .filter(|root| !previous_roots.contains(root));
        let mut routes = Fragment::empty();
        if let Some(root) = destination {
            routes += entity! {
                metadata::tag: faculties::schemas::workspace::PROJECT_DESTINATION,
                config::selects: root,
            };
        }
        for (root, roles) in &destinations {
            routes += entity! {
                config::anchor*: roles.iter(), config::selects: *root,
            };
        }
        let mut source_routes = Fragment::empty();
        if let Some(source) = source {
            anyhow::ensure!(previous == vec![source.id] && source.anchor == value.anchor,
                "migration must replace exactly its original workspace revision");
            for (&role, &root) in &source.routes {
                source_routes += entity! { config::anchor: role, config::selects: root };
            }
        }
        let source_blob = source.map(|_| source_routes.facts().clone());
        let mut fragment = entity! {
            metadata::tag: attrs::WORKSPACE, config::anchor: value.anchor,
            attrs::enrolled: true, metadata::name: value.label.clone(),
            attrs::workspace_route*: routes, metadata::supersedes*: previous,
            attrs::workspace_source_routes?: source_blob,
        };
        fragment.blobs_mut().union(staging.blobs);
        let id = fragment.root().expect("workspace revision has a root");
        self.writer.commit(&mut self.pile, self.config, fragment)?;
        self.pile.flush()?;
        self.select_requested_roots(requested_roots).with_context(|| {
            format!("workspace {id:X} was published; native sync selection failed; reinspect before retrying")
        })?;
        Ok(id)
    }

    pub fn remove_workspace(&mut self, expected: &ConfigView, anchor: Id) -> Result<Id> {
        if self.config_changed(expected)? {
            bail!("node configuration changed since this edit was opened; reload before saving");
        }
        let facts = expected.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let previous: Vec<Id> = find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                config::anchor: anchor }]), maximal(state, &order),
        ))
        .collect();
        if previous.is_empty() {
            bail!("workspace {anchor:X} has no revision to remove");
        }
        let fragment = entity! {
            metadata::tag: attrs::WORKSPACE, config::anchor: anchor,
            attrs::enrolled: false, metadata::supersedes*: previous,
        };
        let id = fragment.root().expect("workspace withdrawal has a root");
        self.writer.commit(&mut self.pile, self.config, fragment)?;
        self.pile.flush()?;
        Ok(id)
    }

    /// Withdraw one selected current revision even when its complete binding
    /// cannot be interpreted. Other concurrent revisions remain separately
    /// visible; no target pile, key, route or signer must be reconstructed.
    pub fn remove_workspace_revision(&mut self, expected: &ConfigView, revision: Id) -> Result<Id> {
        if self.config_changed(expected)? {
            bail!("node configuration changed since this edit was opened; reload before saving");
        }
        let facts = expected.facts()?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let current = find!(state: Id, and!(
            pattern!(&facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                attrs::enrolled: true }]),
            state.is(revision.to_inline()), maximal(state, &order),
        ))
        .next()
        .is_some();
        if !current {
            bail!("workspace revision {revision:X} is no longer current");
        }
        let anchors: Vec<Id> = find!(anchor: Id,
            pattern!(&facts, [{ revision @ config::anchor: ?anchor }])
        )
        .collect();
        let fragment = entity! {
            metadata::tag: attrs::WORKSPACE, config::anchor*: anchors,
            attrs::enrolled: false, metadata::supersedes: revision,
        };
        let id = fragment.root().expect("workspace withdrawal has a root");
        self.writer.commit(&mut self.pile, self.config, fragment)?;
        self.pile.flush()?;
        Ok(id)
    }

    pub fn close(mut self) -> Result<()> {
        if self.owns_pile {
            self.pile.close().context("close node pile")
        } else {
            self.pile.flush().context("flush node pile")
        }
    }
}

#[cfg(test)]
mod tests;
