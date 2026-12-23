//! Server-side workspace-scoped MCP grants and catalog dispatch for hosted zooids.
//!
//! Each committed hosted run receives a fresh ephemeral bearer token stored in
//! a per-run private file (`<credential_dir>/<name>-<run:x>.mcp-token`).
//! Requests authenticated by that credential:
//! - never match the node-wide bearer or access delivery shortcuts,
//! - see only the flat standalone `faculties::mcp::catalog::Catalog` surface
//!   (no `ConfigMcp`, no `list_workspaces`, no desktop local prompts, no owner
//!   environment credentials),
//! - reject any caller-supplied `"workspace"` override,
//! - re-verify the active grant, signing identity, and full exact `Workspace`
//!   binding on every operation (including `tools/list`, notifications, `DELETE`,
//!   and host-input completion), failing closed immediately on withdrawal.

use crate::{
    config::NodeBinding,
    faculty_mcp,
    loaded_faculty::{self, LoadedFacultyRuntime},
    node_store::ConfigView,
    paths::ensure_private_dir,
    status::write_atomic,
    tool_gate::ToolBoundaryGate,
    workspace::Workspace,
};
use anyhow::{Context, Result, bail};
use faculties::spawn::declaration::{Access, allows_tool};
use faculties::{
    mcp::{
        self, Bytes, Faculty, Tool, catalog,
        http::{ScopedAuth, ScopedFaculty},
    },
    out::Out,
    storage::Storage,
};
use serde_json::Value;
use std::{
    cell::{Ref, RefCell},
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use triblespace::core::id::Id;
use zeroize::Zeroizing;

#[derive(Clone, Debug)]
struct GrantRecord {
    access: Access,
    run: Id,
    name: String,
    persona: Id,
    workspace: Workspace,
    token_hash: blake3::Hash,
    credential_path: PathBuf,
}

#[derive(Default)]
struct GrantState {
    placement_incomplete: bool,
    by_grant: HashMap<Id, GrantRecord>,
    by_token: HashMap<blake3::Hash, Id>,
    grants_by_run: HashMap<Id, Vec<Id>>,
}

/// Ephemeral per-run hosted MCP grant registry shared between placement and HTTP.
pub(super) struct HostedMcpAuthority {
    credential_dir: PathBuf,
    grants: Mutex<GrantState>,
    tool_gate: Option<ToolBoundaryGate>,
    tool_list_changes: Option<faculties::mcp::notifications::ToolListChanges>,
}

impl HostedMcpAuthority {
    pub(super) fn new(credential_dir: PathBuf) -> Self {
        Self {
            credential_dir,
            grants: Mutex::new(GrantState::default()),
            tool_gate: None,
            tool_list_changes: None,
        }
    }

    pub(super) fn with_tool_gate(mut self, tool_gate: ToolBoundaryGate) -> Self {
        self.tool_gate = Some(tool_gate);
        self
    }

    pub(super) fn with_tool_list_changes(
        mut self,
        changes: faculties::mcp::notifications::ToolListChanges,
    ) -> Self {
        self.tool_list_changes = Some(changes);
        self
    }

    pub(super) fn credential_dir(&self) -> &Path {
        &self.credential_dir
    }

    pub(super) fn credential_path(&self, name: &str, run: Id) -> PathBuf {
        self.credential_dir.join(format!("{name}-{run:x}.mcp-token"))
    }

    pub(super) fn server_credential_path(&self, name: &str, run: Id, server: &str) -> PathBuf {
        self.credential_dir
            .join(format!("{name}-{run:x}-{server}.mcp-token"))
    }

    fn provision_grant(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        grant: Id,
        access: Access,
        path: PathBuf,
        workspace: Workspace,
    ) -> Result<PathBuf> {
        ensure_private_dir(&self.credential_dir).with_context(|| {
            format!(
                "create hosted MCP credential directory {}",
                self.credential_dir.display()
            )
        })?;
        let mut raw = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut *raw).context("generate hosted MCP bearer credential")?;
        let token = Zeroizing::new(hex::encode(&*raw));
        let token_hash = blake3::hash(token.as_bytes());
        write_atomic(&path, token.as_bytes())
            .with_context(|| format!("write hosted MCP credential {}", path.display()))?;
        let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = state.by_grant.remove(&grant) {
            state.by_token.remove(&old.token_hash);
        }
        state.by_token.insert(token_hash, grant);
        state.by_grant.insert(
            grant,
            GrantRecord {
                access,
                run,
                name: name.to_owned(),
                persona,
                workspace,
                token_hash,
                credential_path: path.clone(),
            },
        );
        let run_grants = state.grants_by_run.entry(run).or_default();
        if !run_grants.contains(&grant) {
            run_grants.push(grant);
        }
        Ok(path)
    }

    /// Issue a fresh ephemeral per-run bearer credential bound to `workspace`
    /// and `persona` and publish it atomically (mode 0600) to `<name>-<run:x>.mcp-token`.
    /// Fails closed without registering a grant if directory/file setup fails.
    #[cfg(test)]
    pub(super) fn provision(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        workspace: Workspace,
    ) -> Result<PathBuf> {
        self.provision_scoped(
            name,
            persona,
            run,
            workspace,
            Access {
                writable: true,
                delegate: true,
            },
        )
    }

    pub(super) fn provision_scoped(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        workspace: Workspace,
        access: Access,
    ) -> Result<PathBuf> {
        let path = self.credential_path(name, run);
        self.provision_grant(name, persona, run, run, access, path, workspace)
    }

    /// Issue an additional named workspace-scoped bearer credential for the same
    /// running zooid (`<name>-<run:x>-<server>.mcp-token`), so one run can hold
    /// distinct named MCP connections per workspace (e.g. `"faculties"` for
    /// `private` and `"work"` for `work`) that all revoke atomically when `run` ends.
    #[cfg(test)]
    pub(super) fn provision_server(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        server: &str,
        workspace: Workspace,
    ) -> Result<(Id, PathBuf)> {
        self.provision_server_scoped(
            name,
            persona,
            run,
            server,
            workspace,
            Access {
                writable: true,
                delegate: true,
            },
        )
    }

    pub(super) fn provision_server_scoped(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        server: &str,
        workspace: Workspace,
        access: Access,
    ) -> Result<(Id, PathBuf)> {
        faculties::spawn::validate_mcp_server_name(server)?;
        let grant = *triblespace::core::id::genid();
        let path = self.server_credential_path(name, run, server);
        let path = self.provision_grant(name, persona, run, grant, access, path, workspace)?;
        Ok((grant, path))
    }

    fn clear_grant_side_effects(&self, grant: Id, credential_path: &Path) {
        if let Some(gate) = &self.tool_gate {
            gate.clear_subject(grant);
        }
        if let Some(changes) = &self.tool_list_changes {
            changes.revoke_scoped(grant);
        }
        let _ = fs::remove_file(credential_path);
    }

    /// Immediately withdraw every grant owned by `run` (both its primary grant
    /// and any additional workspace grants) and remove their credential files.
    /// Idempotent so every run fence (cancel, shutdown, exit, start failure, Drop)
    /// can revoke without waiting for reap or settlement.
    pub(super) fn revoke(&self, run: Id) {
        let removed: Vec<(Id, PathBuf)> = {
            let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            let mut grant_ids = state.grants_by_run.remove(&run).unwrap_or_default();
            if grant_ids.is_empty() && state.by_grant.contains_key(&run) {
                grant_ids.push(run);
            }
            let mut out = Vec::with_capacity(grant_ids.len());
            for grant in grant_ids {
                if let Some(record) = state.by_grant.remove(&grant) {
                    state.by_token.remove(&record.token_hash);
                    out.push((grant, record.credential_path));
                }
            }
            out
        };
        for (grant, path) in removed {
            self.clear_grant_side_effects(grant, &path);
        }
    }

    /// Withdraw one specific workspace grant without touching sibling grants
    /// held by the same run.
    #[allow(dead_code)]
    pub(super) fn revoke_grant(&self, grant: Id) {
        let removed = {
            let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            let record = state.by_grant.remove(&grant);
            if let Some(record) = &record {
                state.by_token.remove(&record.token_hash);
                if let Some(list) = state.grants_by_run.get_mut(&record.run) {
                    list.retain(|id| *id != grant);
                    if list.is_empty() {
                        state.grants_by_run.remove(&record.run);
                    }
                }
            }
            record
        };
        if let Some(record) = removed {
            self.clear_grant_side_effects(grant, &record.credential_path);
        }
    }

    /// Withdraw every active hosted grant and remove its credential file.
    pub(super) fn revoke_all(&self) {
        let (grants, paths): (Vec<Id>, Vec<PathBuf>) = {
            let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            state.by_token.clear();
            state.grants_by_run.clear();
            state
                .by_grant
                .drain()
                .map(|(grant, record)| (grant, record.credential_path))
                .unzip()
        };
        if let Some(gate) = &self.tool_gate {
            gate.close();
        }
        if let Some(changes) = &self.tool_list_changes {
            for grant in grants {
                changes.revoke_scoped(grant);
            }
        }
        for path in paths {
            let _ = fs::remove_file(path);
        }
    }

    /// Remove leftover primary and extra-server credential files from a run
    /// owned by a previous process.
    pub(super) fn cleanup_stale_credential(&self, name: &str, run: Id) {
        let _ = fs::remove_file(self.credential_path(name, run));
        let prefix = format!("{name}-{run:x}-");
        if let Ok(entries) = fs::read_dir(&self.credential_dir) {
            for entry in entries.flatten() {
                if let Some(file_name) = entry.file_name().to_str()
                    && file_name.starts_with(&prefix)
                    && file_name.ends_with(".mcp-token")
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    pub(super) fn grant_for(&self, grant: Id) -> Option<(String, Workspace)> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state
            .by_grant
            .get(&grant)
            .map(|record| (record.name.clone(), record.workspace.clone()))
    }

    #[allow(dead_code)]
    pub(super) fn grants_for_run(&self, run: Id) -> Vec<(Id, Workspace)> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state
            .grants_by_run
            .get(&run)
            .into_iter()
            .flatten()
            .filter_map(|grant| {
                state
                    .by_grant
                    .get(grant)
                    .map(|record| (*grant, record.workspace.clone()))
            })
            .collect()
    }

    pub(super) fn identity_for(&self, grant: Id) -> Option<(String, Id)> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state
            .by_grant
            .get(&grant)
            .map(|record| (record.name.clone(), record.persona))
    }

    pub(super) fn workspace_for(&self, grant: Id) -> Option<Workspace> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state
            .by_grant
            .get(&grant)
            .map(|record| record.workspace.clone())
    }

    pub(super) fn set_incomplete(&self, incomplete: bool) {
        self.grants.lock().unwrap_or_else(|e| e.into_inner()).placement_incomplete = incomplete;
    }

    fn scope(&self, grant: Id) -> Result<(Id, Id, Access)> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        if state.placement_incomplete {
            bail!("run authority unavailable while placement is incomplete");
        }
        let record = state
            .by_grant
            .get(&grant)
            .context("hosted MCP grant is withdrawn")?;
        Ok((record.persona, record.run, record.access))
    }

    pub(super) fn is_active(&self, grant: Id) -> bool {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state.by_grant.contains_key(&grant)
    }
}

