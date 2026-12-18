//! Pile-native workspace faculty definitions, revision selection, and
//! workspace-scoped execution substrate (`b246c8b1`).
//!
//! A faculty-definitions collection is an ordinary TribleSpace collection
//! (shareable across workspaces via ordinary capability grants, separate from
//! every workspace's private domain data collections). Each workspace routes
//! its faculty-definitions collection under [`FACULTY_SCOPE_ID`] and may
//! optionally route an independent selection collection under
//! [`FACULTY_SELECTION_SCOPE_ID`] to pin, hot-swap, roll back, or disable
//! individual tool revisions without affecting other workspaces sharing the
//! same definitions collection.
//!
//! No shadow model or global workspace cache is kept: active tool revisions are
//! queried directly from the pile, and each invocation receives a
//! [`ScopedWorkspaceHost`] bound strictly to the calling workspace's admitted
//! collections for the tool revision's declared `required_roles`.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::VerifyingKey;
use faculties::goals::{Goals, ListOptions};
use faculties::mcp::{self, Bytes};
use faculties::out::Out;
use faculties::storage::{Storage, read_fact_collection};
use serde::Deserialize;
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionHandle, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::macros::id_hex;
use triblespace::prelude::*;

use crate::lean_faculty::{LeanExportKind, LoadedLeanFaculty};

/// Workspace route role for the collection holding versioned faculty tool
/// definitions (shareable across workspaces via ordinary READ grants).
/// Minted verbatim with `trible genid` on 2026-12-18.
pub const FACULTY_SCOPE_ID: Id = id_hex!("67F69E3DD1A8036E97A4A5123FF9454E");

/// Optional workspace route role for an independent per-workspace selection
/// register pinning/disabling exact revisions from [`FACULTY_SCOPE_ID`].
/// Minted verbatim with `trible genid` on 2026-12-18.
pub const FACULTY_SELECTION_SCOPE_ID: Id = id_hex!("7E9DF8B872FEBEDC172F1490DC40F475");

/// Entity tag marking a versioned faculty tool definition revision.
/// Minted verbatim with `trible genid` on 2026-12-18.
pub const TOOL_REVISION_TAG: Id = id_hex!("B435C963EE8796F44603817656FFE0A4");

/// Entity tag marking a workspace's per-tool selection observation.
/// Minted verbatim with `trible genid` on 2026-12-18.
pub const TOOL_SELECTION_TAG: Id = id_hex!("AF33226BA7FBD2302A77AE76BCC8E03A");

/// TribleSpace attributes for versioned faculty definitions and workspace
/// selections. All IDs minted verbatim with `trible genid` on 2026-12-18.
pub mod schema {
    use triblespace::prelude::*;

    attributes! {
        /// MCP tool name advertised by this faculty revision (e.g. `"goals_list"`).
        "D4106EDA8F652CF64CA625D3C74B8432" as pub tool_name: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Tool description advertised in `tools/list`.
        "A5113255CE2127122FFA65FEC4992B05" as pub description: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Plain JSON object input schema for the tool's own arguments (before
        /// `WorkspaceDispatch` wraps the reserved `workspace` field).
        "767BEE9C6B99EE179C47F53F68635766" as pub input_schema: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Collection role scope ID required from the calling workspace for READ (0..N).
        "275C108A0963235DFAF79C7D110CD429" as pub required_role: inlineencodings::GenId;
        /// Collection role scope ID optionally read from the calling workspace when
        /// routed, READ-admitted, and (under a host-trusted selection pin) authorized
        /// by that selection (0..N).
        "5F29C94CE1EC73EC4AF67D29636FBE8A" as pub optional_role: inlineencodings::GenId;
        /// Collection role scope ID required from the calling workspace for WRITE (0..N).
        /// Kept distinct from `required_role` so read-only tools cannot commit even when
        /// the host holds WRITE capability on the underlying collection.
        "CDE21F2C9BBF279DE4F62A1D32605A21" as pub write_role: inlineencodings::GenId;
        /// Entry symbol / handler identifier within the loaded module.
        "6D4173AC88D94C003549510B86EA6A68" as pub entry_symbol: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional content-addressed source blob handle (e.g. Lean 4 source, "view source").
        "6D0CF71D9616FED5F28C7EFA78D41393" as pub source_blob: inlineencodings::Handle<blobencodings::RawBytes>;
        /// Optional content-addressed compiled artifact blob handle (`.dylib` / `.so`).
        "15BC675CEE58599BACC641382ABA81D1" as pub artifact_blob: inlineencodings::Handle<blobencodings::RawBytes>;
        /// Optional `build_input_resource` digest pinning source + toolchain inputs.
        "E188C331EB8F6E69BA3BE134CED82CA0" as pub build_input_digest: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional `artifact_resource` digest pinning build inputs + artifact bytes.
        "B5C5331A4BB82D303B6E30D2513FE0BB" as pub artifact_digest: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Exact tool revision entity ID selected by a workspace selection observation.
        "5D95DABE05E3EFCD98EB14133026A2B1" as pub selects_revision: inlineencodings::GenId;
        /// Explicit enable/disable state for a tool revision or workspace selection.
        "6029BC6E30BF94DB16A5D4C96FF6B4E8" as pub enabled: inlineencodings::Boolean;
    }
}

/// Content-addressed blob handle (BLAKE3 digest).
pub type BlobDigest = [u8; 32];

/// Content-addressed artifact pin recorded in a host-trusted
/// [`FACULTY_SELECTION_SCOPE_ID`] collection (`b246c8b1`, notes `a91c24fe` + `0ee5a3c7`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSelectionPin {
    pub selection_collection: CollectionHandle,
    pub build_input_digest: Option<String>,
    pub artifact_digest: Option<String>,
    /// Explicit optional READ roles authorized by the host-trusted selection.
    /// Open-world `optional_role` annotations on a shared revision cannot grant
    /// read access unless also present here.
    pub allowed_optional_roles: BTreeSet<Id>,
    /// Explicit writable roles authorized by the host-trusted selection.
    /// Open-world `write_role` annotations on a shared revision cannot grant
    /// write access unless also present here.
    pub allowed_write_roles: BTreeSet<Id>,
}

/// One immutable faculty tool revision observed in a workspace's routed
/// faculty-definitions collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacultyToolRevision {
    pub revision_id: Id,
    pub faculty_collection: CollectionHandle,
    pub tool_name: String,
    pub description: String,
    pub input_schema: String,
    pub required_roles: Vec<Id>,
    pub optional_roles: Vec<Id>,
    pub write_roles: Vec<Id>,
    pub entry_symbol: String,
    pub source_blob: Option<BlobDigest>,
    pub artifact_blob: Option<BlobDigest>,
    pub build_input_digest: Option<String>,
    pub artifact_digest: Option<String>,
    pub pinned_selection: Option<HostSelectionPin>,
}

/// Scoped, workspace-isolated host view passed to one loaded faculty call.
///
/// Holds a `Storage` restricted strictly to the calling workspace's routes for
/// the revision's declared `required_roles`. The handler cannot open or name
/// any other workspace's collections or undeclared roles.
pub struct ScopedWorkspaceHost {
    workspace_id: Id,
    allowed_roles: BTreeSet<Id>,
    allowed_write_roles: BTreeSet<Id>,
    scoped_storage: Storage,
}

