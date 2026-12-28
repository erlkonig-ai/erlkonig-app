//! Request-scoped MCP selection of an explicitly configured workspace binding.
//!
//! Protocol connections have no current workspace. Only live native owners are
//! retained here; target data and configuration remain queried at their source.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use faculties::mcp::{self, Bytes, Faculty, Tool, catalog};
use faculties::out::Out;
use faculties::storage::Storage;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json, value::RawValue};
use triblespace::core::id::Id;

use crate::config::NodeBinding;
use crate::faculty_mcp;
use crate::loaded_faculty::{self, LoadedFacultyRuntime};
use crate::node_store::ConfigView;
use crate::protected_access::ProtectedAccessBridge;
use crate::secret_entry::{
    EntryAnswer, EntryInput, EntryKind, EntryRequest, RequestedEntryField, SecretEntry,
};
use crate::local_import::{ImportAnswer, ImportRequest, LocalImport};
use crate::tool_gate::ToolBoundaryGate;
use crate::workspace::Workspace;

mod message_preparation;

const LIST: Tool = Tool {
    name: "list_workspaces",
    description: "List explicitly configured Erlkonig workspaces, exact revision IDs, collection roles, alongside unavailable revisions. This reads app configuration only; it does not open the store or key. Pass one returned workspace ID on every faculty tool call. Optional selector resolves a historical unique name or exact revision to selected_workspace. Pass the exact ID to the next call.",
    input_schema: r#"{"type":"object","properties":{"selector":{"type":"string","minLength":1}},"additionalProperties":false}"#,
};

const ENTER_LOCAL: Tool = Tool {
    name: "secrets_enter_local",
    description: "Ask the running app to show one local secure-entry dialog for the exact workspace, service and secret name. Never put credentials or protection passphrases in these arguments. The person enters a login (native structured encrypted username/password fields) or a generic secret (unchanged raw UTF-8 bytes, or one structured item if the person adds extra fields) locally. Set protected=true to create a new locally passphrase-protected version; the person enters and confirms the protection passphrase locally. This does not convert existing secrets. Protected access later prompts for this exact operation; approval may disclose plaintext to the calling integration when the requested tool exports values. Omitted protected=false preserves ordinary entry. Both login fields, or the generic value, must be nonempty; invalid Save publishes nothing and asks for a new local entry. Save returns only an immutable version ID; Cancel saves nothing. Only one prompt may be active. This synchronous call waits for the person; keep the connection open. Disconnect/cancellation does not undo an admitted Save; an unknown outcome must not be retried automatically. Inspect secrets_items metadata for login or secrets_list for generic entry before any new entry. Creates no grants; collection sharing and secret delivery authority are unchanged.",
    input_schema: r#"{"type":"object","properties":{"service":{"type":"string","minLength":1,"maxLength":160},"name":{"type":"string","minLength":1,"maxLength":160},"kind":{"type":"string","enum":["login","secret"],"default":"login"},"protected":{"type":"boolean","default":false}},"required":["service","name"],"additionalProperties":false}"#,
};

const FULFIL_REQUEST_LOCAL: Tool = Tool {
    name: "secrets_fulfil_request_local",
    description: "Ask the running app to show one local secure-entry form for an open Secret Request declared in the selected workspace's Secrets collection. Never put secret values or protection passphrases in tool arguments. The person sees the request label, one-line reason, and requested typed fields, may add extra named fields, and may Save (encrypting one structured item and marking the request fulfilled in the same commit), Decline (recording a durable decline), or Cancel (writing nothing). Set protected=true to store the fulfilling item with a locally entered passphrase (no node wrap; later reads prompt for local unlock). Omitted protected=false preserves colony vault fulfilment. Already-fulfilled or already-declined requests return their status without opening a form. Only one local prompt may be active; this synchronous call waits for the person.",
    input_schema: r#"{"type":"object","properties":{"request":{"type":"string","pattern":"^[0-9A-Fa-f]{32}$","description":"32-hex ID of the declared Secret Request in the selected workspace."},"by":{"type":"string","minLength":1,"maxLength":160,"description":"Optional Relations person label or 32-hex ID attributed on fulfilment/decline."},"protected":{"type":"boolean","default":false,"description":"Set protected=true to store the fulfilling item with a locally entered passphrase (no node wrap)."}},"required":["request"],"additionalProperties":false}"#,
};

const IMPORT_LOCAL: Tool = Tool {
    name: "secrets_import_1password_local",
    description: "Ask the running app to import a 1Password .1pux export into the exact workspace with user-only passphrase protection. The person chooses the file and enters and confirms an independent app passphrase locally. Never provide a file path, export bytes, credentials or passphrase to this tool. The original archive, imported items, attachments and receipt are protected; ordinary node keys cannot unlock them. Older readable copies are not revoked. No Touch ID or sharing grants are configured. Returns an opaque receipt ID and counts, never export data. Omit previous_import for a NEW import (no automatic deduplication). Supply a returned receipt ID to verify that exact previous import using its passphrase; failure never creates a replacement import. Cancel or expiry before admission saves nothing; an admitted operation runs once. Keep the connection open; disconnect does not undo admitted work. If outcome is unknown, do not retry automatically: inspect metadata first.",
    input_schema: r#"{"type":"object","properties":{"previous_import":{"type":"string","pattern":"^[0-9A-F]{32}$","description":"Optional receipt ID of the exact previous protected import to verify. Omit for a new import; no global content deduplication."}},"additionalProperties":false}"#,
};

pub struct WorkspaceDispatch {
    node: NodeBinding,
    backing: Backing,
    config: Box<dyn Fn() -> Result<ConfigView>>,
    tools: Vec<Tool>,
    schemas: BTreeMap<&'static str, String>,
    // Handles and their adapters, never a materialized dataset or config cache.
    owners: RefCell<BTreeMap<Id, Owner>>,
    secret_entry: Option<SecretEntry>,
    protected_access: Option<ProtectedAccessBridge>,
    local_import: Option<LocalImport>,
    tool_gate: Option<ToolBoundaryGate>,
    loaded_faculty: Option<Arc<dyn LoadedFacultyRuntime>>,
    rust_dep_kits: Arc<std::sync::RwLock<BTreeMap<String, crate::rust_faculty::RustDepKit>>>,
    rustc_analyzer: Arc<std::sync::RwLock<Option<crate::code_analyze::RustcAnalyzerConfig>>>,
    tool_list_changes: Option<faculties::mcp::notifications::ToolListChanges>,
}