impl ScopedAuth for HostedMcpAuthority {
    fn authenticate(&self, bearer: &str) -> Option<Id> {
        if !(32..=1024).contains(&bearer.len())
            || !bearer
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
        {
            return None;
        }
        let hash = blake3::hash(bearer.as_bytes());
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state.by_token.get(&hash).copied()
    }
}

/// Static schema facade mirroring standalone `faculties::mcp::catalog::Catalog`.
/// Never opens storage and refuses direct tool execution so every call must pass
/// through `HostedDispatch::call(grant, ...)`.
struct SchemaOnlyCatalog {
    tools: Vec<Tool>,
    schemas: BTreeMap<&'static str, String>,
    required_roles: BTreeMap<&'static str, &'static [Id]>,
}

impl SchemaOnlyCatalog {
    fn new() -> Self {
        let path = PathBuf::new();
        let catalog = catalog::Catalog::with_storage(
            catalog::Config::new(&path),
            Storage::shared(path, None).with_collections(BTreeMap::new()),
        );
        let mut tools = Vec::new();
        let mut schemas = BTreeMap::new();
        let mut required_roles = BTreeMap::new();
        for faculty in catalog.registrations() {
            let roles = faculty.required_roles();
            for tool in faculty.tools() {
                tools.push(Tool {
                    name: tool.name,
                    description: tool.description,
                    input_schema: tool.input_schema,
                });
                schemas.insert(tool.name, faculty.input_schema(tool).to_owned());
                required_roles.insert(tool.name, roles);
            }
        }
        Self {
            tools,
            schemas,
            required_roles,
        }
    }

