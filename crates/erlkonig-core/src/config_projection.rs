//! The /38 cutover's config projection (cutover order C6): a switched node's
//! legacy configuration, projected into its keyed configuration.
//!
//! The legacy configuration (`config::handle(P_old)`) holds more than sync
//! selections: workspace revisions and their routes, node settings, the
//! health and sync telemetry destinations, direct role registers and address
//! registers. Copying all of it into the keyed successor would keep obsolete
//! addresses and selections (a selection for a new collection does not
//! supersede one for a different handle), and routes belong to their exact
//! workspace revision. So nothing is adopted wholesale. This command:
//!
//! 1. reads the ADMITTED, EFFECTIVE legacy configuration as the retained
//!    public key P_old (read only; nothing is signed with it);
//! 2. validates every mapping against the manifest before anything is
//!    written, and stops on a conflict, an unmapped selected, routed or
//!    pinned collection, a successor that is neither resident nor minted
//!    here, or an unexpectedly empty result; nothing is chosen for the
//!    operator;
//! 3. writes the keyed configuration fresh, as one keyed COMMIT through the
//!    node's keyed writer (WRITE decided Met for H first): selections
//!    remapped by meaning, workspace revisions remapped into new revisions
//!    with successor routes, settings, destinations and direct routes
//!    carried, and one fact naming the old configuration for people.
//!    Address registers are not carried; the endpoint writes its own.
//! 4. with `--mint`, registers the successor descriptors the manifest
//!    describes, and prints the adoption commands the manifest implies.
//!
//! Without `--apply` nothing is written. Every projected state has an
//! identity derived from its content (selections excepted, which are
//! compared by meaning), so a second `--apply` finds everything present and
//! writes nothing. The legacy configuration stays as it was, for history.
//!
//! Consumers pinned to an exact workspace revision (the owner's
//! `--zooid-workspace`, Mini's `--local-mind` provision, a
//! `FACULTIES_WORKSPACE`) live outside the pile, in each host's launch
//! configuration. The manifest names each; this command checks the files it
//! is given and prints the explicit remap. It never edits launch files.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::VerifyingKey;
use faculties::schemas::config::config;
use serde::Deserialize;
use triblespace::core::blob::{Blob, IntoBlob};
use triblespace::core::capability::capability_action;
use triblespace::core::capability::policy::resource_policy;
use triblespace::core::collection::records as descriptor_attrs;
use triblespace::core::collection::selection::{self, Selection};
use triblespace::core::collection::successor::{ml_dsa_44_quorum_roots, quorum_binding};
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, Collection, CollectionHandle, CollectionStoreExt, descriptor,
};
use triblespace::core::metadata::{self, MetaDescribe};
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::{BlobStoreGet, StorageFlush};
use triblespace::core::signing::SigningPublicKey;
use triblespace::prelude::*;

use crate::node_keys::{KeyLayout, KeyedWriter, NodeWriter};
use crate::node_schema as attrs;
use crate::node_store::{
    ConfigView, NodeSettings, NodeStore, read_only_snapshot_as, reporting_revisions,
};
use crate::workspace::Workspace;