impl ScopedWorkspaceHost {
    pub fn workspace_id(&self) -> Id {
        self.workspace_id
    }

    pub fn allowed_roles(&self) -> &BTreeSet<Id> {
        &self.allowed_roles
    }

    pub fn allowed_write_roles(&self) -> &BTreeSet<Id> {
        &self.allowed_write_roles
    }

    /// Return a `Storage` restricted strictly to one declared role in the
    /// calling workspace. Refuses any undeclared role.
    pub fn storage_for_role(&self, role: Id) -> Result<Storage> {
        if !self.allowed_roles.contains(&role) {
            bail!(
                "loaded faculty attempted to access undeclared role {:X} in workspace {:X}",
                role,
                self.workspace_id
            );
        }
        let handle = self
            .scoped_storage
            .collection_routes()
            .and_then(|routes| routes.get(&role).copied())
            .with_context(|| {
                format!(
                    "role {:X} is not configured in workspace {:X}",
                    role, self.workspace_id
                )
            })?;
        let mut routes = BTreeMap::new();
        routes.insert(role, handle);
        Ok(self.scoped_storage.clone().with_collections(routes))
    }

    /// Read admitted facts from one declared role in the calling workspace.
    pub fn read_role_facts(&self, role: Id) -> Result<TribleSet> {
        let storage = self.storage_for_role(role)?;
        storage.with_store(|store, signer, runtime| {
            let collection =
                storage.open_collection_read(store, role, signer.verifying_key(), runtime)?;
            let snapshot = store.snapshot()?;
            let (facts, _support) = read_fact_collection(collection, &snapshot)?;
            Ok(facts)
        })
    }

    /// Read admitted facts AND any resolvable UTF-8 blobs referenced by 32-byte
    /// values from one declared role in the calling workspace. Domain-agnostic:
    /// the host never interprets schema attributes or entity kinds.
    pub fn read_role_bundle(&self, role: Id) -> Result<(TribleSet, BTreeMap<String, String>)> {
        let storage = self.storage_for_role(role)?;
        storage.with_store(|store, signer, runtime| {
            let collection =
                storage.open_collection_read(store, role, signer.verifying_key(), runtime)?;
            let snapshot = store.snapshot()?;
            let (facts, _support) = read_fact_collection(collection, &snapshot)?;
            let mut seen_values: BTreeSet<[u8; 32]> = BTreeSet::new();
            let mut utf8_blobs = BTreeMap::new();
            for trible in facts.iter() {
                let raw = trible.v::<inlineencodings::R256>().raw;
                if seen_values.insert(raw) {
                    let handle =
                        Inline::<inlineencodings::Handle<blobencodings::UTF8String>>::new(raw);
                    if let Ok(view) =
                        BlobStoreGet::get::<View<str>, blobencodings::UTF8String>(&snapshot, handle)
                    {
                        utf8_blobs.insert(hex::encode(raw), (*view).to_owned());
                    }
                }
            }
            Ok((facts, utf8_blobs))
        })
    }

    /// Commit a fragment atomically to one declared writable role in the calling
    /// workspace. Refuses any role not explicitly listed in `write_roles`.
    pub fn commit_role_fragment(&self, role: Id, fragment: Fragment) -> Result<()> {
        if !self.allowed_write_roles.contains(&role) {
            bail!(
                "loaded faculty attempted to write undeclared write_role {:X} in workspace {:X}",
                role,
                self.workspace_id
            );
        }
        let handle = self
            .scoped_storage
            .collection_routes()
            .and_then(|routes| routes.get(&role).copied())
            .with_context(|| {
                format!(
                    "write role {:X} is not configured in workspace {:X}",
                    role, self.workspace_id
                )
            })?;
        let mut routes = BTreeMap::new();
        routes.insert(role, handle);
        let storage = self.scoped_storage.clone().with_collections(routes);
        storage.with_store(|store, signer, runtime| {
            let collection =
                storage.open_collection_write(store, role, signer.verifying_key(), runtime)?;
            store
                .commit(collection, signer, fragment)
                .map_err(|error| anyhow!("commit loaded faculty fragment: {error:?}"))?;
            runtime.block_on(faculties::storage::ensure_downstream(
                store, collection, signer,
            ))?;
            store
                .flush()
                .map_err(|error| anyhow!("flush loaded faculty fragment: {error:?}"))?;
            Ok(())
        })
    }
}

