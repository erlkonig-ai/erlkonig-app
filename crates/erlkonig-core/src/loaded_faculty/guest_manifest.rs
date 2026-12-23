//! Declarative per-guest manifest (`[package.metadata.erlkonig]` in each
//! `guests/<name>/Cargo.toml`) for compiling and publishing native Rust guest
//! faculties from `Code` without hand-assembling tool schemas or central tables.
//!
//! Design boundaries:
//! - Each guest owns its `crate_root`, `kit`, pinned sibling `files`, and
//!   per-tool narrowed `(required_roles, optional_roles, write_roles)` right
//!   inside its `Cargo.toml` (which `code_ingest` already catalogs as
//!   `Language::Toml`).
//! - Standard tools omit `description` and `input_schema` and inherit them by
//!   exact tool name from the running host's I/O-free `NativeFaculties`
//!   registry (zero duplicated JSON schemas). Custom tools not in built-in
//!   `Faculty::tools()` may supply explicit `description` + `input_schema`.
//!   Because standard schemas come from the running host rather than a pinned
//!   `Code` revision, [`BuiltCompilePublishRequest::schema_source`] states that
//!   provenance explicitly.
//! - The TOML manifest never decides activation (`#[serde(deny_unknown_fields)]`
//!   rejects `activate`). Callers pass `activate: bool` explicitly, and
//!   [`build_compile_publish_request`] always emits `"activate": <bool>` so
//!   `faculty_compile_publish`'s omitted-`activate` default (`true`) is never
//!   engaged silently.
//! - When loading from `Code` via [`build_compile_publish_from_code`], the
//!   manifest itself is read via the shared `faculty_mcp` Code resolver at the
//!   exact same `(app_repo, app_rev)` that pins every `erlkonig-app` source file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use faculties::mcp::catalog;
use faculties::storage::Storage;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::faculty_mcp;
use crate::workspace;

/// Human-readable provenance note for standard tool descriptions/schemas.
pub const RUNNING_HOST_SCHEMA_SOURCE: &str =
    "running host NativeFaculties (not pinned to Code revision)";

/// Authoritative tool description and JSON input schema resolved from built-in
/// `Faculty::tools()`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinToolSchema {
    pub description: String,
    pub input_schema: String,
}

/// One source file required to compile a Rust guest via `faculty_compile_publish`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GuestFileSpec {
    /// Virtual path inside the compiled guest bundle (e.g. `erlkonig_app/guests/diagnostics/src/lib.rs`).
    pub path: String,
    /// Repository key whose revision pin is supplied by the caller (e.g. `erlkonig-app`, `faculties`).
    pub repo: String,
    /// Path of the unit inside that repository's `Code` scan (e.g. `guests/diagnostics/src/lib.rs`).
    pub source_path: String,
}

/// One exported MCP tool declared by a Rust guest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GuestToolSpec {
    pub name: String,
    pub entry_symbol: String,
    #[serde(default)]
    pub required_roles: Vec<String>,
    #[serde(default)]
    pub optional_roles: Vec<String>,
    #[serde(default)]
    pub write_roles: Vec<String>,
    /// Optional explicit description for custom tools absent from built-in `Faculty::tools()`.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional explicit JSON schema for custom tools absent from built-in `Faculty::tools()`.
    #[serde(default)]
    pub input_schema: Option<String>,
}

/// Parsed `[package.metadata.erlkonig]` block from one `guests/<name>/Cargo.toml`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GuestManifest {
    pub crate_root: String,
    pub kit: String,
    pub files: Vec<GuestFileSpec>,
    pub tools: Vec<GuestToolSpec>,
}

/// Ready-to-send `faculty_compile_publish` JSON payload together with explicit
/// schema and manifest provenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltCompilePublishRequest {
    pub payload: Value,
    pub schema_source: String,
    /// `(repo, revision, path)` when the manifest itself was loaded from `Code`.
    pub manifest_code_ref: Option<(String, String, String)>,
}

#[derive(Deserialize)]
struct CargoTomlRoot {
    package: Option<CargoPackage>,
}

#[derive(Deserialize)]
struct CargoPackage {
    metadata: Option<CargoMetadata>,
}

#[derive(Deserialize)]
struct CargoMetadata {
    erlkonig: Option<GuestManifest>,
}

