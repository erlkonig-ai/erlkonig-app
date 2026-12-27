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
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::VerifyingKey;
use faculties::goals::{Goals, ListOptions};
use faculties::mcp::{self, Bytes};
use faculties::out::Out;
use faculties::storage::{FactArchive, Storage, stored_canonical_facts_view};
use serde::Deserialize;
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionHandle};
use triblespace::core::metadata;
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::macros::id_hex;
use triblespace::prelude::*;

use crate::faculty_artifact::{FacultyExportKind, LoadedFaculty};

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

/// Entity tag marking a pile-stored compiled [`crate::rust_faculty::RustDepKit`]
/// inside a `faculty` collection. Minted verbatim with `trible genid` on 2026-12-25.
pub const RUST_DEP_KIT_TAG: Id = id_hex!("DB0D04CF0D46C8E1CA64BAD2FE7CE786");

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
        /// Optional canonical zero-JSON source bundle: Lean (`ELSB\x01`) or Rust (`ERSB\x01`).
        /// Minted with CSPRNG on 2026-12-19.
        "5731DDD40A2851896FCBBAEDBD32820B" as pub source_bundle_blob: inlineencodings::Handle<blobencodings::RawBytes>;
        /// Optional multi-valued UTF-8 source module blobs referenced by
        /// `source_bundle_blob`, recorded directly on the revision so ordinary
        /// TribleSpace blob reachability replicates every dependency module.
        /// Minted with CSPRNG on 2026-12-19.
        "24C2BE88C6B29D8563266638110D34ED" as pub source_module_blob: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional platform-independent 64-hex BLAKE3 digest of `source_bundle_blob`,
        /// usable both on tool revisions and as a host-trusted selection pin.
        /// Minted with CSPRNG on 2026-12-19.
        "739A0C18CCA7F11E07D9D01C1ED67D46" as pub source_digest: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional target triple (e.g. `aarch64-macos`, `aarch64-linux`) of `artifact_blob`.
        /// Minted with CSPRNG on 2026-12-19.
        "8D836859609E687F3174B43ABAE39BC2" as pub artifact_target: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional compiler version of `artifact_blob` (`lean --version` or `rustc -vV`).
        /// Minted with CSPRNG on 2026-12-19.
        "71B7157AE624B69275A5C69750998A73" as pub artifact_toolchain: inlineencodings::Handle<blobencodings::UTF8String>;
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
        /// Logical name of a pile-stored Rust dependency kit (e.g. `"erlkonig-guest"`).
        /// Minted verbatim via `trible genid` on 2026-12-25.
        "D6D0B71D963F97C6A821400044AB372E" as pub kit_name: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Canonical zero-JSON `ERDK\x01` binary manifest blob for a pile-stored Rust dependency kit.
        /// Minted verbatim via `trible genid` on 2026-12-25.
        "8FA1604C14F6176F9423D2C47D403952" as pub kit_manifest_blob: inlineencodings::Handle<blobencodings::RawBytes>;
        /// Multi-valued `RawBytes` blob handles for every `.rlib`/`.rmeta`/`.so`/`.dylib`
        /// referenced by `kit_manifest_blob`, recorded directly on the kit entity so
        /// ordinary TribleSpace blob reachability replicates every dependency file.
        /// Minted verbatim via `trible genid` on 2026-12-25.
        "3177626F9A85BD68CBA2A39B41842D77" as pub kit_file_blob: inlineencodings::Handle<blobencodings::RawBytes>;
        /// Compiled 64-hex BLAKE3 [`crate::rust_faculty::RustDepKit::digest`] of a pile-stored kit.
        /// Minted verbatim via `trible genid` on 2026-12-25.
        "30596FBBAE2A02722FA7DE792CACDF9C" as pub kit_digest: inlineencodings::Handle<blobencodings::UTF8String>;
    }
}

/// Whether a committed fact fragment contains any loaded-faculty revision or
/// selection observation. Used by `FacultyRouteObserver` to keep shared
/// single-collection workspaces quiet on unrelated domain commits (e.g. Goals,
/// Relations, Knowledge) without maintaining a shadow tool catalog.
pub(crate) fn is_faculty_fragment(facts: &TribleSet) -> bool {
    if exists!(pattern!(facts, [{ _?e @ metadata::tag: TOOL_REVISION_TAG }]))
        || exists!(pattern!(facts, [{ _?e @ metadata::tag: TOOL_SELECTION_TAG }]))
        || exists!(pattern!(facts, [{ _?e @ metadata::tag: RUST_DEP_KIT_TAG }]))
    {
        return true;
    }
    let faculty_attrs: [Id; 22] = [
        schema::kit_name.id(),
        schema::kit_manifest_blob.id(),
        schema::kit_file_blob.id(),
        schema::kit_digest.id(),
        schema::tool_name.id(),
        schema::description.id(),
        schema::input_schema.id(),
        schema::required_role.id(),
        schema::optional_role.id(),
        schema::write_role.id(),
        schema::entry_symbol.id(),
        schema::source_blob.id(),
        schema::source_bundle_blob.id(),
        schema::source_module_blob.id(),
        schema::source_digest.id(),
        schema::artifact_target.id(),
        schema::artifact_toolchain.id(),
        schema::artifact_blob.id(),
        schema::build_input_digest.id(),
        schema::artifact_digest.id(),
        schema::selects_revision.id(),
        schema::enabled.id(),
    ];
    facts.iter().any(|t| faculty_attrs.contains(t.a()))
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
    /// Platform-independent 64-hex BLAKE3 digest of `source_bundle_blob`,
    /// authorizing cross-host on-demand compilation from a shared revision.
    pub source_digest: Option<String>,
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
    pub source_bundle_blob: Option<BlobDigest>,
    pub source_digest: Option<String>,
    pub artifact_blob: Option<BlobDigest>,
    pub artifact_target: Option<String>,
    pub artifact_toolchain: Option<String>,
    pub build_input_digest: Option<String>,
    pub artifact_digest: Option<String>,
    pub pinned_selection: Option<HostSelectionPin>,
}

/// Platform-independent multi-module Lean source bundle metadata attached to a
/// published tool revision so other OS/arch hosts can compile locally on demand.
pub struct SourceBundlePublish<'a> {
    pub bundle_bytes: &'a [u8],
    pub module_sources: &'a [&'a str],
    pub source_digest: &'a str,
}

/// One compiled artifact as it is published with a tool revision.
///
/// `target` is required: a precompiled artifact runs only on the target it was
/// built for, and the loader refuses it anywhere else.
pub struct ArtifactPublish<'a> {
    pub bytes: &'a [u8],
    pub build_input_digest: &'a str,
    pub artifact_digest: &'a str,
    /// The target triple the artifact was compiled for ([`crate::HOST_TARGET`]
    /// when it was built here).
    pub target: &'a str,
    /// The compiler version, where a source bundle lets a host with another
    /// compiler rebuild instead of loading these bytes.
    pub toolchain: Option<&'a str>,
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

    /// Return the calling node's public author identity (`Author::Legacy`
    /// Ed25519 verifying key or `Author::Keyed` ML-DSA-44 key handle).
    pub fn node_author(&self) -> Result<faculties::storage::Author> {
        Ok(self.scoped_storage.node_key()?.author())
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
    pub fn read_role_facts(&self, role: Id) -> Result<FactArchive> {
        let storage = self.storage_for_role(role)?;
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection =
                storage.open_collection_read_as(writer.store(), role, &node, runtime)?;
            let snapshot = writer.store().snapshot()?;
            stored_canonical_facts_view(&snapshot, collection)
        })
    }

    /// Commit a fragment atomically to one declared writable role in the calling
    /// workspace. Refuses any role not explicitly listed in `write_roles`.
    pub fn commit_role_fragment(&self, role: Id, fragment: Fragment) -> Result<()> {
        // The guest ABI can submit arbitrary facts. A run may publish
        // a rest, but only the node's declaration writer checks delegation.
        if self.scoped_storage.run_scope().is_some() {
            use faculties::schemas::spawn::{KIND_DECLARATION, PLACE_AT_REST, spawn as attrs};
            let facts=fragment.facts();
            for id in find!(id:Id,pattern!(facts,[{?id @ metadata::tag: KIND_DECLARATION}])) {
                if !exists!(pattern!(facts,[{id @ attrs::place: PLACE_AT_REST}])) {
                    bail!("a guest cannot issue a run declaration");
                }
            }
        }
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
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection =
                storage.open_collection_write_as(writer.store(), role, &node, runtime)?;
            writer
                .commit(collection, fragment)
                .map_err(|error| anyhow!("commit loaded faculty fragment: {error:?}"))?;
            writer.ensure_downstream(collection)?;
            writer
                .store()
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
    artifact: Option<&ArtifactPublish<'_>>,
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
        artifact,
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
    artifact: Option<&ArtifactPublish<'_>>,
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
        artifact,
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
    artifact: Option<&ArtifactPublish<'_>>,
    supersedes: &[Id],
) -> Result<Id> {
    publish_tool_revision_with_bundle(
        storage,
        collection,
        tool_name,
        description,
        input_schema,
        required_roles,
        optional_roles,
        write_roles,
        entry_symbol,
        source_bytes,
        None,
        artifact,
        supersedes,
    )
}