    fn required_roles(&self, name: &str) -> &'static [Id] {
        self.required_roles.get(name).copied().unwrap_or(&[])
    }
}

impl Faculty for SchemaOnlyCatalog {
    fn tools(&self) -> &[Tool] {
        &self.tools
    }

    fn input_schema<'a>(&'a self, tool: &'a Tool) -> &'a str {
        self.schemas
            .get(tool.name)
            .map(String::as_str)
            .unwrap_or(tool.input_schema)
    }

    fn call(&self, name: &str, _arguments: Bytes, _out: &mut Out<'_>) -> Result<()> {
        bail!("schema-only hosted catalog cannot directly execute {name:?}")
    }
}

struct HostedOwner {
    binding: Workspace,
    catalog: catalog::Catalog,
    storage: Storage,
}

/// Server-side scoped faculty dispatcher for hosted zooid sessions.
/// Shares the owner's single `Storage` without ever calling `catalog.close()`.
pub(super) struct HostedDispatch {
    node: NodeBinding,
    storage: Storage,
    authority: Arc<HostedMcpAuthority>,
    config: Box<dyn Fn() -> Result<ConfigView>>,
    schema: SchemaOnlyCatalog,
    owners: RefCell<BTreeMap<Id, HostedOwner>>,
    tool_gate: Option<ToolBoundaryGate>,
    loaded_faculty: Option<Arc<dyn LoadedFacultyRuntime>>,
}

