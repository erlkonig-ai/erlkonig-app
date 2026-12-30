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
        http::{ScopedAuth, ScopedFaculty, ScopedGrantError},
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
    provider: Option<String>,
    workspace: Arc<Workspace>,
    token_hash: blake3::Hash,
    credential_path: PathBuf,
}

#[derive(Clone, Debug)]
struct ImmuneReviewRecord {
    hold_id: Id,
    forbidden_subject: Id,
    reviewer_label: String,
    token_hash: blake3::Hash,
    credential_path: PathBuf,
}

#[derive(Default)]
struct GrantState {
    placement_incomplete: bool,
    by_grant: HashMap<Id, GrantRecord>,
    by_review_grant: HashMap<Id, ImmuneReviewRecord>,
    by_token: HashMap<blake3::Hash, Id>,
    grants_by_run: HashMap<Id, Vec<Id>>,
    review_grants_by_hold: HashMap<Id, Vec<Id>>,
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

    pub(super) fn immune_review_credential_path(&self, hold_id: Id) -> PathBuf {
        self.credential_dir
            .join(format!("immune-review-{hold_id:x}.mcp-token"))
    }

    #[allow(clippy::too_many_arguments)]
    fn provision_grant(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        grant: Id,
        access: Access,
        provider: Option<String>,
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
                provider,
                workspace: Arc::new(workspace),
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

    #[cfg(test)]
    pub(super) fn provision_scoped(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        workspace: Workspace,
        access: Access,
    ) -> Result<PathBuf> {
        self.provision_scoped_with_provider(name, persona, run, None, workspace, access)
    }

    pub(super) fn provision_scoped_with_provider(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        provider: Option<&str>,
        workspace: Workspace,
        access: Access,
    ) -> Result<PathBuf> {
        let path = self.credential_path(name, run);
        self.provision_grant(
            name,
            persona,
            run,
            run,
            access,
            provider.map(str::to_owned),
            path,
            workspace,
        )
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

    #[cfg(test)]
    pub(super) fn provision_server_scoped(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        server: &str,
        workspace: Workspace,
        access: Access,
    ) -> Result<(Id, PathBuf)> {
        self.provision_server_scoped_with_provider(
            name, persona, run, None, server, workspace, access,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn provision_server_scoped_with_provider(
        &self,
        name: &str,
        persona: Id,
        run: Id,
        provider: Option<&str>,
        server: &str,
        workspace: Workspace,
        access: Access,
    ) -> Result<(Id, PathBuf)> {
        faculties::spawn::validate_mcp_server_name(server)?;
        let grant = *triblespace::core::id::genid();
        let path = self.server_credential_path(name, run, server);
        let path = self.provision_grant(
            name,
            persona,
            run,
            grant,
            access,
            provider.map(str::to_owned),
            path,
            workspace,
        )?;
        Ok((grant, path))
    }

    /// Issue a fresh ephemeral single-hold Tier-2 immune review bearer token
    /// (`immune-review-<hold_id:x>.mcp-token`, mode 0600) exposing ONLY
    /// `immune_status` (scoped to `hold_id`) and `immune_decide` (pinned to
    /// `hold_id`). Never grants workspace, `ConfigMcp`, or `immune_lift_quarantine`
    /// access.
    pub(super) fn provision_immune_review(
        &self,
        hold_id: Id,
        forbidden_subject: Id,
        reviewer_label: &str,
    ) -> Result<(Id, PathBuf)> {
        ensure_private_dir(&self.credential_dir).with_context(|| {
            format!(
                "create hosted MCP credential directory {}",
                self.credential_dir.display()
            )
        })?;
        let grant = *triblespace::core::id::genid();
        let path = self.immune_review_credential_path(hold_id);
        let mut raw = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut *raw).context("generate immune review bearer credential")?;
        let token = Zeroizing::new(hex::encode(&*raw));
        let token_hash = blake3::hash(token.as_bytes());
        write_atomic(&path, token.as_bytes())
            .with_context(|| format!("write immune review credential {}", path.display()))?;
        let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state.by_token.insert(token_hash, grant);
        state.by_review_grant.insert(
            grant,
            ImmuneReviewRecord {
                hold_id,
                forbidden_subject,
                reviewer_label: reviewer_label.to_owned(),
                token_hash,
                credential_path: path.clone(),
            },
        );
        state
            .review_grants_by_hold
            .entry(hold_id)
            .or_default()
            .push(grant);
        Ok((grant, path))
    }

    /// Immediately withdraw one single-hold immune review grant and unlink its
    /// credential file without touching the paused subject's gate state.
    pub(super) fn revoke_immune_review_grant(&self, grant: Id) {
        let removed = {
            let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            let record = state.by_review_grant.remove(&grant);
            if let Some(record) = &record {
                state.by_token.remove(&record.token_hash);
                if let Some(list) = state.review_grants_by_hold.get_mut(&record.hold_id) {
                    list.retain(|id| *id != grant);
                    if list.is_empty() {
                        state.review_grants_by_hold.remove(&record.hold_id);
                    }
                }
            }
            record
        };
        if let Some(record) = removed {
            if let Some(changes) = &self.tool_list_changes {
                changes.revoke_scoped(grant);
            }
            let _ = fs::remove_file(record.credential_path);
        }
    }

    /// Immediately withdraw every single-hold immune review grant bound to
    /// `hold_id` and unlink their credential files (idempotent).
    pub(super) fn revoke_immune_review_for_hold(&self, hold_id: Id) {
        let removed: Vec<(Id, PathBuf)> = {
            let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            let grant_ids = state
                .review_grants_by_hold
                .remove(&hold_id)
                .unwrap_or_default();
            let mut out = Vec::with_capacity(grant_ids.len());
            for grant in grant_ids {
                if let Some(record) = state.by_review_grant.remove(&grant) {
                    state.by_token.remove(&record.token_hash);
                    out.push((grant, record.credential_path));
                }
            }
            out
        };
        for (grant, path) in removed {
            if let Some(changes) = &self.tool_list_changes {
                changes.revoke_scoped(grant);
            }
            let _ = fs::remove_file(path);
        }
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
        let (mut grants, mut paths): (Vec<Id>, Vec<PathBuf>) = {
            let mut state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            state.by_token.clear();
            state.grants_by_run.clear();
            state.review_grants_by_hold.clear();
            let (mut grants, mut paths): (Vec<Id>, Vec<PathBuf>) = state
                .by_grant
                .drain()
                .map(|(grant, record)| (grant, record.credential_path))
                .unzip();
            for (grant, record) in state.by_review_grant.drain() {
                grants.push(grant);
                paths.push(record.credential_path);
            }
            (grants, paths)
        };
        if let Some(gate) = &self.tool_gate {
            gate.close();
        }
        if let Some(changes) = &self.tool_list_changes {
            for grant in grants.drain(..) {
                changes.revoke_scoped(grant);
            }
        }
        for path in paths.drain(..) {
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

    #[allow(dead_code)]
    pub(super) fn grants_for_run(&self, run: Id) -> Vec<(Id, Arc<Workspace>)> {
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

    pub(super) fn provider_for(&self, grant: Id) -> Option<String> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state
            .by_grant
            .get(&grant)
            .and_then(|record| record.provider.clone())
    }

    pub(super) fn immune_review_for(&self, grant: Id) -> Option<(Id, Id, String)> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state.by_review_grant.get(&grant).map(|record| {
            (
                record.hold_id,
                record.forbidden_subject,
                record.reviewer_label.clone(),
            )
        })
    }

    pub(super) fn workspace_for(&self, grant: Id) -> Option<Arc<Workspace>> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        state
            .by_grant
            .get(&grant)
            .map(|record| record.workspace.clone())
    }

    pub(super) fn set_incomplete(&self, incomplete: bool) {
        self.grants.lock().unwrap_or_else(|e| e.into_inner()).placement_incomplete = incomplete;
    }

    fn scope(&self, grant: Id) -> std::result::Result<(Id, Id, Access), ScopedGrantError> {
        let state = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = state.by_grant.get(&grant) else {
            return Err(ScopedGrantError::Denied("grant_withdrawn"));
        };
        if state.placement_incomplete {
            return Err(ScopedGrantError::Unavailable("placement_incomplete"));
        }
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

    /// Exclusions apply to both discovery and fallback after withdrawal.
    pub(super) fn with_excluded_builtin_tools<'a>(
        mut self,
        excluded: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let excluded: std::collections::BTreeSet<_> = excluded.into_iter().collect();
        self.schema.tools.retain(|tool| !excluded.contains(tool.name));
        self.schema.schemas.retain(|name, _| !excluded.contains(*name));
        self.schema.required_roles.retain(|name, _| !excluded.contains(*name));
        self
    }

    fn subject_label(&self, grant: Id, workspace: &Workspace) -> String {
        match self.authority.identity_for(grant) {
            Some((name, _)) if !name.is_empty() => format!("{name} ({})", workspace.label),
            _ => workspace.label.clone(),
        }
    }

    /// The node identity the grant's storage is pinned to: the legacy key,
    /// or a switched node's typed key with its retained placement name.
    fn verify_signer(&self) -> std::result::Result<faculties::storage::NodeId, ScopedGrantError> {
        let writer = crate::node_keys::NodeWriter::load(&self.node.key)
            .map_err(|_| ScopedGrantError::Unavailable("signer_load_failed"))?;
        if writer.place().to_bytes() != self.node.signer {
            return Err(ScopedGrantError::Denied("signer_changed"));
        }
        Ok(writer.id())
    }

    fn verify_grant(
        &self,
        grant: Id,
    ) -> std::result::Result<(Arc<Workspace>, faculties::storage::NodeId, Access), ScopedGrantError> {
        let Some(expected) = self.authority.workspace_for(grant) else {
            self.owners.borrow_mut().remove(&grant);
            return Err(ScopedGrantError::Denied("grant_withdrawn"));
        };
        let (_, _, access) = self.authority.scope(grant)?;
        let signer = self.verify_signer()?;
        let view = (self.config)()
            .map_err(|_| ScopedGrantError::Unavailable("config_unavailable"))?;
        let current = view
            .facts()
            .and_then(|facts| expected.matches_revision(&facts))
            .map_err(|_| ScopedGrantError::Unavailable("workspace_read_failed"))?;
        if !current {
            self.owners.borrow_mut().remove(&grant);
            return Err(ScopedGrantError::Denied("workspace_binding_changed"));
        }
        Ok((expected, signer, access))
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
        workspace: &Arc<Workspace>,
        signer: faculties::storage::NodeId,
        access: Access,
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
        // A non-delegating writer may end its own placement. The actor
        // is independently pinned below, and neither field grants authority
        // over another zooid, even one this persona previously started.
        if name == "zooid_despawn" && !access.delegate {
            let (own, _) = self.authority.identity_for(grant)
                .context("hosted MCP grant is withdrawn")?;
            if !access.writable || map.get("name").and_then(Value::as_str) != Some(own.as_str()) {
                return Err(mcp::invalid_arguments("this run may only despawn itself"));
            }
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
        workspace: &Arc<Workspace>,
        signer: faculties::storage::NodeId,
    ) -> Result<Ref<'_, HostedOwner>> {
        let mut owners = self.owners.borrow_mut();
        owners.retain(|id, owner| {
            self.authority.is_active(*id)
                && (*id != grant || owner.storage.selected_workspace() == Some(workspace.as_ref()))
        });
        if let std::collections::btree_map::Entry::Vacant(entry) = owners.entry(grant) {
            // Pin the exact resolved workspace and signer; deliberately attach
            // NO protected_access desktop unlock prompt and NO owner env creds.
            let storage = self.storage.clone().with_workspace(workspace.clone(), signer);
            let (persona, run, access) = self.authority.scope(grant)?;
            let storage = storage.with_run_scope(persona, run, access.writable);
            let mut config = catalog::Config::new(&self.node.pile);
            config.key = Some(self.node.key.clone());
            let catalog = catalog::Catalog::with_storage(config, storage.clone());
            entry.insert(HostedOwner {
                catalog,
                storage,
            });
        }
        drop(owners);
        Ok(Ref::map(self.owners.borrow(), |owners| &owners[&grant]))
    }
}

// Only hosted dispatch has the authenticated name needed to constrain
// the target in prepare_hosted_arguments. Do not widen guest capabilities.
fn allows_hosted_builtin(access: Access, name: &str) -> bool {
    allows_tool(access.writable, access.delegate, name)
        || (access.writable && name == "zooid_despawn")
}

fn is_reserved_hosted_tool(name: &str) -> bool {
    name == "list_workspaces"
        || name.starts_with("config_")
        || name.starts_with("immune_")
        || name == "secrets_enter_local"
        || name == "secrets_fulfil_request_local"
        || name == "secrets_import_1password_local"
        || faculty_mcp::is_reserved_faculty_tool(name)
        || crate::code_analyze::is_reserved_code_tool(name)
}

impl ScopedFaculty for HostedDispatch {
    fn catalog(&self) -> &dyn Faculty {
        &self.schema
    }

    fn check(&self, grant: Id) -> std::result::Result<(), ScopedGrantError> {
        if self.authority.immune_review_for(grant).is_some() {
            let _ = self.verify_signer()?;
            return Ok(());
        }
        self.verify_grant(grant).map(|_| ())
    }

    fn notification_scope(&self, grant: Id) -> Option<Id> {
        if self.authority.immune_review_for(grant).is_some() {
            return None;
        }
        self.authority.workspace_for(grant).map(|ws| ws.id)
    }

    fn tool_filter(
        &self,
        grant: Id,
    ) -> std::result::Result<Option<Box<dyn Fn(&str) -> bool + '_>>, ScopedGrantError> {
        if self.authority.immune_review_for(grant).is_some() {
            let _ = self.verify_signer()?;
            return Ok(Some(Box::new(|name: &str| {
                matches!(name, "immune_status" | "immune_decide")
            })));
        }
        let (workspace, signer, access) = self.verify_grant(grant)?;
        // A selected writer shadows even a normally readable builtin. Resolve
        // once per request, only when the static catalog is actually queried.
        let selected = std::cell::OnceCell::new();
        Ok(Some(Box::new(move |name: &str| {
            // The workspace defines the built-in catalogue. Authority for a
            // particular operation is checked on dispatch, including its target.
            if !self.workspace_allows_tool(&workspace, name) {
                return false;
            }
            if access.delegate || self.loaded_faculty.is_none()
                || !workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID)
            {
                return true;
            }
            selected.get_or_init(|| {
                let owner = self.owner_for(grant, &workspace, signer.clone())?;
                loaded_faculty::active_workspace_tools(&owner.storage)
            }).as_ref().is_ok_and(|active| {
                active.get(name).is_none_or(|rev| loaded_faculty::allows_loaded_tool(access, rev))
            })
        })))
    }

    fn dynamic_tools(&self, grant: Id) -> Result<Vec<mcp::DynamicTool>> {
        if self.authority.immune_review_for(grant).is_some() {
            let _ = self.verify_signer()?;
            if self.tool_gate.is_none() {
                return Ok(Vec::new());
            }
            return Ok(crate::immune_mcp::scoped_review_tools());
        }
        let Some(_) = &self.loaded_faculty else {
            return Ok(Vec::new());
        };
        let (workspace, signer, access) = self.verify_grant(grant)?;
        if !workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID) {
            return Ok(Vec::new());
        }
        let storage = {
            let owner = self.owner_for(grant, &workspace, signer)?;
            owner.storage.clone()
        };
        let active = loaded_faculty::active_workspace_tools(&storage)?;
        let mut tools = Vec::new();
        for (name, revision) in active {
            if !loaded_faculty::allows_loaded_tool(access, &revision) {
                continue;
            }
            if is_reserved_hosted_tool(&name) {
                bail!(
                    "loaded hosted workspace faculty tool {name:?} collides with reserved host tool"
                );
            }
            if self.schema.schemas.contains_key(name.as_str())
                && self.workspace_allows_tool(&workspace, &name)
            {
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
        if self.authority.immune_review_for(grant).is_some() {
            return Ok(None);
        }
        Self::reject_workspace_override(&arguments)?;
        if name != "habit_add" || !self.schema.schemas.contains_key(name) {
            return Ok(None);
        }
        let (_, _, access) = self.authority.scope(grant)?;
        if !allows_hosted_builtin(access, name) {
            bail!("run lacks permission for {name}")
        }
        let Some(add) = faculties::habits::mcp::ScriptPath::from_arguments(arguments.clone())? else {
            return Ok(None);
        };
        let (workspace, _, _) = self.verify_grant(grant)?;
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
                let (current, signer, _) = self.verify_grant(grant)?;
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
        if self.authority.immune_review_for(grant).is_some() {
            return Ok(None);
        }
        let Some(gate) = &self.tool_gate else {
            return Ok(None);
        };
        let (workspace, signer, access) = self.verify_grant(grant)?;
        let arguments = self.prepare_hosted_arguments(grant, &workspace, signer, access, name, arguments)?;
        let label = self.subject_label(grant, &workspace);
        let provider = self.authority.provider_for(grant);
        let Some(pause) = gate.prepare_boundary_for_provider(
            grant,
            &label,
            provider.as_deref(),
            name,
            arguments.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let tool_name = name.to_owned();
        Ok(Some(mcp::PendingWork {
            wait: Box::new(move |cancelled| pause.wait(cancelled)),
            finish: Box::new(move |out| self.call(grant, &tool_name, arguments, out)),
        }))
    }

    fn call(&self, grant: Id, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        if let Some((hold_id, _forbidden_subject, _reviewer_label)) =
            self.authority.immune_review_for(grant)
        {
            let _ = self.verify_signer()?;
            let gate = self
                .tool_gate
                .as_ref()
                .context("immune boundary gate is not configured on this node")?;
            let decided = crate::immune_mcp::call_scoped_review(gate, hold_id, name, arguments, out)?;
            if decided {
                self.authority.revoke_immune_review_grant(grant);
            }
            return Ok(());
        }
        let (workspace, signer, access) = self.verify_grant(grant)?;
        let arguments =
            self.prepare_hosted_arguments(grant, &workspace, signer.clone(), access, name, arguments)?;
        if let Some(gate) = &self.tool_gate {
            let label = self.subject_label(grant, &workspace);
            gate.check_boundary(grant, &label, name, arguments.as_ref())?;
        }
        if let Some(runtime) = &self.loaded_faculty
            && workspace.routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID)
        {
            let workspace_storage = {
                let owner = self.owner_for(grant, &workspace, signer.clone())?;
                owner.storage.clone()
            };
            let active = loaded_faculty::active_workspace_tools(&workspace_storage)?;
            if let Some(revision) = active.get(name) {
                if is_reserved_hosted_tool(name) {
                    bail!(
                        "loaded hosted workspace faculty tool {name:?} collides with reserved host tool"
                    );
                }
                if !loaded_faculty::allows_loaded_tool(access, revision) {
                    bail!("run lacks permission for loaded writer {name}");
                }
                let scoped_host = loaded_faculty::prepare_scoped_host_with_access(
                    workspace.id,
                    &workspace_storage,
                    revision,
                    access.delegate,
                )?;
                let handler = runtime.load(revision, &workspace_storage)?;
                return ToolBoundaryGate::run_watching_untrusted(
                    self.tool_gate.as_ref(),
                    grant,
                    name,
                    out,
                    |tee| handler.invoke(&scoped_host, arguments, tee),
                );
            }
        }
        if !allows_hosted_builtin(access, name) {
            bail!("run lacks permission for {name}");
        }
        if !self.schema.schemas.contains_key(name) || !self.workspace_allows_tool(&workspace, name) {
            return Err(mcp::invalid_arguments(format!(
                "tool {name:?} is not available in hosted workspace {:?}",
                workspace.label
            )));
        }
        ToolBoundaryGate::run_watching_untrusted(
            self.tool_gate.as_ref(),
            grant,
            name,
            out,
            |tee| {
                let owner = self.owner_for(grant, &workspace, signer)?;
                let faculty = owner
                    .catalog
                    .registrations()
                    .into_iter()
                    .find(|faculty| faculty.tools().iter().any(|tool| tool.name == name))
                    .with_context(|| format!("unknown hosted MCP tool {name:?}"))?;
                faculty.call(name, arguments, tee)
            },
        )
    }
}

#[cfg(test)]
mod tests;