/// The Storage every workspace this dispatch opens clones.
enum Backing {
    /// The node runtime's single Storage. The runtime closes it.
    Shared(Storage),
    /// This dispatch's own Storage, built at the first open: which key signs
    /// content is read from the node's key layout then, never at
    /// construction. Closed by this dispatch if it was built.
    Owned {
        storage: std::cell::OnceCell<Storage>,
        owner_socket: Option<PathBuf>,
    },
}

struct Owner {
    binding: Workspace,
    catalog: NativeFaculties,
    storage: Storage,
}

/// Each adapter borrows the same workspace storage. The catalog closes it once.
struct NativeFaculties {
    catalog: catalog::Catalog,
    erp: faculties_erp::bookkeeping::mcp::Erp,
}

impl NativeFaculties {
    fn with_storage(config: catalog::Config, storage: Storage) -> Self {
        Self {
            catalog: catalog::Catalog::with_storage(config, storage.clone()),
            erp: faculties_erp::bookkeeping::mcp::Erp::with_storage(storage),
        }
    }

    fn registrations(&self) -> Vec<&dyn Faculty> {
        let mut registrations = self.catalog.registrations();
        registrations.push(&self.erp);
        registrations
    }

}

fn is_reserved_host_tool(name: &str) -> bool {
    name == LIST.name
        || name == ENTER_LOCAL.name
        || name == FULFIL_REQUEST_LOCAL.name
        || name == IMPORT_LOCAL.name
        || faculty_mcp::is_reserved_faculty_tool(name)
        || crate::code_analyze::is_reserved_code_tool(name)
}

/// Names validated against the static workspace catalog before opening a node.
#[derive(Clone, Debug, Default)]
pub struct BuiltinExclusions(Vec<String>);

impl BuiltinExclusions {
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

impl TryFrom<Vec<String>> for BuiltinExclusions {
    type Error = anyhow::Error;

    fn try_from(names: Vec<String>) -> Result<Self> {
        if names.is_empty() {
            return Ok(Self::default());
        }
        let builtins = loaded_faculty::guest_manifest::builtin_tool_schemas()?;
        for name in names.iter().map(String::as_str) {
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                bail!("invalid built-in tool name {name:?}");
            }
            if is_reserved_host_tool(name)
                || ["config_", "faculty_", "immune_", "orient_"]
                    .iter()
                    .any(|p| name.starts_with(p))
                || matches!(
                    name,
                    "zooid_spawn" | "zooid_goal" | "zooid_despawn" | "zooid_brief"
                        | "relations_retire" | "relations_unretire"
                )
            {
                bail!("cannot exclude reserved host tool {name:?}");
            }
            if !builtins.contains_key(name) {
                bail!("unknown built-in tool {name:?}");
            }
        }
        Ok(Self(names))
    }
}

impl WorkspaceDispatch {
    pub fn new(
        node: NodeBinding,
        config: impl Fn() -> Result<ConfigView> + 'static,
    ) -> Result<Self> {
        let backing = Backing::Owned {
            storage: std::cell::OnceCell::new(),
            owner_socket: None,
        };
        Self::build(node, backing, config)
    }

    /// Share the node runtime's single backing `Storage`. Workspace retirement
    /// and shutdown drop adapters without closing the shared store; the runtime
    /// closes it once after all workers join.
    pub fn with_shared_storage(
        node: NodeBinding,
        storage: Storage,
        config: impl Fn() -> Result<ConfigView> + 'static,
    ) -> Result<Self> {
        Self::build(node, Backing::Shared(storage), config)
    }

    fn build(
        node: NodeBinding,
        backing: Backing,
        config: impl Fn() -> Result<ConfigView> + 'static,
    ) -> Result<Self> {
        // Catalog construction is I/O-free. The schema-only catalog has no
        // usable path and is never dispatched; there is no node-pile fallback.
        let path = PathBuf::new();
        let catalog = NativeFaculties::with_storage(
            catalog::Config::new(&path),
            Storage::shared(path, None).with_collections(BTreeMap::new()),
        );
        let mut tools = vec![LIST];
        let mut schemas = BTreeMap::new();
        for faculty in catalog.registrations() {
            for tool in faculty.tools() {
                register_tool(&mut tools, &mut schemas, tool, faculty.input_schema(tool))?;
            }
        }
        register_tool(
            &mut tools,
            &mut schemas,
            &ENTER_LOCAL,
            ENTER_LOCAL.input_schema,
        )?;
        register_tool(
            &mut tools,
            &mut schemas,
            &FULFIL_REQUEST_LOCAL,
            FULFIL_REQUEST_LOCAL.input_schema,
        )?;
        register_tool(&mut tools, &mut schemas, &IMPORT_LOCAL, IMPORT_LOCAL.input_schema)?;
        register_tool(
            &mut tools,
            &mut schemas,
            &faculty_mcp::FACULTY_LIST,
            faculty_mcp::FACULTY_LIST.input_schema,
        )?;
        register_tool(
            &mut tools,
            &mut schemas,
            &faculty_mcp::FACULTY_COMPILE_PUBLISH,
            faculty_mcp::FACULTY_COMPILE_PUBLISH.input_schema,
        )?;
        register_tool(
            &mut tools,
            &mut schemas,
            &faculty_mcp::FACULTY_SELECT,
            faculty_mcp::FACULTY_SELECT.input_schema,
        )?;
        register_tool(
            &mut tools,
            &mut schemas,
            &faculty_mcp::FACULTY_PUBLISH_RUST_KIT,
            faculty_mcp::FACULTY_PUBLISH_RUST_KIT.input_schema,
        )?;
        register_tool(
            &mut tools,
            &mut schemas,
            &crate::code_analyze::CODE_ANALYZE_RUST,
            crate::code_analyze::CODE_ANALYZE_RUST.input_schema,
        )?;
        Ok(Self {
            node,
            backing,
            config: Box::new(config),
            tools,
            schemas,
            owners: RefCell::new(BTreeMap::new()),
            secret_entry: None,
            protected_access: None,
            local_import: None,
            tool_gate: None,
            loaded_faculty: None,
            rust_dep_kits: Arc::new(std::sync::RwLock::new(BTreeMap::new())),
            rustc_analyzer: Arc::new(std::sync::RwLock::new(None)),
            tool_list_changes: None,
        })
    }

    /// Attach host-registered Rust dependency kits available by name to
    /// `faculty_compile_publish(language: "rust", kit: ...)` and `code_analyze_rust`.
    pub fn with_rust_dep_kits(
        mut self,
        kits: Arc<std::sync::RwLock<BTreeMap<String, crate::rust_faculty::RustDepKit>>>,
    ) -> Self {
        self.rust_dep_kits = kits;
        self
    }