impl HostedDispatch {
    pub(super) fn new(
        node: NodeBinding,
        storage: Storage,
        authority: Arc<HostedMcpAuthority>,
        config: impl Fn() -> Result<ConfigView> + 'static,
    ) -> Self {
        Self {
            node,
            storage,
            authority,
            config: Box::new(config),
            schema: SchemaOnlyCatalog::new(),
            owners: RefCell::new(BTreeMap::new()),
            tool_gate: None,
            loaded_faculty: None,
        }
    }

    pub(super) fn with_tool_gate(mut self, tool_gate: ToolBoundaryGate) -> Self {
        self.tool_gate = Some(tool_gate);
        self
    }

    pub(super) fn with_loaded_faculty_runtime(
        mut self,
        runtime: Arc<dyn LoadedFacultyRuntime>,
    ) -> Self {
        self.loaded_faculty = Some(runtime);
        self
    }

    fn subject_label(&self, grant: Id, workspace: &Workspace) -> String {
        match self.authority.grant_for(grant) {
            Some((name, _)) if !name.is_empty() => format!("{name} ({})", workspace.label),
            _ => workspace.label.clone(),
        }
    }

    /// The node identity the grant's storage is pinned to: the legacy key,
    /// or a switched node's typed key with its retained placement name.
    fn verify_signer(&self) -> Result<faculties::storage::NodeId> {
        let writer = crate::node_keys::NodeWriter::load(&self.node.key)
            .context("load hosted MCP workspace signing identity")?;
        if writer.place().to_bytes() != self.node.signer {
            bail!("workspace signing identity changed; hosted MCP grant refused");
        }
        Ok(writer.id())
    }