/// Author one versioned faculty tool revision with an optional platform-independent
/// [`SourceBundlePublish`] so other OS/arch hosts can verify `source_digest` and
/// compile locally on demand.
#[allow(clippy::too_many_arguments)]
pub fn publish_tool_revision_with_bundle(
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
    source_bundle: Option<&SourceBundlePublish<'_>>,
    artifact: Option<&ArtifactPublish<'_>>,
    supersedes: &[Id],
) -> Result<Id> {
    let rev_id = genid();
    let rev_raw = *rev_id;
    storage.with_authored(|writer, _runtime| {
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
        if let Some(bundle) = source_bundle {
            frag += entity! { &rev_id @
                schema::source_bundle_blob: bundle.bundle_bytes.to_vec(),
                schema::source_module_blob*: bundle.module_sources.iter().copied(),
                schema::source_digest: bundle.source_digest,
            };
        }
        if let Some(artifact) = artifact {
            frag += entity! { &rev_id @
                schema::artifact_blob: artifact.bytes.to_vec(),
                schema::build_input_digest: artifact.build_input_digest,
                schema::artifact_digest: artifact.artifact_digest,
                schema::artifact_target: artifact.target,
                schema::artifact_toolchain?: artifact.toolchain,
            };
        }
        writer
            .commit(collection, frag)
            .map_err(|error| anyhow!("commit faculty tool revision: {error:?}"))?;
        writer
            .ensure_downstream(collection)
            .map_err(|error| anyhow!("ensure downstream for faculty tool revision: {error:?}"))?;
        writer
            .store()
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
        None,
        allowed_optional_roles,
        allowed_write_roles,
        supersedes,
    )
}

/// Author one per-workspace tool selection observation pinning an optional
/// platform-independent `source_digest` and/or `(build_input_digest, artifact_digest)`,
/// plus explicit host-authorized `allowed_optional_roles` and `allowed_write_roles`.
#[allow(clippy::too_many_arguments)]
pub fn select_workspace_tool_pinned_with_source(
    storage: &Storage,
    selection_collection: Collection<blobencodings::SimpleArchive>,
    tool_name: &str,
    selected_revision: Id,
    build_input_digest: Option<&str>,
    artifact_digest: Option<&str>,
    source_digest: Option<&str>,
    allowed_optional_roles: &[Id],
    allowed_write_roles: &[Id],
    supersedes: &[Id],
) -> Result<Id> {
    select_workspace_tool_with_pin(
        storage,
        selection_collection,
        tool_name,
        Some(selected_revision),
        build_input_digest,
        artifact_digest,
        source_digest,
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
    source_digest: Option<&str>,
    allowed_optional_roles: &[Id],
    allowed_write_roles: &[Id],
    supersedes: &[Id],
) -> Result<Id> {
    let sel_id = genid();
    let sel_raw = *sel_id;
    storage.with_authored(|writer, _runtime| {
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
        if let Some(digest) = source_digest {
            frag += entity! { &sel_id @
                schema::source_digest: digest,
            };
        }
        writer
            .commit(selection_collection, frag)
            .map_err(|error| anyhow!("commit workspace faculty selection: {error:?}"))?;
        writer
            .ensure_downstream(selection_collection)
            .map_err(|error| anyhow!("ensure downstream for workspace faculty selection: {error:?}"))?;
        writer
            .store()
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
    facts: &FactArchive,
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
    let source_bundle_blob = unique_blob_field(
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            pattern!(facts, [{ rev_id @ schema::source_bundle_blob: ?h }])
        ),
        rev_id,
        "source_bundle_blob",
    )?;
    let source_digest = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::source_digest: ?h }])
        ),
        rev_id,
        "source_digest",
    )?;
    let artifact_blob = unique_blob_field(
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            pattern!(facts, [{ rev_id @ schema::artifact_blob: ?h }])
        ),
        rev_id,
        "artifact_blob",
    )?;
    let artifact_target = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::artifact_target: ?h }])
        ),
        rev_id,
        "artifact_target",
    )?;
    let artifact_toolchain = unique_text_field(
        snapshot,
        find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(facts, [{ rev_id @ schema::artifact_toolchain: ?h }])
        ),
        rev_id,
        "artifact_toolchain",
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
        source_bundle_blob,
        source_digest,
        artifact_blob,
        artifact_target,
        artifact_toolchain,
        build_input_digest,
        artifact_digest,
        pinned_selection,
    }))
}

/// Metadata summary for one pile-stored [`crate::rust_faculty::RustDepKit`]
/// observed in a workspace's `faculty` collection (for read-only listing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PileRustDepKitSummary {
    pub entity_id: Id,
    pub name: String,
    pub target_triple: String,
    pub toolchain_version: String,
    pub source_digest: String,
    pub kit_digest: String,
    pub direct_crates: Vec<String>,
    pub file_count: usize,
}

/// Publish a validated, compiled [`crate::rust_faculty::RustDepKit`] and every
/// `.rlib`/`.rmeta`/`.so`/`.dylib` blob it contains into a writable `faculty`
/// collection as content-addressed `RawBytes` blobs plus a canonical `ERDK\x01`
/// manifest (zero JSON, content-derived intrinsic entity ID).
pub fn publish_rust_dep_kit(
    storage: &Storage,
    collection: Collection<blobencodings::SimpleArchive>,
    kit_name: &str,
    target_triple: &str,
    toolchain_version: &str,
    kit: &crate::rust_faculty::RustDepKit,
) -> Result<Id> {
    let compiled_digest = kit
        .digest()
        .map_err(|e| anyhow!("validate RustDepKit {kit_name:?}: {e}"))?;
    let source_digest = kit
        .source_digest()
        .map_err(|e| anyhow!("validate RustDepKit {kit_name:?} source_digest: {e}"))?;
    let manifest = crate::rust_faculty::OwnedRustDepKitManifest::from_dep_kit(kit)
        .map_err(|e| anyhow!("build ERDK\x01 manifest for {kit_name:?}: {e}"))?;
    let manifest_bytes = manifest.encode();

    // Read and BLAKE3-verify every file BEFORE acquiring the store write lock.
    let mut verified_files: Vec<(String, Vec<u8>, [u8; 32])> = Vec::with_capacity(kit.files.len());
    for kf in &kit.files {
        let bytes = kf
            .read_verified_bytes()
            .map_err(|e| anyhow!("verify kit file {:?} for {kit_name:?}: {e}", kf.file_name))?;
        verified_files.push((kf.file_name.clone(), bytes, kf.blake3));
    }

    let source_digest_hex = hex::encode(source_digest);
    let kit_digest_hex = hex::encode(compiled_digest);

    storage.with_authored(|writer, _runtime| {
        let mut frag = Fragment::default();
        let manifest_handle =
            frag.put::<blobencodings::RawBytes, _>(Bytes::from(manifest_bytes.clone()));
        let kit_core = entity! { _ @
            metadata::tag: RUST_DEP_KIT_TAG,
            schema::kit_name: kit_name,
            schema::kit_manifest_blob: manifest_handle,
            schema::source_digest: source_digest_hex.as_str(),
            schema::kit_digest: kit_digest_hex.as_str(),
            schema::artifact_target: target_triple,
            schema::artifact_toolchain: toolchain_version,
        };
        let kit_id = kit_core
            .root()
            .ok_or_else(|| anyhow!("missing intrinsic root for RustDepKit {kit_name:?}"))?;
        frag += kit_core;
        for (_, bytes, expected_blake3) in &verified_files {
            let file_handle = frag.put::<blobencodings::RawBytes, _>(Bytes::from(bytes.clone()));
            if file_handle.raw != *expected_blake3 {
                bail!("RustDepKit {kit_name:?} blob handle mismatch after put");
            }
            frag += entity! { ExclusiveId::force_ref(&kit_id) @
                schema::kit_file_blob: file_handle,
            };
        }
        writer
            .commit(collection, frag)
            .map_err(|error| anyhow!("commit RustDepKit {kit_name:?}: {error:?}"))?;
        writer
            .ensure_downstream(collection)
            .map_err(|error| anyhow!("ensure downstream for RustDepKit {kit_name:?}: {error:?}"))?;
        writer
            .store()
            .flush()
            .map_err(|error| anyhow!("flush RustDepKit {kit_name:?}: {error:?}"))?;
        Ok(kit_id)
    })
}