    /// Attach the host-configured `rustc-v1` compiler analyzer available to
    /// `code_analyze_rust`.
    pub fn with_rustc_analyzer(
        mut self,
        analyzer: Arc<std::sync::RwLock<Option<crate::code_analyze::RustcAnalyzerConfig>>>,
    ) -> Self {
        self.rustc_analyzer = analyzer;
        self
    }

    /// Attach a live MCP `notifications/tools/list_changed` hub notified
    /// whenever `faculty_compile_publish` (with `activate: true`) or
    /// `faculty_select` changes a workspace's active loaded tools.
    pub fn with_tool_list_changes(
        mut self,
        changes: faculties::mcp::notifications::ToolListChanges,
    ) -> Self {
        self.tool_list_changes = Some(changes);
        self
    }

    /// Attach a workspace-scoped loaded-faculty runtime (`b246c8b1`). When
    /// present, `tools/list` and `tools/call` resolve active versioned faculty
    /// revisions from each workspace's routed faculty collections without
    /// restarting the MCP server or conversation.
    pub fn with_loaded_faculty_runtime(
        mut self,
        runtime: Arc<dyn LoadedFacultyRuntime>,
    ) -> Self {
        self.loaded_faculty = Some(runtime);
        self
    }

    /// Remove named built-in tools from static dispatch so they are served
    /// strictly through workspace-loaded faculty revisions instead of
    /// hardcoded Rust handlers.
    pub fn with_excluded_builtin_tools<'a>(
        mut self,
        excluded: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let excluded: BTreeSet<&'a str> = excluded.into_iter().collect();
        self.tools.retain(|tool| !excluded.contains(tool.name));
        self.schemas.retain(|name, _| !excluded.contains(*name));
        self
    }

    fn resolve_workspace(&self, id: Id) -> Result<Workspace> {
        let view = (self.config)().map_err(|_| {
            anyhow::anyhow!("node configuration is unavailable; native data recovery is required")
        })?;
        // Config text handles are bearer capabilities, not diagnostic detail.
        let resolved = view.runtime_workspace(id)
            .map_err(|error| anyhow::anyhow!(error.to_string()));
        // IDs are opaque: native annotation can change the value under an
        // existing ID. Reuse only an owner for this exact observed value.
        let unchanged = matches!(&resolved, Ok(Some(binding))
            if self.owners.borrow().get(&id).is_some_and(|owner| owner.binding == *binding));
        if !unchanged {
            // Drop the stale workspace adapter without closing the shared Storage.
            self.owners.borrow_mut().remove(&id);
        }
        self.retire(&view, Some(id))?;
        resolved?.ok_or_else(|| {
            mcp::invalid_arguments("unknown, removed, or superseded workspace binding; call list_workspaces and explicitly choose a current ID")
        })
    }

    fn verify_signer(&self) -> Result<()> {
        // Even a tool without a storage entrypoint must not run under a
        // silently replaced binding. Storage repeats this at its own opening
        // boundary, so a replacement between these checks cannot retarget it.
        let signer = crate::node_keys::NodeWriter::load(&self.node.key)
            .context("load explicitly selected workspace signing identity")?;
        if signer.place().to_bytes() != self.node.signer {
            bail!("workspace signing identity changed; configure and select a new binding");
        }
        Ok(())
    }

    fn workspace_owner(&self, workspace: &Workspace) -> Result<std::cell::Ref<'_, Owner>> {
        self.verify_signer()?;
        let mut owners = self.owners.borrow_mut();
        if let std::collections::btree_map::Entry::Vacant(entry) = owners.entry(workspace.id) {
            entry.insert(self.open(workspace.clone())?);
        }
        drop(owners);
        Ok(std::cell::Ref::map(self.owners.borrow(), |owners| &owners[&workspace.id]))
    }

    pub fn with_secret_entry(mut self, secret_entry: SecretEntry) -> Self {
        self.secret_entry = Some(secret_entry);
        self
    }

    pub fn with_protected_access(mut self, protected_access: ProtectedAccessBridge) -> Self {
        self.protected_access = Some(protected_access);
        self
    }

    pub fn with_local_import(mut self, local_import: LocalImport) -> Self {
        self.local_import = Some(local_import);
        self
    }

    /// Ask the pile's owner at `socket` rather than at the pile's default
    /// owner socket: for an owner serving a scratch pile at a scratch socket.
    /// Set on the backing Storage, so every workspace this dispatch opens
    /// shares it.
    pub fn with_owner_socket(mut self, socket: PathBuf) -> Self {
        match &mut self.backing {
            Backing::Shared(storage) => *storage = storage.clone().with_owner_socket(socket),
            Backing::Owned { owner_socket, .. } => *owner_socket = Some(socket),
        }
        self
    }

    /// The backing Storage, building an owned one at its first use.
    fn storage(&self) -> Result<Storage> {
        match &self.backing {
            Backing::Shared(storage) => Ok(storage.clone()),
            Backing::Owned {
                storage,
                owner_socket,
            } => {
                if let Some(storage) = storage.get() {
                    return Ok(storage.clone());
                }
                let mut built =
                    Storage::shared(self.node.pile.clone(), Some(self.node.storage_key()?));
                if let Some(socket) = owner_socket {
                    built = built.with_owner_socket(socket.clone());
                }
                Ok(storage.get_or_init(|| built).clone())
            }
        }
    }

    pub fn with_tool_gate(mut self, tool_gate: ToolBoundaryGate) -> Self {
        self.tool_gate = Some(tool_gate);
        self
    }

    /// Stop owners whose binding was removed or superseded. HTTP dispatch is
    /// sequential: an already admitted native call drains before this runs.
    fn retire(&self, view: &ConfigView, selected: Option<Id>) -> Result<()> {
        let ids: Vec<_> = self.owners.borrow().keys().copied().collect();
        for id in ids {
            // The selected value is resolved exactly once by its caller.
            if selected == Some(id) {
                continue;
            }
            let current = view.runtime_workspace(id);
            let unchanged = matches!(&current, Ok(Some(binding))
                if self.owners.borrow().get(&id).is_some_and(|owner| owner.binding == *binding));
            if !unchanged {
                // Drop the retired adapter without closing the shared Storage.
                self.owners.borrow_mut().remove(&id);
            }
        }
        Ok(())
    }

    fn open(&self, workspace: Workspace) -> Result<Owner> {
        // The node identity this workspace's Storage is pinned to: the legacy
        // key, or a switched node's typed key with its placement name.
        let signer = self
            .node
            .node_id()
            .context("workspace has an invalid configured signing identity")?;
        // Clone the shared Storage with this workspace's exact frozen routes
        // and expected signer (preserving frozen-binding local entry/import
        // and explicit-route search semantics while sharing the node store).
        // A miss asks the pile's owner -- this app's sync owner, when it
        // runs -- and mints no endpoint of its own.
        let mut storage = self
            .storage()?
            .with_collections(workspace.routes.clone())
            .with_expected_signer(signer);
        if let Some(bridge) = &self.protected_access {
            let bridge = bridge.clone();
            let workspace_id = format!("{:X}", workspace.id);
            let workspace_label = workspace
                .label
                .chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect::<String>();
            // Secrets alone invokes this resolver, after releasing its store
            // lease. It reopens and validates the exact detached operation
            // before using the returned key; dispatch never retries a call.
            storage = storage.with_protected_access(Arc::new(move |request| {
                bridge.request(workspace_id.clone(), workspace_label.clone(), request.clone())
            }));
        }
        let mut config = catalog::Config::new(&self.node.pile);
        config.key = Some(self.node.storage_key()?);
        Ok(Owner {
            binding: workspace,
            storage: storage.clone(),
            catalog: NativeFaculties::with_storage(config, storage),
        })
    }

    /// Transport shutdown first drains requests; drop every native adapter,
    /// and close the backing store only when this dispatch owns it directly.
    pub fn close(&self) -> Result<()> {
        let _owners = std::mem::take(&mut *self.owners.borrow_mut());
        if let Backing::Owned { storage, .. } = &self.backing
            && let Some(storage) = storage.get()
        {
            storage.close()?;
        }
        Ok(())
    }

    pub fn finish<T>(&self, result: Result<T>) -> Result<T> {
        match (result, self.close()) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(close)) => {
                Err(error.context(format!("workspace shutdown: {close:#}")))
            }
        }
    }
}