    fn verify_grant(&self, grant: Id) -> Result<(Workspace, faculties::storage::NodeId)> {
        let Some(expected) = self.authority.workspace_for(grant) else {
            self.owners.borrow_mut().remove(&grant);
            bail!("hosted MCP grant is withdrawn");
        };
        self.authority.scope(grant)?;
        let signer = self.verify_signer()?;
        let view = (self.config)().map_err(|_| {
            anyhow::anyhow!("node configuration is unavailable; hosted MCP grant refused")
        })?;
        let current = view
            .workspace(expected.id)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        if current.as_ref() != Some(&expected) {
            self.owners.borrow_mut().remove(&grant);
            bail!(
                "hosted MCP workspace {:X} changed or was removed; grant refused",
                expected.id
            );
        }
        Ok((expected, signer))
    }

    fn reject_workspace_override(arguments: &Bytes) -> Result<()> {
        let value: Value = serde_json::from_slice(arguments.as_ref())
            .map_err(|_| mcp::invalid_arguments("tool arguments must be a JSON object"))?;
        let Some(map) = value.as_object() else {
            return Err(mcp::invalid_arguments("tool arguments must be a JSON object"));
        };
        if map.contains_key("workspace") {
            return Err(mcp::invalid_arguments(
                "hosted MCP session is pinned to its granted workspace; caller-supplied workspace argument is rejected",
            ));
        }
        Ok(())
    }