/// Look up a verified compiled [`crate::rust_faculty::RustDepKit`] stored inside
/// `def_facts` matching `target_triple`, `toolchain_version`, and optionally
/// `kit_name` and/or `source_digest`.
///
/// Callers MUST verify host trust for the `faculty` collection BEFORE calling
/// this function (never link dependency `.rlib`s from an untrusted collection).
pub(crate) fn find_pile_rust_dep_kit_in_facts<S: BlobStoreGet>(
    snapshot: &S,
    def_facts: &FactArchive,
    target_triple: &str,
    toolchain_version: &str,
    kit_name: Option<&str>,
    source_digest: Option<[u8; 32]>,
) -> Result<Option<(String, crate::rust_faculty::RustDepKit)>> {
    let target_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(target_triple.to_owned())
            .get_handle()
            .into();
    let tc_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(toolchain_version.to_owned())
            .get_handle()
            .into();

    let mut candidates: Vec<(
        [u8; 32],
        Id,
        Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
    )> = find!(
        (
            kit_id: Id,
            manifest_h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
        ),
        pattern!(def_facts, [{ ?kit_id @
            metadata::tag: RUST_DEP_KIT_TAG,
            schema::kit_manifest_blob: ?manifest_h,
            schema::artifact_target: target_h,
            schema::artifact_toolchain: tc_h
        }])
    )
    .map(|(kit_id, manifest_h)| (manifest_h.raw, kit_id, manifest_h))
    .collect();
    candidates.sort_by_key(|(manifest_raw, kit_id, _)| (*manifest_raw, *kit_id));

    for (manifest_raw, kit_id, manifest_h) in candidates {
        let Ok(Some(name_unique)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ kit_id @ schema::kit_name: ?h }])
            ),
            kit_id,
            "kit_name",
        ) else {
            continue;
        };
        if let Some(wanted_name) = kit_name
            && name_unique != wanted_name
        {
            continue;
        }
        let Ok(Some(tgt_unique)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ kit_id @ schema::artifact_target: ?h }])
            ),
            kit_id,
            "artifact_target",
        ) else {
            continue;
        };
        if tgt_unique != target_triple {
            continue;
        }
        let Ok(Some(tc_unique)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ kit_id @ schema::artifact_toolchain: ?h }])
            ),
            kit_id,
            "artifact_toolchain",
        ) else {
            continue;
        };
        if tc_unique != toolchain_version {
            continue;
        }
        let Ok(Some(unique_manifest)) = unique_blob_field(
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
                pattern!(def_facts, [{ kit_id @ schema::kit_manifest_blob: ?h }])
            ),
            kit_id,
            "kit_manifest_blob",
        ) else {
            continue;
        };
        if unique_manifest != manifest_raw {
            continue;
        }
        let Ok(Some(src_hex)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ kit_id @ schema::source_digest: ?h }])
            ),
            kit_id,
            "source_digest",
        ) else {
            continue;
        };
        let Ok(declared_src) = parse_digest_resource(&src_hex, "kit.source_digest") else {
            continue;
        };
        if let Some(wanted_src) = source_digest
            && *declared_src.as_bytes() != wanted_src
        {
            continue;
        }
        let Ok(Some(dig_hex)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ kit_id @ schema::kit_digest: ?h }])
            ),
            kit_id,
            "kit_digest",
        ) else {
            continue;
        };
        let Ok(declared_dig) = parse_digest_resource(&dig_hex, "kit.kit_digest") else {
            continue;
        };

        let Ok(manifest_bytes): Result<Bytes, _> = BlobStoreGet::get(snapshot, manifest_h) else {
            continue;
        };
        if *blake3::hash(manifest_bytes.as_ref()).as_bytes() != manifest_raw {
            continue;
        }
        let Ok(manifest) =
            crate::rust_faculty::OwnedRustDepKitManifest::decode(manifest_bytes.as_ref())
        else {
            continue;
        };
        if manifest.source_digest != *declared_src.as_bytes() {
            continue;
        }
        let Ok(kit) = manifest.materialize_from_pile(snapshot) else {
            continue;
        };
        let Ok(actual_dig) = kit.digest() else {
            continue;
        };
        if actual_dig != *declared_dig.as_bytes() {
            continue;
        }
        return Ok(Some((name_unique, kit)));
    }

    Ok(None)
}

/// Convenience wrapper for `faculty_compile_publish` (which already verified
/// host trust and admission on `faculty_col`).
pub(crate) fn find_pile_rust_dep_kit(
    storage: &Storage,
    faculty_col: Collection<blobencodings::SimpleArchive>,
    target_triple: &str,
    toolchain_version: &str,
    kit_name: Option<&str>,
    source_digest: Option<[u8; 32]>,
) -> Result<Option<(String, crate::rust_faculty::RustDepKit)>> {
    storage.with_authored(|writer, _runtime| {
        let snapshot = writer.store().snapshot()?;
        let def_facts = stored_canonical_facts_view(&snapshot, faculty_col)?;
        find_pile_rust_dep_kit_in_facts(
            &snapshot,
            &def_facts,
            target_triple,
            toolchain_version,
            kit_name,
            source_digest,
        )
    })
}

/// Read-only listing of pile-stored Rust dependency kits in the workspace's
/// routed `faculty` collection (invokes no compiler and loads no `.rlib` blobs).
pub(crate) fn list_pile_rust_dep_kits(storage: &Storage) -> Result<Vec<PileRustDepKitSummary>> {
    let Some(_faculty_handle) = storage
        .collection_routes()
        .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
    else {
        return Ok(Vec::new());
    };
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let faculty_col =
            storage.open_collection_read_as(writer.store(), FACULTY_SCOPE_ID, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        let def_facts = stored_canonical_facts_view(&snapshot, faculty_col)?;
        let mut kit_ids: Vec<Id> = find!(
            kit_id: Id,
            pattern!(&def_facts, [{ ?kit_id @ metadata::tag: RUST_DEP_KIT_TAG }])
        )
        .collect();
        kit_ids.sort();
        kit_ids.dedup();
        let mut out = Vec::new();
        for kit_id in kit_ids {
            let Ok(Some(name)) = unique_text_field(
                &snapshot,
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    pattern!(&def_facts, [{ kit_id @ schema::kit_name: ?h }])
                ),
                kit_id,
                "kit_name",
            ) else {
                continue;
            };
            let Ok(Some(target_triple)) = unique_text_field(
                &snapshot,
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    pattern!(&def_facts, [{ kit_id @ schema::artifact_target: ?h }])
                ),
                kit_id,
                "artifact_target",
            ) else {
                continue;
            };
            let Ok(Some(toolchain_version)) = unique_text_field(
                &snapshot,
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    pattern!(&def_facts, [{ kit_id @ schema::artifact_toolchain: ?h }])
                ),
                kit_id,
                "artifact_toolchain",
            ) else {
                continue;
            };
            let Ok(Some(source_digest)) = unique_text_field(
                &snapshot,
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    pattern!(&def_facts, [{ kit_id @ schema::source_digest: ?h }])
                ),
                kit_id,
                "source_digest",
            ) else {
                continue;
            };
            let Ok(Some(kit_digest)) = unique_text_field(
                &snapshot,
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    pattern!(&def_facts, [{ kit_id @ schema::kit_digest: ?h }])
                ),
                kit_id,
                "kit_digest",
            ) else {
                continue;
            };
            let Ok(Some(manifest_raw)) = unique_blob_field(
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
                    pattern!(&def_facts, [{ kit_id @ schema::kit_manifest_blob: ?h }])
                ),
                kit_id,
                "kit_manifest_blob",
            ) else {
                continue;
            };
            let manifest_h =
                Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(manifest_raw);
            let Ok(manifest_bytes): Result<Bytes, _> = BlobStoreGet::get(&snapshot, manifest_h)
            else {
                continue;
            };
            let Ok(manifest) =
                crate::rust_faculty::OwnedRustDepKitManifest::decode(manifest_bytes.as_ref())
            else {
                continue;
            };
            out.push(PileRustDepKitSummary {
                entity_id: kit_id,
                name,
                target_triple,
                toolchain_version,
                source_digest,
                kit_digest,
                direct_crates: manifest.direct.keys().cloned().collect(),
                file_count: manifest.files.len(),
            });
        }
        out.sort_by(|a, b| {
            (
                a.name.as_str(),
                a.target_triple.as_str(),
                a.toolchain_version.as_str(),
                a.entity_id,
            )
                .cmp(&(
                    b.name.as_str(),
                    b.target_triple.as_str(),
                    b.toolchain_version.as_str(),
                    b.entity_id,
                ))
        });
        Ok(out)
    })
}