impl Drop for WorkspaceDispatch {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("Erlkonig workspace shutdown: {error:#}");
        }
    }
}

impl Faculty for WorkspaceDispatch {
    fn tools(&self) -> &[Tool] {
        &self.tools
    }

    fn dynamic_tools(&self) -> Result<Vec<mcp::DynamicTool>> {
        let Some(_) = &self.loaded_faculty else {
            return Ok(Vec::new());
        };
        let view = (self.config)().map_err(|_| {
            anyhow::anyhow!("node configuration is unavailable; native data recovery is required")
        })?;
        self.retire(&view, None)?;
        let mut discovered: BTreeMap<String, mcp::DynamicTool> = BTreeMap::new();
        for id in view.workspace_ids()? {
            let Ok(Some(workspace)) = view.runtime_workspace(id) else {
                continue;
            };
            if !workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID) {
                continue;
            }
            let storage = {
                let owner = self.workspace_owner(&workspace)?;
                owner.storage.clone()
            };
            let active = loaded_faculty::active_workspace_tools(&storage)?;
            for (name, revision) in active {
                if is_reserved_host_tool(&name) {
                    bail!(
                        "loaded workspace faculty tool {name:?} collides with reserved host tool"
                    );
                }
                // A workspace may override an ordinary built-in tool (such as
                // `goals_list`) per-workspace while unmigrated workspaces keep
                // using the built-in; `tools/list` already advertises the name
                // once from `self.tools`, so omit a duplicate dynamic entry.
                if self.schemas.contains_key(name.as_str()) {
                    continue;
                }
                let wrapped = wrapped_schema(&revision.input_schema)
                    .with_context(|| format!("wrap loaded MCP tool {name:?}"))?;
                let candidate = mcp::DynamicTool {
                    name: name.clone(),
                    description: revision.description,
                    input_schema: wrapped,
                };
                if let Some(existing) = discovered.get(&name) {
                    if existing.input_schema != candidate.input_schema {
                        bail!(
                            "workspaces advertise conflicting input schemas for loaded tool {name:?}"
                        );
                    }
                } else {
                    discovered.insert(name, candidate);
                }
            }
        }
        Ok(discovered.into_values().collect())
    }

    fn input_schema<'a>(&'a self, tool: &'a Tool) -> &'a str {
        self.schemas
            .get(tool.name)
            .map(String::as_str)
            .unwrap_or(tool.input_schema)
    }

    fn prepare_host_input(&self, name: &str, arguments: Bytes) -> Result<Option<mcp::HostInput<'_>>> {
        // The script_path continuation publishes directly through native Habits,
        // even with a guest selected. Retiring that built-in must retire this
        // shortcut too. The guest accepts script or script_file_id instead.
        if name != "habit_add" || !self.schemas.contains_key(name) {
            return Ok(None);
        }
        let selected: SelectedArguments = mcp::decode_arguments(arguments)?;
        let Some(add) =
            faculties::habits::mcp::ScriptPath::from_arguments(selected.arguments.clone())?
        else {
            return Ok(None);
        };
        let workspace = self.resolve_workspace(selected.workspace)?;
        if let Some(gate) = &self.tool_gate {
            // Checked before taking any workspace owner/store lease so a paused
            // effectful call never holds the pile lock while awaiting Tier-2 review.
            gate.check_boundary(
                workspace.id,
                &workspace.label,
                name,
                selected.arguments.as_ref(),
            )?;
        }
        self.verify_signer()?;
        if !workspace.routes.contains_key(&faculties::schemas::habit::DEFAULT_SCOPE_ID) {
            return Err(mcp::invalid_arguments("workspace collection role habit is unconfigured"));
        }
        Ok(Some(mcp::HostInput {
            path: add.path().to_owned(),
            finish: Box::new(move |bytes, out| {
                if self.resolve_workspace(workspace.id)? != workspace {
                    bail!("workspace changed while awaiting host input; Habit was not added");
                }
                let owner = self.workspace_owner(&workspace)?;
                let habits = faculties::habits::Habits::with_storage(owner.storage.clone());
                add.publish(&habits, bytes, out)
            }),
        }))
    }

    fn prepare_pending(&self, name: &str, arguments: Bytes) -> Result<Option<mcp::PendingWork<'_>>> {
        let Some(gate) = &self.tool_gate else {
            return Ok(None);
        };
        if name == LIST.name
            || (!self.schemas.contains_key(name) && self.loaded_faculty.is_none())
        {
            return Ok(None);
        }
        let selected: SelectedArguments = mcp::decode_arguments(arguments.clone()).map_err(|error| {
            if name == IMPORT_LOCAL.name {
                mcp::invalid_arguments("local import requires one exact workspace ID and optional previous_import receipt ID; invalid arguments")
            } else {
                error
            }
        })?;
        let workspace = self.resolve_workspace(selected.workspace)?;
        let Some(pause) = gate.prepare_boundary(
            workspace.id,
            &workspace.label,
            name,
            selected.arguments.as_ref(),
        )? else {
            return Ok(None);
        };
        let tool_name = name.to_owned();
        Ok(Some(mcp::PendingWork {
            wait: Box::new(move |cancelled| pause.wait(cancelled)),
            finish: Box::new(move |out| self.call(&tool_name, arguments, out)),
        }))
    }

    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        if name == LIST.name {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct List { selector: Option<String> }
            let list: List = mcp::decode_arguments(arguments)?;
            let view = (self.config)().map_err(|_| {
                anyhow::anyhow!(
                    "node configuration is unavailable; native data recovery is required"
                )
            })?;
            self.retire(&view, None)?;
            if let Some(selector) = list.selector {
                let selected = view.runtime_workspace(view.workspace_pin(&selector)?)?.context("workspace revision is unavailable")?;
                return out.text(serde_json::to_string(&json!({
                    "selected_workspace": format!("{:X}", selected.id)
                }))?);
            }
            let mut workspaces = Vec::new();
            let mut unavailable = Vec::new();
            for id in view.workspace_ids()? {
                match view.runtime_workspace(id) {
                    Ok(Some(workspace)) => {
                        let roles: Vec<_> = workspace
                            .routes
                            .iter()
                            .map(|(role, root)| {
                                json!({
                                    "role": crate::workspace::role_name(*role),
                                    "role_id": format!("{role:X}"),
                                    "root": format!("blake3:{}", hex::encode(root.raw)),
                                })
                            })
                            .collect();
                        workspaces.push(json!({
                            "workspace": format!("{:X}", workspace.id),
                            "label": workspace.label,

                            "roles": roles,
                        }));
                    }
                    other => unavailable.push(json!({
                        "workspace": format!("{id:X}"),
                        "reason": match other {
                            Err(error) => error.to_string(),
                            _ => "workspace was removed or superseded".to_owned(),
                        },
                    })),
                }
            }
            return out.text(serde_json::to_string(&json!({
                "node_signer": hex::encode(self.node.signer), "workspaces": workspaces, "unavailable": unavailable,
            }))?);
        }
        let is_builtin = self.schemas.contains_key(name);
        if !is_builtin && self.loaded_faculty.is_none() {
            bail!("unknown workspace MCP tool {name:?}");
        }
        let selected: SelectedArguments = mcp::decode_arguments(arguments).map_err(|error| {
            if name == IMPORT_LOCAL.name {
                mcp::invalid_arguments("local import requires one exact workspace ID and optional previous_import receipt ID; invalid arguments")
            } else { error }
        })?;
        let workspace = self.resolve_workspace(selected.workspace)?;
        if let Some(gate) = &self.tool_gate {
            // Checked before taking any workspace owner/store lease so a paused
            // effectful call never holds the pile lock while awaiting Tier-2 review.
            gate.check_boundary(
                workspace.id,
                &workspace.label,
                name,
                selected.arguments.as_ref(),
            )?;
        }
        if crate::code_analyze::is_reserved_code_tool(name) {
            let workspace_storage = {
                let owner = self.workspace_owner(&workspace)?;
                owner.storage.clone()
            };
            let trusted = (self.config)()
                .map_err(|_| {
                    anyhow::anyhow!(
                        "node configuration is unavailable; native data recovery is required"
                    )
                })?
                .trusted_faculty_collections()?;
            let rust_kits_snapshot = self
                .rust_dep_kits
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let analyzer_snapshot = self
                .rustc_analyzer
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            return crate::code_analyze::call_code_analyze_rust(
                selected.arguments,
                &workspace_storage,
                &trusted,
                &rust_kits_snapshot,
                analyzer_snapshot.as_ref(),
                out,
            );
        }
        if faculty_mcp::is_reserved_faculty_tool(name) {
            let workspace_storage = {
                let owner = self.workspace_owner(&workspace)?;
                owner.storage.clone()
            };
            let trusted = (self.config)()
                .map_err(|_| {
                    anyhow::anyhow!(
                        "node configuration is unavailable; native data recovery is required"
                    )
                })?
                .trusted_faculty_collections()?;
            let reserved = BTreeSet::from([
                LIST.name,
                ENTER_LOCAL.name,
                FULFIL_REQUEST_LOCAL.name,
                IMPORT_LOCAL.name,
                faculty_mcp::FACULTY_LIST.name,
                faculty_mcp::FACULTY_COMPILE_PUBLISH.name,
                faculty_mcp::FACULTY_SELECT.name,
                faculty_mcp::FACULTY_PUBLISH_RUST_KIT.name,
                crate::code_analyze::CODE_ANALYZE_RUST.name,
            ]);
            let rust_kits_snapshot = self
                .rust_dep_kits
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let changed = faculty_mcp::call_faculty_tool(
                name,
                selected.arguments,
                &workspace_storage,
                &trusted,
                &reserved,
                &rust_kits_snapshot,
                out,
            )?;
            if changed && let Some(changes) = &self.tool_list_changes {
                changes.notify_scope(workspace.id);
            }
            return Ok(());
        }
        if !is_reserved_host_tool(name) && let Some(runtime) = &self.loaded_faculty {
            if workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID) {
                // Clone workspace storage and drop `owner` borrow before invoking
                // the loaded handler so concurrent calls / hot-swaps never collide
                // on `self.owners`.
                let workspace_storage = {
                    let owner = self.workspace_owner(&workspace)?;
                    owner.storage.clone()
                };
                let active = loaded_faculty::active_workspace_tools(&workspace_storage)?;
                if let Some(revision) = active.get(name) {
                    let scoped_host = loaded_faculty::prepare_scoped_host(
                        workspace.id,
                        &workspace_storage,
                        revision,
                    )?;
                    let handler = runtime.load(revision, &workspace_storage)?;
                    return ToolBoundaryGate::run_watching_untrusted(
                        self.tool_gate.as_ref(),
                        workspace.id,
                        name,
                        out,
                        |tee| handler.invoke(&scoped_host, selected.arguments, tee),
                    );
                }
            }
            if !is_builtin {
                return Err(mcp::invalid_arguments(format!(
                    "loaded tool {name:?} is not enabled in workspace {:X}",
                    workspace.id
                )));
            }
        } else if !is_builtin {
            bail!("unknown workspace MCP tool {name:?}");
        }
        if (name == ENTER_LOCAL.name
            || name == FULFIL_REQUEST_LOCAL.name
            || name == IMPORT_LOCAL.name)
            && !workspace
                .routes
                .contains_key(&faculties::secrets::DEFAULT_SCOPE_ID)
        {
            return Err(mcp::invalid_arguments(
                "workspace collection role secrets is unconfigured; no local entry was requested",
            ));
        }
        let owner = self.workspace_owner(&workspace)?;
        if name == IMPORT_LOCAL.name {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Import {
                #[serde(default, deserialize_with = "present_receipt")]
                previous_import: Option<String>,
            }
            fn present_receipt<'de, D: Deserializer<'de>>(value: D) -> std::result::Result<Option<String>, D::Error> {
                String::deserialize(value).map(Some)
            }
            // Fixed error: serde's unknown-field diagnostics can echo an
            // arbitrary caller-provided key. Nothing supplied is repeated.
            let args: Import = mcp::decode_arguments(selected.arguments).map_err(|_| {
                mcp::invalid_arguments("local import accepts only workspace and optional previous_import receipt ID; select the export and enter its protection passphrase in the app")
            })?;
            let previous_receipt = args.previous_import.as_ref().map(|text| {
                Id::from_hex(text).filter(|id| format!("{id:X}") == *text)
                    .ok_or_else(|| mcp::invalid_arguments("previous_import must be an exact uppercase receipt ID"))
            }).transpose()?;
            let Some(bridge) = &self.local_import else {
                return out.text(r#"{"status":"unavailable"}"#);
            };
            preflight_local_secrets_write(&owner.storage, true)?;
            // Storage lease is released for the entire file picker/passphrase
            // interaction. The owner and its workspace route remain frozen.
            let answer = bridge.request(ImportRequest {
                workspace: format!("{:X}", owner.binding.id),
                workspace_label: owner.binding.label.chars().filter(|c| !c.is_control()).take(160).collect(),
                previous_import: args.previous_import,
            })?;
            let response = match answer {
                ImportAnswer::Cancelled => json!({"status": "cancelled"}),
                ImportAnswer::Unavailable => json!({"status": "unavailable"}),
                ImportAnswer::Invalid => json!({"status": "not_saved", "message": "The local selection or passphrase was invalid; nothing was saved."}),
                ImportAnswer::Submit { source, passphrase } => {
                    if passphrase.is_empty() || passphrase.len() > 1024 {
                        return out.text(r#"{"status":"not_saved","message":"Invalid local protection passphrase; nothing was saved."}"#);
                    }
                    let limits = faculties::secrets::onepassword::ImportLimits::default();
                    let bytes = match source.read(limits.archive_bytes) {
                        Ok(bytes) => bytes,
                        Err(_) => return out.text(r#"{"status":"not_saved","message":"Selected export changed, is unreadable, or exceeds the import limit; nothing was saved."}"#),
                    };
                    let secrets = faculties::secrets::Secrets::with_storage(owner.storage.clone());
                    let protection = faculties::secrets::protected::Protection { password: passphrase.as_bytes(), device: None };
                    match secrets.import_1password_protected(&bytes, limits, protection, previous_receipt) {
                        Ok(report) => json!({
                            "status": "saved",
                            "receipt": format!("{:X}", report.receipt), "protected": true,
                            "reused": report.reused, "view_maintenance_pending": report.view_maintenance_pending,
                            "counts": {"accounts": report.counts.accounts, "vaults": report.counts.vaults,
                                "items": report.counts.items, "fields": report.counts.fields,
                                "attachments": report.counts.attachments, "files": report.counts.files,
                                "archive_only_files": report.counts.archive_only_files,
                                "archive_only_values": report.counts.archive_only_values},
                        }),
                        Err(error) => local_import_failure(&error),
                    }
                }
            };
            return out.text(serde_json::to_string(&response)?);
        }
        if name == ENTER_LOCAL.name {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Entry {
                service: String,
                name: String,
                #[serde(default)]
                kind: EntryKind,
                #[serde(default)]
                protected: bool,
            }
            let args: Entry = mcp::decode_arguments(selected.arguments)?;
            for text in [&args.service, &args.name] {
                if text.trim().is_empty()
                    || text.chars().count() > 160
                    || text.chars().any(char::is_control)
                {
                    return Err(mcp::invalid_arguments(
                        "service and name must be 1–160 visible characters",
                    ));
                }
            }
            let Some(bridge) = &self.secret_entry else {
                return out.text(r#"{"status":"unavailable"}"#);
            };
            // A read-only admission preflight on the same owner, before asking
            // for plaintext. Rechecked by native Secrets authoring at its write
            // boundary for either raw bytes or a structured item.
            preflight_local_secrets_write(&owner.storage, args.protected)?;
            let answer = bridge.request(EntryRequest {
                workspace: format!("{:X}", owner.binding.id),
                workspace_label: owner
                    .binding
                    .label
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(160)
                    .collect(),
                service: args.service,
                name: args.name.clone(),
                kind: args.kind,
                protected: args.protected,
                reason: None,
                request_id: None,
                request_fields: Vec::new(),
            })?;
            let response = match answer {
                EntryAnswer::Cancelled | EntryAnswer::Declined => json!({"status": "cancelled"}),
                EntryAnswer::Unavailable => json!({"status": "unavailable"}),
                EntryAnswer::Submit(value) => {
                    use faculties::secrets::item::{FieldInput, FieldValue, ItemInput};
                    use faculties::secrets::schema::{ROLE_CUSTOM, ROLE_PASSWORD, ROLE_USERNAME};
                    let input = value.input(args.kind)?;
                    let protection = value.protection();
                    if args.protected != protection.is_some() {
                        bail!("local entry protection mismatch; no secret was saved");
                    }
                    let secrets = faculties::secrets::Secrets::with_storage(owner.storage.clone());
                    // Only this worker touches the request-bound storage. An
                    // error may follow commit, so never claim that it rolled back.
                    let saved = match input {
                        EntryInput::Login {
                            username,
                            password,
                            added,
                        } => {
                            let mut fields = Vec::with_capacity(2 + added.len());
                            fields.push(FieldInput {
                                role: ROLE_USERNAME,
                                label: None,
                                value: FieldValue::Text(username),
                            });
                            fields.push(FieldInput {
                                role: ROLE_PASSWORD,
                                label: None,
                                value: FieldValue::Text(password),
                            });
                            for extra in added {
                                fields.push(FieldInput {
                                    role: extra.kind.role(),
                                    label: Some(extra.name.trim()),
                                    value: FieldValue::Text(&extra.value),
                                });
                            }
                            let item = ItemInput {
                                fields: &fields,
                                attachments: &[],
                            };
                            match protection {
                                Some(protection) => {
                                    secrets.add_item_protected(&args.name, item, protection)
                                }
                                None => secrets.add_item(&args.name, item),
                            }
                        }
                        EntryInput::Secret { value, added } => {
                            if added.is_empty() {
                                match protection {
                                    Some(protection) => secrets.add_protected(
                                        &args.name,
                                        value.as_bytes(),
                                        protection,
                                    ),
                                    None => secrets.add(&args.name, value.as_bytes()),
                                }
                            } else {
                                let mut fields = Vec::with_capacity(1 + added.len());
                                fields.push(FieldInput {
                                    role: ROLE_CUSTOM,
                                    label: Some(args.name.trim()),
                                    value: FieldValue::Text(value),
                                });
                                for extra in added {
                                    fields.push(FieldInput {
                                        role: extra.kind.role(),
                                        label: Some(extra.name.trim()),
                                        value: FieldValue::Text(&extra.value),
                                    });
                                }
                                let item = ItemInput {
                                    fields: &fields,
                                    attachments: &[],
                                };
                                match protection {
                                    Some(protection) => {
                                        secrets.add_item_protected(&args.name, item, protection)
                                    }
                                    None => secrets.add_item(&args.name, item),
                                }
                            }
                        }
                        EntryInput::Request { .. } => {
                            bail!("local entry kind mismatch; no secret was saved");
                        }
                    };
                    match saved {
                        Ok(id) => json!({"status": "saved", "secret": format!("{id:X}")}),
                        Err(_) => {
                            json!({"status": "outcome_unknown", "message": "Saving did not report success; it may have committed. Inspect secret metadata before any new entry; nothing was retried."})
                        }
                    }
                }
            };
            return out.text(serde_json::to_string(&response)?);
        }
        if name == FULFIL_REQUEST_LOCAL.name {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct FulfilArgs {
                request: String,
                #[serde(default)]
                by: Option<String>,
                #[serde(default)]
                protected: bool,
            }
            let args: FulfilArgs = mcp::decode_arguments(selected.arguments)?;
            let request_id = Id::from_hex(args.request.trim()).ok_or_else(|| {
                mcp::invalid_arguments("request must be a 32-character hexadecimal request ID")
            })?;
            let Some(bridge) = &self.secret_entry else {
                return out.text(r#"{"status":"unavailable"}"#);
            };
            preflight_local_secrets_write(&owner.storage, args.protected)?;
            let secrets = faculties::secrets::Secrets::with_storage(owner.storage.clone());
            let by = match args.by.as_deref() {
                Some(selector) => Some(secrets.resolve_person(selector)?),
                None => None,
            };
            let form = secrets.request_form(request_id)?;
            if !form.fulfilled_by.is_empty() {
                let items: Vec<String> = form.fulfilled_by.iter().map(|id| format!("{id:X}")).collect();
                let response = json!({
                    "status": "already_fulfilled",
                    "request": format!("{:X}", form.id),
                    "items": items,
                });
                return out.text(serde_json::to_string(&response)?);
            }
            if form.declined {
                let response = json!({
                    "status": "already_declined",
                    "request": format!("{:X}", form.id),
                });
                return out.text(serde_json::to_string(&response)?);
            }
            if form.fields.iter().any(|field| field.required && field.kind.is_none()) {
                bail!("request {:X} has a required field with an unsupported role; refusing to open form", form.id);
            }
            let expected_fields: Vec<Id> = form.fields.iter().map(|field| field.id).collect();
            let request_fields: Vec<RequestedEntryField> = form
                .fields
                .iter()
                .map(|field| RequestedEntryField {
                    id: field.id,
                    name: field.name.clone(),
                    kind: field.kind,
                    required: field.required,
                    concealed: field.concealed,
                })
                .collect();
            let answer = bridge.request(EntryRequest {
                workspace: format!("{:X}", owner.binding.id),
                workspace_label: owner
                    .binding
                    .label
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(160)
                    .collect(),
                service: form.label.clone(),
                name: form.label.clone(),
                kind: EntryKind::Request,
                protected: args.protected,
                reason: Some(form.reason.clone()),
                request_id: Some(form.id),
                request_fields,
            })?;
            let response = match answer {
                EntryAnswer::Cancelled => json!({"status": "cancelled"}),
                EntryAnswer::Unavailable => json!({"status": "unavailable"}),
                EntryAnswer::Declined => match secrets.request_decline(form.id, by) {
                    Ok(()) => json!({
                        "status": "declined",
                        "request": format!("{:X}", form.id),
                    }),
                    Err(_) => json!({
                        "status": "outcome_unknown",
                        "message": "Declining did not report success; it may have committed. Inspect secrets_request_show before retrying.",
                    }),
                },
                EntryAnswer::Submit(value) => {
                    use faculties::secrets::request::{AddedField, ProvidedValue};
                    let EntryInput::Request { provided, added } = value.input(EntryKind::Request)?
                    else {
                        bail!("local request entry kind mismatch; no secret was saved");
                    };
                    let protection = value.protection();
                    if args.protected != protection.is_some() {
                        bail!("local request entry protection mismatch; no secret was saved");
                    }
                    let provided_refs: Vec<ProvidedValue<'_>> = provided
                        .iter()
                        .filter(|entry| !entry.value.is_empty())
                        .map(|entry| ProvidedValue {
                            field: entry.field,
                            value: &entry.value,
                        })
                        .collect();
                    let added_refs: Vec<AddedField<'_>> = added
                        .iter()
                        .map(|extra| AddedField {
                            name: extra.name.trim(),
                            kind: extra.kind,
                            value: &extra.value,
                        })
                        .collect();
                    let saved = match protection {
                        Some(protection) => secrets.request_fulfil_protected(
                            form.id,
                            &expected_fields,
                            &provided_refs,
                            &added_refs,
                            by,
                            protection,
                        ),
                        None => secrets.request_fulfil(
                            form.id,
                            &expected_fields,
                            &provided_refs,
                            &added_refs,
                            by,
                        ),
                    };
                    match saved {
                        Ok(fulfilment) => {
                            let items: Vec<String> = fulfilment
                                .items
                                .iter()
                                .map(|id| format!("{id:X}"))
                                .collect();
                            json!({
                                "status": "saved",
                                "request": format!("{:X}", form.id),
                                "items": items,
                                "reused": fulfilment.reused,
                                "protected": args.protected,
                            })
                        }
                        Err(_) => json!({
                            "status": "outcome_unknown",
                            "message": "Saving did not report success; it may have committed. Inspect secrets_request_show before any new entry; nothing was retried.",
                        }),
                    }
                }
            };
            return out.text(serde_json::to_string(&response)?);
        }
        let mut prep_note = None;
        if name == "message_list" {
            // This explicitly routed foreground operation owns a bounded
            // preparation step. The ordinary Faculty reader below still
            // selects only persisted host cover from a fresh observation.
            message_preparation::validate_list_arguments(selected.arguments.clone())?;
            let prepared = message_preparation::prepare(&owner.storage)?;
            if let Some(note) = prepared.note() {
                out.note(note.clone())?;
                prep_note = Some(note);
            }
        }
        let result = ToolBoundaryGate::run_watching_untrusted(
            self.tool_gate.as_ref(),
            workspace.id,
            name,
            out,
            move |tee| {
                let faculty = owner
                    .catalog
                    .registrations()
                    .into_iter()
                    .find(|faculty| faculty.tools().iter().any(|tool| tool.name == name))
                    .context("registered workspace tool has no native adapter")?;
                faculty.call(name, selected.arguments, tee)
            },
        );
        if let Some(note) = prep_note {
            result.context(note)
        } else {
            result
        }
    }
}

/// Only core-owned static classifications cross this boundary. Never format an
/// underlying error: archive paths, field labels and values may be in its cause.
fn local_import_failure(error: &anyhow::Error) -> Value {
    use faculties::secrets::onepassword::{ProtectedImportPublicationError, ProtectedImportRejection};
    if let Some(unknown) = error.downcast_ref::<ProtectedImportPublicationError>() {
        return json!({"status": "outcome_unknown", "receipt": format!("{:X}", unknown.receipt),
            "code": "publication_uncertain", "message": "Import may have committed. Keep this receipt; inspect metadata before explicitly verifying it. Nothing was retried."});
    }
    if let Some(rejection) = error.downcast_ref::<ProtectedImportRejection>() {
        let mut response = json!({"status": "not_saved", "stage": rejection.stage.as_str(), "code": rejection.code.as_str()});
        if let Some(code) = rejection.os_error_code.filter(|code| *code > 0) {
            response["os_error_code"] = json!(code);
        }
        return response;
    }
    json!({"status": "not_saved", "code": "import_rejected",
        "message": "The export or previous receipt could not be accepted; no import was published. Nothing was retried."})
}

fn register_tool(
    tools: &mut Vec<Tool>,
    schemas: &mut BTreeMap<&'static str, String>,
    tool: &Tool,
    schema: &str,
) -> Result<()> {
    if tool.name == LIST.name || schemas.contains_key(tool.name) {
        bail!("workspace MCP tool name collision: {}", tool.name);
    }
    schemas.insert(
        tool.name,
        wrapped_schema(schema).with_context(|| format!("wrap MCP tool {}", tool.name))?,
    );
    tools.push(Tool {
        name: tool.name,
        description: tool.description,
        input_schema: tool.input_schema,
    });
    Ok(())
}

fn wrapped_schema(source: &str) -> Result<String> {
    let mut schema: Value = serde_json::from_str(source)?;
    if schema["type"] != "object" {
        bail!("workspace wrapper requires an object input schema");
    }
    let properties = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .context("workspace wrapper requires explicit object properties")?;
    if properties.contains_key("workspace") {
        bail!("faculty input schema already declares the reserved workspace argument");
    }
    properties.insert("workspace".into(), json!({
        "type": "string",
        "pattern": "^[0-9A-F]{32}$",
        "description": "Exact workspace revision ID returned by list_workspaces. The current configured binding value is frozen for this call. Required on every call; never a label, prefix, path, key, or connection-global selection.",
    }));
    let required = schema
        .as_object_mut()
        .context("object schema")?
        .entry("required")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("schema required must be an array")?;
    if required.iter().any(|field| field == "workspace") {
        bail!("faculty input schema already requires reserved workspace argument");
    }
    required.push(json!("workspace"));
    Ok(serde_json::to_string(&schema)?)
}

struct SelectedArguments {
    workspace: Id,
    arguments: Bytes,
}

impl<'de> Deserialize<'de> for SelectedArguments {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Selection;
        impl<'de> Visitor<'de> for Selection {
            type Value = SelectedArguments;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("tool argument object with one exact workspace ID")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                use serde::de::Error;
                let mut seen = BTreeSet::new();
                let mut workspace = None;
                let mut arguments = String::from("{");
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(M::Error::custom(format!("duplicate argument {key:?}")));
                    }
                    if key == "workspace" {
                        let text = map.next_value::<String>()?;
                        let id = Id::from_hex(&text)
                            .filter(|id| format!("{id:X}") == text)
                            .ok_or_else(|| {
                                M::Error::custom(
                                    "workspace must be an exact ID returned by list_workspaces",
                                )
                            })?;
                        workspace = Some(id);
                    } else {
                        // Keep nested JSON verbatim, especially duplicate keys
                        // that the adapter must reject rather than normalize.
                        let value = map.next_value::<Box<RawValue>>()?;
                        if arguments.len() > 1 {
                            arguments.push(',');
                        }
                        arguments.push_str(&serde_json::to_string(&key).map_err(M::Error::custom)?);
                        arguments.push(':');
                        arguments.push_str(value.get());
                    }
                }
                arguments.push('}');
                Ok(SelectedArguments {
                    workspace: workspace.ok_or_else(|| M::Error::missing_field("workspace"))?,
                    arguments: Bytes::from(arguments.into_bytes()),
                })
            }
        }
        deserializer.deserialize_map(Selection)
    }
}