    /// Validate hosted MCP arguments (no workspace override, and actor-bound
    /// write fields match the authenticated run's typed persona `Id`) and pin
    /// Relations-resolved selectors to the canonical lowercase 32-hex `Id` so
    /// boundary approval hashing and downstream execution share identical bytes.
    fn prepare_hosted_arguments(
        &self,
        grant: Id,
        workspace: &Workspace,
        signer: faculties::storage::NodeId,
        name: &str,
        arguments: Bytes,
    ) -> Result<Bytes> {
        let value: Value = serde_json::from_slice(arguments.as_ref())
            .map_err(|_| mcp::invalid_arguments("tool arguments must be a JSON object"))?;
        let Value::Object(mut map) = value else {
            return Err(mcp::invalid_arguments("tool arguments must be a JSON object"));
        };
        if map.contains_key("workspace") {
            return Err(mcp::invalid_arguments(
                "hosted MCP session is pinned to its granted workspace; caller-supplied workspace argument is rejected",
            ));
        }
        let Some(binding) = catalog::caller_persona_binding(name, &map) else {
            return Ok(arguments);
        };
        let field = binding.field();
        let Some(raw) = map.get(field) else {
            return Ok(arguments);
        };
        if raw.is_null() {
            return Ok(arguments);
        }
        let Some(supplied) = raw.as_str() else {
            return Err(mcp::invalid_arguments(format!(
                "hosted MCP {name}.{field} must be a string"
            )));
        };
        let trimmed = supplied.trim();
        if trimmed.is_empty() {
            return Err(mcp::invalid_arguments(format!(
                "hosted MCP {name}.{field} must not be empty"
            )));
        }
        let Some((grant_name, grant_persona)) = self.authority.identity_for(grant) else {
            bail!("hosted MCP grant is withdrawn");
        };
        let canonical_hex = format!("{grant_persona:x}");
        let pinned_value = match binding {
            catalog::CallerPersonaBinding::RelationsId(_) => {
                if let Some(parsed_id) = Id::from_hex(trimmed) {
                    if parsed_id != grant_persona {
                        return Err(mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} cannot act as {trimmed:?}"
                        )));
                    }
                    if supplied == canonical_hex {
                        return Ok(arguments);
                    }
                    canonical_hex
                } else {
                    if !workspace
                        .routes
                        .contains_key(&faculties::schemas::relations::DEFAULT_SCOPE_ID)
                    {
                        return Err(mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             cannot verify label {trimmed:?} for {name}.{field} in workspace {:?} \
                             without a Relations route (pass exact id {canonical_hex})",
                            workspace.label
                        )));
                    }
                    let owner = self.owner_for(grant, workspace, signer)?;
                    let resolved = faculties::relations::operations::resolve_writer(
                        &owner.storage,
                        trimmed,
                    )
                    .map_err(|error| {
                        mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} selector {trimmed:?} could not be verified: {error:#}"
                        ))
                    })?;
                    if resolved != grant_persona {
                        return Err(mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} resolved {trimmed:?} to {resolved:x}, refusing \
                             cross-persona action"
                        )));
                    }
                    canonical_hex
                }
            }
            catalog::CallerPersonaBinding::LiteralName(_) => {
                if trimmed == grant_name {
                    if supplied == grant_name {
                        return Ok(arguments);
                    }
                    grant_name
                } else if let Some(parsed_id) = Id::from_hex(trimmed) {
                    if parsed_id != grant_persona {
                        return Err(mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} cannot act as {trimmed:?}"
                        )));
                    }
                    grant_name
                } else {
                    if !workspace
                        .routes
                        .contains_key(&faculties::schemas::relations::DEFAULT_SCOPE_ID)
                    {
                        return Err(mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} cannot act as {trimmed:?}"
                        )));
                    }
                    let owner = self.owner_for(grant, workspace, signer)?;
                    let resolved = faculties::relations::operations::resolve_writer(
                        &owner.storage,
                        trimmed,
                    )
                    .map_err(|error| {
                        mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} selector {trimmed:?} could not be verified: {error:#}"
                        ))
                    })?;
                    if resolved != grant_persona {
                        return Err(mcp::invalid_arguments(format!(
                            "hosted MCP session is bound to {grant_name} ({canonical_hex}); \
                             {name}.{field} resolved {trimmed:?} to {resolved:x}, refusing \
                             cross-persona action"
                        )));
                    }
                    grant_name
                }
            }
        };
        map.insert(field.to_owned(), Value::String(pinned_value));
        let encoded = serde_json::to_vec(&Value::Object(map))
            .context("encode pinned hosted MCP arguments")?;
        Ok(Bytes::from(encoded))
    }

    fn workspace_allows_tool(&self, workspace: &Workspace, name: &str) -> bool {
        self.schema
            .required_roles(name)
            .iter()
            .all(|role| workspace.routes.contains_key(role))
    }

    fn owner_for(
        &self,
        grant: Id,
        workspace: &Workspace,
        signer: faculties::storage::NodeId,
    ) -> Result<Ref<'_, HostedOwner>> {
        let mut owners = self.owners.borrow_mut();
        owners.retain(|id, owner| {
            self.authority.is_active(*id) && (*id != grant || owner.binding == *workspace)
        });
        if let std::collections::btree_map::Entry::Vacant(entry) = owners.entry(grant) {
            // Pin the exact resolved workspace and signer; deliberately attach
            // NO protected_access desktop unlock prompt and NO owner env creds.
            let storage = self.storage.clone().with_workspace(
                faculties::workspace::Workspace {
                    id: workspace.id,
                    anchor: workspace.anchor,
                    label: workspace.label.clone(),
                    routes: workspace.routes.clone(),
                },
                signer,
            );
            let (persona, run, access) = self.authority.scope(grant)?;
            let storage = storage.with_run_scope(persona, run, access.writable);
            let mut config = catalog::Config::new(&self.node.pile);
            config.key = Some(self.node.key.clone());
            let catalog = catalog::Catalog::with_storage(config, storage.clone());
            entry.insert(HostedOwner {
                binding: workspace.clone(),
                catalog,
                storage,
            });
        }
        drop(owners);
        Ok(Ref::map(self.owners.borrow(), |owners| &owners[&grant]))
    }
}