/// Parse and structurally validate `[package.metadata.erlkonig]` from a
/// `Cargo.toml` document.
pub fn parse_cargo_toml_manifest(toml_str: &str) -> Result<GuestManifest> {
    let parsed: CargoTomlRoot =
        toml::from_str(toml_str).context("parse Cargo.toml for [package.metadata.erlkonig]")?;
    let manifest = parsed
        .package
        .and_then(|pkg| pkg.metadata)
        .and_then(|meta| meta.erlkonig)
        .ok_or_else(|| anyhow::anyhow!("Cargo.toml has no [package.metadata.erlkonig] section"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &GuestManifest) -> Result<()> {
    if manifest.crate_root.trim().is_empty() {
        bail!("guest manifest crate_root must be non-empty");
    }
    if manifest.kit.trim().is_empty() {
        bail!("guest manifest kit must be non-empty");
    }
    if manifest.files.is_empty() {
        bail!("guest manifest must declare at least one source file");
    }
    if manifest.tools.is_empty() {
        bail!("guest manifest must declare at least one exported tool");
    }

    let mut seen_paths = BTreeSet::new();
    for file in &manifest.files {
        if file.path.trim().is_empty()
            || file.repo.trim().is_empty()
            || file.source_path.trim().is_empty()
        {
            bail!("guest manifest file entry must have non-empty path, repo, and source_path");
        }
        if !seen_paths.insert(file.path.as_str()) {
            bail!("duplicate guest manifest file path {:?}", file.path);
        }
    }
    if !seen_paths.contains(manifest.crate_root.as_str()) {
        bail!(
            "guest manifest crate_root {:?} is not listed in files",
            manifest.crate_root
        );
    }

    let mut seen_names = BTreeSet::new();
    let mut seen_symbols = BTreeSet::new();
    for tool in &manifest.tools {
        if tool.name.trim().is_empty() || tool.entry_symbol.trim().is_empty() {
            bail!("guest manifest tool must have non-empty name and entry_symbol");
        }
        if !seen_names.insert(tool.name.as_str()) {
            bail!("duplicate guest manifest tool name {:?}", tool.name);
        }
        if !seen_symbols.insert(tool.entry_symbol.as_str()) {
            bail!(
                "duplicate guest manifest entry_symbol {:?}",
                tool.entry_symbol
            );
        }
        if tool.description.is_some() != tool.input_schema.is_some() {
            bail!(
                "guest manifest tool {:?} must specify both description and input_schema or neither",
                tool.name
            );
        }
        if let Some(schema) = &tool.input_schema {
            serde_json::from_str::<Value>(schema).with_context(|| {
                format!("guest manifest tool {:?} has invalid JSON input_schema", tool.name)
            })?;
        }

        let mut readable_role_ids = BTreeSet::new();
        for role in &tool.required_roles {
            let (id, _) = workspace::parse_role(role).with_context(|| {
                format!(
                    "guest manifest tool {:?} has invalid required_role {:?}",
                    tool.name, role
                )
            })?;
            readable_role_ids.insert(id);
        }
        for role in &tool.optional_roles {
            let (id, _) = workspace::parse_role(role).with_context(|| {
                format!(
                    "guest manifest tool {:?} has invalid optional_role {:?}",
                    tool.name, role
                )
            })?;
            readable_role_ids.insert(id);
        }
        for role in &tool.write_roles {
            let (id, _) = workspace::parse_role(role).with_context(|| {
                format!(
                    "guest manifest tool {:?} has invalid write_role {:?}",
                    tool.name, role
                )
            })?;
            if !readable_role_ids.contains(&id) {
                bail!(
                    "guest manifest tool {:?} declares write_role {:?} not in required_roles or optional_roles",
                    tool.name,
                    role
                );
            }
        }
    }

    Ok(())
}

/// Build the I/O-free map of all built-in `Faculty::tools()` descriptions and
/// input schemas from the running host.
pub fn builtin_tool_schemas() -> Result<BTreeMap<String, BuiltinToolSchema>> {
    let path = PathBuf::new();
    let storage = Storage::shared(path.clone(), None).with_collections(BTreeMap::new());
    let native = catalog::Catalog::with_storage(catalog::Config::new(&path), storage.clone());
    let erp = faculties_erp::bookkeeping::mcp::Erp::with_storage(storage);

    let mut out = BTreeMap::new();
    let mut registrations = native.registrations();
    registrations.push(&erp);
    for faculty in registrations {
        for tool in faculty.tools() {
            let schema = faculty.input_schema(tool);
            out.insert(
                tool.name.to_owned(),
                BuiltinToolSchema {
                    description: tool.description.to_owned(),
                    input_schema: schema.to_owned(),
                },
            );
        }
    }
    Ok(out)
}

/// Read and parse `guests/<guest_dir>/Cargo.toml` from the workspace's `Code`
/// collection using the exact shared `faculty_mcp` Code resolver.
pub fn load_from_code(
    storage: &Storage,
    app_repo: &str,
    app_rev: &str,
    guest_dir: &str,
) -> Result<(GuestManifest, String)> {
    let manifest_path = format!("guests/{guest_dir}/Cargo.toml");
    let toml_text =
        faculty_mcp::read_code_unit_source_by_parts(storage, app_repo, app_rev, &manifest_path)?;
    let manifest = parse_cargo_toml_manifest(&toml_text)
        .with_context(|| format!("parse {manifest_path} at {app_repo}@{app_rev}"))?;
    Ok((manifest, manifest_path))
}

/// Build an exact `faculty_compile_publish` JSON payload from a validated
/// [`GuestManifest`], explicit `{repo_key -> revision}` pins, optional
/// `{repo_key -> code_repo_name}` overrides (defaults to identity), and the
/// running host's built-in tool schema map.
///
/// Always emits explicit `"activate": activate` (never omitted) so callers
/// opt in explicitly before activating/pinning optional or write roles.
pub fn build_compile_publish_request(
    manifest: &GuestManifest,
    revisions: &BTreeMap<String, String>,
    repo_names: &BTreeMap<String, String>,
    schemas: &BTreeMap<String, BuiltinToolSchema>,
    activate: bool,
) -> Result<BuiltCompilePublishRequest> {
    validate_manifest(manifest)?;

    let mut files_json = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        let rev = revisions.get(&file.repo).ok_or_else(|| {
            anyhow::anyhow!(
                "missing Code revision pin for repo {:?} required by {:?}",
                file.repo,
                file.path
            )
        })?;
        if rev.trim().is_empty() {
            bail!("empty Code revision pin for repo {:?}", file.repo);
        }
        let code_repo = repo_names
            .get(&file.repo)
            .map(String::as_str)
            .unwrap_or(&file.repo);
        files_json.push(json!({
            "path": file.path,
            "code": {
                "repo": code_repo,
                "revision": rev,
                "path": file.source_path,
            }
        }));
    }

    let mut used_host_schemas = false;
    let mut used_explicit_schemas = false;
    let mut tools_json = Vec::with_capacity(manifest.tools.len());
    for tool in &manifest.tools {
        let (description, input_schema) = match (&tool.description, &tool.input_schema) {
            (Some(desc), Some(schema)) => {
                used_explicit_schemas = true;
                (desc.as_str(), schema.as_str())
            }
            (None, None) => {
                let builtin = schemas.get(&tool.name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "tool {:?} has no explicit schema in manifest and is not present in running host NativeFaculties",
                        tool.name
                    )
                })?;
                used_host_schemas = true;
                (builtin.description.as_str(), builtin.input_schema.as_str())
            }
            _ => unreachable!("validated above"),
        };

        let mut obj = serde_json::Map::new();
        obj.insert("name".into(), Value::String(tool.name.clone()));
        obj.insert("description".into(), Value::String(description.to_owned()));
        obj.insert("input_schema".into(), Value::String(input_schema.to_owned()));
        obj.insert(
            "entry_symbol".into(),
            Value::String(tool.entry_symbol.clone()),
        );
        if !tool.required_roles.is_empty() {
            obj.insert("required_roles".into(), json!(tool.required_roles));
        }
        if !tool.optional_roles.is_empty() {
            obj.insert("optional_roles".into(), json!(tool.optional_roles));
        }
        if !tool.write_roles.is_empty() {
            obj.insert("write_roles".into(), json!(tool.write_roles));
        }
        tools_json.push(Value::Object(obj));
    }

    let schema_source = match (used_host_schemas, used_explicit_schemas) {
        (true, false) => RUNNING_HOST_SCHEMA_SOURCE.to_owned(),
        (false, true) => "explicit manifest descriptions and schemas".to_owned(),
        (true, true) => format!("{RUNNING_HOST_SCHEMA_SOURCE} + explicit manifest overrides"),
        (false, false) => unreachable!("manifest has at least one tool"),
    };

    Ok(BuiltCompilePublishRequest {
        payload: json!({
            "language": "rust",
            "kit": manifest.kit,
            "crate_root": manifest.crate_root,
            "files": files_json,
            "tools": tools_json,
            "activate": activate,
        }),
        schema_source,
        manifest_code_ref: None,
    })
}