/// One loaded, pinned revision handler. Cloned as an `Arc` before invocation so
/// in-flight calls complete on their pinned revision while newer calls hot-swap
/// to a replacement revision without restarting the host or conversation.
pub trait LoadedToolHandler: Send + Sync {
    fn revision_id(&self) -> Id;
    fn invoke(&self, host: &ScopedWorkspaceHost, arguments: Bytes, out: &mut Out<'_>)
    -> Result<()>;
}

/// Runtime seam that verifies and loads a [`FacultyToolRevision`] into an
/// executable [`LoadedToolHandler`] (for example, a Lean 4 `.dylib`/`.so`
/// artifact loader verifying `build_input_digest` and `artifact_digest`, or a
/// migrated native handler during Rust-to-Lean transition).
pub trait LoadedFacultyRuntime: Send + Sync {
    fn load(
        &self,
        revision: &FacultyToolRevision,
        storage: &Storage,
    ) -> Result<Arc<dyn LoadedToolHandler>>;
}

/// Author one versioned read-only faculty tool revision into `collection`.
#[allow(clippy::too_many_arguments)]
pub fn publish_tool_revision(
    storage: &Storage,
    collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    description: &str,
    input_schema: &str,
    required_roles: &[Id],
    entry_symbol: &str,
    source_bytes: Option<&[u8]>,
    artifact_bytes: Option<&[u8]>,
    build_input_digest: Option<&str>,
    artifact_digest: Option<&str>,
    supersedes: &[Id],
) -> Result<Id> {
    publish_tool_revision_with_writes(
        storage,
        collection,
        tool_name,
        description,
        input_schema,
        required_roles,
        &[],
        entry_symbol,
        source_bytes,
        artifact_bytes,
        build_input_digest,
        artifact_digest,
        supersedes,
    )
}

/// Author one versioned faculty tool revision into `collection` with explicit
/// `required_roles` (READ) and `write_roles` (WRITE).
#[allow(clippy::too_many_arguments)]
pub fn publish_tool_revision_with_writes(
    storage: &Storage,
    collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    description: &str,
    input_schema: &str,
    required_roles: &[Id],
    write_roles: &[Id],
    entry_symbol: &str,
    source_bytes: Option<&[u8]>,
    artifact_bytes: Option<&[u8]>,
    build_input_digest: Option<&str>,
    artifact_digest: Option<&str>,
    supersedes: &[Id],
) -> Result<Id> {
    publish_tool_revision_with_roles(
        storage,
        collection,
        tool_name,
        description,
        input_schema,
        required_roles,
        &[],
        write_roles,
        entry_symbol,
        source_bytes,
        artifact_bytes,
        build_input_digest,
        artifact_digest,
        supersedes,
    )
}

/// Author one versioned faculty tool revision into `collection` with explicit
/// `required_roles` (mandatory READ), `optional_roles` (optional READ when
/// routed and authorized), and `write_roles` (WRITE).
#[allow(clippy::too_many_arguments)]
pub fn publish_tool_revision_with_roles(
    storage: &Storage,
    collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    description: &str,
    input_schema: &str,
    required_roles: &[Id],
    optional_roles: &[Id],
    write_roles: &[Id],
    entry_symbol: &str,
    source_bytes: Option<&[u8]>,
    artifact_bytes: Option<&[u8]>,
    build_input_digest: Option<&str>,
    artifact_digest: Option<&str>,
    supersedes: &[Id],
) -> Result<Id> {
    let rev_id = genid();
    let rev_raw = *rev_id;
    storage.with_store(|store, signer, _runtime| {
        let mut frag = entity! { &rev_id @
            metadata::tag: TOOL_REVISION_TAG,
            schema::tool_name: tool_name,
            schema::description: description,
            schema::input_schema: input_schema,
            schema::entry_symbol: entry_symbol,
            schema::required_role*: required_roles.iter().copied(),
            schema::optional_role*: optional_roles.iter().copied(),
            schema::write_role*: write_roles.iter().copied(),
            schema::enabled: true,
            metadata::supersedes*: supersedes.iter().copied(),
        };
        if let Some(bytes) = source_bytes {
            frag += entity! { &rev_id @
                schema::source_blob: bytes.to_vec(),
            };
        }
        if let Some(bytes) = artifact_bytes {
            frag += entity! { &rev_id @
                schema::artifact_blob: bytes.to_vec(),
            };
        }
        if let Some(digest) = build_input_digest {
            frag += entity! { &rev_id @
                schema::build_input_digest: digest,
            };
        }
        if let Some(digest) = artifact_digest {
            frag += entity! { &rev_id @
                schema::artifact_digest: digest,
            };
        }
        store
            .commit(collection, signer, frag)
            .map_err(|error| anyhow!("commit faculty tool revision: {error:?}"))?;
        store
            .flush()
            .map_err(|error| anyhow!("flush faculty tool revision: {error:?}"))?;
        Ok(rev_raw)
    })
}

/// Author one per-workspace tool selection observation into `selection_collection`.
/// Passing `selected_revision: Some(rev_id)` selects that revision for `tool_name`;
/// passing `None` disables `tool_name` in this workspace without affecting others.
pub fn select_workspace_tool(
    storage: &Storage,
    selection_collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    selected_revision: Option<Id>,
    supersedes: &[Id],
) -> Result<Id> {
    select_workspace_tool_with_pin(
        storage,
        selection_collection,
        tool_name,
        selected_revision,
        None,
        None,
        &[],
        &[],
        supersedes,
    )
}

/// Author one per-workspace tool selection observation explicitly pinning exact
/// content-addressed `(build_input_digest, artifact_digest)` inside the
/// host-trusted `selection_collection`. Required for loading native artifacts
/// from a shared/third-party [`FACULTY_SCOPE_ID`] collection so open-world
/// annotations on `revision_id` can never swap executed bytes.
///
/// Defaults to read-only (`allowed_optional_roles = []`, `allowed_write_roles = []`);
/// use [`select_workspace_tool_pinned_with_writes`] or
/// [`select_workspace_tool_pinned_with_roles`] to authorize optional reads or writes.
pub fn select_workspace_tool_pinned(
    storage: &Storage,
    selection_collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    selected_revision: Id,
    build_input_digest: &str,
    artifact_digest: &str,
    supersedes: &[Id],
) -> Result<Id> {
    select_workspace_tool_pinned_with_roles(
        storage,
        selection_collection,
        tool_name,
        selected_revision,
        build_input_digest,
        artifact_digest,
        &[],
        &[],
        supersedes,
    )
}

/// Author one per-workspace tool selection observation pinning exact
/// `(build_input_digest, artifact_digest)` AND explicit host-authorized
/// `allowed_write_roles`.
#[allow(clippy::too_many_arguments)]
pub fn select_workspace_tool_pinned_with_writes(
    storage: &Storage,
    selection_collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    selected_revision: Id,
    build_input_digest: &str,
    artifact_digest: &str,
    allowed_write_roles: &[Id],
    supersedes: &[Id],
) -> Result<Id> {
    select_workspace_tool_pinned_with_roles(
        storage,
        selection_collection,
        tool_name,
        selected_revision,
        build_input_digest,
        artifact_digest,
        &[],
        allowed_write_roles,
        supersedes,
    )
}

/// Author one per-workspace tool selection observation pinning exact
/// `(build_input_digest, artifact_digest)`, explicit host-authorized
/// `allowed_optional_roles`, and explicit host-authorized `allowed_write_roles`.
#[allow(clippy::too_many_arguments)]
pub fn select_workspace_tool_pinned_with_roles(
    storage: &Storage,
    selection_collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    selected_revision: Id,
    build_input_digest: &str,
    artifact_digest: &str,
    allowed_optional_roles: &[Id],
    allowed_write_roles: &[Id],
    supersedes: &[Id],
) -> Result<Id> {
    select_workspace_tool_with_pin(
        storage,
        selection_collection,
        tool_name,
        Some(selected_revision),
        Some(build_input_digest),
        Some(artifact_digest),
        allowed_optional_roles,
        allowed_write_roles,
        supersedes,
    )
}

#[allow(clippy::too_many_arguments)]
fn select_workspace_tool_with_pin(
    storage: &Storage,
    selection_collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    selected_revision: Option<Id>,
    build_input_digest: Option<&str>,
    artifact_digest: Option<&str>,
    allowed_optional_roles: &[Id],
    allowed_write_roles: &[Id],
    supersedes: &[Id],
) -> Result<Id> {
    let sel_id = genid();
    let sel_raw = *sel_id;
    storage.with_store(|store, signer, _runtime| {
        let mut frag = entity! { &sel_id @
            metadata::tag: TOOL_SELECTION_TAG,
            schema::tool_name: tool_name,
            schema::enabled: selected_revision.is_some(),
            schema::optional_role*: allowed_optional_roles.iter().copied(),
            schema::write_role*: allowed_write_roles.iter().copied(),
            metadata::supersedes*: supersedes.iter().copied(),
        };
        if let Some(rev) = selected_revision {
            frag += entity! { &sel_id @
                schema::selects_revision: rev,
            };
        }
        if let Some(digest) = build_input_digest {
            frag += entity! { &sel_id @
                schema::build_input_digest: digest,
            };
        }
        if let Some(digest) = artifact_digest {
            frag += entity! { &sel_id @
                schema::artifact_digest: digest,
            };
        }
        store
            .commit(selection_collection, signer, frag)
            .map_err(|error| anyhow!("commit workspace faculty selection: {error:?}"))?;
        store
            .flush()
            .map_err(|error| anyhow!("flush workspace faculty selection: {error:?}"))?;
        Ok(sel_raw)
    })
}

fn read_text<R: BlobStoreGet>(
    snapshot: &R,
    handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
) -> Result<String> {
    let view: View<str> = snapshot
        .get(handle)
        .map_err(|error| anyhow!("read UTF-8 blob from faculty collection: {error:?}"))?;
    Ok(view.to_string())
}

fn unique_text_field<R: BlobStoreGet>(
    snapshot: &R,
    values: impl IntoIterator<Item = Inline<inlineencodings::Handle<blobencodings::UTF8String>>>,
    rev_id: Id,
    field: &str,
) -> Result<Option<String>> {
    let mut distinct: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut first = None;
    for h in values {
        if distinct.insert(h.raw) && first.is_none() {
            first = Some(h);
        }
    }
    if distinct.len() > 1 {
        bail!(
            "conflicting {field} values ({} distinct) on faculty entity {rev_id:X}",
            distinct.len()
        );
    }
    first.map(|h| read_text(snapshot, h)).transpose()
}

fn unique_blob_field(
    values: impl IntoIterator<Item = Inline<inlineencodings::Handle<blobencodings::RawBytes>>>,
    rev_id: Id,
    field: &str,
) -> Result<Option<BlobDigest>> {
    let mut distinct: BTreeSet<[u8; 32]> = BTreeSet::new();
    for h in values {
        distinct.insert(h.raw);
    }
    if distinct.len() > 1 {
        bail!(
            "conflicting {field} handles ({} distinct) on faculty entity {rev_id:X}",
            distinct.len()
        );
    }
    Ok(distinct.into_iter().next())
}

fn parse_revision<R: BlobStoreGet>(
    snapshot: &R,
    facts: &TribleSet,
    faculty_collection: CollectionHandle,
    rev_id: Id,
    pinned_selection: Option<HostSelectionPin>,
) -> Result<Option<FacultyToolRevision>> {
    let Some(tool_name) = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::tool_name: ?h }])
        ),
        rev_id,
        "tool_name",
    )?
    else {
        return Ok(None);
    };
    let description = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::description: ?h }])
        ),
        rev_id,
        "description",
    )?
    .with_context(|| format!("faculty revision {rev_id:X} missing description"))?;
    let input_schema = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::input_schema: ?h }])
        ),
        rev_id,
        "input_schema",
    )?
    .with_context(|| format!("faculty revision {rev_id:X} missing input_schema"))?;
    let entry_symbol = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::entry_symbol: ?h }])
        ),
        rev_id,
        "entry_symbol",
    )?
    .with_context(|| format!("faculty revision {rev_id:X} missing entry_symbol"))?;

    let mut required_roles: Vec<Id> = find!(
        r: Id,
        pattern!(facts, [{ rev_id @ schema::required_role: ?r }])
    )
    .collect();
    required_roles.sort();
    required_roles.dedup();

    let mut optional_roles: Vec<Id> = find!(
        r: Id,
        pattern!(facts, [{ rev_id @ schema::optional_role: ?r }])
    )
    .collect();
    optional_roles.sort();
    optional_roles.dedup();

    let mut write_roles: Vec<Id> = find!(
        r: Id,
        pattern!(facts, [{ rev_id @ schema::write_role: ?r }])
    )
    .collect();
    write_roles.sort();
    write_roles.dedup();

    let source_blob = unique_blob_field(
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            pattern!(facts, [{ rev_id @ schema::source_blob: ?h }])
        ),
        rev_id,
        "source_blob",
    )?;
    let artifact_blob = unique_blob_field(
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            pattern!(facts, [{ rev_id @ schema::artifact_blob: ?h }])
        ),
        rev_id,
        "artifact_blob",
    )?;
    let build_input_digest = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::build_input_digest: ?h }])
        ),
        rev_id,
        "build_input_digest",
    )?;
    let artifact_digest = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::artifact_digest: ?h }])
        ),
        rev_id,
        "artifact_digest",
    )?;

    Ok(Some(FacultyToolRevision {
        revision_id: rev_id,
        faculty_collection,
        tool_name,
        description,
        input_schema,
        required_roles,
        optional_roles,
        write_roles,
        entry_symbol,
        source_blob,
        artifact_blob,
        build_input_digest,
        artifact_digest,
        pinned_selection,
    }))
}