/// Look up an already-published, digest-verified compiled artifact inside a
/// workspace's `faculty` collection matching the exact `build_inputs`,
/// `target_triple`, and `toolchain_version`, without any host disk cache.
///
/// Callers MUST verify host consent for `faculty_col` before reusing bytes
/// from it (for example, `trusted_collections.contains(&faculty_handle)` in
/// `faculty_compile_publish`, or `faculty_is_trusted` / `ACTION_FACULTY_LOAD`
/// quorum in `WorkspaceFacultyRuntime::load_from_source_bundle`).
///
/// Candidates are evaluated in deterministic `(artifact_blob_handle, rev_id)`
/// order. Any revision with conflicting artifact metadata, missing blob bytes,
/// or a failing `artifact_resource(build_inputs, bytes)` check is skipped so
/// open-world partial sync or a stale/tampered entry falls through cleanly.
pub(crate) fn find_reusable_compiled_artifact_in_facts<S, F>(
    snapshot: &S,
    def_facts: &FactArchive,
    build_inputs: CapabilityResource,
    target_triple: &str,
    toolchain_version: &str,
    mut accept_artifact: F,
) -> Result<Option<crate::faculty_artifact::CompiledArtifact>>
where
    S: BlobStoreGet,
    F: FnMut(CapabilityResource) -> Result<bool>,
{
    let target_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(target_triple.to_owned())
            .get_handle()
            .into();
    let tc_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(toolchain_version.to_owned())
            .get_handle()
            .into();
    let bi_lower_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(hex::encode(build_inputs.as_bytes()))
            .get_handle()
            .into();

    let mut candidates: Vec<(
        [u8; 32],
        Id,
        Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
        Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
        Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
    )> = find!(
        (
            rev_id: Id,
            bi_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            blob_h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            art_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
        ),
        pattern!(def_facts, [{ ?rev_id @
            metadata::tag: TOOL_REVISION_TAG,
            schema::build_input_digest: ?bi_h,
            schema::artifact_target: target_h,
            schema::artifact_toolchain: tc_h,
            schema::artifact_blob: ?blob_h,
            schema::artifact_digest: ?art_h
        }])
    )
    .map(|(rev_id, bi_h, blob_h, art_h)| (blob_h.raw, rev_id, bi_h, blob_h, art_h))
    .collect();
    candidates.sort_by_key(|(blob_raw, rev_id, _, _, _)| (*blob_raw, *rev_id));

    for (blob_raw, rev_id, bi_h, blob_h, art_h) in candidates {
        if bi_h != bi_lower_h {
            let Ok(bi_text) = read_text(snapshot, bi_h) else {
                continue;
            };
            if parse_digest_resource(&bi_text, "build_input_digest").ok() != Some(build_inputs) {
                continue;
            }
        }

        // Open-world discipline: skip revisions with conflicting artifact metadata.
        let Ok(Some(bi_unique)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ rev_id @ schema::build_input_digest: ?h }])
            ),
            rev_id,
            "build_input_digest",
        ) else {
            continue;
        };
        if parse_digest_resource(&bi_unique, "build_input_digest").ok() != Some(build_inputs) {
            continue;
        }
        let Ok(Some(tgt_unique)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ rev_id @ schema::artifact_target: ?h }])
            ),
            rev_id,
            "artifact_target",
        ) else {
            continue;
        };
        if tgt_unique != target_triple {
            continue;
        }
        let Ok(Some(tc_unique)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ rev_id @ schema::artifact_toolchain: ?h }])
            ),
            rev_id,
            "artifact_toolchain",
        ) else {
            continue;
        };
        if tc_unique != toolchain_version {
            continue;
        }
        let Ok(Some(unique_blob)) = unique_blob_field(
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
                pattern!(def_facts, [{ rev_id @ schema::artifact_blob: ?h }])
            ),
            rev_id,
            "artifact_blob",
        ) else {
            continue;
        };
        if unique_blob != blob_raw {
            continue;
        }
        let Ok(Some(declared_art_hex)) = unique_text_field(
            snapshot,
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(def_facts, [{ rev_id @ schema::artifact_digest: ?h }])
            ),
            rev_id,
            "artifact_digest",
        ) else {
            continue;
        };
        if read_text(snapshot, art_h).ok().as_deref() != Some(declared_art_hex.as_str()) {
            continue;
        }
        let Ok(expected_art) = parse_digest_resource(&declared_art_hex, "artifact_digest") else {
            continue;
        };

        let Ok(artifact_bytes): Result<Bytes, _> = BlobStoreGet::get(snapshot, blob_h) else {
            continue;
        };
        let actual_art =
            crate::faculty_artifact::artifact_resource(build_inputs, artifact_bytes.as_ref());
        if actual_art != expected_art {
            continue;
        }
        let artifact_blake3 = *blake3::hash(artifact_bytes.as_ref()).as_bytes();
        if artifact_blake3 != blob_raw {
            continue;
        }
        if !accept_artifact(actual_art)? {
            continue;
        }
        return Ok(Some(crate::faculty_artifact::CompiledArtifact {
            build_inputs,
            artifact_resource: actual_art,
            artifact_blake3,
            bytes: artifact_bytes.to_vec(),
        }));
    }

    Ok(None)
}