/// Read-only Secrets admission preflight before opening a local file picker or
/// plaintext prompt. Writes zero bytes to the pile; the native Secrets write
/// path rechecks admission again at its commit boundary.
///
/// Unprotected shared colony Secrets writes (`protected == false`) require a
/// local encryption key for X25519 envelope wrapping (zero Ed25519 signing).
/// A switched node has its retained encryption key and proceeds via ML-DSA-44;
/// a typed-only node without an encryption key refuses before prompting.
fn preflight_local_secrets_write(
    storage: &faculties::storage::Storage,
    protected: bool,
) -> Result<()> {
    use triblespace::core::repo::SnapshotSource;
    let handle = storage
        .collection_handle(faculties::secrets::DEFAULT_SCOPE_ID)?
        .context("workspace collection role \"secrets\" is unconfigured")?;
    storage.with_authored(|writer, runtime| {
        let key = writer.key();
        if !protected && !matches!(key, faculties::storage::NodeKey::Legacy(_)) {
            storage.check_envelope_key(key).context(
                "unprotected shared Secrets writes require a local encryption key; \
                 use protected local entry (`protected: true`) on a typed-only node",
            )?;
        }
        let node = key.id();
        match &node {
            faculties::storage::NodeId::Legacy(verifying) => {
                let reader = faculties::storage::AcquiringReader::new(
                    writer.store().snapshot()?,
                    runtime.clone(),
                );
                faculties::collection_names::open_workspace_write_in(&reader, *verifying, handle)?;
            }
            faculties::storage::NodeId::Keyed { .. } => {
                let snapshot = writer.store().snapshot()?;
                faculties::collection_names::open_workspace_write_as(&snapshot, &node, handle)?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;