/// Resolve all currently enabled [`FacultyToolRevision`]s for one workspace's
/// `Storage` (reading directly from its routed `FACULTY_SCOPE_ID` and optional
/// `FACULTY_SELECTION_SCOPE_ID` collections under the caller's READ authority).
///
/// Returns an empty map if the workspace routes no `FACULTY_SCOPE_ID`.
pub fn active_workspace_tools(storage: &Storage) -> Result<BTreeMap<String, FacultyToolRevision>> {
    let Some(faculty_handle) = storage
        .collection_routes()
        .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
    else {
        return Ok(BTreeMap::new());
    };
    let selection_handle = storage
        .collection_routes()
        .and_then(|routes| routes.get(&FACULTY_SELECTION_SCOPE_ID).copied());

    storage.with_store(|store, signer, runtime| {
        let faculty_col = storage.open_collection_read(
            store,
            FACULTY_SCOPE_ID,
            signer.verifying_key(),
            runtime,
        )?;
        let selection_col = if selection_handle.is_some() {
            Some(storage.open_collection_read(
                store,
                FACULTY_SELECTION_SCOPE_ID,
                signer.verifying_key(),
                runtime,
            )?)
        } else {
            None
        };

        let snapshot = store.snapshot()?;
        let (def_facts, _) = read_fact_collection(faculty_col, &snapshot)?;

        if let Some(sel_col) = selection_col {
            // Explicit per-workspace selection register: each tool name's
            // maximal selection head either pins one exact revision ID from
            // `def_facts` or disables it (`enabled == false`).
            let (sel_facts, _) = read_fact_collection(sel_col, &snapshot)?;
            let sel_order = ObservationOrder::new(&sel_facts, metadata::supersedes.id());
            let mut heads_by_name: BTreeMap<String, Vec<Id>> = BTreeMap::new();
            for (sel_id, name_h) in find!(
                (sel_id: Id, name_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>),
                and!(
                    pattern!(&sel_facts, [{ ?sel_id @
                        metadata::tag: TOOL_SELECTION_TAG,
                        schema::tool_name: ?name_h
                    }]),
                    maximal(sel_id, &sel_order),
                )
            ) {
                let name = read_text(&snapshot, name_h)?;
                heads_by_name.entry(name).or_default().push(sel_id);
            }
            let mut active = BTreeMap::new();
            for (name, heads) in heads_by_name {
                if heads.len() != 1 {
                    bail!(
                        "conflicting workspace faculty selections for tool {name:?} ({} maximal heads)",
                        heads.len()
                    );
                }
                let sel_id = heads[0];
                let enabled = find!(
                    flag: bool,
                    pattern!(&sel_facts, [{ sel_id @ schema::enabled: ?flag }])
                )
                .next()
                .unwrap_or(false);
                if !enabled {
                    continue;
                }
                let rev_id = find!(
                    rev: Id,
                    pattern!(&sel_facts, [{ sel_id @ schema::selects_revision: ?rev }])
                )
                .next()
                .with_context(|| {
                    format!("enabled selection {sel_id:X} for {name:?} names no revision")
                })?;
                let sel_collection_handle =
                    selection_handle.expect("selection_col implies selection_handle");
                let pinned_build_inputs = unique_text_field(
                    &snapshot,
                    find!(
                        h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                        pattern!(&sel_facts, [{ sel_id @ schema::build_input_digest: ?h }])
                    ),
                    sel_id,
                    "selection.build_input_digest",
                )?;
                let pinned_artifact = unique_text_field(
                    &snapshot,
                    find!(
                        h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                        pattern!(&sel_facts, [{ sel_id @ schema::artifact_digest: ?h }])
                    ),
                    sel_id,
                    "selection.artifact_digest",
                )?;
                let allowed_optional_roles: BTreeSet<Id> = find!(
                    role: Id,
                    pattern!(&sel_facts, [{ sel_id @ schema::optional_role: ?role }])
                )
                .collect();
                let allowed_write_roles: BTreeSet<Id> = find!(
                    role: Id,
                    pattern!(&sel_facts, [{ sel_id @ schema::write_role: ?role }])
                )
                .collect();
                let pin = HostSelectionPin {
                    selection_collection: sel_collection_handle,
                    build_input_digest: pinned_build_inputs,
                    artifact_digest: pinned_artifact,
                    allowed_optional_roles,
                    allowed_write_roles,
                };
                let rev = parse_revision(&snapshot, &def_facts, faculty_handle, rev_id, Some(pin))?
                    .with_context(|| {
                        format!(
                            "selected revision {rev_id:X} for {name:?} not found in faculty collection"
                        )
                    })?;
                if rev.tool_name != name {
                    bail!(
                        "selection for {name:?} points to revision {rev_id:X} named {:?}",
                        rev.tool_name
                    );
                }
                active.insert(name, rev);
            }
            return Ok(active);
        }

        // No separate selection collection: maximal enabled revisions in the
        // workspace's faculty collection are active.
        let def_order = ObservationOrder::new(&def_facts, metadata::supersedes.id());
        let mut active: BTreeMap<String, FacultyToolRevision> = BTreeMap::new();
        for rev_id in find!(
            rev_id: Id,
            and!(
                pattern!(&def_facts, [{ ?rev_id @ metadata::tag: TOOL_REVISION_TAG }]),
                maximal(rev_id, &def_order),
            )
        ) {
            let enabled = find!(
                flag: bool,
                pattern!(&def_facts, [{ rev_id @ schema::enabled: ?flag }])
            )
            .next()
            .unwrap_or(true);
            if !enabled {
                continue;
            }
            if let Some(rev) =
                parse_revision(&snapshot, &def_facts, faculty_handle, rev_id, None)?
            {
                if active.contains_key(&rev.tool_name) {
                    bail!(
                        "conflicting maximal faculty definitions for tool {:?}",
                        rev.tool_name
                    );
                }
                active.insert(rev.tool_name.clone(), rev);
            }
        }
        Ok(active)
    })
}