/// Convenience wrapper for callers (such as `faculty_compile_publish`) that
/// already verified host trust and admission on `faculty_col`.
pub(crate) fn find_reusable_compiled_artifact(
    storage: &Storage,
    faculty_col: Collection<blobencodings::SimpleArchive>,
    build_inputs: CapabilityResource,
    target_triple: &str,
    toolchain_version: &str,
) -> Result<Option<crate::faculty_artifact::CompiledArtifact>> {
    storage.with_authored(|writer, _runtime| {
        let snapshot = writer.store().snapshot()?;
        let def_facts = stored_canonical_facts_view(&snapshot, faculty_col)?;
        find_reusable_compiled_artifact_in_facts(
            &snapshot,
            &def_facts,
            build_inputs,
            target_triple,
            toolchain_version,
            |_| Ok(true),
        )
    })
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

    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let faculty_col =
            storage.open_collection_read_as(writer.store(), FACULTY_SCOPE_ID, &node, runtime)?;
        let selection_col = if selection_handle.is_some() {
            Some(storage.open_collection_read_as(
                writer.store(),
                FACULTY_SELECTION_SCOPE_ID,
                &node,
                runtime,
            )?)
        } else {
            None
        };

        let snapshot = writer.store().snapshot()?;
        let def_facts = stored_canonical_facts_view(&snapshot, faculty_col)?;

        if let Some(sel_col) = selection_col {
            // Explicit per-workspace selection register: each tool name's
            // maximal selection head either pins one exact revision ID from
            // `def_facts` or disables it (`enabled == false`).
            let sel_facts = if sel_col.handle() == faculty_handle {
                def_facts.clone()
            } else {
                stored_canonical_facts_view(&snapshot, sel_col)?
            };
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
                let pinned_source = unique_text_field(
                    &snapshot,
                    find!(
                        h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                        pattern!(&sel_facts, [{ sel_id @ schema::source_digest: ?h }])
                    ),
                    sel_id,
                    "selection.source_digest",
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
                    source_digest: pinned_source,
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
        workspace_storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            workspace_storage
                .open_collection_read_as(writer.store(), role, &node, runtime)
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
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                workspace_storage
                    .open_collection_read_as(writer.store(), role, &node, runtime)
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
        workspace_storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            workspace_storage
                .open_collection_write_as(writer.store(), role, &node, runtime)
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

/// Capability-gated faculty `.dylib`/`.so` runtime (Lean and native guests)
/// bridging [`crate::faculty_artifact::LoadedFaculty`] directly into
/// [`WorkspaceDispatch`].
///
/// Each revision's compiled artifact bytes are verified against
/// `build_input_digest`, `artifact_digest`, and the host's [`HostLoadConsent`]
/// policy on EVERY `load()` before returning a cached or newly staged handler.
///
/// When a replicated revision carries a platform-independent
/// `source_bundle_blob` (Lean `ELSB\x01` or Rust `ERSB\x01`) and lacks a
/// matching native artifact for this host's `(target_triple, toolchain)` — or
/// is pinned on an untrusted shared collection by `source_digest` — this
/// runtime verifies consent and `source_digest` first, then compiles locally on
/// demand with the compiler the bundle's magic names (caching the compiled
/// native library both in memory across multi-tool bundles and optionally in a
/// host-local private disk cache).
pub struct WorkspaceFacultyRuntime {
    consent: HostLoadConsent,
    host_target: &'static str,
    local_cache_dir: Option<std::path::PathBuf>,
    toolchain: Mutex<Option<crate::lean_faculty::LeanToolchain>>,
    rust_toolchain: Mutex<Option<crate::rust_faculty::RustToolchain>>,
    rust_dep_kits: Arc<RwLock<BTreeMap<String, crate::rust_faculty::RustDepKit>>>,
    cache: Mutex<BTreeMap<(Id, [u8; 32]), Arc<dyn LoadedToolHandler>>>,
    loaded_modules: Mutex<BTreeMap<[u8; 32], (Arc<LoadedFaculty>, CapabilityResource)>>,
    #[cfg(test)]
    on_demand_compile_count: AtomicUsize,
}

impl WorkspaceFacultyRuntime {
    pub fn new(trust_roots: Vec<VerifyingKey>, threshold: NonZeroUsize) -> Self {
        Self::with_consent(HostLoadConsent::CapabilityQuorum {
            trust_roots,
            threshold,
        })
    }

    /// Construct a runtime using the unified host-trusted selection consent
    /// path (`b246c8b1`, notes `a91c24fe` + `0ee5a3c7`).
    pub fn with_host_trusted_collections(
        trusted: impl IntoIterator<Item = CollectionHandle>,
    ) -> Self {
        Self::with_consent(HostLoadConsent::HostTrustedCollections(
            trusted.into_iter().collect(),
        ))
    }

    /// Construct a runtime whose host-trusted collection set is queried live on
    /// every invocation (e.g. from the node's private `config` collection).
    pub fn with_dynamic_host_trusted(
        resolver: Arc<dyn Fn() -> Result<BTreeSet<CollectionHandle>> + Send + Sync>,
    ) -> Self {
        Self::with_consent(HostLoadConsent::DynamicHostTrusted(resolver))
    }

    fn with_consent(consent: HostLoadConsent) -> Self {
        Self {
            consent,
            host_target: crate::HOST_TARGET,
            local_cache_dir: None,
            toolchain: Mutex::new(None),
            rust_toolchain: Mutex::new(None),
            rust_dep_kits: Arc::default(),
            cache: Mutex::new(BTreeMap::new()),
            loaded_modules: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            on_demand_compile_count: AtomicUsize::new(0),
        }
    }

    /// Persist locally compiled cross-host faculty artifacts under a private
    /// host-local directory keyed by `(source_bundle_digest, toolchain, target)`
    /// so process restarts skip recompilation while still re-checking consent.
    pub fn with_local_cache_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.local_cache_dir = Some(dir);
        self
    }

    /// Read the host-registered Rust dependency kits, which a Rust source
    /// bundle names by digest when it is rebuilt here.
    pub fn with_rust_dep_kits(
        mut self,
        kits: Arc<RwLock<BTreeMap<String, crate::rust_faculty::RustDepKit>>>,
    ) -> Self {
        self.rust_dep_kits = kits;
        self
    }

    fn discover_toolchain(&self) -> Result<crate::lean_faculty::LeanToolchain> {
        let mut guard = self.toolchain.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tc) = guard.as_ref() {
            return Ok(tc.clone());
        }
        let tc = crate::lean_faculty::LeanToolchain::discover()
            .map_err(|e| anyhow!("discover local Lean 4 toolchain for on-demand compile: {e}"))?;
        *guard = Some(tc.clone());
        Ok(tc)
    }

    fn discover_rust_toolchain(&self) -> Result<crate::rust_faculty::RustToolchain> {
        let mut guard = self
            .rust_toolchain
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(tc) = guard.as_ref() {
            return Ok(tc.clone());
        }
        let tc = crate::rust_faculty::RustToolchain::discover_for_host()
            .map_err(|e| anyhow!("discover local Rust toolchain for on-demand compile: {e}"))?;
        *guard = Some(tc.clone());
        Ok(tc)
    }

    /// Read `source_bundle_blob` from the pile and check it against its handle.
    fn read_source_bundle(
        &self,
        revision: &FacultyToolRevision,
        storage: &Storage,
        bundle_raw: [u8; 32],
    ) -> Result<Bytes> {
        storage.with_store(|store, _signer, _runtime| {
            let snapshot = store.snapshot()?;
            let bundle_handle =
                Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(bundle_raw);
            let bundle_bytes: Bytes = BlobStoreGet::get(&snapshot, bundle_handle)
                .map_err(|error| anyhow!("read source_bundle_blob from pile: {error:?}"))?;
            if crate::lean_faculty::source_bundle_digest(bundle_bytes.as_ref()) != bundle_raw {
                bail!(
                    "source_bundle_blob digest mismatch for revision {:X}",
                    revision.revision_id
                );
            }
            Ok(bundle_bytes)
        })
    }

    /// Whether a target-matching artifact may load as published.
    ///
    /// A Rust guest is a self-contained native library (static std, C ABI): it
    /// needs no rustc to run, and a different local rustc is no reason to
    /// rebuild it, so it always loads as published (its digest is still
    /// checked) and rustc is never asked. A Lean guest links `libleanshared`,
    /// so it only loads as published when the local Lean is the one that built
    /// it. A bundle that is neither Lean nor Rust asks no compiler: it goes on
    /// to [`Self::load_from_source_bundle`], which refuses it by name.
    fn precompiled_toolchain_matches(
        &self,
        revision: &FacultyToolRevision,
        storage: &Storage,
        bundle_raw: [u8; 32],
        artifact_toolchain: &str,
    ) -> bool {
        let Ok(bundle_bytes) = self.read_source_bundle(revision, storage, bundle_raw) else {
            return false;
        };
        let bytes = bundle_bytes.as_ref();
        if bytes.starts_with(crate::rust_faculty::SOURCE_BUNDLE_MAGIC) {
            true
        } else if bytes.starts_with(crate::lean_faculty::SOURCE_BUNDLE_MAGIC) {
            self.discover_toolchain()
                .is_ok_and(|tc| tc.version == artifact_toolchain)
        } else {
            false
        }
    }

    /// The registered kit a Rust source bundle names, matched by its
    /// target-independent `source_digest`.
    fn registered_kit(
        &self,
        revision: &FacultyToolRevision,
        bundle: &crate::rust_faculty::OwnedRustSourceBundle,
    ) -> Result<Option<crate::rust_faculty::RustDepKit>> {
        let Some(wanted) = &bundle.kit else {
            return Ok(None);
        };
        let kits = self.rust_dep_kits.read().unwrap_or_else(|e| e.into_inner());
        let kit = kits
            .values()
            .find(|kit| {
                kit.source_digest()
                    .is_ok_and(|digest| digest == wanted.digest)
            })
            .with_context(|| {
                format!(
                    "faculty revision {:X} needs Rust dependency kit {:?} (source digest {}), and this host has registered no kit with that source digest",
                    revision.revision_id,
                    wanted.name,
                    hex::encode(wanted.digest)
                )
            })?;
        Ok(Some(kit.clone()))
    }

    fn try_read_local_disk_cache(
        &self,
        local_key: [u8; 32],
        local_build_inputs: CapabilityResource,
    ) -> Option<(Vec<u8>, CapabilityResource)> {
        let dir = self.local_cache_dir.as_ref()?;
        let key_hex = hex::encode(local_key);
        let bin_path = dir.join(format!("{key_hex}.bin"));
        let art_path = dir.join(format!("{key_hex}.art"));
        let bin_meta = std::fs::symlink_metadata(&bin_path).ok()?;
        let art_meta = std::fs::symlink_metadata(&art_path).ok()?;
        if !bin_meta.is_file() || !art_meta.is_file() {
            return None;
        }
        let expected_hex = std::fs::read_to_string(&art_path).ok()?;
        let expected_art = parse_digest_resource(expected_hex.trim(), "local_cache.art").ok()?;
        let bytes = std::fs::read(&bin_path).ok()?;
        let actual_art =
            crate::faculty_artifact::artifact_resource(local_build_inputs, bytes.as_slice());
        if actual_art != expected_art {
            return None;
        }
        Some((bytes, actual_art))
    }

    fn write_local_disk_cache(
        &self,
        local_key: [u8; 32],
        artifact_resource: CapabilityResource,
        bytes: &[u8],
    ) {
        let Some(dir) = self.local_cache_dir.as_ref() else {
            return;
        };
        if crate::paths::ensure_private_dir(dir).is_err() {
            return;
        }
        let key_hex = hex::encode(local_key);
        let bin_path = dir.join(format!("{key_hex}.bin"));
        let art_path = dir.join(format!("{key_hex}.art"));
        let art_hex = hex::encode(artifact_resource.as_bytes());
        let _ = crate::status::write_atomic(&bin_path, bytes);
        let _ = crate::status::write_atomic(&art_path, art_hex.as_bytes());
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

struct FacultyToolHandler {
    revision_id: Id,
    entry_symbol: String,
    loaded: Arc<LoadedFaculty>,
}

impl LoadedToolHandler for FacultyToolHandler {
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

        if self.loaded.export_kind(&self.entry_symbol) != Some(FacultyExportKind::HostBytes) {
            bail!(
                "Lean faculty export {:?} must use HostBytes ABI (found {:?})",
                self.entry_symbol,
                self.loaded.export_kind(&self.entry_symbol)
            );
        }
        host_abi::invoke_host_bytes(&self.loaded, &self.entry_symbol, host, args_map, out)
    }
}

impl LoadedFacultyRuntime for WorkspaceFacultyRuntime {
    fn load(
        &self,
        revision: &FacultyToolRevision,
        storage: &Storage,
    ) -> Result<Arc<dyn LoadedToolHandler>> {
        // Resolve dynamic host-trusted collections once up front so live trust
        // revocation takes effect immediately BEFORE consulting any cache or compiler.
        let trusted_set: Option<BTreeSet<CollectionHandle>> = match &self.consent {
            HostLoadConsent::HostTrustedCollections(trusted) => Some(trusted.clone()),
            HostLoadConsent::DynamicHostTrusted(resolver) => Some(resolver()?),
            HostLoadConsent::CapabilityQuorum { .. } => None,
        };
        let faculty_is_trusted = trusted_set
            .as_ref()
            .is_some_and(|t| t.contains(&revision.faculty_collection));
        let selection_is_trusted = trusted_set.as_ref().is_some_and(|t| {
            revision
                .pinned_selection
                .as_ref()
                .is_some_and(|p| t.contains(&p.selection_collection))
        });

        let binary_pinned = revision
            .pinned_selection
            .as_ref()
            .is_some_and(|pin| pin.build_input_digest.is_some() && pin.artifact_digest.is_some());
        let source_pinned = revision
            .pinned_selection
            .as_ref()
            .is_some_and(|pin| pin.source_digest.is_some());

        // Determine whether the replicated precompiled artifact matches THIS host
        // and satisfies host consent. Short-circuit BEFORE asking the bundle's
        // compiler for its version (which spawns `lean` or `rustc`) so untrusted
        // revisions, mismatched targets, and source-only revisions never invoke
        // a compiler before consent is established.
        let target_matches = revision
            .artifact_target
            .as_deref()
            .is_none_or(|t| t == self.host_target);
        let precompiled_allowed_by_consent = match &self.consent {
            HostLoadConsent::CapabilityQuorum { .. } => true,
            HostLoadConsent::HostTrustedCollections(_) | HostLoadConsent::DynamicHostTrusted(_) => {
                match &revision.pinned_selection {
                    Some(_) => selection_is_trusted && (faculty_is_trusted || binary_pinned),
                    None => faculty_is_trusted,
                }
            }
        };
        let can_use_precompiled = revision.artifact_blob.is_some()
            && revision.build_input_digest.is_some()
            && target_matches
            && precompiled_allowed_by_consent
            && match (
                revision.artifact_toolchain.as_deref(),
                revision.source_bundle_blob,
            ) {
                (Some(art_tc), Some(bundle_raw)) => {
                    self.precompiled_toolchain_matches(revision, storage, bundle_raw, art_tc)
                }
                _ => true,
            };

        if !can_use_precompiled && revision.source_bundle_blob.is_some() {
            return self.load_from_source_bundle(
                revision,
                storage,
                faculty_is_trusted,
                selection_is_trusted,
                source_pinned,
            );
        }

        // Nothing can rebuild this revision here, so bytes built for another
        // target are refused by name before they are read, not by the platform
        // loader afterwards.
        if let Some(target) = revision
            .artifact_target
            .as_deref()
            .filter(|_| !target_matches)
        {
            bail!(
                "faculty revision {:X} was compiled for {target}, this host is {}, and it carries no source bundle to rebuild from",
                revision.revision_id,
                self.host_target
            );
        }

        let artifact_raw = revision.artifact_blob.with_context(|| {
            format!(
                "Lean faculty revision {:X} is missing artifact_blob and source_bundle_blob",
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

        let (loaded, actual_art) = storage.with_authored(|writer, _runtime| {
            let snapshot = writer.store().snapshot()?;
            let artifact_handle =
                Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(artifact_raw);
            let artifact_bytes: Bytes = BlobStoreGet::get(&snapshot, artifact_handle)
                .map_err(|error| anyhow!("read Lean artifact blob from pile: {error:?}"))?;
            let actual =
                crate::faculty_artifact::artifact_resource(build_inputs, artifact_bytes.as_ref());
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
            if let Some(trusted) = &trusted_set {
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
                        "host has not consented to load native Lean faculty {:X} from untrusted collection blake3:{}; pin exact build_input_digest+artifact_digest or source_digest in a host-trusted selection collection",
                        revision.revision_id,
                        hex::encode(revision.faculty_collection.raw)
                    );
                }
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
                    let faculties::storage::NodeKey::Legacy(signer) = writer.key() else {
                        bail!(
                            "legacy Ed25519 capability-quorum faculty consent is not supported on a keyed node"
                        );
                    };
                    let decision = crate::faculty_artifact::decide_capability_quorum(
                        &snapshot,
                        trust_roots,
                        signer.verifying_key(),
                        actual,
                        crate::faculty_artifact::ACTION_FACULTY_LOAD,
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
                } => {
                    let faculties::storage::NodeKey::Legacy(signer) = writer.key() else {
                        bail!(
                            "legacy Ed25519 capability-quorum faculty consent is not supported on a keyed node"
                        );
                    };
                    LoadedFaculty::load_authorized(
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
                    })?
                }
                HostLoadConsent::HostTrustedCollections(_)
                | HostLoadConsent::DynamicHostTrusted(_) => LoadedFaculty::load_verified_bytes(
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
            let handler: Arc<dyn LoadedToolHandler> = Arc::new(FacultyToolHandler {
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

/// A decoded `source_bundle_blob`, by the compiler its magic names.
enum SourceBundle {
    Lean(crate::lean_faculty::OwnedLeanSourceBundle),
    Rust(crate::rust_faculty::OwnedRustSourceBundle),
}

impl SourceBundle {
    fn decode(revision: &FacultyToolRevision, bytes: &[u8]) -> Result<Self> {
        if bytes.starts_with(crate::lean_faculty::SOURCE_BUNDLE_MAGIC) {
            crate::lean_faculty::OwnedLeanSourceBundle::decode(bytes)
                .map(Self::Lean)
                .map_err(|error| {
                    anyhow!(
                        "decode Lean source_bundle_blob for revision {:X}: {error}",
                        revision.revision_id
                    )
                })
        } else if bytes.starts_with(crate::rust_faculty::SOURCE_BUNDLE_MAGIC) {
            crate::rust_faculty::OwnedRustSourceBundle::decode(bytes)
                .map(Self::Rust)
                .map_err(|error| {
                    anyhow!(
                        "decode Rust source_bundle_blob for revision {:X}: {error}",
                        revision.revision_id
                    )
                })
        } else {
            bail!(
                "faculty revision {:X} carries a source bundle this host cannot rebuild: its magic {:02X?} is neither Lean (ELSB\\x01) nor Rust (ERSB\\x01)",
                revision.revision_id,
                &bytes[..bytes.len().min(5)]
            )
        }
    }
}

/// A source bundle linked to this host's compiler, ready to rebuild.
enum LocalBuild<'a> {
    Lean {
        tc: crate::lean_faculty::LeanToolchain,
        spec: crate::lean_faculty::LeanBuildSpec<'a>,
    },
    Rust {
        tc: crate::rust_faculty::RustToolchain,
        spec: crate::rust_faculty::RustBuildSpec<'a>,
    },
}

impl LocalBuild<'_> {
    fn language(&self) -> &'static str {
        match self {
            Self::Lean { .. } => "Lean",
            Self::Rust { .. } => "Rust",
        }
    }

    fn target_triple(&self) -> &str {
        match self {
            Self::Lean { tc, .. } => &tc.target_triple,
            Self::Rust { tc, .. } => &tc.target_triple,
        }
    }

    fn toolchain_version(&self) -> &str {
        match self {
            Self::Lean { tc, .. } => &tc.version,
            Self::Rust { tc, .. } => &tc.version,
        }
    }

    /// Host-local cache key over the bundle digest, compiler version, target,
    /// and (for Rust) this host's local compiled dependency kit digest.
    fn cache_key(&self, bundle_digest: [u8; 32]) -> Result<[u8; 32]> {
        match self {
            Self::Lean { tc, .. } => Ok(crate::lean_faculty::local_cache_key(
                bundle_digest,
                &tc.version,
                &tc.target_triple,
            )),
            Self::Rust { tc, spec } => {
                let kit_compiled = spec
                    .kit
                    .map(crate::rust_faculty::RustDepKit::digest)
                    .transpose()
                    .map_err(|e| anyhow!("{e}"))?;
                Ok(crate::rust_faculty::local_cache_key(
                    bundle_digest,
                    &tc.version,
                    &tc.target_triple,
                    kit_compiled.as_ref(),
                ))
            }
        }
    }

    fn build_inputs(&self) -> Result<CapabilityResource> {
        match self {
            Self::Lean { tc, spec } => {
                crate::lean_faculty::build_input_resource(&tc.version, &tc.target_triple, spec)
                    .map_err(|e| anyhow!("{e}"))
            }
            Self::Rust { tc, spec } => {
                crate::rust_faculty::build_input_resource(&tc.version, &tc.target_triple, spec)
                    .map_err(|e| anyhow!("{e}"))
            }
        }
    }

    /// Source names (Lean modules or Rust file paths) and their blob handles.
    fn sources(
        &self,
    ) -> Vec<(
        &str,
        Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
    )> {
        match self {
            Self::Lean { spec, .. } => spec
                .modules
                .iter()
                .map(|m| (m.module_name, m.blob_handle))
                .collect(),
            Self::Rust { spec, .. } => spec.files.iter().map(|f| (f.path, f.blob_handle)).collect(),
        }
    }

    fn compile(
        &self,
        build_inputs: CapabilityResource,
        sources: &[(&str, String)],
        scratch: &std::path::Path,
    ) -> Result<crate::faculty_artifact::CompiledArtifact> {
        match self {
            Self::Lean { tc, spec } => crate::lean_faculty::compile_verified_sources(
                tc,
                build_inputs,
                spec,
                sources,
                scratch,
            )
            .map_err(|e| anyhow!("{e}")),
            Self::Rust { tc, spec } => crate::rust_faculty::compile_verified_sources(
                tc,
                build_inputs,
                spec,
                sources,
                scratch,
            )
            .map_err(|e| anyhow!("{e}")),
        }
    }
}

impl WorkspaceFacultyRuntime {
    fn load_from_source_bundle(
        &self,
        revision: &FacultyToolRevision,
        storage: &Storage,
        faculty_is_trusted: bool,
        selection_is_trusted: bool,
        source_pinned: bool,
    ) -> Result<Arc<dyn LoadedToolHandler>> {
        // 1. Check host consent BEFORE discovering a compiler, reading disk
        //    cache, or invoking the compiler.
        match &self.consent {
            HostLoadConsent::HostTrustedCollections(_) | HostLoadConsent::DynamicHostTrusted(_) => {
                let consented = match &revision.pinned_selection {
                    Some(_) => selection_is_trusted && (faculty_is_trusted || source_pinned),
                    None => faculty_is_trusted,
                };
                if !consented {
                    bail!(
                        "host has not consented to compile/load faculty {:X} from untrusted collection blake3:{}; pin exact source_digest in a host-trusted selection collection",
                        revision.revision_id,
                        hex::encode(revision.faculty_collection.raw)
                    );
                }
            }
            HostLoadConsent::CapabilityQuorum { .. } => {}
        }

        let bundle_raw = revision.source_bundle_blob.with_context(|| {
            format!(
                "faculty revision {:X} has no source_bundle_blob for on-demand cross-host compile",
                revision.revision_id
            )
        })?;
        let actual_source_hex = hex::encode(bundle_raw);
        if let Some(rev_sd) = revision.source_digest.as_deref()
            && !rev_sd.eq_ignore_ascii_case(&actual_source_hex)
        {
            bail!(
                "faculty revision {:X} source_digest mismatch (declared {rev_sd}, bundle handle {actual_source_hex})",
                revision.revision_id
            );
        }
        if let Some(pin) = &revision.pinned_selection
            && let Some(pin_sd) = pin.source_digest.as_deref()
            && !pin_sd.eq_ignore_ascii_case(&actual_source_hex)
        {
            bail!(
                "faculty revision {:X} source_bundle_blob ({actual_source_hex}) does not match host selection source_digest pin ({pin_sd})",
                revision.revision_id
            );
        }

        // 2. Decode the bundle by its magic and link it to this host's compiler
        //    (and, for Rust, to the registered kit it names by digest).
        let bundle_bytes = self.read_source_bundle(revision, storage, bundle_raw)?;
        let bundle = SourceBundle::decode(revision, bundle_bytes.as_ref())?;
        let mut rust_tc: Option<crate::rust_faculty::RustToolchain> = None;
        let rust_kit = match &bundle {
            SourceBundle::Rust(rust) => {
                if let Some(wanted) = &rust.kit {
                    if let Ok(Some(host_kit)) = self.registered_kit(revision, rust) {
                        Some(host_kit)
                    } else if matches!(
                        self.consent,
                        HostLoadConsent::HostTrustedCollections(_)
                            | HostLoadConsent::DynamicHostTrusted(_)
                    ) && faculty_is_trusted
                    {
                        // Check whether any pile kit with `wanted.digest` exists BEFORE
                        // discovering `rustc`, so a missing kit is refused without invoking
                        // any compiler.
                        let wanted_src_h: Inline<
                            inlineencodings::Handle<blobencodings::UTF8String>,
                        > = IntoBlob::<blobencodings::UTF8String>::to_blob(hex::encode(
                            wanted.digest,
                        ))
                        .get_handle()
                        .into();
                        let has_candidate = storage.with_authored(|writer, runtime| {
                            let node = writer.key().id();
                            let faculty_col = storage.open_collection_read_as(
                                writer.store(),
                                FACULTY_SCOPE_ID,
                                &node,
                                runtime,
                            )?;
                            let snapshot = writer.store().snapshot()?;
                            let def_facts = stored_canonical_facts_view(&snapshot, faculty_col)?;
                            Ok(exists!(pattern!(&def_facts, [{ _?kit_id @
                                metadata::tag: RUST_DEP_KIT_TAG,
                                schema::source_digest: wanted_src_h
                            }])))
                        })?;
                        if !has_candidate {
                            self.registered_kit(revision, rust)?
                        } else {
                            let tc = self.discover_rust_toolchain()?;
                            let pile_kit = storage.with_authored(|writer, runtime| {
                                let node = writer.key().id();
                                let faculty_col = storage.open_collection_read_as(
                                    writer.store(),
                                    FACULTY_SCOPE_ID,
                                    &node,
                                    runtime,
                                )?;
                                let snapshot = writer.store().snapshot()?;
                                let def_facts =
                                    stored_canonical_facts_view(&snapshot, faculty_col)?;
                                find_pile_rust_dep_kit_in_facts(
                                    &snapshot,
                                    &def_facts,
                                    &tc.target_triple,
                                    &tc.version,
                                    None,
                                    Some(wanted.digest),
                                )
                            })?;
                            rust_tc = Some(tc);
                            if let Some((_, kit)) = pile_kit {
                                Some(kit)
                            } else {
                                self.registered_kit(revision, rust)?
                            }
                        }
                    } else {
                        self.registered_kit(revision, rust)?
                    }
                } else {
                    None
                }
            }
            SourceBundle::Lean(_) => None,
        };
        let build = match &bundle {
            SourceBundle::Lean(lean) => LocalBuild::Lean {
                tc: self.discover_toolchain()?,
                spec: lean.as_spec(),
            },
            SourceBundle::Rust(rust) => {
                let tc = match rust_tc {
                    Some(tc) => tc,
                    None => self.discover_rust_toolchain()?,
                };
                LocalBuild::Rust {
                    tc,
                    spec: rust.as_spec(rust_kit.as_ref()).map_err(|error| {
                        anyhow!(
                            "link Rust source bundle for revision {:X}: {error}",
                            revision.revision_id
                        )
                    })?,
                }
            }
        };
        let language = build.language();
        let local_key = build.cache_key(bundle_raw)?;
        let local_build_inputs = build.build_inputs().map_err(|error| {
            anyhow!(
                "compute local {language} build_input_resource for revision {:X}: {error}",
                revision.revision_id
            )
        })?;

        // 3. Fast in-memory hit shared across every tool in the same module bundle.
        if let Some((loaded, _)) = self.loaded_modules.lock().unwrap().get(&local_key).cloned() {
            if let HostLoadConsent::CapabilityQuorum {
                trust_roots,
                threshold,
            } = &self.consent
            {
                storage.with_authored(|writer, _runtime| {
                    let faculties::storage::NodeKey::Legacy(signer) = writer.key() else {
                        bail!(
                            "legacy Ed25519 capability-quorum faculty consent is not supported on a keyed node"
                        );
                    };
                    let snapshot = writer.store().snapshot()?;
                    let decision = crate::faculty_artifact::decide_capability_quorum(
                        &snapshot,
                        trust_roots,
                        signer.verifying_key(),
                        local_build_inputs,
                        crate::faculty_artifact::ACTION_FACULTY_COMPILE,
                        *threshold,
                    )
                    .map_err(|error| {
                        anyhow!(
                            "re-check compile capability quorum for {language} faculty {:X}: {error}",
                            revision.revision_id
                        )
                    })?;
                    if decision != triblespace::core::capability::QuorumOutcome::Met {
                        bail!(
                            "authorize/compile {language} faculty {:X}: CompileRefused({decision:?})",
                            revision.revision_id
                        );
                    }
                    Ok(())
                })?;
            }
            return Ok(Arc::new(FacultyToolHandler {
                revision_id: revision.revision_id,
                entry_symbol: revision.entry_symbol.clone(),
                loaded,
            }));
        }

        // 4. Check the compile quorum, check the pile-backed `faculty`
        //    collection (strictly under host consent) for an existing verified
        //    artifact matching `local_build_inputs`, and otherwise read every
        //    source from the pile inside one brief store lock before releasing
        //    the lock for disk I/O or compilation.
        enum PileBuildLookup<'a> {
            Reused(crate::faculty_artifact::CompiledArtifact),
            Sources(Vec<(&'a str, String)>),
        }

        let lookup: PileBuildLookup<'_> = storage.with_authored(|writer, runtime| {
            let snapshot = writer.store().snapshot()?;
            if let HostLoadConsent::CapabilityQuorum {
                trust_roots,
                threshold,
            } = &self.consent
            {
                let faculties::storage::NodeKey::Legacy(signer) = writer.key() else {
                    bail!(
                        "legacy Ed25519 capability-quorum faculty consent is not supported on a keyed node"
                    );
                };
                let decision = crate::faculty_artifact::decide_capability_quorum(
                    &snapshot,
                    trust_roots,
                    signer.verifying_key(),
                    local_build_inputs,
                    crate::faculty_artifact::ACTION_FACULTY_COMPILE,
                    *threshold,
                )
                .map_err(|error| {
                    anyhow!(
                        "check compile capability quorum for {language} faculty {:X}: {error}",
                        revision.revision_id
                    )
                })?;
                if decision != triblespace::core::capability::QuorumOutcome::Met {
                    bail!(
                        "authorize/compile {language} faculty {:X}: CompileRefused({decision:?})",
                        revision.revision_id
                    );
                }
            }

            // Pile-native compiled-artifact reuse (no host file cache).
            // Under host-trusted collections, ONLY consult `faculty_col` when
            // `faculty_is_trusted` is true; a source-pinned selection over an
            // untrusted `faculty` collection must compile honestly from source.
            let can_consult_pile = match &self.consent {
                HostLoadConsent::HostTrustedCollections(_)
                | HostLoadConsent::DynamicHostTrusted(_) => faculty_is_trusted,
                HostLoadConsent::CapabilityQuorum { .. } => true,
            };
            if can_consult_pile {
                let node = writer.key().id();
                if let Ok(faculty_col) = storage.open_collection_read_as(
                    writer.store(),
                    FACULTY_SCOPE_ID,
                    &node,
                    runtime,
                ) && let Ok(def_facts) = stored_canonical_facts_view(&snapshot, faculty_col)
                {
                    let reused = match &self.consent {
                        HostLoadConsent::HostTrustedCollections(_)
                        | HostLoadConsent::DynamicHostTrusted(_) => {
                            find_reusable_compiled_artifact_in_facts(
                                &snapshot,
                                &def_facts,
                                local_build_inputs,
                                build.target_triple(),
                                build.toolchain_version(),
                                |_| Ok(true),
                            )?
                        }
                        HostLoadConsent::CapabilityQuorum {
                            trust_roots,
                            threshold,
                        } => {
                            let faculties::storage::NodeKey::Legacy(signer) = writer.key() else {
                                bail!(
                                    "legacy Ed25519 capability-quorum faculty consent is not supported on a keyed node"
                                );
                            };
                            let vk = signer.verifying_key();
                            find_reusable_compiled_artifact_in_facts(
                                &snapshot,
                                &def_facts,
                                local_build_inputs,
                                build.target_triple(),
                                build.toolchain_version(),
                                |actual_art| {
                                    let decision =
                                        crate::faculty_artifact::decide_capability_quorum(
                                            &snapshot,
                                            trust_roots,
                                            vk,
                                            actual_art,
                                            crate::faculty_artifact::ACTION_FACULTY_LOAD,
                                            *threshold,
                                        )
                                        .map_err(|error| {
                                            anyhow!(
                                                "check load capability quorum for reusable {language} artifact on revision {:X}: {error}",
                                                revision.revision_id
                                            )
                                        })?;
                                    Ok(decision
                                        == triblespace::core::capability::QuorumOutcome::Met)
                                },
                            )?
                        }
                    };
                    if let Some(reused) = reused {
                        return Ok(PileBuildLookup::Reused(reused));
                    }
                }
            }

            let sources = build
                .sources()
                .into_iter()
                .map(|(name, handle)| {
                    let src_view: View<str> =
                        BlobStoreGet::get(&snapshot, handle).map_err(|error| {
                            anyhow!(
                                "read {language} source {name:?} (blake3:{}) for revision {:X}: {error:?}",
                                hex::encode(handle.raw),
                                revision.revision_id
                            )
                        })?;
                    Ok((name, src_view.to_string()))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(PileBuildLookup::Sources(sources))
        })?;

        // 5. Load directly from pile reuse, else check host-local disk cache
        //    (outside pile lock) before compiling.
        let loaded = match lookup {
            PileBuildLookup::Reused(reused) => LoadedFaculty::load_verified_bytes(
                local_build_inputs,
                reused.artifact_resource,
                reused.bytes.as_slice(),
            )
            .map_err(|error| {
                anyhow!(
                    "stage/load pile-reused {language} faculty {:X}: {error}",
                    revision.revision_id
                )
            })?,
            PileBuildLookup::Sources(sources) => {
                if let Some((cached_bytes, cached_art)) =
                    self.try_read_local_disk_cache(local_key, local_build_inputs)
                {
                    LoadedFaculty::load_verified_bytes(
                        local_build_inputs,
                        cached_art,
                        cached_bytes.as_slice(),
                    )
                    .map_err(|error| {
                        anyhow!(
                            "stage/load locally cached {language} faculty {:X}: {error}",
                            revision.revision_id
                        )
                    })?
                } else {
                    // 6. Compile locally in a private 0700 scratch dir.
                    #[cfg(test)]
                    self.on_demand_compile_count.fetch_add(1, Ordering::SeqCst);
                    struct ScratchBuildDir(std::path::PathBuf);
                    impl Drop for ScratchBuildDir {
                        fn drop(&mut self) {
                            let _ = std::fs::remove_dir_all(&self.0);
                        }
                    }
                    let scratch_path = std::env::temp_dir().join(format!(
                        "erlkonig-{}-ondemand-{:X}",
                        language.to_ascii_lowercase(),
                        genid().id
                    ));
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        std::fs::DirBuilder::new()
                            .mode(0o700)
                            .create(&scratch_path)
                            .with_context(|| {
                                format!("create temporary on-demand {language} build directory")
                            })?;
                    }
                    #[cfg(not(unix))]
                    std::fs::create_dir(&scratch_path).with_context(|| {
                        format!("create temporary on-demand {language} build directory")
                    })?;
                    let temp_dir = ScratchBuildDir(scratch_path);
                    let compiled = build
                        .compile(local_build_inputs, &sources, &temp_dir.0)
                        .map_err(|error| {
                            anyhow!(
                                "on-demand cross-host {language} compile failed for revision {:X}: {error}",
                                revision.revision_id
                            )
                        })?;
                    drop(temp_dir);

                    self.write_local_disk_cache(
                        local_key,
                        compiled.artifact_resource,
                        &compiled.bytes,
                    );
                    LoadedFaculty::load_verified_bytes(
                        local_build_inputs,
                        compiled.artifact_resource,
                        &compiled.bytes,
                    )
                    .map_err(|error| {
                        anyhow!(
                            "stage/load on-demand compiled {language} faculty {:X}: {error}",
                            revision.revision_id
                        )
                    })?
                }
            }
        };

        self.loaded_modules
            .lock()
            .unwrap()
            .insert(local_key, (Arc::clone(&loaded), local_build_inputs));
        Ok(Arc::new(FacultyToolHandler {
            revision_id: revision.revision_id,
            entry_symbol: revision.entry_symbol.clone(),
            loaded,
        }))
    }
}

pub mod guest_manifest;
pub mod host_abi;

#[cfg(test)]
mod rust_alarm_tests;
#[cfg(test)]
mod rust_archive_tests;
#[cfg(test)]
mod rust_body_tests;
#[cfg(test)]
mod rust_code_tests;
#[cfg(test)]
mod rust_comb_tests;
#[cfg(test)]
mod rust_decisions_tests;
#[cfg(test)]
mod rust_diagnostics_tests;
#[cfg(test)]
mod rust_discord_tests;
#[cfg(test)]
pub(crate) mod rust_goals_tests;
#[cfg(test)]
mod rust_knowledge_health_tests;
#[cfg(test)]
mod rust_knowledge_tests;
#[cfg(test)]
mod rust_linkedin_tests;
#[cfg(test)]
mod rust_events_tests;
#[cfg(test)]
mod rust_message_tests;
#[cfg(test)]
mod rust_patience_reason_tests;
#[cfg(test)]
mod rust_profiles_tests;
#[cfg(test)]
mod rust_habits_tests;
#[cfg(test)]
mod rust_feed_tests;
#[cfg(test)]
mod rust_files_tests;
#[cfg(test)]
mod rust_mail_tests;
#[cfg(test)]
mod rust_memory_tests;
#[cfg(test)]
mod rust_posture_tests;
#[cfg(test)]
mod rust_rules_view_tests;
#[cfg(test)]
mod rust_quota_tests;
#[cfg(test)]
mod rust_relations_tests;
#[cfg(test)]
mod rust_schema_catalog_tests;
#[cfg(test)]
mod rust_teams_tests;
#[cfg(test)]
mod rust_voice_tests;
#[cfg(test)]
mod rust_zooid_tests;
#[cfg(test)]
mod tests;