/// The host's projection manifest: its part of the frozen colony manifest.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// The host this part belongs to, for the report.
    #[serde(default)]
    pub host: Option<String>,
    /// P_old: the retained Ed25519 public key (64 hex).
    pub legacy_public: String,
    /// H: the typed `self.key`'s handle (64 hex).
    pub typed_handle: String,
    /// One row per legacy collection this host's configuration names.
    #[serde(default)]
    pub collections: Vec<ManifestCollection>,
    /// The successors this host must select after C6, and after a restart.
    pub expected_selections: Vec<String>,
    /// Every consumer pinned to an exact workspace revision.
    #[serde(default)]
    pub consumers: Vec<Consumer>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestCollection {
    /// The legacy collection handle (`blake3:` optional).
    pub legacy: String,
    /// Its successor's handle.
    pub successor: String,
    /// How to mint the successor (`--mint`): its roots and threshold. Its
    /// name, bundle tags and role are the legacy descriptor's.
    #[serde(default)]
    pub mint: Option<MintSpec>,
    /// Whether this host is the designated adopter (default: yes).
    #[serde(default = "yes")]
    pub adopt: bool,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct MintSpec {
    /// Each root: `self` (this node's typed key) or the hex of a canonical
    /// ML-DSA-44 public key blob.
    pub roots: Vec<String>,
    pub threshold: u32,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Consumer {
    /// A name for people: "sky owner unit", "stars mini provision".
    pub name: String,
    /// `zooid-workspace`, `local-mind`, `faculties-workspace` or `other`.
    pub kind: String,
    /// The exact legacy workspace revision it pins (32 hex).
    pub revision: String,
    /// The file that pins it, checked read-only when given.
    #[serde(default)]
    pub path: Option<PathBuf>,
}

/// What `--apply` would do with one projected item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Written by this projection.
    Write,
    /// Already in the keyed configuration: nothing to write.
    Present,
    /// Nothing is written, and why.
    Nothing(&'static str),
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write => f.write_str("write"),
            Self::Present => f.write_str("present"),
            Self::Nothing(why) => write!(f, "nothing ({why})"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SelectionRow {
    pub legacy: CollectionHandle,
    pub state: Selection,
    pub successor: Option<CollectionHandle>,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct WorkspaceRow {
    pub label: String,
    pub anchor: Id,
    pub old: Id,
    pub new: Id,
    /// role -> (legacy root, successor root)
    pub routes: BTreeMap<Id, (CollectionHandle, CollectionHandle)>,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct RegisterRow {
    pub what: String,
    pub from: String,
    pub to: String,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct ConsumerRow {
    pub name: String,
    pub kind: String,
    pub path: Option<PathBuf>,
    pub old: Id,
    pub new: Option<Id>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct MintRow {
    pub legacy: CollectionHandle,
    pub successor: CollectionHandle,
    pub name: String,
    pub roots: Vec<String>,
    pub threshold: u32,
    pub action: Action,
}

/// Everything the projection read, decided and would write.
pub struct Plan {
    pub host: Option<String>,
    pub pile: PathBuf,
    pub key: PathBuf,
    pub typed: String,
    pub place: String,
    pub legacy_config: CollectionHandle,
    pub legacy_facts: usize,
    pub keyed_config: CollectionHandle,
    pub keyed_resident: bool,
    pub selections: Vec<SelectionRow>,
    pub undecodable_heads: usize,
    pub workspaces: Vec<WorkspaceRow>,
    pub registers: Vec<RegisterRow>,
    pub address_registers: usize,
    pub consumers: Vec<ConsumerRow>,
    pub mints: Vec<MintRow>,
    pub adopt: Vec<String>,
    pub expected: BTreeSet<CollectionHandle>,
    pub projected: BTreeSet<CollectionHandle>,
    pub stops: Vec<String>,
    /// The one keyed COMMIT `--apply` appends to the keyed configuration.
    fragment: Fragment,
    states: usize,
    /// Successor descriptors `--apply --mint` registers.
    mint_fragments: Vec<(CollectionHandle, Fragment)>,
}

impl Plan {
    /// The configuration states `--apply` would write.
    pub fn states(&self) -> usize {
        self.states
    }

    /// The descriptors `--apply` would register.
    pub fn registrations(&self) -> usize {
        self.mint_fragments.len()
    }

    pub fn writes_nothing(&self) -> bool {
        self.states == 0 && self.mint_fragments.is_empty()
    }
}

fn hex_handle(handle: CollectionHandle) -> String {
    format!("blake3:{}", hex::encode(handle.raw))
}

fn parse_handle(text: &str, what: &str) -> Result<CollectionHandle> {
    crate::config::parse_handle(text).with_context(|| format!("manifest {what} {text:?}"))
}

fn role(role: Id) -> String {
    crate::workspace::role_name(role).map_or_else(|| format!("{role:X}"), str::to_owned)
}

/// A frozen view of the configuration collection at `handle`, if resident.
fn view_at(snapshot: &PileSnapshot, handle: CollectionHandle) -> Result<Option<ConfigView>> {
    if !snapshot.contains_blob(handle)? {
        return Ok(None);
    }
    let collection =
        Collection::open(snapshot, handle).context("open a configuration collection")?;
    Ok(Some(ConfigView::from_snapshot(
        snapshot.clone(),
        collection,
    )?))
}

/// The current direct role registers (`config::anchor` + `config::selects`,
/// outside any workspace revision and the reporting registers): anchor ->
/// every root its heads select.
///
/// This is the projection's own contract, narrower than faculties'
/// `config::configured_in`, which counts every maximal head of an anchor,
/// workspace route entities included, and refuses when they disagree. The
/// projection carries direct registers and workspace routes separately, as
/// the legacy configuration holds them, so a reader using `configured_in`
/// sees the same heads on the keyed side as on the legacy side.
fn direct_routes(facts: &TribleSet) -> BTreeMap<Id, BTreeSet<CollectionHandle>> {
    let routes: BTreeSet<Id> = find!(route: Id,
        pattern!(facts, [{ _?workspace @ attrs::workspace_route: ?route }]))
    .collect();
    let reserved = [
        attrs::NODE_SETTINGS,
        attrs::HEALTH_REPORTING,
        attrs::SYNC_TELEMETRY,
    ];
    let order = ObservationOrder::new(facts, metadata::supersedes.id());
    let mut found: BTreeMap<Id, BTreeSet<CollectionHandle>> = BTreeMap::new();
    for (state, anchor, root) in find!((state: Id, anchor: Id, root: CollectionHandle), and!(
        pattern!(facts, [{ ?state @ config::anchor: ?anchor, config::selects: ?root }]),
        maximal(state, &order),
    )) {
        if !routes.contains(&state) && !reserved.contains(&anchor) {
            found.entry(anchor).or_default().insert(root);
        }
    }
    found
}

/// Whether a head of `anchor`'s register in `facts` selects exactly `root`,
/// counting a workspace route entity of the same content (it is the same
/// entity).
fn selects(facts: &TribleSet, anchor: Id, root: CollectionHandle) -> bool {
    let order = ObservationOrder::new(facts, metadata::supersedes.id());
    find!(state: Id, and!(
        pattern!(facts, [{ ?state @ config::anchor: anchor, config::selects: root }]),
        maximal(state, &order),
    ))
    .next()
    .is_some()
}

/// The keyed successor of the root descriptor `legacy`: the same name,
/// bundle tags, role and representation, with one ML-DSA-44 quorum binding
/// each for READ and WRITE over `roots` at `threshold`. A plain private
/// legacy descriptor with this node's key as its only root becomes exactly
/// `keyed_private_descriptor(name, H)`.
pub(crate) fn successor_descriptor(
    snapshot: &PileSnapshot,
    legacy: CollectionHandle,
    roots: &[Blob<SigningPublicKey>],
    threshold: u32,
) -> Result<(String, Fragment)> {
    let facts: TribleSet = snapshot
        .get(legacy)
        .map_err(|error| anyhow!("read legacy descriptor {}: {error:?}", hex_handle(legacy)))?;
    let root = descriptor::entity(&facts).map_err(|error| anyhow!("{error:?}"))?;
    if descriptor::source(&facts)
        .map_err(|error| anyhow!("{error:?}"))?
        .is_some()
        || !descriptor::parents(&facts)
            .map_err(|error| anyhow!("{error:?}"))?
            .is_empty()
    {
        bail!(
            "{} is not a root collection; only roots are minted here",
            hex_handle(legacy)
        );
    }
    let simple = <blobencodings::SimpleArchive as MetaDescribe>::describe();
    if descriptor::representation(&facts).map_err(|error| anyhow!("{error:?}"))?
        != simple.root().context("the representation has a root")?
    {
        bail!("{} does not hold SimpleArchive records", hex_handle(legacy));
    }
    let carried = [
        metadata::tag.id(),
        descriptor_attrs::collection_name.id(),
        resource_policy.id(),
        descriptor_attrs::collection_representation.id(),
        attrs::collection_role.id(),
    ];
    if let Some(other) = facts
        .iter()
        .find(|t| *t.e() == root && !carried.contains(t.a()))
    {
        bail!(
            "{} carries attribute {:X}, which the minted successor would not carry",
            hex_handle(legacy),
            other.a()
        );
    }
    let name = descriptor::name(&facts)
        .map_err(|error| anyhow!("{error:?}"))?
        .context("a root descriptor has a name")?;
    let name: View<str> = snapshot
        .get(name)
        .map_err(|error| anyhow!("read the name of {}: {error:?}", hex_handle(legacy)))?;
    let name = name.to_string();
    let tags: BTreeSet<Id> =
        find!(tag: Id, pattern!(&facts, [{ root @ metadata::tag: ?tag }])).collect();
    let mut roles = find!(role: Id, pattern!(&facts, [{ root @ attrs::collection_role: ?role }]));
    let role = roles.next();
    if roles.next().is_some() {
        bail!("{} names more than one role", hex_handle(legacy));
    }
    let bind = |definition: Fragment| {
        quorum_binding(definition, roots.iter().cloned(), threshold)
            .map_err(|error| anyhow!("successor of {}: {error}", hex_handle(legacy)))
    };
    let bindings = bind(entity! { capability_action: ACTION_READ })?
        + bind(entity! { capability_action: ACTION_WRITE })?;
    let fragment = entity! {
        metadata::tag*: tags,
        descriptor_attrs::collection_name: name.clone(),
        attrs::collection_role?: role,
        resource_policy*: bindings,
        descriptor_attrs::collection_representation*: simple,
    };
    Ok((name, fragment))
}

fn handle_of(fragment: &Fragment) -> CollectionHandle {
    IntoBlob::<blobencodings::SimpleArchive>::to_blob(fragment.facts().clone()).get_handle()
}

/// Load a frozen projection manifest JSON file.
pub fn load_manifest(path: &Path) -> Result<Manifest> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

/// Verify a loaded switched writer against a frozen projection manifest's
/// `legacy_public` (P_old) and `typed_handle` (H). Names expected and found
/// identities on mismatch; opens no pile.
pub fn verify_manifest_identity<'a>(
    manifest: &Manifest,
    writer: &'a NodeWriter,
) -> Result<&'a KeyedWriter> {
    let Some(keyed) = writer.keyed() else {
        bail!(
            "the manifest expects switched key H {}, but the node has not switched from legacy P_old {}: refused, nothing was read",
            manifest.typed_handle,
            hex::encode(writer.place().to_bytes())
        );
    };
    let actual_place = hex::encode(writer.place().to_bytes());
    if manifest.legacy_public != actual_place {
        bail!(
            "the manifest names P_old {}, the retained key is {}: refused, nothing was read",
            manifest.legacy_public,
            actual_place
        );
    }
    let actual_handle = hex::encode(keyed.handle().raw);
    if manifest.typed_handle != actual_handle {
        bail!(
            "the manifest names H {}, the typed self.key is {}: refused, nothing was read",
            manifest.typed_handle,
            actual_handle
        );
    }
    Ok(keyed)
}

/// Verify that `writer`'s keyed configuration already carries explicit
/// `NODE_SETTINGS` with both `sync_enabled == false` and
/// `maintenance_enabled == false`, using a read-only snapshot so nothing is
/// opened writable or registered if the check fails.
pub fn verify_paused_keyed_settings(pile: &Path, writer: &NodeWriter) -> Result<()> {
    let keyed = writer
        .keyed()
        .context("cutover hold requires a switched keyed writer")?;
    let snapshot = read_only_snapshot_as(pile, writer.host())?;
    let keyed_config = selection::keyed_config_handle(keyed.public_key())
        .map_err(|error| anyhow!("keyed configuration: {error}"))?;
    let Some(view) = view_at(&snapshot, keyed_config)? else {
        bail!("keyed configuration is not resident; project paused settings (C6) before C7 startup");
    };
    let facts = view.facts()?;
    if !exists!(pattern!(&facts, [{ _?state @ config::anchor: attrs::NODE_SETTINGS }])) {
        bail!(
            "keyed configuration has no explicit node settings (would default to sync on); project sync=off, maintenance=off before C7 startup"
        );
    }
    let settings = view.settings()?;
    if settings.sync_enabled || settings.maintenance_enabled {
        bail!(
            "cutover hold requires explicit sync_enabled=false and maintenance_enabled=false in keyed config (found sync={}, maintenance={})",
            settings.sync_enabled,
            settings.maintenance_enabled
        );
    }
    Ok(())
}

/// Read, validate and plan. Opens the pile read-only; writes nothing.
pub fn plan(
    pile: &Path,
    key: &Path,
    keyed: &KeyedWriter,
    place: VerifyingKey,
    manifest: &Manifest,
    mint: bool,
) -> Result<Plan> {
    let mut stops = Vec::new();
    let writer = NodeWriter::Keyed(keyed.clone());
    if writer.place() != place {
        bail!(
            "retained key {} disagrees with supplied place {}: refused, nothing was read",
            hex::encode(writer.place().to_bytes()),
            hex::encode(place.to_bytes())
        );
    }
    verify_manifest_identity(manifest, &writer)?;
    let host = faculties::storage::Host::Switched {
        place,
        handle: keyed.handle(),
    };
    let snapshot = read_only_snapshot_as(pile, host)?;
    let legacy_config = faculties::config::handle(place);
    let keyed_config = selection::keyed_config_handle(keyed.public_key())
        .map_err(|error| anyhow!("keyed configuration: {error}"))?;
    let legacy = view_at(&snapshot, legacy_config)?;
    let legacy_facts = match &legacy {
        Some(view) => view.facts()?,
        None => TribleSet::new(),
    };
    let keyed_view = view_at(&snapshot, keyed_config)?;
    let keyed_facts = match &keyed_view {
        Some(view) => view.facts()?,
        None => TribleSet::new(),
    };

    // The manifest's mapping, checked before anything else is decided.
    let mut successors: BTreeMap<CollectionHandle, &ManifestCollection> = BTreeMap::new();
    let mut mapping = BTreeMap::new();
    for row in &manifest.collections {
        let from = parse_handle(&row.legacy, "legacy")?;
        let to = parse_handle(&row.successor, "successor")?;
        if mapping.insert(from, to).is_some() {
            bail!("the manifest maps {} twice", hex_handle(from));
        }
        successors.insert(from, row);
    }
    let expected = manifest
        .expected_selections
        .iter()
        .map(|text| parse_handle(text, "expected selection"))
        .collect::<Result<BTreeSet<_>>>()?;
    let unmapped = |stops: &mut Vec<String>, legacy: CollectionHandle, why: &str| {
        let line = format!(
            "{} is {why} and has no successor in the manifest",
            hex_handle(legacy)
        );
        if !stops.contains(&line) {
            stops.push(line);
        }
    };
    let mut fragment = Fragment::empty();
    let mut states = 0;
    let mut write = |fragment_part: Fragment, fragment: &mut Fragment| {
        *fragment += fragment_part;
        states += 1;
    };

    if legacy_facts.is_empty() {
        stops.push(format!(
            "the legacy configuration {} under P_old is {}: nothing to project (an \
             unexpectedly empty result)",
            hex_handle(legacy_config),
            if legacy.is_some() {
                "empty"
            } else {
                "not resident"
            }
        ));
    }

    // Workspaces: every current revision, remapped into a new revision.
    let mut workspaces = Vec::new();
    let mut routed: BTreeSet<CollectionHandle> = BTreeSet::new();
    let mut historical_revisions: BTreeSet<Id> = BTreeSet::new();
    if let Some(view) = &legacy {
        historical_revisions.extend(find!(state: Id,
            pattern!(&legacy_facts, [{ ?state @ metadata::tag: attrs::WORKSPACE }])));
        // Every current head per anchor in the keyed configuration, a
        // withdrawal included: membership in the enrolled set is not enough.
        let keyed_order = ObservationOrder::new(&keyed_facts, metadata::supersedes.id());
        let keyed_heads = |anchor: Id| -> BTreeSet<Id> {
            find!(state: Id, and!(
                pattern!(&keyed_facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
                    config::anchor: anchor }]),
                maximal(state, &keyed_order),
            ))
            .collect()
        };
        for old in view.workspace_ids()? {
            let workspace = match view.workspace(old) {
                Ok(Some(workspace)) => workspace,
                Ok(None) => continue,
                Err(error) => {
                    stops.push(format!("workspace revision {old:X}: {error:#}"));
                    continue;
                }
            };
            let mut routes = BTreeMap::new();
            let mut complete = true;
            for (role_id, root) in &workspace.routes {
                routed.insert(*root);
                match mapping.get(root) {
                    Some(successor) => {
                        routes.insert(*role_id, (*root, *successor));
                    }
                    None => {
                        complete = false;
                        unmapped(
                            &mut stops,
                            *root,
                            &format!(
                                "routed as {} in workspace {:?} ({old:X})",
                                role(*role_id),
                                workspace.label
                            ),
                        );
                    }
                }
            }
            let mut route_facts = Fragment::empty();
            for (role_id, (_, successor)) in &routes {
                route_facts += entity! { config::anchor: *role_id, config::selects: *successor };
            }
            let revision = entity! {
                metadata::tag: attrs::WORKSPACE, config::anchor: workspace.anchor,
                attrs::enrolled: true, metadata::name: workspace.label.clone(),
                attrs::workspace_route*: route_facts,
            };
            let new = revision.root().expect("a workspace revision has a root");
            let heads = keyed_heads(workspace.anchor);
            let action = if !complete {
                Action::Nothing("stopped: unmapped routes")
            } else if heads.is_empty() {
                write(revision, &mut fragment);
                Action::Write
            } else if heads == BTreeSet::from([new]) {
                // The one head is the projected revision: it must also
                // resolve to exactly the projection.
                let expected_workspace = Workspace {
                    id: new,
                    anchor: workspace.anchor,
                    label: workspace.label.clone(),
                    routes: routes
                        .iter()
                        .map(|(role_id, (_, successor))| (*role_id, *successor))
                        .collect(),
                };
                let resolved = match &keyed_view {
                    Some(keyed) => keyed.workspace(new),
                    None => Ok(None),
                };
                match resolved {
                    Ok(Some(found)) if found == expected_workspace => Action::Present,
                    other => {
                        stops.push(format!(
                            "the keyed configuration's revision {new:X} of workspace {:?} \
                             resolves to {}, not the projection; it diverges",
                            workspace.label,
                            match other {
                                Ok(Some(found)) => format!(
                                    "label {:?} anchor {:X} with {} routes",
                                    found.label,
                                    found.anchor,
                                    found.routes.len()
                                ),
                                Ok(None) => "nothing current".into(),
                                Err(error) => format!("an error ({error:#})"),
                            }
                        ));
                        Action::Nothing("stopped: keyed configuration diverges")
                    }
                }
            } else {
                stops.push(format!(
                    "the keyed configuration holds {} current heads for workspace {:?} \
                     (anchor {:X}: {}), withdrawals included, not just the projected \
                     revision {new:X}; it diverges",
                    heads.len(),
                    workspace.label,
                    workspace.anchor,
                    heads
                        .iter()
                        .map(|id| format!("{id:X}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                Action::Nothing("stopped: keyed configuration diverges")
            };
            workspaces.push(WorkspaceRow {
                label: workspace.label,
                anchor: workspace.anchor,
                old,
                new,
                routes,
                action,
            });
        }
    }

    // Selections, by meaning.
    let mut selections = Vec::new();
    let mut undecodable_heads = 0;
    let mut desired: BTreeMap<CollectionHandle, (bool, CollectionHandle)> = BTreeMap::new();
    let order = ObservationOrder::new(&legacy_facts, metadata::supersedes.id());
    let registered: BTreeSet<CollectionHandle> = find!(collection: CollectionHandle,
        pattern!(&legacy_facts, [{ _?state @ selection::sync_collection: ?collection }]))
    .collect();
    for legacy_root in registered.iter().copied() {
        let heads = find!(state: Id, and!(
            pattern!(&legacy_facts, [{ ?state @ selection::sync_collection: legacy_root }]),
            maximal(state, &order),
        ))
        .count();
        let decoded = find!((state: Id, selected: bool), and!(
            pattern!(&legacy_facts, [{ ?state @ selection::sync_collection: legacy_root,
                selection::sync_selected: ?selected }]),
            maximal(state, &order),
        ))
        .map(|(state, _)| state)
        .collect::<BTreeSet<_>>()
        .len();
        undecodable_heads += heads.saturating_sub(decoded);
        let state = selection::sync_selection(&legacy_facts, legacy_root);
        let successor = mapping.get(&legacy_root).copied();
        let action = match (&state, successor) {
            (Selection::Conflicted(heads), _) => {
                stops.push(format!(
                    "the selection of {} is Conflicted ({} heads): settle it on the legacy \
                     configuration with the old build; nothing is chosen here",
                    hex_handle(legacy_root),
                    heads.len()
                ));
                Action::Nothing("stopped: conflicted")
            }
            (Selection::Unset, _) => Action::Nothing("unset"),
            (Selection::Selected, None) => {
                unmapped(&mut stops, legacy_root, "selected");
                Action::Nothing("stopped: unmapped")
            }
            (Selection::Unselected, None) => {
                Action::Nothing("explicitly unselected, no successor: not carried")
            }
            (Selection::Selected | Selection::Unselected, Some(successor)) => {
                let selected = state == Selection::Selected;
                match desired.insert(successor, (selected, legacy_root)) {
                    Some((other, from)) if other != selected => {
                        stops.push(format!(
                            "{} and {} map to {} with different selections",
                            hex_handle(from),
                            hex_handle(legacy_root),
                            hex_handle(successor)
                        ));
                        Action::Nothing("stopped: successors disagree")
                    }
                    Some(_) => Action::Nothing("another legacy collection carries it"),
                    None => match selection::sync_selection(&keyed_facts, successor) {
                        Selection::Unset => {
                            write(
                                entity! { &genid() @
                                    selection::sync_collection: successor,
                                    selection::sync_selected: selected,
                                },
                                &mut fragment,
                            );
                            Action::Write
                        }
                        current if current == state => Action::Present,
                        current => {
                            stops.push(format!(
                                "the keyed configuration already holds {current:?} for {}, \
                                 the projection says {state:?}; it diverges",
                                hex_handle(successor)
                            ));
                            Action::Nothing("stopped: keyed configuration diverges")
                        }
                    },
                }
            }
        };
        selections.push(SelectionRow {
            legacy: legacy_root,
            state,
            successor,
            action,
        });
    }
    // Routed roots no register names: Unset, and they stay Unset.
    for legacy_root in routed.difference(&registered) {
        selections.push(SelectionRow {
            legacy: *legacy_root,
            state: Selection::Unset,
            successor: mapping.get(legacy_root).copied(),
            action: Action::Nothing("routed, unset: stays unset"),
        });
    }
    // The keyed configuration's selections as they will stand: every root it
    // already names, with this projection's writes over them. Exactness is
    // read from that, never from the manifest's mapping alone.
    let mut final_state: BTreeMap<CollectionHandle, Selection> = find!(root: CollectionHandle,
        pattern!(&keyed_facts, [{ _?state @ selection::sync_collection: ?root }]))
    .collect::<BTreeSet<_>>()
    .into_iter()
    .map(|root| (root, selection::sync_selection(&keyed_facts, root)))
    .collect();
    for (successor, (selected, _)) in &desired {
        let state = final_state.entry(*successor).or_insert(Selection::Unset);
        if *state == Selection::Unset {
            *state = if *selected {
                Selection::Selected
            } else {
                Selection::Unselected
            };
        }
    }
    let successors_named: BTreeSet<CollectionHandle> = mapping.values().copied().collect();
    for (root, state) in &final_state {
        match state {
            Selection::Conflicted(heads) => stops.push(format!(
                "the keyed configuration's selection of {} is Conflicted ({} heads): nothing \
                 is chosen here",
                hex_handle(*root),
                heads.len()
            )),
            Selection::Unset => {}
            _ if successors_named.contains(root) || expected.contains(root) => {}
            other => stops.push(format!(
                "the keyed configuration holds {other:?} for {}, which the manifest neither \
                 maps nor expects",
                hex_handle(*root)
            )),
        }
    }
    // Every mapped legacy state, Unset included, arrives at its successor
    // exactly. Conflicts on either side have stopped above.
    for (legacy_root, successor) in &mapping {
        let from = selection::sync_selection(&legacy_facts, *legacy_root);
        let to = final_state
            .get(successor)
            .cloned()
            .unwrap_or(Selection::Unset);
        if matches!(from, Selection::Conflicted(_)) || matches!(to, Selection::Conflicted(_)) {
            continue;
        }
        if from != to {
            stops.push(format!(
                "{} is {from:?} in the legacy configuration, and its successor {} would be \
                 {to:?} in the keyed configuration",
                hex_handle(*legacy_root),
                hex_handle(*successor)
            ));
        }
    }
    let projected: BTreeSet<CollectionHandle> = final_state
        .iter()
        .filter(|(_, state)| **state == Selection::Selected)
        .map(|(root, _)| *root)
        .collect();

    let mut registers = Vec::new();
    if let Some(view) = &legacy {
        // Node settings, when the legacy configuration holds any.
        if exists!(pattern!(&legacy_facts, [{ _?state @ config::anchor: attrs::NODE_SETTINGS }])) {
            match view.settings() {
                Err(error) => stops.push(format!("node settings: {error:#}")),
                Ok(value) => {
                    let text = format!(
                        "port {}, sync {}, maintenance {}",
                        value.mcp_port,
                        if value.sync_enabled { "on" } else { "off" },
                        if value.maintenance_enabled {
                            "on"
                        } else {
                            "off"
                        }
                    );
                    let present = keyed_view.as_ref().filter(|_| {
                        exists!(pattern!(&keyed_facts,
                            [{ _?state @ config::anchor: attrs::NODE_SETTINGS }]))
                    });
                    let action = match present.map(ConfigView::settings) {
                        None => {
                            write(settings_state(&value), &mut fragment);
                            Action::Write
                        }
                        Some(Ok(current)) if current == value => Action::Present,
                        Some(current) => {
                            stops.push(format!(
                                "the keyed configuration already holds other node settings \
                                 ({current:?}); it diverges"
                            ));
                            Action::Nothing("stopped: keyed configuration diverges")
                        }
                    };
                    registers.push(RegisterRow {
                        what: "node settings".into(),
                        from: text.clone(),
                        to: text,
                        action,
                    });
                }
            }
        }

        // The health destination: enabled or disabled, as it stands.
        if !reporting_revisions(&legacy_facts, attrs::HEALTH_REPORTING).is_empty() {
            match view.health_destination() {
                Err(error) => stops.push(format!("health destination: {error:#}")),
                Ok(root) => {
                    let target = match root {
                        None => Some(None),
                        Some(root) => match mapping.get(&root) {
                            Some(successor) => Some(Some(*successor)),
                            None => {
                                unmapped(&mut stops, root, "the health destination");
                                None
                            }
                        },
                    };
                    let action = match target {
                        None => Action::Nothing("stopped: unmapped"),
                        Some(target) => {
                            let present = keyed_view.as_ref().filter(|_| {
                                !reporting_revisions(&keyed_facts, attrs::HEALTH_REPORTING)
                                    .is_empty()
                            });
                            match present.map(ConfigView::health_destination) {
                                None => {
                                    write(
                                        entity! {
                                            config::anchor: attrs::HEALTH_REPORTING,
                                            config::selects?: target,
                                        },
                                        &mut fragment,
                                    );
                                    Action::Write
                                }
                                Some(Ok(current)) if current == target => Action::Present,
                                Some(_) => {
                                    stops.push(
                                        "the keyed configuration already holds another health \
                                         destination; it diverges"
                                            .into(),
                                    );
                                    Action::Nothing("stopped: keyed configuration diverges")
                                }
                            }
                        }
                    };
                    registers.push(RegisterRow {
                        what: "health destination".into(),
                        from: root.map_or_else(|| "disabled".into(), hex_handle),
                        to: match root {
                            None => "disabled".into(),
                            Some(root) => mapping
                                .get(&root)
                                .map_or_else(|| "(no successor)".into(), |s| hex_handle(*s)),
                        },
                        action,
                    });
                }
            }
        }

        // The sync telemetry destination and worker.
        if !reporting_revisions(&legacy_facts, attrs::SYNC_TELEMETRY).is_empty() {
            match view.sync_telemetry() {
                Err(error) => stops.push(format!("sync telemetry: {error:#}")),
                Ok(current) => {
                    let target = match &current {
                        None => Some(None),
                        Some(destination) => match mapping.get(&destination.root) {
                            Some(successor) => Some(Some(crate::sync_telemetry::Destination {
                                root: *successor,
                                worker: destination.worker.clone(),
                            })),
                            None => {
                                unmapped(
                                    &mut stops,
                                    destination.root,
                                    "the sync telemetry destination",
                                );
                                None
                            }
                        },
                    };
                    let to = match &target {
                        None => "(no successor)".into(),
                        Some(None) => "disabled".into(),
                        Some(Some(target)) => {
                            format!("{} worker {:?}", hex_handle(target.root), target.worker)
                        }
                    };
                    let action = match target {
                        None => Action::Nothing("stopped: unmapped"),
                        Some(target) => {
                            let present = keyed_view.as_ref().filter(|_| {
                                !reporting_revisions(&keyed_facts, attrs::SYNC_TELEMETRY).is_empty()
                            });
                            match present.map(ConfigView::sync_telemetry) {
                                None => {
                                    use triblespace_net::telemetry::attrs::worker;
                                    write(
                                        entity! {
                                            config::anchor: attrs::SYNC_TELEMETRY,
                                            config::selects?: target.as_ref().map(|t| t.root),
                                            worker?: target.as_ref().map(|t| t.worker.as_str()),
                                        },
                                        &mut fragment,
                                    );
                                    Action::Write
                                }
                                Some(Ok(keyed)) if keyed == target => Action::Present,
                                Some(_) => {
                                    stops.push(
                                        "the keyed configuration already holds another sync \
                                         telemetry destination; it diverges"
                                            .into(),
                                    );
                                    Action::Nothing("stopped: keyed configuration diverges")
                                }
                            }
                        }
                    };
                    registers.push(RegisterRow {
                        what: "sync telemetry".into(),
                        from: match &current {
                            None => "disabled".into(),
                            Some(destination) => format!(
                                "{} worker {:?}",
                                hex_handle(destination.root),
                                destination.worker
                            ),
                        },
                        to,
                        action,
                    });
                }
            }
        }

        // Direct role registers, outside any workspace revision.
        let keyed_direct = direct_routes(&keyed_facts);
        for (anchor, roots) in direct_routes(&legacy_facts) {
            let what = format!("direct route {}", role(anchor));
            if roots.len() > 1 {
                stops.push(format!(
                    "the {what} register has {} concurrent heads: settle it on the legacy \
                     configuration; nothing is chosen here",
                    roots.len()
                ));
                continue;
            }
            let root = *roots.first().expect("one root");
            let Some(successor) = mapping.get(&root).copied() else {
                unmapped(&mut stops, root, &format!("selected by the {what}"));
                registers.push(RegisterRow {
                    what,
                    from: hex_handle(root),
                    to: "(no successor)".into(),
                    action: Action::Nothing("stopped: unmapped"),
                });
                continue;
            };
            // Every direct head of the anchor on the keyed side first: one
            // selecting another root diverges, whatever else selects the
            // successor. A workspace route entity identical in content to
            // the register is the same entity: `selects` counts it, and
            // `direct_routes` (which leaves workspace routes out) does not
            // make it a conflict.
            let others: Vec<String> = keyed_direct
                .get(&anchor)
                .into_iter()
                .flatten()
                .filter(|other| **other != successor)
                .map(|other| hex_handle(*other))
                .collect();
            let action = if !others.is_empty() {
                stops.push(format!(
                    "the keyed configuration's {what} register also selects {}; it diverges",
                    others.join(", ")
                ));
                Action::Nothing("stopped: keyed configuration diverges")
            } else if selects(&keyed_facts, anchor, successor) {
                Action::Present
            } else {
                write(
                    entity! { config::anchor: anchor, config::selects: successor },
                    &mut fragment,
                );
                Action::Write
            };
            registers.push(RegisterRow {
                what,
                from: hex_handle(root),
                to: hex_handle(successor),
                action,
            });
        }
    }

    // Unexpected emptiness and the expected selection list.
    if !legacy_facts.is_empty()
        && workspaces.is_empty()
        && desired.is_empty()
        && registers.is_empty()
    {
        stops.push(
            "the legacy configuration holds facts but projects to nothing: an unexpectedly \
             empty result"
                .into(),
        );
    }
    if projected != expected {
        let missing = expected
            .difference(&projected)
            .map(|h| hex_handle(*h))
            .collect::<Vec<_>>();
        let extra = projected
            .difference(&expected)
            .map(|h| hex_handle(*h))
            .collect::<Vec<_>>();
        stops.push(format!(
            "the projected selections differ from the manifest's expected list: missing \
             {missing:?}, unexpected {extra:?}"
        ));
    }

    // The one fact for people that names the old configuration.
    let named = entity! { attrs::projected_from_config: legacy_config };
    let named_action = if exists!(pattern!(&keyed_facts,
        [{ _?entity @ attrs::projected_from_config: legacy_config }]))
    {
        Action::Present
    } else if legacy_facts.is_empty() {
        Action::Nothing("nothing projected")
    } else {
        write(named, &mut fragment);
        Action::Write
    };
    registers.push(RegisterRow {
        what: "projected from (for people)".into(),
        from: hex_handle(legacy_config),
        to: "keyed configuration".into(),
        action: named_action,
    });
    let address_registers = find!(endpoint: VerifyingKey,
        pattern!(&legacy_facts, [{ _?state @ selection::sync_endpoint: ?endpoint }]))
    .map(|endpoint| endpoint.to_bytes())
    .collect::<BTreeSet<_>>()
    .len();

    // Consumers pinned to an exact revision.
    let remap: BTreeMap<Id, Id> = workspaces.iter().map(|row| (row.old, row.new)).collect();
    let current_new: BTreeSet<Id> = workspaces.iter().map(|row| row.new).collect();
    let mut consumers = Vec::new();
    for consumer in &manifest.consumers {
        let old = Id::from_hex(&consumer.revision)
            .with_context(|| format!("consumer {:?}: revision is not 32 hex", consumer.name))?;
        let mut notes = Vec::new();
        let new = remap.get(&old).copied();
        if new.is_none() {
            if current_new.contains(&old) {
                notes.push("already pins the projected revision".into());
            } else {
                stops.push(format!(
                    "consumer {:?} pins {old:X}, which is not a current workspace revision of \
                     the legacy configuration",
                    consumer.name
                ));
            }
        }
        if let Some(path) = &consumer.path {
            // Both sets: a consumer may already pin the projected revision.
            let known: BTreeSet<Id> = historical_revisions.union(&current_new).copied().collect();
            match consumer_file(path, &consumer.kind, old, &known, &mapping, &routed) {
                Ok(found) => notes.extend(found),
                Err(error) => stops.push(format!("consumer {:?}: {error:#}", consumer.name)),
            }
        }
        consumers.push(ConsumerRow {
            name: consumer.name.clone(),
            kind: consumer.kind.clone(),
            path: consumer.path.clone(),
            old,
            new,
            notes,
        });
    }

    // Successors: resident and keyed, or minted here.
    let mut mints = Vec::new();
    let mut mint_fragments = Vec::new();
    let mut adopt = Vec::new();
    for (legacy_root, row) in &successors {
        let successor = mapping[legacy_root];
        // A supplied spec is checked against the manifest's successor first,
        // whether or not that successor is resident: a resident successor with
        // another spec is not "present".
        let minted = match (&row.mint, mint) {
            (Some(spec), true) => {
                let built = mint_roots(spec, keyed).and_then(|roots| {
                    successor_descriptor(&snapshot, *legacy_root, &roots, spec.threshold)
                });
                match built {
                    Err(error) => {
                        stops.push(format!("mint {}: {error:#}", hex_handle(successor)));
                        None
                    }
                    Ok((name, descriptor)) => {
                        let computed = handle_of(&descriptor);
                        if computed != successor {
                            stops.push(format!(
                                "the mint spec for {} describes {}, not the manifest's \
                                 successor {}",
                                hex_handle(*legacy_root),
                                hex_handle(computed),
                                hex_handle(successor)
                            ));
                            None
                        } else {
                            Some((spec, name, descriptor))
                        }
                    }
                }
            }
            _ => None,
        };
        if snapshot.contains_blob(successor)? {
            let facts: TribleSet = snapshot
                .get(successor)
                .map_err(|error| anyhow!("read successor {}: {error:?}", hex_handle(successor)))?;
            if ml_dsa_44_quorum_roots(&facts).is_empty() {
                stops.push(format!(
                    "successor {} is not a keyed (ML-DSA-44) descriptor",
                    hex_handle(successor)
                ));
            }
            // Content addressing: the resident descriptor is the spec's.
            if let Some((spec, name, _)) = minted {
                mints.push(MintRow {
                    legacy: *legacy_root,
                    successor,
                    name,
                    roots: spec.roots.clone(),
                    threshold: spec.threshold,
                    action: Action::Present,
                });
            }
        } else {
            match minted {
                Some((spec, name, descriptor)) => {
                    mints.push(MintRow {
                        legacy: *legacy_root,
                        successor,
                        name,
                        roots: spec.roots.clone(),
                        threshold: spec.threshold,
                        action: Action::Write,
                    });
                    mint_fragments.push((successor, descriptor));
                }
                // The spec's own stop says why.
                None if mint && row.mint.is_some() => {}
                None => stops.push(format!(
                    "successor {} (of {}) is not resident{}",
                    hex_handle(successor),
                    hex_handle(*legacy_root),
                    if row.mint.is_some() {
                        "; --mint would register it"
                    } else {
                        " and the manifest gives no mint spec"
                    }
                )),
            }
        }
        if row.adopt {
            adopt.push(format!(
                "trible pile collection adopt {} --into {} --from {} --key {}",
                pile.display(),
                hex_handle(successor),
                hex_handle(*legacy_root),
                key.display()
            ));
        }
    }

    Ok(Plan {
        host: manifest.host.clone(),
        pile: pile.to_owned(),
        key: key.to_owned(),
        typed: hex::encode(keyed.handle().raw),
        place: hex::encode(place.to_bytes()),
        legacy_config,
        legacy_facts: legacy_facts.len(),
        keyed_config,
        keyed_resident: keyed_view.is_some(),
        selections,
        undecodable_heads,
        workspaces,
        registers,
        address_registers,
        consumers,
        mints,
        adopt,
        expected,
        projected,
        stops,
        fragment,
        states,
        mint_fragments,
    })
}

fn settings_state(value: &NodeSettings) -> Fragment {
    entity! {
        config::anchor: attrs::NODE_SETTINGS,
        attrs::mcp_port: value.mcp_port,
        attrs::sync_enabled: value.sync_enabled,
        attrs::maintenance_enabled: value.maintenance_enabled,
    }
}

fn mint_roots(spec: &MintSpec, keyed: &KeyedWriter) -> Result<Vec<Blob<SigningPublicKey>>> {
    spec.roots
        .iter()
        .map(|root| {
            if root == "self" {
                return Ok(keyed.public_key().clone());
            }
            let bytes = hex::decode(root).context("a mint root is `self` or a key blob's hex")?;
            Ok(Blob::new(bytes.into()))
        })
        .collect()
}

/// Check a consumer's file read-only: it must pin the declared revision
/// and no other. A pin is an actual argument or assignment ([`pins`]): the
/// effective `--zooid-workspace ID` of a systemd unit, the effective
/// `FACULTIES_WORKSPACE=ID` of a unit or an environment file, or a Mini
/// provision's `workspace` field. A consumer of kind
/// `other` has no known syntax, so its file is only scanned for any 32-hex
/// revision of either configuration (legacy or projected), and the result is
/// reported as advisory: such a scan cannot tell a comment from a pin. A Mini
/// provision's `model_collection` is remapped when it is a collection of
/// this node's configuration.
fn consumer_file(
    path: &Path,
    kind: &str,
    revision: Id,
    known: &BTreeSet<Id>,
    mapping: &BTreeMap<CollectionHandle, CollectionHandle>,
    routed: &BTreeSet<CollectionHandle>,
) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut notes = Vec::new();
    if kind == "local-mind" {
        let value: serde_json::Value =
            serde_json::from_str(&text).context("a Mini provision is JSON")?;
        let pinned = value["workspace"].as_str().and_then(Id::from_hex);
        if pinned != Some(revision) {
            bail!(
                "{} pins workspace {:?}, the manifest says {revision:X}",
                path.display(),
                value["workspace"]
            );
        }
        if let Some(model) = value["model_collection"].as_str() {
            let model = crate::config::parse_handle(model)?;
            match mapping.get(&model) {
                Some(successor) => notes.push(format!(
                    "model_collection {} -> {}",
                    hex_handle(model),
                    hex_handle(*successor)
                )),
                None if routed.contains(&model) => {
                    bail!(
                        "its model_collection {} is routed and has no successor",
                        hex_handle(model)
                    )
                }
                None => notes.push(format!(
                    "model_collection {} is not in this node's configuration (model pile): unchanged",
                    hex_handle(model)
                )),
            }
        }
        return Ok(notes);
    }
    let marker = match kind {
        "zooid-workspace" => Some("--zooid-workspace"),
        "faculties-workspace" => Some("FACULTIES_WORKSPACE"),
        _ => None,
    };
    let mut seen = BTreeSet::new();
    match marker {
        Some(marker) => {
            seen = pins(&text, marker).map_err(|why| anyhow!("{}: {why}", path.display()))?
        }
        None => {
            let bytes = text.as_bytes();
            let mut start = 0;
            while start < bytes.len() {
                if !bytes[start].is_ascii_hexdigit() {
                    start += 1;
                    continue;
                }
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                    end += 1;
                }
                if end - start == 32 {
                    if let Some(id) = Id::from_hex(&text[start..end]) {
                        if known.contains(&id) {
                            seen.insert(id);
                        }
                    }
                }
                start = end;
            }
            notes.push(format!(
                "advisory: kind {kind:?} has no known pin syntax; a text scan found {} \
                 revision(s) of either configuration, comments included",
                seen.len()
            ));
        }
    }
    if !seen.contains(&revision) {
        bail!("{} does not pin {revision:X}", path.display());
    }
    if let Some(other) = seen.iter().find(|id| **id != revision) {
        bail!(
            "{} also pins revision {other:X}{}, which the manifest does not declare",
            path.display(),
            if known.contains(other) {
                ""
            } else {
                " (not a revision of either configuration)"
            }
        );
    }
    Ok(notes)
}

/// The revisions `text` pins with `marker`, read as narrowly as the
/// cutover needs. `--zooid-workspace` is read from a systemd unit only (as
/// `systemctl cat` prints it, drop-ins included): `[Service]` sections, an
/// empty `ExecStart=` resets the commands before it, and exactly one
/// effective ExecStart must remain; the pin is the whole word after
/// `--zooid-workspace` in it. `FACULTIES_WORKSPACE` is read from a unit's
/// `[Service]` `Environment=` assignments (an empty `Environment=` resets
/// them, the last assignment wins), or from a plain environment file whose
/// lines naming it are exactly `NAME=VALUE`. Lines starting with `#` or `;`
/// are comments. A pinned value is exactly 32 hex digits. Anything else
/// naming the marker (scripts, `export`, `echo`, quoting, backslashes,
/// `--zooid-workspace=ID`, which the CLI does not accept) is refused rather
/// than guessed. Not a shell or systemd interpreter.
fn pins(text: &str, marker: &str) -> Result<BTreeSet<Id>, String> {
    let exact = |value: &str| -> Result<Id, String> {
        (value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Id::from_hex(value))
            .flatten()
            .ok_or_else(|| format!("{marker} has the value {value:?}, not a 32-hex revision"))
    };
    let unquoted = |line: &str| -> Result<(), String> {
        if line.contains(['"', '\'', '\\']) {
            return Err(format!(
                "{marker} on a line with quotes or backslashes, which this check does not \
                 interpret: {line:?}"
            ));
        }
        Ok(())
    };
    let lines = || {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with(';'))
    };
    let unit = lines().any(|line| line.starts_with('[') && line.ends_with(']'));
    let argument = marker.starts_with("--");
    if !unit {
        if argument {
            return Err(format!(
                "{marker} is read from a systemd unit's [Service] ExecStart= only, and this \
                 file has no [Section]"
            ));
        }
        let mut value = None;
        for line in lines().filter(|line| line.contains(marker)) {
            unquoted(line)?;
            let Some((name, assigned)) = line.split_once('=') else {
                return Err(format!("{line:?} names {marker} but is not NAME=VALUE"));
            };
            if name.contains(char::is_whitespace) || assigned.contains(char::is_whitespace) {
                return Err(format!(
                    "{line:?}: an environment file's lines naming {marker} must be exactly \
                     NAME=VALUE"
                ));
            }
            if name == marker {
                value = Some(exact(assigned)?);
            }
        }
        return Ok(value.into_iter().collect());
    }
    let mut service = false;
    let mut commands: Vec<&str> = Vec::new();
    let mut assigned: Option<Id> = None;
    for line in lines() {
        if line.starts_with('[') && line.ends_with(']') {
            service = line == "[Service]";
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| service) else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "ExecStart" if value.is_empty() => commands.clear(),
            "ExecStart" => commands.push(value),
            "Environment" if !argument && value.is_empty() => assigned = None,
            "Environment" if !argument && value.contains(marker) => {
                unquoted(line)?;
                for word in value.split_whitespace() {
                    if let Some((name, set)) = word.split_once('=') {
                        if name == marker {
                            assigned = Some(exact(set)?);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !argument {
        return Ok(assigned.into_iter().collect());
    }
    let command = match commands.as_slice() {
        [] => return Ok(BTreeSet::new()),
        [command] => command.trim_start_matches(['-', '@', ':', '+', '!']),
        several => {
            return Err(format!(
                "{} effective ExecStart= commands; the cutover reads exactly one",
                several.len()
            ));
        }
    };
    let mut found = BTreeSet::new();
    if command.contains(marker) {
        unquoted(command)?;
        let words: Vec<&str> = command.split_whitespace().collect();
        for (at, word) in words.iter().enumerate() {
            if *word == marker {
                // The CLI refuses a repeated option, even with the same value.
                if !found.is_empty() {
                    return Err(format!("{marker} appears more than once in the command"));
                }
                found.insert(exact(words.get(at + 1).copied().unwrap_or(""))?);
            } else if word.starts_with(&format!("{marker}=")) {
                return Err(format!(
                    "{word:?}: the CLI takes {marker} and its value as two words"
                ));
            }
        }
    }
    Ok(found)
}

/// What `--apply` did.
pub struct Applied {
    pub states: usize,
    pub registered: usize,
}

/// Register the minted successors and append the projection, as one keyed
/// COMMIT through the node's keyed writer, which decides WRITE for H on the
/// keyed configuration first. Refused when the plan has stops.
pub fn apply(pile: &Path, keyed: &KeyedWriter, plan: &Plan) -> Result<Applied> {
    if !plan.stops.is_empty() {
        bail!(
            "the plan has {} stop conditions; nothing was written",
            plan.stops.len()
        );
    }
    if plan.writes_nothing() {
        return Ok(Applied {
            states: 0,
            registered: 0,
        });
    }
    let mut node = NodeStore::open(pile, NodeWriter::Keyed(keyed.clone()))?;
    let written = (|| -> Result<()> {
        for (successor, descriptor) in &plan.mint_fragments {
            let collection = node
                .pile
                .register_collection::<blobencodings::SimpleArchive>(descriptor.clone())
                .map_err(|error| anyhow!("register {}: {error:?}", hex_handle(*successor)))?;
            if collection.handle() != *successor {
                bail!(
                    "registered {} for {}",
                    hex_handle(collection.handle()),
                    hex_handle(*successor)
                );
            }
        }
        if plan.states > 0 {
            let config = node.config;
            node.writer
                .commit(&mut node.pile, config, plan.fragment.clone())?;
        }
        node.pile.flush().context("flush the node pile")?;
        Ok(())
    })();
    let closed = node.close();
    match (written, closed) {
        (Ok(()), Ok(())) => Ok(Applied {
            states: plan.states,
            registered: plan.mint_fragments.len(),
        }),
        (Ok(()), Err(close)) => Err(close),
        (Err(error), closed) => Err(crate::node_store::with_close_error(error, closed)),
    }
}

/// The node's switched writer, or a refusal: an unswitched or interrupted
/// key layout is never projected.
pub fn switched_writer(key: &Path) -> Result<(KeyedWriter, VerifyingKey)> {
    match crate::node_keys::classify(key)? {
        KeyLayout::Switched { .. } => {}
        KeyLayout::Unswitched => bail!(
            "{} is the unswitched legacy key: the projection runs only on a finished switch \
             (state 5, `{}`); refused, nothing was read",
            key.display(),
            crate::node_keys::SWITCH
        ),
        KeyLayout::Interrupted { state, .. } => bail!(
            "the key switch beside {} is unfinished ({state}): the projection runs only on a \
             finished switch; refused, nothing was read",
            key.display()
        ),
    }
    let writer = NodeWriter::load(key)?;
    let place = writer.place();
    let NodeWriter::Keyed(keyed) = writer else {
        bail!("{} changed while it was read", key.display());
    };
    Ok((keyed, place))
}

/// One run: plan, print, and with `apply` write and verify by a cold
/// re-read that plans nothing new. Returns the report and whether it
/// passed (no stop condition).
pub fn project(
    pile: &Path,
    key: &Path,
    expected_place: Option<[u8; 32]>,
    manifest: &Manifest,
    mint: bool,
    apply_it: bool,
) -> Result<(String, bool)> {
    let (keyed, place) = switched_writer(key)?;
    if expected_place.is_some_and(|expected| expected != place.to_bytes()) {
        bail!("node locator signing identity mismatch: refused, nothing was read");
    }
    let planned = plan(pile, key, &keyed, place, manifest, mint)?;
    let mut report = planned.to_string();
    if !planned.stops.is_empty() {
        let _ = writeln!(
            report,
            "nothing was written: resolve every stop condition first"
        );
        return Ok((report, false));
    }
    if !apply_it {
        let _ = writeln!(report, "dry run: nothing was written (--apply writes)");
        return Ok((report, true));
    }
    let applied = apply(pile, &keyed, &planned)?;
    let _ = writeln!(
        report,
        "applied: {} configuration states in {} keyed commit, {} descriptors registered",
        applied.states,
        usize::from(applied.states > 0),
        applied.registered
    );
    let again = plan(pile, key, &keyed, place, manifest, mint)?;
    if !again.stops.is_empty() || !again.writes_nothing() {
        let _ = writeln!(
            report,
            "VERIFY FAILED: a cold re-read still plans {} states, {} registrations, stops {:?}",
            again.states(),
            again.registrations(),
            again.stops
        );
        return Ok((report, false));
    }
    let _ = writeln!(
        report,
        "verified: a cold re-read plans nothing new; the keyed configuration selects exactly \
         the {} expected successors",
        again.projected.len()
    );
    Ok((report, true))
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "cutover project-config{}",
            self.host
                .as_ref()
                .map(|h| format!(" ({h})"))
                .unwrap_or_default()
        )?;
        writeln!(f, "node pile      {}", self.pile.display())?;
        writeln!(
            f,
            "H              {} (typed {})",
            self.typed,
            self.key.display()
        )?;
        writeln!(
            f,
            "P_old          {} (retained key: read only, signs nothing)",
            self.place
        )?;
        writeln!(
            f,
            "legacy config  {} ({} admitted facts, read as P_old)",
            hex_handle(self.legacy_config),
            self.legacy_facts
        )?;
        writeln!(
            f,
            "keyed config   {} ({})",
            hex_handle(self.keyed_config),
            if self.keyed_resident {
                "resident"
            } else {
                "not resident yet"
            }
        )?;
        writeln!(
            f,
            "selections ({} collections, {} undecodable heads skipped)",
            self.selections.len(),
            self.undecodable_heads
        )?;
        for row in &self.selections {
            let state = match &row.state {
                Selection::Conflicted(heads) => format!("Conflicted({})", heads.len()),
                other => format!("{other:?}"),
            };
            writeln!(
                f,
                "  {state:<11} {} -> {}  {}",
                hex_handle(row.legacy),
                row.successor
                    .map_or_else(|| "(no successor)".into(), hex_handle),
                row.action
            )?;
        }
        writeln!(
            f,
            "workspaces ({} current revisions)",
            self.workspaces.len()
        )?;
        for row in &self.workspaces {
            writeln!(
                f,
                "  {:?} anchor {:X}: revision {:X} -> {:X}  {}",
                row.label, row.anchor, row.old, row.new, row.action
            )?;
            for (role_id, (from, to)) in &row.routes {
                writeln!(
                    f,
                    "    {:<12} {} -> {}",
                    role(*role_id),
                    hex_handle(*from),
                    hex_handle(*to)
                )?;
            }
        }
        writeln!(f, "registers")?;
        for row in &self.registers {
            writeln!(
                f,
                "  {}: {} -> {}  {}",
                row.what, row.from, row.to, row.action
            )?;
        }
        writeln!(
            f,
            "  address registers: {} in the legacy configuration, not carried (the endpoint writes its own)",
            self.address_registers
        )?;
        writeln!(
            f,
            "consumers pinned to a revision ({}; this command never edits them)",
            self.consumers.len()
        )?;
        for row in &self.consumers {
            writeln!(
                f,
                "  {:?} [{}]{}: {:X} -> {}",
                row.name,
                row.kind,
                row.path
                    .as_ref()
                    .map(|p| format!(" {}", p.display()))
                    .unwrap_or_default(),
                row.old,
                row.new
                    .map_or_else(|| "(none)".into(), |id| format!("{id:X}"))
            )?;
            for note in &row.notes {
                writeln!(f, "    {note}")?;
            }
        }
        // A consumer declares the legacy revision or, on a rerun after it
        // was updated, the projected one.
        let pinned: BTreeSet<Id> = self.consumers.iter().map(|row| row.old).collect();
        for row in self
            .workspaces
            .iter()
            .filter(|row| !pinned.contains(&row.old) && !pinned.contains(&row.new))
        {
            writeln!(
                f,
                "  (no consumer declared for {:?} {:X})",
                row.label, row.old
            )?;
        }
        if !self.mints.is_empty() {
            writeln!(f, "mint ({} successors)", self.mints.len())?;
            for row in &self.mints {
                writeln!(
                    f,
                    "  {} -> {} {:?} roots {:?} threshold {}  {}",
                    hex_handle(row.legacy),
                    hex_handle(row.successor),
                    row.name,
                    row.roots,
                    row.threshold,
                    if row.action == Action::Present {
                        "present".to_string()
                    } else {
                        "register".into()
                    }
                )?;
            }
        }
        writeln!(
            f,
            "adopt (after --apply: each first without, then with --apply)"
        )?;
        for line in &self.adopt {
            writeln!(f, "  {line}")?;
        }
        writeln!(
            f,
            "expected selections: {} in the manifest, {} projected{}",
            self.expected.len(),
            self.projected.len(),
            if self.expected == self.projected {
                ": equal"
            } else {
                ": DIFFER"
            }
        )?;
        writeln!(
            f,
            "would write: {} configuration states in {} keyed commit; {} descriptors to register",
            self.states,
            usize::from(self.states > 0),
            self.mint_fragments.len()
        )?;
        if self.stops.is_empty() {
            writeln!(f, "stop conditions: none")?;
        } else {
            writeln!(f, "STOP ({}):", self.stops.len())?;
            for stop in &self.stops {
                writeln!(f, "  {stop}")?;
            }
        }
        Ok(())
    }
}

pub const USAGE: &str =
    "erlkonig cutover project-config --data-dir ABSOLUTE_APP_DIR --manifest FILE [--mint] [--apply]
  Projects a switched node's legacy configuration into its keyed configuration
  (cutover C6: the owner and every writer stopped, sync off). Dry run unless
  --apply. --mint also registers the successor descriptors the manifest
  describes. Refused on an unswitched or interrupted key layout.

erlkonig cutover serve-held --data-dir ABSOLUTE_APP_DIR --manifest FILE
  Starts a cutover-only C7 owner: verifies P_old and H against the frozen
  manifest and requires explicit sync=off, maintenance=off in H's keyed config
  before touching the pile (without placement or ordinary writers). Release
  sync through ordinary config_set_settings on the running owner.";

/// `erlkonig cutover ...`: returns whether the run passed.
pub fn command(args: &[OsString]) -> Result<bool> {
    let words: Vec<&str> = args
        .iter()
        .map(|arg| arg.to_str().context("arguments must be UTF-8"))
        .collect::<Result<_>>()?;
    match words.as_slice() {
        [] | ["--help"] | ["-h"] => {
            println!("{USAGE}");
            return Ok(true);
        }
        ["project-config", ..] => {
            let mut data_dir = None;
            let mut manifest = None;
            let (mut mint, mut apply_it) = (false, false);
            let mut rest = words[1..].iter();
            while let Some(word) = rest.next() {
                match *word {
                    "--mint" if !mint => mint = true,
                    "--apply" if !apply_it => apply_it = true,
                    "--data-dir" if data_dir.is_none() => {
                        data_dir = Some(PathBuf::from(
                            rest.next().context("--data-dir needs a value")?,
                        ))
                    }
                    "--manifest" if manifest.is_none() => {
                        manifest = Some(PathBuf::from(
                            rest.next().context("--manifest needs a value")?,
                        ))
                    }
                    other => bail!("unexpected or repeated argument {other:?}\n{USAGE}"),
                }
            }
            let data_dir = data_dir.context("--data-dir is required")?;
            if !data_dir.is_absolute() {
                bail!("--data-dir must be an absolute path");
            }
            let manifest_path = manifest.context("--manifest is required")?;
            let manifest = load_manifest(&manifest_path)?;
            let (report, passed) = run_in(&data_dir, &manifest, mint, apply_it)?;
            print!("{report}");
            Ok(passed)
        }
        ["serve-held", ..] => {
            let mut data_dir = None;
            let mut manifest = None;
            let mut rest = words[1..].iter();
            while let Some(word) = rest.next() {
                match *word {
                    "--data-dir" if data_dir.is_none() => {
                        data_dir = Some(PathBuf::from(
                            rest.next().context("--data-dir needs a value")?,
                        ))
                    }
                    "--manifest" if manifest.is_none() => {
                        manifest = Some(PathBuf::from(
                            rest.next().context("--manifest needs a value")?,
                        ))
                    }
                    other => bail!("unexpected or repeated argument {other:?}\n{USAGE}"),
                }
            }
            let data_dir = data_dir.context("--data-dir is required")?;
            if !data_dir.is_absolute() {
                bail!("--data-dir must be an absolute path");
            }
            let manifest_path = manifest.context("--manifest is required")?;
            serve_held(&data_dir, &manifest_path)?;
            Ok(true)
        }
        _ => bail!("unknown cutover command\n{USAGE}"),
    }
}

mod hold_signal {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn request(_: libc::c_int) {
        REQUESTED.store(true, Ordering::Relaxed);
    }

    pub(super) fn requested() -> bool {
        REQUESTED.load(Ordering::Relaxed)
    }

    pub(super) fn install() -> std::io::Result<()> {
        REQUESTED.store(false, Ordering::Relaxed);
        #[cfg(target_os = "linux")]
        let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGUSR1];
        #[cfg(not(target_os = "linux"))]
        let signals = [libc::SIGINT, libc::SIGTERM];
        for signal in signals {
            // SAFETY: foreground cutover process owns these dispositions until exit;
            // handler writes only to a static lock-free flag.
            let prev = unsafe { libc::signal(signal, request as *const () as libc::sighandler_t) };
            if prev == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

fn serve_held(data_dir: &Path, manifest_path: &Path) -> Result<()> {
    use std::io::Write as _;
    hold_signal::install()?;
    let layout = crate::paths::Layout::application(data_dir)?;
    let control = crate::pile_upgrade::StartupControl::new(false)
        .with_cutover_hold(manifest_path.to_path_buf());
    let mut runtime = crate::runtime::Runtime::start_controlled(&layout, &control)?;
    let status = runtime.status();
    println!(
        "node_id={} mcp_url={} services={:?}",
        status.node_id.as_deref().unwrap_or(""),
        status.mcp_url.as_deref().unwrap_or(""),
        status.node.services,
    );
    let _ = std::io::stdout().flush();
    while !hold_signal::requested() {
        if let Some(prompt) = runtime.take_secret_prompt() {
            prompt.answer(crate::secret_entry::EntryAnswer::Unavailable);
        }
        if let Some(prompt) = runtime.take_import_prompt() {
            prompt.answer(crate::local_import::ImportAnswer::Unavailable);
        }
        if let Some(prompt) = runtime.take_protected_prompt() {
            prompt.answer(crate::protected_access::unavailable());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    runtime.finish()
}

/// [`project`] for the node an app data directory selects, holding its
/// owner lock: refused while an owner runs.
pub fn run_in(
    data_dir: &Path,
    manifest: &Manifest,
    mint: bool,
    apply_it: bool,
) -> Result<(String, bool)> {
    let layout = crate::paths::Layout::application(data_dir)?;
    let lock = layout.lock();
    let _held = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(apply_it)
        .truncate(false)
        .open(&lock)
    {
        Ok(file) => {
            file.try_lock().map_err(|_| {
                anyhow!(
                    "an Erlkonig owner holds {}: stop it (and every writer) first",
                    lock.display()
                )
            })?;
            Some(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !apply_it => None,
        Err(error) => return Err(error).with_context(|| format!("open {}", lock.display())),
    };
    let (node, expected) = layout.selected_node()?;
    project(&node.pile, &node.key, expected, manifest, mint, apply_it)
}

#[cfg(test)]
mod tests;