/// Build a strictly workspace-scoped host view for executing `revision` inside
/// `workspace_id`, verifying upfront that every declared `required_role` is
/// configured AND READ-admitted in `workspace_storage` (never caching across
/// workspaces or leaking another workspace's handles).
pub fn prepare_scoped_host(
    workspace_id: Id,
    workspace_storage: &Storage,
    revision: &FacultyToolRevision,
) -> Result<ScopedWorkspaceHost> {
    let mut allowed_roles = BTreeSet::new();
    let mut allowed_write_roles = BTreeSet::new();
    let mut scoped_routes = BTreeMap::new();
    for &role in &revision.required_roles {
        let handle = workspace_storage
            .collection_routes()
            .and_then(|routes| routes.get(&role).copied())
            .ok_or_else(|| {
                mcp::invalid_arguments(format!(
                    "workspace {:X} does not configure required collection role {:X} for tool {:?}",
                    workspace_id, role, revision.tool_name
                ))
            })?;
        // Verify READ admission in the calling workspace before handing off.
        workspace_storage.with_store(|store, signer, runtime| {
            workspace_storage
                .open_collection_read(store, role, signer.verifying_key(), runtime)
                .map(|_| ())
        })?;
        allowed_roles.insert(role);
        scoped_routes.insert(role, handle);
    }
    for &role in &revision.optional_roles {
        if let Some(pin) = &revision.pinned_selection
            && !pin.allowed_optional_roles.contains(&role)
        {
            // Host-trusted selection did not authorize optional READ for this role;
            // open-world annotations on a shared revision cannot escalate reads.
            continue;
        }
        let Some(handle) = workspace_storage
            .collection_routes()
            .and_then(|routes| routes.get(&role).copied())
        else {
            continue;
        };
        let read_ok = workspace_storage
            .with_store(|store, signer, runtime| {
                workspace_storage
                    .open_collection_read(store, role, signer.verifying_key(), runtime)
                    .map(|_| ())
            })
            .is_ok();
        if read_ok {
            allowed_roles.insert(role);
            scoped_routes.insert(role, handle);
        }
    }
    for &role in &revision.write_roles {
        if let Some(pin) = &revision.pinned_selection
            && !pin.allowed_write_roles.contains(&role)
        {
            // Host-trusted selection did not authorize writes to this role;
            // open-world annotations on a shared revision cannot escalate it.
            continue;
        }
        let handle = workspace_storage
            .collection_routes()
            .and_then(|routes| routes.get(&role).copied())
            .ok_or_else(|| {
                mcp::invalid_arguments(format!(
                    "workspace {:X} does not configure writable collection role {:X} for tool {:?}",
                    workspace_id, role, revision.tool_name
                ))
            })?;
        // Verify WRITE admission in the calling workspace before handing off.
        workspace_storage.with_store(|store, signer, runtime| {
            workspace_storage
                .open_collection_write(store, role, signer.verifying_key(), runtime)
                .map(|_| ())
        })?;
        allowed_write_roles.insert(role);
        scoped_routes.insert(role, handle);
    }
    let scoped_storage = workspace_storage.clone().with_collections(scoped_routes);
    Ok(ScopedWorkspaceHost {
        workspace_id,
        allowed_roles,
        allowed_write_roles,
        scoped_storage,
    })
}

/// First migrated existing faculty handler (`goals_list`), reading strictly
/// through [`ScopedWorkspaceHost`] (zero access to other workspaces or roles).
///
/// Supports:
/// - `entry_symbol == "goals_list_v1"`: exact parity with built-in `goals_list`
///   via `faculties::goals::Goals::with_storage(host.storage_for_role(GOALS))`.
/// - `entry_symbol == "goals_list_v2_tagged"`: versioned successor that appends
///   a revision provenance footer (used to verify live hot-swap & pinning
///   independently of equal output).
/// - Any unknown or `"broken"` entry symbol is refused at `load()` time so a
///   broken candidate never replaces an active working revision.
pub struct MigratedGoalsListRuntime {
    cache: Mutex<BTreeMap<Id, Arc<dyn LoadedToolHandler>>>,
    /// Optional per-revision execution hook (for deterministic concurrent
    /// in-flight pinning tests).
    on_invoke: Option<Arc<dyn Fn(Id) + Send + Sync>>,
}