/// Load `guests/<guest_dir>/Cargo.toml` from `Code` at `(app_repo, app_rev)`,
/// bind all `erlkonig-app` source entries to that exact same `(app_repo, app_rev)`,
/// bind any sibling repos via `extra_revisions` / `extra_repo_names`, and build
/// the `faculty_compile_publish` request using the running host's schemas.
pub fn build_compile_publish_from_code(
    storage: &Storage,
    app_repo: &str,
    app_rev: &str,
    extra_revisions: &BTreeMap<String, String>,
    extra_repo_names: &BTreeMap<String, String>,
    guest_dir: &str,
    activate: bool,
) -> Result<BuiltCompilePublishRequest> {
    let (manifest, manifest_path) = load_from_code(storage, app_repo, app_rev, guest_dir)?;
    let mut revisions = extra_revisions.clone();
    revisions.insert("erlkonig-app".to_owned(), app_rev.to_owned());
    let mut repo_names = extra_repo_names.clone();
    repo_names.insert("erlkonig-app".to_owned(), app_repo.to_owned());
    let schemas = builtin_tool_schemas()?;
    let mut built = build_compile_publish_request(
        &manifest,
        &revisions,
        &repo_names,
        &schemas,
        activate,
    )?;
    built.manifest_code_ref = Some((app_repo.to_owned(), app_rev.to_owned(), manifest_path));
    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use faculties::code::{self, extract};
    use faculties::mcp::Bytes;
    use faculties::memory::{self as memory_model, ChunkDraft, ChunkDraftContent};
    use faculties::out::{Out, Part};
    use faculties::schemas::code::{DEFAULT_SCOPE_ID as CODE, Language};
    use faculties::schemas::cognition::DEFAULT_SCOPE_ID as COGNITION;
    use faculties::schemas::memory::DEFAULT_SCOPE_ID as MEMORY;
    use faculties::schemas::triage::{KIND_EXEC_REQUEST_ID, exec as exec_attrs};
    use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
    use triblespace::core::metadata;
    use triblespace::core::repo::StorageFlush;
    use triblespace::macros::entity;
    use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
    use triblespace::prelude::inlineencodings::NsTAIInterval;
    use triblespace::prelude::{Fragment, Inline, TryToInline, genid};

    use crate::loaded_faculty::{
        FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, LoadedFacultyRuntime, WorkspaceFacultyRuntime,
        active_workspace_tools, prepare_scoped_host,
    };
    use crate::rust_faculty::{
        DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustDepKit,
    };

    fn extract_export_symbols(lib_src: &str) -> Vec<String> {
        let start = lib_src
            .find("export_faculty!")
            .expect("export_faculty! macro in guest lib.rs");
        let after = &lib_src[start..];
        let brace_open = after.find('{').expect("opening brace");
        let brace_close = after[brace_open..].find('}').expect("closing brace");
        let block = &after[brace_open + 1..brace_open + brace_close];
        let mut syms = Vec::new();
        for line in block.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix('"') {
                if let Some(end_quote) = rest.find('"') {
                    syms.push(rest[..end_quote].to_owned());
                }
            }
        }
        syms
    }

    fn extract_non_comment_paths(rs_src: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in rs_src.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if let Some(idx) = trimmed.find("#[path") {
                let tail = &trimmed[idx..];
                if let Some(q1) = tail.find('"') {
                    let after_q1 = &tail[q1 + 1..];
                    if let Some(q2) = after_q1.find('"') {
                        out.push(after_q1[..q2].to_owned());
                    }
                }
            }
        }
        out
    }

    fn tai_point(secs: i128) -> Inline<NsTAIInterval> {
        let ns = secs * 1_000_000_000;
        (ns, ns).try_to_inline().expect("valid TAI interval")
    }

    #[test]
    fn all_thirty_guests_manifests_match_source_exports_paths_and_builtin_schemas() {
        let app_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let guests_dir = app_root.join("guests");
        let faculties_root = app_root.join("../faculties");
        let schemas = builtin_tool_schemas().expect("load I/O-free built-in schemas");

        let mut guest_dirs: Vec<String> = std::fs::read_dir(&guests_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.path().is_dir()
                    && e.file_name() != "erlkonig-guest"
                    && e.path().join("Cargo.toml").exists()
            })
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        guest_dirs.sort();
        assert_eq!(guest_dirs.len(), 30, "expected 30 native Rust guests");

        let revisions = BTreeMap::from([
            ("erlkonig-app".to_owned(), "app-rev-test".to_owned()),
            ("faculties".to_owned(), "fac-rev-test".to_owned()),
        ]);
        let repo_names = BTreeMap::new();

        let mut all_tool_names = BTreeSet::new();
        for guest in &guest_dirs {
            let cargo_path = guests_dir.join(guest).join("Cargo.toml");
            let cargo_text = std::fs::read_to_string(&cargo_path).unwrap();
            let manifest = parse_cargo_toml_manifest(&cargo_text)
                .unwrap_or_else(|e| panic!("parse manifest for {guest}: {e:#}"));

            // 1. Verify export_faculty! symbols match 1-to-1.
            let lib_src =
                std::fs::read_to_string(guests_dir.join(guest).join("src/lib.rs")).unwrap();
            let source_symbols = extract_export_symbols(&lib_src);
            let manifest_symbols: Vec<String> = manifest
                .tools
                .iter()
                .map(|t| t.entry_symbol.clone())
                .collect();
            assert_eq!(
                manifest_symbols, source_symbols,
                "export_faculty! symbol mismatch in guests/{guest}"
            );

            // 2. Verify every local .rs file and every non-comment #[path] is declared,
            //    and every declared source_path exists on disk.
            let manifest_paths: BTreeSet<&str> =
                manifest.files.iter().map(|f| f.path.as_str()).collect();
            for entry in std::fs::read_dir(guests_dir.join(guest).join("src")).unwrap() {
                let p = entry.unwrap().path();
                if p.extension().and_then(|s| s.to_str()) != Some("rs") {
                    continue;
                }
                let rel = p.strip_prefix(&app_root).unwrap().to_str().unwrap();
                let expected_bpath = format!("erlkonig_app/{rel}");
                assert!(
                    manifest_paths.contains(expected_bpath.as_str()),
                    "guests/{guest} missing local source {expected_bpath}"
                );
                let rs_src = std::fs::read_to_string(&p).unwrap();
                for attr_path in extract_non_comment_paths(&rs_src) {
                    let fac_rel = attr_path
                        .strip_prefix("../../../../faculties/")
                        .unwrap_or_else(|| {
                            panic!("unexpected #[path = {attr_path:?}] in guests/{guest}")
                        });
                    let expected_fac = format!("faculties/{fac_rel}");
                    assert!(
                        manifest_paths.contains(expected_fac.as_str()),
                        "guests/{guest} missing #[path] source {expected_fac}"
                    );
                }
            }
            for file in &manifest.files {
                let disk_path = match file.repo.as_str() {
                    "erlkonig-app" => app_root.join(&file.source_path),
                    "faculties" => faculties_root.join(&file.source_path),
                    other => panic!("unexpected repo {other:?} in guests/{guest}"),
                };
                assert!(
                    disk_path.exists(),
                    "declared source_path {:?} does not exist at {}",
                    file.source_path,
                    disk_path.display()
                );
            }

            // 3. Build compile_publish request with explicit activate=false and verify schemas.
            let built = build_compile_publish_request(
                &manifest,
                &revisions,
                &repo_names,
                &schemas,
                false,
            )
            .unwrap_or_else(|e| panic!("build publish request for {guest}: {e:#}"));
            assert_eq!(built.payload["activate"], json!(false));
            assert_eq!(built.schema_source, RUNNING_HOST_SCHEMA_SOURCE);
            let tools_arr = built.payload["tools"].as_array().unwrap();
            assert_eq!(tools_arr.len(), manifest.tools.len());
            for (spec, rendered) in manifest.tools.iter().zip(tools_arr) {
                assert!(
                    all_tool_names.insert(spec.name.clone()),
                    "duplicate tool {:?} across guests",
                    spec.name
                );
                assert!(!rendered["description"].as_str().unwrap().is_empty());
                let schema_str = rendered["input_schema"].as_str().unwrap();
                serde_json::from_str::<Value>(schema_str).unwrap_or_else(|e| {
                    panic!("invalid JSON schema for {}: {e}", spec.name)
                });
            }
        }

        assert_eq!(
            all_tool_names.len(),
            166,
            "expected all 166 standard guest tools across 30 guests"
        );
    }

    #[test]
    fn manifest_validation_rejects_activate_in_toml_unknown_tools_roles_and_missing_revisions() {
        let schemas = builtin_tool_schemas().unwrap();
        let valid_revs = BTreeMap::from([("erlkonig-app".to_owned(), "rev1".to_owned())]);
        let empty_names = BTreeMap::new();

        // 1. TOML cannot smuggle `activate = true`.
        let with_activate = r#"
[package]
name = "test"

[package.metadata.erlkonig]
crate_root = "erlkonig_app/guests/body/src/lib.rs"
kit = "erlkonig-guest"
activate = true

[[package.metadata.erlkonig.files]]
path = "erlkonig_app/guests/body/src/lib.rs"
repo = "erlkonig-app"
source_path = "guests/body/src/lib.rs"

[[package.metadata.erlkonig.tools]]
name = "body_list"
entry_symbol = "erlkonig_body_list"
required_roles = ["body"]
"#;
        assert!(parse_cargo_toml_manifest(with_activate).is_err());

        // 2. Mismatched older guest / removed tool fails loudly when absent from host schemas.
        let removed_tool = r#"
[package]
name = "test"

[package.metadata.erlkonig]
crate_root = "erlkonig_app/guests/legacy/src/lib.rs"
kit = "erlkonig-guest"

[[package.metadata.erlkonig.files]]
path = "erlkonig_app/guests/legacy/src/lib.rs"
repo = "erlkonig-app"
source_path = "guests/legacy/src/lib.rs"

[[package.metadata.erlkonig.tools]]
name = "retired_legacy_tool_v0"
entry_symbol = "erlkonig_retired_legacy_tool_v0"
required_roles = ["compass"]
"#;
        let parsed = parse_cargo_toml_manifest(removed_tool).unwrap();
        let err = build_compile_publish_request(&parsed, &valid_revs, &empty_names, &schemas, false)
            .unwrap_err();
        assert!(
            err.to_string().contains("not present in running host NativeFaculties"),
            "unexpected error: {err:#}"
        );

        // 3. Custom tool supplying explicit description + input_schema succeeds with explicit activate.
        let custom_tool = r#"
[package]
name = "test"

[package.metadata.erlkonig]
crate_root = "erlkonig_app/guests/custom/src/lib.rs"
kit = "erlkonig-guest"

[[package.metadata.erlkonig.files]]
path = "erlkonig_app/guests/custom/src/lib.rs"
repo = "erlkonig-app"
source_path = "guests/custom/src/lib.rs"

[[package.metadata.erlkonig.tools]]
name = "custom_ping"
entry_symbol = "erlkonig_custom_ping"
required_roles = ["compass"]
description = "Custom ping tool"
input_schema = '{"type":"object","properties":{},"additionalProperties":false}'
"#;
        let parsed_custom = parse_cargo_toml_manifest(custom_tool).unwrap();
        let built =
            build_compile_publish_request(&parsed_custom, &valid_revs, &empty_names, &schemas, false)
                .unwrap();
        assert_eq!(built.payload["activate"], json!(false));
        assert_eq!(built.schema_source, "explicit manifest descriptions and schemas");

        // 4. Missing revision pin fails loudly.
        assert!(
            build_compile_publish_request(
                &parsed_custom,
                &BTreeMap::new(),
                &empty_names,
                &schemas,
                false
            )
            .is_err()
        );

        // 5. write_role not in required_roles or optional_roles fails validation.
        let bad_write = r#"
[package]
name = "test"

[package.metadata.erlkonig]
crate_root = "erlkonig_app/guests/body/src/lib.rs"
kit = "erlkonig-guest"

[[package.metadata.erlkonig.files]]
path = "erlkonig_app/guests/body/src/lib.rs"
repo = "erlkonig-app"
source_path = "guests/body/src/lib.rs"

[[package.metadata.erlkonig.tools]]
name = "body_intent_set"
entry_symbol = "erlkonig_body_intent_set"
required_roles = ["compass"]
write_roles = ["body"]
"#;
        assert!(parse_cargo_toml_manifest(bad_write).is_err());

        // 6. Invalid role name fails validation.
        let bad_role = r#"
[package]
name = "test"

[package.metadata.erlkonig]
crate_root = "erlkonig_app/guests/body/src/lib.rs"
kit = "erlkonig-guest"

[[package.metadata.erlkonig.files]]
path = "erlkonig_app/guests/body/src/lib.rs"
repo = "erlkonig-app"
source_path = "guests/body/src/lib.rs"

[[package.metadata.erlkonig.tools]]
name = "body_list"
entry_symbol = "erlkonig_body_list"
required_roles = ["not-a-real-role"]
"#;
        assert!(parse_cargo_toml_manifest(bad_role).is_err());
    }

    #[test]
    fn diagnostics_guest_manifest_compiles_publishes_and_enforces_per_tool_roles_from_code() {
        let app_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let guests_dir = app_root.join("guests");
        let faculties_root = app_root.join("../faculties");

        let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
            .map_or_else(|| guests_dir.join("target"), PathBuf::from)
            .join("guest-manifest-kit");
        let kit = RustDepKit::from_cargo_build(
            &guests_dir,
            DEFAULT_RUST_GUEST_PACKAGE,
            DEFAULT_RUST_GUEST_DIRECT_CRATES,
            &target_dir,
        )
        .expect("build default erlkonig-guest RustDepKit");
        let kits = BTreeMap::from([("erlkonig-guest".to_owned(), kit.clone())]);

        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));

        let (code_col, faculty_col, selection_col, memory_col, cognition_col) =
            storage
                .with_store(|store, signer, _| {
                    let policy = private_policy(signer.verifying_key());
                    let c: Collection<SimpleArchive> = store.collection("code", policy.clone())?;
                    let f: Collection<SimpleArchive> =
                        store.collection("faculty", policy.clone())?;
                    let s: Collection<SimpleArchive> =
                        store.collection("faculty-selection", policy.clone())?;
                    let m: Collection<SimpleArchive> =
                        store.collection("memory", policy.clone())?;
                    let cog: Collection<SimpleArchive> =
                        store.collection("cognition", policy)?;
                    store.flush()?;
                    Ok((c, f, s, m, cog))
                })
                .unwrap();

        let admin_storage = storage.clone().with_collections(BTreeMap::from([
            (CODE, code_col.into()),
            (FACULTY_SCOPE_ID, faculty_col.into()),
            (FACULTY_SELECTION_SCOPE_ID, selection_col.into()),
            (MEMORY, memory_col.into()),
            (COGNITION, cognition_col.into()),
        ]));

        // Ingest guests/diagnostics/Cargo.toml + src/lib.rs into Code (`erlkonig-app`)
        // and src/schemas/{cognition,triage}.rs into Code (`faculties`).
        let app_rev = "apprevdiag00000001";
        let fac_rev = "facrevdiag00000001";
        let ingest_scan = |repo: &str, commit: &str, files: &[(&str, PathBuf)]| {
            let mut frag = code::law_fragment();
            let repo_h = frag.put::<UTF8String, _>(repo.to_owned());
            let commit_h = frag.put::<UTF8String, _>(commit.to_owned());
            let scan_core = code::scan_core(repo_h, commit_h);
            let scan = scan_core.root().unwrap();
            frag += scan_core;
            frag += code::scan_annotation(scan, tai_point(1_700_000_100), "commit");
            for (rel, disk) in files {
                let bytes = std::fs::read(disk).unwrap();
                let lang = Language::of_path(rel).expect("supported language");
                let text = std::str::from_utf8(&bytes).unwrap();
                let extracted = extract::extract(text, lang);
                let (unit_frag, unit) = code::unit_fragment(repo, rel, lang, &bytes, &extracted);
                frag += unit_frag;
                frag += code::scan_holds(scan, unit);
            }
            admin_storage
                .with_authored(|writer, _| {
                    writer.commit(code_col, frag)?;
                    writer.ensure_downstream(code_col)?;
                    Ok(())
                })
                .unwrap();
        };
        ingest_scan(
            "erlkonig-app",
            app_rev,
            &[
                (
                    "guests/diagnostics/Cargo.toml",
                    guests_dir.join("diagnostics/Cargo.toml"),
                ),
                (
                    "guests/diagnostics/src/lib.rs",
                    guests_dir.join("diagnostics/src/lib.rs"),
                ),
            ],
        );
        ingest_scan(
            "faculties",
            fac_rev,
            &[
                (
                    "src/schemas/cognition.rs",
                    faculties_root.join("src/schemas/cognition.rs"),
                ),
                (
                    "src/schemas/triage.rs",
                    faculties_root.join("src/schemas/triage.rs"),
                ),
            ],
        );

        // Seed one Memory chunk and one Cognition exec request so we can exercise live calls.
        let (chunk_frag, chunk_id) = memory_model::chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("Manifest-published chunk witness".to_owned()),
            start_at: tai_point(1_700_000_200),
            end_at: tai_point(1_700_000_260),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([tai_point(1_700_000_260)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let req_id = genid();
        let mut cog_frag = Fragment::empty();
        let cmd_h = cog_frag.put::<UTF8String, _>("echo manifest-turn-witness".to_owned());
        cog_frag += entity! { &req_id @
            metadata::tag: &KIND_EXEC_REQUEST_ID,
            exec_attrs::command_text: cmd_h,
            metadata::created_at: tai_point(1_700_000_300),
        };
        admin_storage
            .with_authored(|writer, _| {
                writer.commit(memory_col, chunk_frag)?;
                writer.ensure_downstream(memory_col)?;
                writer.commit(cognition_col, cog_frag)?;
                writer.ensure_downstream(cognition_col)?;
                Ok(())
            })
            .unwrap();

        // 1. Derive the compile_publish request straight from Code with activate=false.
        let built = build_compile_publish_from_code(
            &admin_storage,
            "erlkonig-app",
            app_rev,
            &BTreeMap::from([("faculties".to_owned(), fac_rev.to_owned())]),
            &BTreeMap::new(),
            "diagnostics",
            false,
        )
        .expect("build diagnostics publish request from Code manifest");
        assert_eq!(built.payload["activate"], json!(false));
        assert_eq!(built.schema_source, RUNNING_HOST_SCHEMA_SOURCE);
        assert_eq!(
            built.manifest_code_ref,
            Some((
                "erlkonig-app".to_owned(),
                app_rev.to_owned(),
                "guests/diagnostics/Cargo.toml".to_owned(),
            ))
        );

        // 2. Publish via real `faculty_compile_publish` (zero hand-assembled JSON!).
        let trusted = BTreeSet::from([faculty_col.into(), selection_col.into()]);
        let reserved = BTreeSet::new();
        let call_tool = |name: &str, payload: &Value| -> Value {
            let mut text = String::new();
            let mut emit = |part| {
                if let Part::Text { text: t } = part {
                    text.push_str(&t);
                }
                Ok(())
            };
            faculty_mcp::call_faculty_tool(
                name,
                Bytes::from(serde_json::to_vec(payload).unwrap()),
                &admin_storage,
                &trusted,
                &reserved,
                &kits,
                &mut Out::new(&mut emit),
            )
            .unwrap_or_else(|e| panic!("{name} failed: {e:#}"));
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON from {name}: {e}\n{text}"))
        };

        let published = call_tool("faculty_compile_publish", &built.payload);
        assert_eq!(published["activated"], json!(false));
        let pub_list = published["published"].as_array().unwrap();
        assert_eq!(pub_list.len(), 4);
        let build_input_digest = published["build_input_digest"].as_str().unwrap();
        let artifact_digest = published["artifact_digest"].as_str().unwrap();

        // Because activate=false, zero tools are active yet.
        assert!(
            active_workspace_tools(&admin_storage).unwrap().is_empty(),
            "activate=false must leave tools inactive until explicitly selected"
        );

        // 3. Explicitly activate `diagnostics_chunk` and `diagnostics_turn` via `faculty_select`.
        for tool_name in ["diagnostics_chunk", "diagnostics_turn"] {
            let entry = pub_list
                .iter()
                .find(|p| p["tool"].as_str() == Some(tool_name))
                .expect("published tool revision");
            assert!(entry["selection"].is_null());
            call_tool(
                "faculty_select",
                &json!({
                    "tool": tool_name,
                    "active": true,
                    "revision": entry["revision"].as_str().unwrap(),
                    "build_input_digest": build_input_digest,
                    "artifact_digest": artifact_digest,
                }),
            );
        }

        let active = active_workspace_tools(&admin_storage).unwrap();
        let chunk_rev = &active["diagnostics_chunk"];
        let turn_rev = &active["diagnostics_turn"];
        assert_eq!(chunk_rev.required_roles, vec![MEMORY]);
        assert_eq!(turn_rev.required_roles, vec![COGNITION]);

        let runtime = WorkspaceFacultyRuntime::with_host_trusted_collections(trusted)
            .with_rust_dep_kits(std::sync::Arc::new(std::sync::RwLock::new(kits)));
        let chunk_handler = runtime.load(chunk_rev, &admin_storage).unwrap();
        let turn_handler = runtime.load(turn_rev, &admin_storage).unwrap();

        // 4. Strict per-tool workspace isolation:
        //    - memory_only workspace runs `diagnostics_chunk` and refuses `diagnostics_turn`.
        //    - cognition_only workspace runs `diagnostics_turn` and refuses `diagnostics_chunk`.
        let memory_only = storage.clone().with_collections(BTreeMap::from([(MEMORY, memory_col.into())]));
        let cognition_only =
            storage.with_collections(BTreeMap::from([(COGNITION, cognition_col.into())]));
        let ws_mem = genid().id;
        let ws_cog = genid().id;

        let mem_host = prepare_scoped_host(ws_mem, &memory_only, chunk_rev)
            .expect("diagnostics_chunk needs ONLY memory-journal");
        assert!(
            prepare_scoped_host(ws_mem, &memory_only, turn_rev).is_err(),
            "diagnostics_turn must be refused in memory-only workspace"
        );
        let mut chunk_out = String::new();
        let mut emit_chunk = |part| {
            if let Part::Text { text } = part {
                chunk_out.push_str(&text);
            }
            Ok(())
        };
        chunk_handler
            .invoke(
                &mem_host,
                Bytes::from(
                    serde_json::to_vec(&json!({"id": &format!("{chunk_id:x}")[..8]})).unwrap(),
                ),
                &mut Out::new(&mut emit_chunk),
            )
            .expect("invoke diagnostics_chunk in memory-only workspace");
        assert!(
            chunk_out.contains("Manifest-published chunk witness"),
            "unexpected diagnostics_chunk output:\n{chunk_out}"
        );

        let cog_host = prepare_scoped_host(ws_cog, &cognition_only, turn_rev)
            .expect("diagnostics_turn needs ONLY cognition");
        assert!(
            prepare_scoped_host(ws_cog, &cognition_only, chunk_rev).is_err(),
            "diagnostics_chunk must be refused in cognition-only workspace"
        );
        let mut turn_out = String::new();
        let mut emit_turn = |part| {
            if let Part::Text { text } = part {
                turn_out.push_str(&text);
            }
            Ok(())
        };
        turn_handler
            .invoke(
                &cog_host,
                Bytes::from(serde_json::to_vec(&json!({"turn": 1})).unwrap()),
                &mut Out::new(&mut emit_turn),
            )
            .expect("invoke diagnostics_turn in cognition-only workspace");
        assert!(
            turn_out.contains("echo manifest-turn-witness"),
            "unexpected diagnostics_turn output:\n{turn_out}"
        );
    }
}