impl ScopedFaculty for HostedDispatch {
    fn catalog(&self) -> &dyn Faculty {
        &self.schema
    }

    fn check(&self, grant: Id) -> Result<()> {
        self.verify_grant(grant).map(|_| ())
    }

    fn notification_scope(&self, grant: Id) -> Option<Id> {
        self.authority.workspace_for(grant).map(|ws| ws.id)
    }

    fn tool_filter(&self, grant: Id) -> Result<Option<Box<dyn Fn(&str) -> bool + '_>>> {
        let (workspace, _) = self.verify_grant(grant)?;
        let (_, _, access) = self.authority.scope(grant)?;
        Ok(Some(Box::new(move |name: &str| {
            allows_tool(access.writable, access.delegate, name)
                && self.workspace_allows_tool(&workspace, name)
        })))
    }

    fn dynamic_tools(&self, grant: Id) -> Result<Vec<mcp::DynamicTool>> {
        let Some(_) = &self.loaded_faculty else {
            return Ok(Vec::new());
        };
        let (workspace, signer) = self.verify_grant(grant)?;
        if !workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID) {
            return Ok(Vec::new());
        }
        let storage = {
            let owner = self.owner_for(grant, &workspace, signer)?;
            owner.storage.clone()
        };
        let active = loaded_faculty::active_workspace_tools(&storage)?;
        let mut tools = Vec::new();
        let (_, _, access) = self.authority.scope(grant)?;
        for (name, revision) in active {
            if !revision.write_roles.is_empty() && (!access.writable || !access.delegate) {
                continue;
            }
            if name == "list_workspaces"
                || name.starts_with("config_")
                || name == "secrets_enter_local"
                || name == "secrets_fulfil_request_local"
                || name == "secrets_import_1password_local"
                || faculty_mcp::is_reserved_faculty_tool(&name)
            {
                bail!(
                    "loaded hosted workspace faculty tool {name:?} collides with reserved host tool"
                );
            }
            if self.schema.schemas.contains_key(name.as_str()) {
                continue;
            }
            tools.push(mcp::DynamicTool {
                name,
                description: revision.description,
                input_schema: revision.input_schema,
            });
        }
        Ok(tools)
    }

    fn prepare_host_input(
        &self,
        grant: Id,
        name: &str,
        arguments: Bytes,
    ) -> Result<Option<mcp::HostInput<'_>>> {
        Self::reject_workspace_override(&arguments)?;
        if name != "habit_add" {
            return Ok(None);
        }
        let (_, _, access) = self.authority.scope(grant)?;
        if !allows_tool(access.writable, access.delegate, name) {
            bail!("run lacks permission for {name}")
        }
        let Some(add) = faculties::habits::mcp::ScriptPath::from_arguments(arguments.clone())? else {
            return Ok(None);
        };
        let (workspace, _) = self.verify_grant(grant)?;
        if let Some(gate) = &self.tool_gate {
            let label = self.subject_label(grant, &workspace);
            gate.check_boundary(grant, &label, name, arguments.as_ref())?;
        }
        if !workspace
            .routes
            .contains_key(&faculties::schemas::habit::DEFAULT_SCOPE_ID)
        {
            return Err(mcp::invalid_arguments(
                "workspace collection role habit is unconfigured",
            ));
        }
        Ok(Some(mcp::HostInput {
            path: add.path().to_owned(),
            finish: Box::new(move |bytes, out| {
                let (current, signer) = self.verify_grant(grant)?;
                if current != workspace {
                    bail!("hosted workspace changed while awaiting host input; Habit was not added");
                }
                let owner = self.owner_for(grant, &current, signer)?;
                let habits = faculties::habits::Habits::with_storage(owner.storage.clone());
                add.publish(&habits, bytes, out)
            }),
        }))
    }

    fn prepare_pending(
        &self,
        grant: Id,
        name: &str,
        arguments: Bytes,
    ) -> Result<Option<mcp::PendingWork<'_>>> {
        let Some(gate) = &self.tool_gate else {
            return Ok(None);
        };
        let (workspace, signer) = self.verify_grant(grant)?;
        let arguments = self.prepare_hosted_arguments(grant, &workspace, signer, name, arguments)?;
        let label = self.subject_label(grant, &workspace);
        let Some(pause) = gate.prepare_boundary(grant, &label, name, arguments.as_ref())? else {
            return Ok(None);
        };
        let tool_name = name.to_owned();
        Ok(Some(mcp::PendingWork {
            wait: Box::new(move |cancelled| pause.wait(cancelled)),
            finish: Box::new(move |out| self.call(grant, &tool_name, arguments, out)),
        }))
    }

    fn call(&self, grant: Id, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        let (workspace, signer) = self.verify_grant(grant)?;
        let arguments =
            self.prepare_hosted_arguments(grant, &workspace, signer.clone(), name, arguments)?;
        if let Some(gate) = &self.tool_gate {
            let label = self.subject_label(grant, &workspace);
            gate.check_boundary(grant, &label, name, arguments.as_ref())?;
        }
        let (_, _, access) = self.authority.scope(grant)?;
        if let Some(runtime) = &self.loaded_faculty
            && workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID)
        {
            let workspace_storage = {
                let owner = self.owner_for(grant, &workspace, signer.clone())?;
                owner.storage.clone()
            };
            let active = loaded_faculty::active_workspace_tools(&workspace_storage)?;
            if let Some(revision) = active.get(name) {
                // A guest can emit arbitrary facts, including declarations
                // in a unified workspace. Only a delegator can use that API.
                if !revision.write_roles.is_empty() && (!access.writable || !access.delegate) {
                    bail!("run lacks permission for loaded writer {name}");
                }
                let scoped_host = loaded_faculty::prepare_scoped_host(
                    workspace.id,
                    &workspace_storage,
                    revision,
                )?;
                let handler = runtime.load(revision, &workspace_storage)?;
                return handler.invoke(&scoped_host, arguments, out);
            }
        }
        if !allows_tool(access.writable, access.delegate, name) {
            bail!("run lacks permission for {name}");
        }
        if !self.workspace_allows_tool(&workspace, name) {
            return Err(mcp::invalid_arguments(format!(
                "tool {name:?} is not available in hosted workspace {:?}",
                workspace.label
            )));
        }
        let owner = self.owner_for(grant, &workspace, signer)?;
        let faculty = owner
            .catalog
            .registrations()
            .into_iter()
            .find(|faculty| faculty.tools().iter().any(|tool| tool.name == name))
            .with_context(|| format!("unknown hosted MCP tool {name:?}"))?;
        let watch_output = self
            .tool_gate
            .as_ref()
            .is_some_and(|gate| gate.has_watcher())
            && crate::tool_gate::is_untrusted_content_tool(name);
        if watch_output {
            let mut captured = String::new();
            let call_res = {
                let mut emit = |part: faculties::out::Part| -> Result<()> {
                    if let faculties::out::Part::Text { text } = &part {
                        let remaining = crate::tool_gate::MAX_UNTRUSTED_INSPECT_BYTES
                            .saturating_sub(captured.len());
                        if remaining > 0 {
                            if text.len() <= remaining {
                                captured.push_str(text);
                            } else {
                                let mut end = remaining;
                                while end > 0 && !text.is_char_boundary(end) {
                                    end -= 1;
                                }
                                captured.push_str(&text[..end]);
                            }
                        }
                    }
                    out.emit(part)
                };
                let mut tee = Out::new(&mut emit);
                faculty.call(name, arguments, &mut tee)
            };
            drop(owner);
            if call_res.is_ok() {
                if let Some(gate) = &self.tool_gate {
                    gate.inspect_untrusted_output(grant, name, &captured);
                }
            }
            call_res
        } else {
            faculty.call(name, arguments, out)
        }
    }
}

#[cfg(test)]
mod tests;