impl Default for MigratedGoalsListRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl MigratedGoalsListRuntime {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(BTreeMap::new()),
            on_invoke: None,
        }
    }

    pub fn with_invoke_hook(mut self, hook: Arc<dyn Fn(Id) + Send + Sync>) -> Self {
        self.on_invoke = Some(hook);
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalsListArgs {
    #[serde(default)]
    all: bool,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    statuses: Vec<String>,
}

struct GoalsListHandler {
    revision_id: Id,
    footer: Option<String>,
    on_invoke: Option<Arc<dyn Fn(Id) + Send + Sync>>,
}

impl LoadedToolHandler for GoalsListHandler {
    fn revision_id(&self) -> Id {
        self.revision_id
    }

    fn invoke(
        &self,
        host: &ScopedWorkspaceHost,
        arguments: Bytes,
        out: &mut Out<'_>,
    ) -> Result<()> {
        if let Some(hook) = &self.on_invoke {
            hook(self.revision_id);
        }
        let args: GoalsListArgs = mcp::decode_arguments(arguments)?;
        let goals_storage = host.storage_for_role(faculties::schemas::compass::DEFAULT_SCOPE_ID)?;
        let goals = Goals::with_storage(goals_storage);
        let board = goals.board(ListOptions {
            statuses: &args.statuses,
            tags: &args.tags,
            all: args.all,
        })?;
        for note in board.notes {
            out.note(note)?;
        }
        out.text(board.text)?;
        if let Some(footer) = &self.footer {
            out.text(footer.clone())?;
        }
        Ok(())
    }
}

impl LoadedFacultyRuntime for MigratedGoalsListRuntime {
    fn load(
        &self,
        revision: &FacultyToolRevision,
        _storage: &Storage,
    ) -> Result<Arc<dyn LoadedToolHandler>> {
        if let Some(existing) = self.cache.lock().unwrap().get(&revision.revision_id) {
            return Ok(Arc::clone(existing));
        }
        let handler: Arc<dyn LoadedToolHandler> = match revision.entry_symbol.as_str() {
            "goals_list_v1" => Arc::new(GoalsListHandler {
                revision_id: revision.revision_id,
                footer: None,
                on_invoke: self.on_invoke.clone(),
            }),
            "goals_list_v2_tagged" => Arc::new(GoalsListHandler {
                revision_id: revision.revision_id,
                footer: Some(format!("loaded_revision:{:X}", revision.revision_id)),
                on_invoke: self.on_invoke.clone(),
            }),
            other => bail!(
                "refusing to load faculty revision {:X}: unsupported entry symbol {:?}",
                revision.revision_id,
                other
            ),
        };
        self.cache
            .lock()
            .unwrap()
            .insert(revision.revision_id, Arc::clone(&handler));
        Ok(handler)
    }
}

/// How the host decides whether it consents to `dlopen` a compiled native
/// Lean artifact (`b246c8b1`, notes `a91c24fe` + `0ee5a3c7`).
#[derive(Clone)]
pub enum HostLoadConsent {
    /// Explicit capability-quorum mode: requires `ACTION_FACULTY_LOAD` proof
    /// over `artifact_resource(build_inputs, artifact_bytes)` from `trust_roots`.
    CapabilityQuorum {
        trust_roots: Vec<VerifyingKey>,
        threshold: NonZeroUsize,
    },
    /// Unified host-trusted selection path (Astra `88af81b6`, JP `4090c363`):
    /// only collections whose handles appear in this set are trusted by the
    /// host to authorize native execution in this process.
    /// - Private workspace: `FACULTY_SCOPE_ID` itself is in the set (zero extra
    ///   `LOAD` ceremony).
    /// - Shared/third-party definitions: `FACULTY_SCOPE_ID` is NOT in the set
    ///   ("view source" readable only); loading requires a selection record in a
    ///   trusted `FACULTY_SELECTION_SCOPE_ID` collection pinning exact
    ///   `(build_input_digest, artifact_digest)`.
    HostTrustedCollections(BTreeSet<CollectionHandle>),
    /// Live host-trusted selection resolver queried on every `load()` (e.g.
    /// reading the node's private `config` collection via `ConfigView`), so
    /// granting or revoking trust takes effect immediately without restarting
    /// `Runtime` or evicting unrelated work.
    DynamicHostTrusted(Arc<dyn Fn() -> Result<BTreeSet<CollectionHandle>> + Send + Sync>),
}

/// Capability-gated Lean 4 `.dylib`/`.so` runtime bridging
/// [`crate::lean_faculty::LoadedLeanFaculty`] directly into
/// [`WorkspaceDispatch`].
///
/// Each revision's compiled artifact bytes are read directly from the pile,
/// verified against `build_input_digest`, `artifact_digest`, and the host's
/// [`HostLoadConsent`] policy on EVERY `load()` before returning a cached or
/// newly staged handler.
pub struct LeanWorkspaceFacultyRuntime {
    consent: HostLoadConsent,
    cache: Mutex<BTreeMap<(Id, [u8; 32]), Arc<dyn LoadedToolHandler>>>,
}

impl LeanWorkspaceFacultyRuntime {
    pub fn new(trust_roots: Vec<VerifyingKey>, threshold: NonZeroUsize) -> Self {
        Self {
            consent: HostLoadConsent::CapabilityQuorum {
                trust_roots,
                threshold,
            },
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Construct a runtime using the unified host-trusted selection consent
    /// path (`b246c8b1`, notes `a91c24fe` + `0ee5a3c7`).
    pub fn with_host_trusted_collections(
        trusted: impl IntoIterator<Item = CollectionHandle>,
    ) -> Self {
        Self {
            consent: HostLoadConsent::HostTrustedCollections(trusted.into_iter().collect()),
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Construct a runtime whose host-trusted collection set is queried live on
    /// every invocation (e.g. from the node's private `config` collection).
    pub fn with_dynamic_host_trusted(
        resolver: Arc<dyn Fn() -> Result<BTreeSet<CollectionHandle>> + Send + Sync>,
    ) -> Self {
        Self {
            consent: HostLoadConsent::DynamicHostTrusted(resolver),
            cache: Mutex::new(BTreeMap::new()),
        }
    }
}

fn parse_digest_resource(hex_str: &str, label: &str) -> Result<CapabilityResource> {
    let raw =
        hex::decode(hex_str).with_context(|| format!("invalid hex for {label}: {hex_str:?}"))?;
    let bytes: [u8; 32] = raw
        .try_into()
        .map_err(|_| anyhow!("{label} must be 32 bytes (64 hex chars)"))?;
    Ok(CapabilityResource::new(bytes))
}

struct LeanToolHandler {
    revision_id: Id,
    entry_symbol: String,
    loaded: Arc<LoadedLeanFaculty>,
}

impl LoadedToolHandler for LeanToolHandler {
    fn revision_id(&self) -> Id {
        self.revision_id
    }

    fn invoke(
        &self,
        host: &ScopedWorkspaceHost,
        arguments: Bytes,
        out: &mut Out<'_>,
    ) -> Result<()> {
        let args_value: serde_json::Value = if arguments.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_slice(arguments.as_ref()).map_err(|error| {
                mcp::invalid_arguments(format!("invalid JSON arguments: {error}"))
            })?
        };
        let Some(args_map) = args_value.as_object() else {
            return Err(mcp::invalid_arguments(
                "tool arguments must be a JSON object",
            ));
        };

        if self.loaded.export_kind(&self.entry_symbol) == Some(LeanExportKind::HostBytes) {
            return host_abi::invoke_host_bytes(
                &self.loaded,
                &self.entry_symbol,
                host,
                args_map,
                out,
            );
        }

        let mut roles_map = serde_json::Map::new();
        for &role in host.allowed_roles() {
            let (facts, utf8_blobs) = host.read_role_bundle(role)?;
            let mut tribles: Vec<[String; 3]> = facts
                .iter()
                .map(|trible| {
                    [
                        format!("{:x}", trible.e()),
                        format!("{:x}", trible.a()),
                        hex::encode(trible.v::<inlineencodings::R256>().raw),
                    ]
                })
                .collect();
            tribles.sort();
            roles_map.insert(
                format!("{role:x}"),
                serde_json::json!({
                    "tribles": tribles,
                    "utf8_blobs": utf8_blobs,
                }),
            );
        }

        let now_tai =
            faculties::clock::point_now().context("read TAI clock for Lean faculty envelope")?;
        let fresh_ids: Vec<String> = (0..8).map(|_| format!("{:x}", genid().id)).collect();
        let envelope = serde_json::json!({
            "workspace": format!("{:x}", host.workspace_id()),
            "now_tai_interval": hex::encode(now_tai.raw),
            "fresh_ids": fresh_ids,
            "arguments": args_value,
            "roles": serde_json::Value::Object(roles_map),
        });
        let input = serde_json::to_string(&envelope)
            .context("serialize domain-agnostic Lean faculty envelope")?;

        let rendered = self
            .loaded
            .call_utf8(&self.entry_symbol, &input)
            .map_err(|error| anyhow!("Lean faculty invocation failed: {error}"))?;

        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&rendered)
            && value.get("erlkonig_result").and_then(|v| v.as_bool()) == Some(true)
        {
            if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
                bail!("{err}");
            }
            let mut aliases = BTreeMap::new();
            let commits = prepare_lean_commits(host, &value, &mut aliases)?;
            // Resolve every reference before publishing any writes.
            let notes = value
                .get("notes")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .map(|note| render_lean_text(note, &aliases))
                .collect::<Result<Vec<_>>>()?;
            let text = value
                .get("text")
                .map(|v| render_lean_text(v, &aliases))
                .transpose()?;
            for (role, fragment) in commits {
                host.commit_role_fragment(role, fragment)?;
            }
            out.notes(&notes)?;
            if let Some(text) = text {
                out.text(text)?;
            }
            return Ok(());
        }

        out.text(rendered)?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LeanCommitSpec {
    role: String,
    #[serde(default)]
    entities: Vec<LeanEntityCommitSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LeanEntityCommitSpec {
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    facts: Vec<[String; 2]>,
    #[serde(default)]
    text_facts: Vec<[String; 2]>,
}

fn parse_id_hex(s: &str, label: &str) -> Result<Id> {
    Id::from_hex(s.trim()).ok_or_else(|| anyhow!("invalid 32-hex {label}: {s:?}"))
}

fn resolve_inline_value(raw: &str, aliases: &BTreeMap<String, Id>) -> Result<[u8; 32]> {
    if let Some(name) = raw.strip_prefix('$') {
        let id = aliases
            .get(name)
            .copied()
            .ok_or_else(|| anyhow!("unknown entity alias ${name} in Lean commit"))?;
        let encoded: Inline<inlineencodings::GenId> = id.to_inline();
        return Ok(encoded.raw);
    }
    let bytes = hex::decode(raw.trim())
        .with_context(|| format!("invalid 64-hex trible value in Lean commit: {raw:?}"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("Lean commit trible value must be 32 bytes (64 hex): {raw:?}"))
}

/// Strings are literal, including dollar signs. A result that needs generated IDs
/// can interleave literal strings with explicit {"alias": "name"} parts.
fn render_lean_text(value: &serde_json::Value, aliases: &BTreeMap<String, Id>) -> Result<String> {
    use serde_json::Value;
    if let Value::String(text) = value {
        return Ok(text.clone());
    }
    let parts = value
        .as_array()
        .context("expected Lean text or an array of text parts")?;
    let mut text = String::new();
    for part in parts {
        if let Value::String(literal) = part {
            text.push_str(literal);
        } else {
            let name = part
                .as_object()
                .filter(|o| o.len() == 1)
                .and_then(|o| o.get("alias"))
                .and_then(Value::as_str)
                .context("expected a literal string or Lean alias part")?;
            let id = aliases
                .get(name)
                .with_context(|| format!("unknown Lean output alias {name:?}"))?;
            text.push_str(&format!("{id:x}"));
        }
    }
    Ok(text)
}

fn prepare_lean_commits(
    host: &ScopedWorkspaceHost,
    result_value: &serde_json::Value,
    aliases: &mut BTreeMap<String, Id>,
) -> Result<Vec<(Id, Fragment)>> {
    let Some(commits_val) = result_value.get("commits") else {
        return Ok(Vec::new());
    };
    let commits: Vec<LeanCommitSpec> =
        serde_json::from_value(commits_val.clone()).context("decode Lean faculty commits array")?;
    let mut prepared = Vec::with_capacity(commits.len());
    for commit in commits {
        let role = parse_id_hex(&commit.role, "commit role")?;
        if !host.allowed_write_roles().contains(&role) {
            bail!(
                "loaded faculty attempted to commit to undeclared write_role {:X} in workspace {:X}",
                role,
                host.workspace_id()
            );
        }
        let mut fragment = Fragment::empty();
        for ent in commit.entities {
            let mut rows: Vec<(Id, [u8; 32])> =
                Vec::with_capacity(ent.facts.len() + ent.text_facts.len());
            for [attr_hex, val_spec] in &ent.facts {
                let attr = parse_id_hex(attr_hex, "fact attribute")?;
                let raw_val = resolve_inline_value(val_spec, aliases)?;
                rows.push((attr, raw_val));
            }
            for [attr_hex, text] in &ent.text_facts {
                let attr = parse_id_hex(attr_hex, "text_fact attribute")?;
                let handle = fragment.put::<blobencodings::UTF8String, _>(text.clone());
                rows.push((attr, handle.raw));
            }
            if rows.is_empty() {
                continue;
            }
            if let Some(id_spec) = ent.id {
                let existing_id = if let Some(name) = id_spec.strip_prefix('$') {
                    aliases
                        .get(name)
                        .copied()
                        .ok_or_else(|| anyhow!("unknown entity alias ${name} in Lean commit id"))?
                } else {
                    parse_id_hex(&id_spec, "entity id")?
                };
                let mut entity_facts = TribleSet::new();
                for (attr, raw_val) in rows {
                    let val = Inline::<inlineencodings::R256>::new(raw_val);
                    entity_facts.insert(&Trible::force(&existing_id, &attr, &val));
                }
                fragment += Fragment::rooted(existing_id, entity_facts);
                if let Some(alias) = ent.alias {
                    aliases.insert(alias, existing_id);
                }
            } else {
                let intrinsic_rows: Vec<triblespace::core::trible::IntrinsicEntityRow> = rows
                    .into_iter()
                    .map(|(attr, raw_val)| {
                        triblespace::core::trible::IntrinsicEntityRow::new(attr, raw_val)
                    })
                    .collect();
                let (derived_id, entity_facts) =
                    triblespace::core::trible::build_intrinsic_entity(intrinsic_rows);
                fragment += Fragment::rooted(derived_id, entity_facts);
                if let Some(alias) = ent.alias {
                    aliases.insert(alias, derived_id);
                }
            }
        }
        prepared.push((role, fragment));
    }

    Ok(prepared)
}

impl LoadedFacultyRuntime for LeanWorkspaceFacultyRuntime {
    fn load(
        &self,
        revision: &FacultyToolRevision,
        storage: &Storage,
    ) -> Result<Arc<dyn LoadedToolHandler>> {
        let artifact_raw = revision.artifact_blob.with_context(|| {
            format!(
                "Lean faculty revision {:X} is missing artifact_blob",
                revision.revision_id
            )
        })?;
        let build_inputs_hex = revision.build_input_digest.as_deref().with_context(|| {
            format!(
                "Lean faculty revision {:X} is missing build_input_digest",
                revision.revision_id
            )
        })?;
        let build_inputs = parse_digest_resource(build_inputs_hex, "build_input_digest")?;
        let expected_art = revision
            .artifact_digest
            .as_deref()
            .map(|h| parse_digest_resource(h, "artifact_digest"))
            .transpose()?;

        // Check host selection pin digests upfront when present.
        if let Some(pin) = &revision.pinned_selection {
            if let Some(pinned_bi_hex) = &pin.build_input_digest {
                let pinned_bi =
                    parse_digest_resource(pinned_bi_hex, "selection.build_input_digest")?;
                if pinned_bi != build_inputs {
                    bail!(
                        "Lean faculty revision {:X} build_input_digest does not match host selection pin",
                        revision.revision_id
                    );
                }
            }
            if let Some(pinned_art_hex) = &pin.artifact_digest {
                let pinned_art =
                    parse_digest_resource(pinned_art_hex, "selection.artifact_digest")?;
                if let Some(expected) = expected_art
                    && expected != pinned_art
                {
                    bail!(
                        "Lean faculty revision {:X} artifact_digest does not match host selection pin",
                        revision.revision_id
                    );
                }
            }
        }

        let (loaded, actual_art) = storage.with_store(|store, signer, _runtime| {
            let snapshot = store.snapshot()?;
            let artifact_handle =
                Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(artifact_raw);
            let artifact_bytes: Bytes = BlobStoreGet::get(&snapshot, artifact_handle)
                .map_err(|error| anyhow!("read Lean artifact blob from pile: {error:?}"))?;
            let actual =
                crate::lean_faculty::artifact_resource(build_inputs, artifact_bytes.as_ref());
            if let Some(expected) = expected_art
                && actual != expected
            {
                bail!(
                    "Lean faculty revision {:X} artifact_digest mismatch (expected {}, got {})",
                    revision.revision_id,
                    hex::encode(expected.as_bytes()),
                    hex::encode(actual.as_bytes()),
                );
            }
            if let Some(pin) = &revision.pinned_selection
                && let Some(pinned_art_hex) = &pin.artifact_digest
            {
                let pinned_art =
                    parse_digest_resource(pinned_art_hex, "selection.artifact_digest")?;
                if actual != pinned_art {
                    bail!(
                        "Lean faculty revision {:X} artifact bytes do not match host selection pin",
                        revision.revision_id
                    );
                }
            }

            // Evaluate host consent BEFORE consulting the loaded-handler cache so
            // live trust revocation takes effect immediately on the next call.
            let check_host_trusted = |trusted: &BTreeSet<CollectionHandle>| -> Result<()> {
                let consented = match &revision.pinned_selection {
                    Some(pin) => {
                        trusted.contains(&pin.selection_collection)
                            && (trusted.contains(&revision.faculty_collection)
                                || (pin.build_input_digest.is_some()
                                    && pin.artifact_digest.is_some()))
                    }
                    None => trusted.contains(&revision.faculty_collection),
                };
                if !consented {
                    bail!(
                        "host has not consented to load native Lean faculty {:X} from untrusted collection blake3:{}; pin exact build_input_digest and artifact_digest in a host-trusted selection collection",
                        revision.revision_id,
                        hex::encode(revision.faculty_collection.raw)
                    );
                }
                Ok(())
            };

            match &self.consent {
                HostLoadConsent::HostTrustedCollections(trusted) => check_host_trusted(trusted)?,
                HostLoadConsent::DynamicHostTrusted(resolver) => {
                    let trusted = resolver()?;
                    check_host_trusted(&trusted)?;
                }
                HostLoadConsent::CapabilityQuorum { .. } => {}
            }

            if let Some(existing) = self
                .cache
                .lock()
                .unwrap()
                .get(&(revision.revision_id, *actual.as_bytes()))
            {
                if let HostLoadConsent::CapabilityQuorum {
                    trust_roots,
                    threshold,
                } = &self.consent
                {
                    let decision = crate::lean_faculty::decide_capability_quorum(
                        &snapshot,
                        trust_roots,
                        signer.verifying_key(),
                        actual,
                        crate::lean_faculty::ACTION_FACULTY_LOAD,
                        *threshold,
                    )
                    .map_err(|error| {
                        anyhow!(
                            "re-check capability quorum for Lean faculty {:X}: {error}",
                            revision.revision_id
                        )
                    })?;
                    if decision != triblespace::core::capability::QuorumOutcome::Met {
                        bail!(
                            "authorize/load Lean faculty {:X}: LoadRefused({decision:?})",
                            revision.revision_id
                        );
                    }
                }
                return Ok((None, (Arc::clone(existing), actual)));
            }

            let loaded = match &self.consent {
                HostLoadConsent::CapabilityQuorum {
                    trust_roots,
                    threshold,
                } => LoadedLeanFaculty::load_authorized(
                    &snapshot,
                    trust_roots,
                    signer.verifying_key(),
                    *threshold,
                    build_inputs,
                    artifact_bytes.as_ref(),
                )
                .map_err(|error| {
                    anyhow!(
                        "authorize/load Lean faculty {:X}: {error}",
                        revision.revision_id
                    )
                })?,
                HostLoadConsent::HostTrustedCollections(_)
                | HostLoadConsent::DynamicHostTrusted(_) => LoadedLeanFaculty::load_verified_bytes(
                    build_inputs,
                    actual,
                    artifact_bytes.as_ref(),
                )
                .map_err(|error| {
                    anyhow!(
                        "stage/load host-consented Lean faculty {:X}: {error}",
                        revision.revision_id
                    )
                })?,
            };
            let handler: Arc<dyn LoadedToolHandler> = Arc::new(LeanToolHandler {
                revision_id: revision.revision_id,
                entry_symbol: revision.entry_symbol.clone(),
                loaded,
            });
            Ok((Some(()), (handler, actual)))
        })?;

        let (handler, actual) = actual_art;
        if loaded.is_some() {
            self.cache.lock().unwrap().insert(
                (revision.revision_id, *actual.as_bytes()),
                Arc::clone(&handler),
            );
        }
        Ok(handler)
    }
}

pub mod host_abi;

#[cfg(test)]
mod tests;
