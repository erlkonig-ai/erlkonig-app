//! Host-owned `code_analyze_rust` MCP tool: runs a configured `rustc-v1`
//! compiler analyzer (such as `graph-rustc-xrate`) over a single catalogued
//! `Code` scan without ever exposing the live `self.pile` or live signing keys
//! to the child process, validates all emitted `unit` identities against the
//! selected scan, and commits the resulting `KIND_RESOLUTION` /
//! `KIND_COMPILER_BINDING` / `KIND_EXTERNAL_ITEM` facts directly through the
//! owner's `SharedPile` (`Code::record_compiler_facts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use faculties::code::navigate::store::{
    CompilerExternalResolution, CompilerExternalTarget, CompilerResolution, CompilerSite,
    CompilerTarget,
};
use faculties::code::operations::Code;
use faculties::mcp::{self, Bytes, Tool};
use faculties::out::Out;
use faculties::schemas::code::{
    DEFAULT_SCOPE_ID as CODE_SCOPE_ID, KIND_COMPILER_BINDING, KIND_EXTERNAL_ITEM, KIND_OCCURRENCE,
    KIND_RESOLUTION, KIND_SCAN, KIND_UNIT, RESOLVER_RUSTC_V1, attrs as code_attrs,
};
use faculties::schemas::files::file as file_attrs;
use faculties::storage::{Storage, initialize_signer, stored_canonical_facts_view};
use serde::Deserialize;
use serde_json::json;
use triblespace::core::blob::Bytes as BlobBytes;
use triblespace::core::collection::{Collection, CollectionHandle, CollectionSnapshotExt};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileFile;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::LineLocation;
use triblespace::prelude::*;

use crate::loaded_faculty::{self, FACULTY_SCOPE_ID};
use crate::rust_faculty::{RustDepKit, RustToolchain};

type TextHandle = Inline<inlineencodings::Handle<UTF8String>>;
type BytesHandle = Inline<inlineencodings::Handle<RawBytes>>;
type SpanValue = Inline<LineLocation>;

/// Host configuration for the external `rustc-v1` analyzer driver (e.g.
/// `graph-rustc-xrate`) invoked by [`CODE_ANALYZE_RUST`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustcAnalyzerConfig {
    /// Absolute path to the analyzer executable (e.g. `graph-rustc-xrate`).
    pub driver: PathBuf,
    /// Optional absolute path to the pinned `rustc` sysroot matching `driver`
    /// (supplies `--sysroot` and `<sysroot>/lib` dynamic library path).
    pub sysroot: Option<PathBuf>,
}

impl RustcAnalyzerConfig {
    pub fn new(driver: PathBuf, sysroot: Option<PathBuf>) -> Self {
        Self { driver, sysroot }
    }

    pub fn validate(&self) -> Result<()> {
        if !self.driver.is_absolute() {
            bail!(
                "rustc analyzer path must be absolute: {}",
                self.driver.display()
            );
        }
        if !self.driver.is_file() {
            bail!(
                "rustc analyzer executable not found at {}",
                self.driver.display()
            );
        }
        if let Some(sysroot) = &self.sysroot {
            if !sysroot.is_absolute() {
                bail!(
                    "rustc analyzer sysroot must be absolute: {}",
                    sysroot.display()
                );
            }
            if !sysroot.is_dir() {
                bail!(
                    "rustc analyzer sysroot directory not found at {}",
                    sysroot.display()
                );
            }
        }
        Ok(())
    }
}

pub(crate) const CODE_ANALYZE_RUST: Tool = Tool {
    name: "code_analyze_rust",
    description: "Run the host-configured rustc-v1 compiler analyzer over ONE catalogued Code scan (zero git repo on disk, zero live self.pile access by the analyzer child) and commit compiler-backed coverage marks, local/cross-crate bindings, and external crate bindings into this workspace's code collection so code_definition, code_references, code_arch, and CodeViewer immediately reflect rustc-v1 evidence. Requires WRITE admission on the workspace's code collection and host-configured --rustc-analyzer; pile-stored RustDepKits additionally require host trust on the workspace's faculty collection.",
    input_schema: r#"{"type":"object","properties":{"repo":{"type":"string","minLength":1,"description":"Catalogued repository name in this workspace's code collection."},"revision":{"type":"string","minLength":1,"description":"Commit SHA (or unique prefix) of the scan to analyze."},"root":{"type":"string","minLength":1,"default":"src/lib.rs","description":"Crate root unit path inside the scan (e.g. src/lib.rs)."},"crate_name":{"type":"string","minLength":1,"description":"Rust crate identifier passed to --crate-name (defaults to repo with '-' replaced by '_')."},"crate_type":{"type":"string","enum":["lib","rlib","bin","cdylib","dylib"],"default":"lib","description":"Crate type passed to rustc."},"edition":{"type":"string","enum":["2015","2018","2021","2024"],"description":"Optional Rust edition (defaults to the driver's default, 2021)."},"kit":{"type":"string","minLength":1,"description":"Optional RustDepKit name (host-registered or pile-stored in a host-trusted faculty collection) providing prebuilt external .rlib dependencies."},"extern_aliases":{"type":"object","additionalProperties":{"type":"string","minLength":1},"description":"Optional map of extra --extern alias names to crate names in `kit` (e.g. {\"my_renamed_json\": \"fake_json\"}). Requires `kit`."},"cfg":{"type":"array","items":{"type":"string","minLength":1},"default":[],"description":"Optional safe Rust --cfg atoms (e.g. feature=\"foo\" or unix)."}},"required":["repo","revision"],"additionalProperties":false}"#,
};

pub(crate) fn is_reserved_code_tool(name: &str) -> bool {
    name == CODE_ANALYZE_RUST.name
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyzeRustArgs {
    repo: String,
    revision: String,
    root: Option<String>,
    crate_name: Option<String>,
    crate_type: Option<String>,
    edition: Option<String>,
    kit: Option<String>,
    #[serde(default)]
    extern_aliases: BTreeMap<String, String>,
    #[serde(default)]
    cfg: Vec<String>,
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create(prefix: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{:X}", genid().id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .context("create temporary code analysis directory")?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&path).context("create temporary code analysis directory")?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn validate_rust_ident(label: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 128 {
        return Err(mcp::invalid_arguments(format!(
            "{label} must be 1..=128 ASCII identifier characters, got {value:?}"
        )));
    }
    let bytes = value.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(mcp::invalid_arguments(format!(
            "{label} must start with an ASCII letter or '_', got {value:?}"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(mcp::invalid_arguments(format!(
            "{label} contains invalid identifier characters: {value:?}"
        )));
    }
    Ok(())
}

fn validate_relative_unit_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.bytes().any(|b| b == 0 || b < 0x20)
    {
        return Err(mcp::invalid_arguments(format!(
            "root must be a clean relative forward-slash path, got {path:?}"
        )));
    }
    if path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(mcp::invalid_arguments(format!(
            "root cannot contain empty, '.', or '..' path segments: {path:?}"
        )));
    }
    Ok(())
}

fn validate_cfg_atom(atom: &str) -> Result<()> {
    if atom.is_empty()
        || atom.len() > 256
        || atom.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(mcp::invalid_arguments(format!(
            "invalid --cfg atom {atom:?}"
        )));
    }
    if let Some((lhs, rhs)) = atom.split_once('=') {
        validate_rust_ident("cfg key", lhs)?;
        let inner = rhs
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .ok_or_else(|| {
                mcp::invalid_arguments(format!(
                    "cfg assignment value must be double-quoted: {atom:?}"
                ))
            })?;
        if inner.contains('"') || inner.contains('\\') {
            return Err(mcp::invalid_arguments(format!(
                "cfg assignment value contains disallowed quotes or backslashes: {atom:?}"
            )));
        }
        Ok(())
    } else {
        validate_rust_ident("cfg flag", atom)
    }
}

fn format_handle(handle: CollectionHandle) -> String {
    hex::encode_upper(handle.raw)
}

fn discover_analyzer_toolchain(sysroot: Option<&Path>) -> Result<(String, String)> {
    if let Some(sysroot) = sysroot {
        let rustc = sysroot.join("bin").join("rustc");
        if rustc.is_file() {
            let mut cmd = Command::new(&rustc);
            cmd.arg("-vV").env_remove("RUSTC_WRAPPER");
            let lib_dir = sysroot.join("lib");
            if lib_dir.is_dir() {
                #[cfg(target_os = "linux")]
                cmd.env("LD_LIBRARY_PATH", &lib_dir);
                #[cfg(target_os = "macos")]
                cmd.env("DYLD_LIBRARY_PATH", &lib_dir);
            }
            let out = cmd
                .output()
                .with_context(|| format!("invoke {} -vV", rustc.display()))?;
            if !out.status.success() {
                bail!(
                    "{} -vV failed ({:?}): {}",
                    rustc.display(),
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let target_triple = version
                .lines()
                .find_map(|l| l.strip_prefix("host:"))
                .map(|h| h.trim().to_owned())
                .filter(|h| !h.is_empty())
                .ok_or_else(|| anyhow!("{} -vV missing host: line", rustc.display()))?;
            return Ok((target_triple, version));
        }
    }
    let tc = RustToolchain::discover_for_host()
        .map_err(|e| anyhow!("discover host Rust toolchain: {e}"))?;
    Ok((tc.target_triple, tc.version))
}

struct SelectedScanExport {
    scan_id: Id,
    full_commit: String,
    units: BTreeMap<String, (Id, Vec<u8>)>,
    known_units: BTreeSet<Id>,
    total_rust_units: usize,
}

fn load_selected_scan_for_analysis(
    storage: &Storage,
    repo: &str,
    revision_prefix: &str,
    root: &str,
) -> Result<SelectedScanExport> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        // Enforce WRITE admission BEFORE reading blobs or spawning any compiler.
        let _write_col = storage
            .open_collection_write_as(writer.store(), CODE_SCOPE_ID, &node, runtime)
            .context("code_analyze_rust requires WRITE admission on workspace code collection")?;
        let read_col = storage
            .open_collection_read_as(writer.store(), CODE_SCOPE_ID, &node, runtime)
            .context("open workspace code collection for read")?;
        let snapshot = writer.store().snapshot()?;
        let facts = stored_canonical_facts_view(&snapshot, read_col)
            .context("read workspace code facts")?;

        let mut matched_scans: Vec<(Id, String)> = Vec::new();
        for (scan, repo_h, commit_h) in find!(
            (scan: Id, repo_h: TextHandle, commit_h: TextHandle),
            pattern!(&facts, [{
                ?scan @
                metadata::tag: &KIND_SCAN,
                code_attrs::repo: ?repo_h,
                code_attrs::commit: ?commit_h,
            }])
        ) {
            let Ok(r_view) = BlobStoreGet::get::<View<str>, UTF8String>(&snapshot, repo_h) else {
                continue;
            };
            let Ok(c_view) = BlobStoreGet::get::<View<str>, UTF8String>(&snapshot, commit_h) else {
                continue;
            };
            let r = r_view.to_string();
            let c = c_view.to_string();
            if r == repo && c.starts_with(revision_prefix) {
                matched_scans.push((scan, c));
            }
        }
        matched_scans.sort();
        matched_scans.dedup();
        let (scan_id, full_commit) = match matched_scans.as_slice() {
            [one] => one.clone(),
            [] => bail!("no scan found for repo {repo:?} revision {revision_prefix:?}"),
            many => bail!(
                "ambiguous scan ({} matches) for repo {repo:?} revision {revision_prefix:?}",
                many.len()
            ),
        };

        let mut units: BTreeMap<String, (Id, Vec<u8>)> = BTreeMap::new();
        let mut known_units: BTreeSet<Id> = BTreeSet::new();
        let mut total_rust_units = 0usize;
        for (unit, path_h, blob_h) in find!(
            (unit: Id, path_h: TextHandle, blob_h: BytesHandle),
            pattern!(&facts, [
                { scan_id @ code_attrs::holds: ?unit },
                { ?unit @
                    metadata::tag: &KIND_UNIT,
                    code_attrs::path: ?path_h,
                    file_attrs::content: ?blob_h,
                }
            ])
        ) {
            let path: String = BlobStoreGet::get::<View<str>, UTF8String>(&snapshot, path_h)
                .map_err(|e| anyhow!("read unit path blob: {e:?}"))?
                .to_string();
            known_units.insert(unit);
            if path.ends_with(".rs") {
                total_rust_units += 1;
            }
            let bytes: BlobBytes = BlobStoreGet::get::<BlobBytes, RawBytes>(&snapshot, blob_h)
                .map_err(|e| anyhow!("read unit bytes for {path:?}: {e:?}"))?;
            // `graph-rustc-xrate` requires UTF-8 on every staged unit; skip
            // non-UTF-8 binary files while keeping all UTF-8 sources/text.
            if std::str::from_utf8(bytes.as_ref()).is_ok() {
                units.insert(path, (unit, bytes.as_ref().to_vec()));
            }
        }

        if !units.contains_key(root) {
            bail!(
                "scan {scan_id:X} ({repo}@{full_commit}) does not contain UTF-8 root unit {root:?}"
            );
        }

        Ok(SelectedScanExport {
            scan_id,
            full_commit,
            units,
            known_units,
            total_rust_units,
        })
    })
}

fn stage_ephemeral_scan_pile(
    scratch_dir: &Path,
    repo: &str,
    scan: &SelectedScanExport,
) -> Result<(PathBuf, PathBuf, CollectionHandle)> {
    let pile_path = scratch_dir.join("scratch.pile");
    let key_path = scratch_dir.join("scratch.key");
    fs::File::create(&pile_path).context("create ephemeral scratch.pile")?;
    initialize_signer(&pile_path, Some(&key_path)).context("initialize ephemeral scratch.key")?;

    let scratch_storage = Storage::new(pile_path.clone(), Some(key_path.clone()));
    let col_handle = scratch_storage.with_authored(|author, runtime| {
        let node = author.key().id();
        let col = scratch_storage.open_collection_write_as(
            author.store(),
            CODE_SCOPE_ID,
            &node,
            runtime,
        )?;
        let mut frag = Fragment::empty();
        let repo_h: TextHandle = frag.put::<UTF8String, _>(repo.to_owned());
        let commit_h: TextHandle = frag.put::<UTF8String, _>(scan.full_commit.clone());
        let unit_ids: Vec<Id> = scan.units.values().map(|(id, _)| *id).collect();
        frag += entity! { ExclusiveId::force_ref(&scan.scan_id) @
            metadata::tag: &KIND_SCAN,
            code_attrs::repo: repo_h,
            code_attrs::commit: commit_h,
            code_attrs::holds*: unit_ids.iter(),
        };
        for (path, (unit_id, bytes)) in &scan.units {
            let path_h: TextHandle = frag.put::<UTF8String, _>(path.clone());
            let blob_h: BytesHandle =
                frag.put::<RawBytes, _>(Blob::<RawBytes>::new(BlobBytes::from_source(bytes.clone())));
            frag += entity! { ExclusiveId::force_ref(unit_id) @
                metadata::tag: &KIND_UNIT,
                code_attrs::path: path_h,
                file_attrs::content: blob_h,
            };
        }
        author
            .commit(col, frag)
            .context("commit ephemeral scan units to scratch.pile")?;
        Ok(col.handle())
    })?;
    drop(scratch_storage);

    Ok((pile_path, key_path, col_handle))
}

struct ExtractedCompilerFacts {
    covered_units: Vec<Id>,
    resolutions: Vec<CompilerResolution>,
    external_resolutions: Vec<CompilerExternalResolution>,
}

fn read_and_validate_compiler_facts(
    scratch_pile: &Path,
    col_handle: CollectionHandle,
    expected_scan: Id,
    known_units: &BTreeSet<Id>,
) -> Result<ExtractedCompilerFacts> {
    let file = PileFile::open_read_only(scratch_pile)
        .map_err(|e| anyhow!("reopen scratch.pile read-only: {e:?}"))?;
    let mut pile = Pile::new(file);
    let snapshot = pile
        .snapshot()
        .map_err(|e| anyhow!("snapshot scratch.pile: {e:?}"))?;
    pile.close()
        .map_err(|e| anyhow!("close scratch.pile: {e:?}"))?;

    let col: Collection<SimpleArchive> = Collection::open(&snapshot, col_handle)
        .map_err(|e| anyhow!("open scratch code collection: {e:?}"))?;
    let facts: TribleSet = snapshot
        .collection(col)
        .map_err(|e| anyhow!("observe scratch code collection: {e:?}"))?
        .view::<TribleSet>()
        .map_err(|e| anyhow!("materialize scratch code facts: {e:?}"))?;

    let read_text = |h: TextHandle| -> Result<String> {
        Ok(snapshot
            .get::<View<str>, UTF8String>(h)
            .map_err(|e| anyhow!("read scratch text blob: {e:?}"))?
            .to_string())
    };

    let resolution_ids: BTreeSet<Id> = find!(
        res: Id,
        pattern!(&facts, [{
            ?res @
            metadata::tag: &KIND_RESOLUTION,
            code_attrs::scan: &expected_scan,
            code_attrs::resolver: &RESOLVER_RUSTC_V1,
        }])
    )
    .collect();
    if resolution_ids.is_empty() {
        bail!(
            "analyzer produced no KIND_RESOLUTION mark for scan {expected_scan:X} (resolver rustc-v1)"
        );
    }

    let mut covered_units: BTreeSet<Id> = BTreeSet::new();
    for res_id in &resolution_ids {
        for unit_id in find!(
            unit_id: Id,
            pattern!(&facts, [{ res_id @ code_attrs::holds: ?unit_id }])
        ) {
            if !known_units.contains(&unit_id) {
                bail!(
                    "analyzer emitted covered unit {unit_id:X} outside selected scan {expected_scan:X}"
                );
            }
            covered_units.insert(unit_id);
        }
    }

    // Index occurrences emitted by the analyzer by Id.
    struct OccInfo {
        unit: Id,
        range: (u64, u64, u64, u64),
        role: Option<String>,
        mentions: Option<String>,
        name: Option<String>,
        kind: Option<String>,
    }
    let mut occurrences: BTreeMap<Id, OccInfo> = BTreeMap::new();
    for (occ_id, unit_id, span) in find!(
        (occ_id: Id, unit_id: Id, span: SpanValue),
        pattern!(&facts, [{
            ?occ_id @
            metadata::tag: &KIND_OCCURRENCE,
            code_attrs::unit: ?unit_id,
            code_attrs::source_range: ?span,
        }])
    ) {
        let range: (u64, u64, u64, u64) = span.from_inline();
        occurrences.entry(occ_id).or_insert(OccInfo {
            unit: unit_id,
            range,
            role: None,
            mentions: None,
            name: None,
            kind: None,
        });
    }
    for (occ_id, info) in &mut occurrences {
        let mut roles: Vec<String> = Vec::new();
        for h in find!(
            h: TextHandle,
            pattern!(&facts, [{ occ_id @ code_attrs::role: ?h }])
        ) {
            roles.push(read_text(h)?);
        }
        roles.sort();
        info.role = roles.into_iter().next();

        let mut mentions: Vec<String> = Vec::new();
        for h in find!(
            h: TextHandle,
            pattern!(&facts, [{ occ_id @ code_attrs::mentions: ?h }])
        ) {
            mentions.push(read_text(h)?);
        }
        mentions.sort();
        info.mentions = mentions.into_iter().next();

        let mut names: Vec<String> = Vec::new();
        for h in find!(
            h: TextHandle,
            pattern!(&facts, [{ occ_id @ metadata::name: ?h }])
        ) {
            names.push(read_text(h)?);
        }
        names.sort();
        info.name = names.into_iter().next();

        let mut kinds: Vec<String> = Vec::new();
        for h in find!(
            h: TextHandle,
            pattern!(&facts, [{ occ_id @ code_attrs::kind: ?h }])
        ) {
            kinds.push(read_text(h)?);
        }
        kinds.sort();
        info.kind = kinds.into_iter().next();
    }

    // Extract local/cross-crate bindings (skip self-bindings occ == target;
    // `stage_compiler_facts` regenerates them canonically).
    let mut resolutions: Vec<CompilerResolution> = Vec::new();
    for (bind_id, occ_id, target_id) in find!(
        (bind_id: Id, occ_id: Id, target_id: Id),
        pattern!(&facts, [{
            ?bind_id @
            metadata::tag: &KIND_COMPILER_BINDING,
            code_attrs::scan: &expected_scan,
            code_attrs::resolver: &RESOLVER_RUSTC_V1,
            code_attrs::occurrence: ?occ_id,
            code_attrs::binds: ?target_id,
        }])
    ) {
        if occ_id == target_id {
            continue;
        }
        let site_info = occurrences.get(&occ_id).ok_or_else(|| {
            anyhow!("analyzer emitted binding {bind_id:X} for unknown site occurrence {occ_id:X}")
        })?;
        let target_info = occurrences.get(&target_id).ok_or_else(|| {
            anyhow!(
                "analyzer emitted binding {bind_id:X} for unknown target occurrence {target_id:X}"
            )
        })?;
        if !known_units.contains(&site_info.unit) {
            bail!(
                "analyzer emitted site unit {:X} outside selected scan {expected_scan:X}",
                site_info.unit
            );
        }
        if !known_units.contains(&target_info.unit) {
            bail!(
                "analyzer emitted target unit {:X} outside selected scan {expected_scan:X}",
                target_info.unit
            );
        }
        let mut outcomes: Vec<String> = Vec::new();
        for h in find!(
            h: TextHandle,
            pattern!(&facts, [{ bind_id @ code_attrs::outcome: ?h }])
        ) {
            outcomes.push(read_text(h)?);
        }
        outcomes.sort();
        let qualified = outcomes.into_iter().next();

        resolutions.push(CompilerResolution {
            site: CompilerSite {
                unit: site_info.unit,
                range: site_info.range,
                role: site_info.role.clone().unwrap_or_else(|| "path".to_owned()),
                spelling: site_info.mentions.clone().unwrap_or_default(),
            },
            target: CompilerTarget {
                unit: target_info.unit,
                range: target_info.range,
                kind: target_info.kind.clone().unwrap_or_else(|| "item".to_owned()),
                name: target_info
                    .name
                    .clone()
                    .or_else(|| target_info.mentions.clone())
                    .unwrap_or_default(),
                qualified,
            },
        });
    }
    resolutions.sort();
    resolutions.dedup();

    // Extract external-crate bindings.
    let mut external_resolutions: Vec<CompilerExternalResolution> = Vec::new();
    for (bind_id, occ_id, ext_id, crate_h, qual_h) in find!(
        (bind_id: Id, occ_id: Id, ext_id: Id, crate_h: TextHandle, qual_h: TextHandle),
        pattern!(&facts, [
            { ?bind_id @
                metadata::tag: &KIND_COMPILER_BINDING,
                code_attrs::scan: &expected_scan,
                code_attrs::resolver: &RESOLVER_RUSTC_V1,
                code_attrs::occurrence: ?occ_id,
                code_attrs::binds_external: ?ext_id,
            },
            { ?ext_id @
                metadata::tag: &KIND_EXTERNAL_ITEM,
                code_attrs::crate_name: ?crate_h,
                code_attrs::qualified: ?qual_h,
            }
        ])
    ) {
        let site_info = occurrences.get(&occ_id).ok_or_else(|| {
            anyhow!(
                "analyzer emitted external binding {bind_id:X} for unknown site occurrence {occ_id:X}"
            )
        })?;
        if !known_units.contains(&site_info.unit) {
            bail!(
                "analyzer emitted external site unit {:X} outside selected scan {expected_scan:X}",
                site_info.unit
            );
        }
        let mut kinds: Vec<String> = Vec::new();
        for h in find!(
            h: TextHandle,
            pattern!(&facts, [{ ext_id @ code_attrs::kind: ?h }])
        ) {
            kinds.push(read_text(h)?);
        }
        kinds.sort();
        let kind = kinds.into_iter().next().unwrap_or_else(|| "item".to_owned());

        external_resolutions.push(CompilerExternalResolution {
            site: CompilerSite {
                unit: site_info.unit,
                range: site_info.range,
                role: site_info.role.clone().unwrap_or_else(|| "path".to_owned()),
                spelling: site_info.mentions.clone().unwrap_or_default(),
            },
            target: CompilerExternalTarget {
                crate_name: read_text(crate_h)?,
                qualified: read_text(qual_h)?,
                kind,
            },
        });
    }
    external_resolutions.sort();
    external_resolutions.dedup();

    Ok(ExtractedCompilerFacts {
        covered_units: covered_units.into_iter().collect(),
        resolutions,
        external_resolutions,
    })
}

pub(crate) struct AnalyzerInvocation<'a> {
    pub scratch_dir: &'a Path,
    pub scratch_pile: &'a Path,
    pub scratch_key: &'a Path,
    pub scratch_collection: CollectionHandle,
    pub repo: &'a str,
    pub full_commit: &'a str,
    pub crate_name: &'a str,
    pub root: &'a str,
    pub rustc_args: &'a [String],
}

fn run_subprocess_analyzer(
    config: &RustcAnalyzerConfig,
    inv: &AnalyzerInvocation<'_>,
) -> Result<()> {
    let mut cmd = Command::new(&config.driver);
    cmd.current_dir(inv.scratch_dir);
    // Scrub ambient pile/persona routing so the analyzer can never touch live storage.
    cmd.env_remove("PILE")
        .env_remove("PERSONA")
        .env_remove("RUSTC_WRAPPER");
    for (k, _) in std::env::vars_os() {
        if let Some(s) = k.to_str()
            && s.starts_with("TRIBLESPACE_")
        {
            cmd.env_remove(k);
        }
    }
    if let Some(sysroot) = &config.sysroot {
        let lib_dir = sysroot.join("lib");
        if lib_dir.is_dir() {
            #[cfg(target_os = "linux")]
            cmd.env("LD_LIBRARY_PATH", &lib_dir);
            #[cfg(target_os = "macos")]
            cmd.env("DYLD_LIBRARY_PATH", &lib_dir);
        }
    }

    cmd.arg("--pile")
        .arg(inv.scratch_pile)
        .arg("--collection")
        .arg(format_handle(inv.scratch_collection))
        .arg("--key")
        .arg(inv.scratch_key)
        .arg("--repo")
        .arg(inv.repo)
        .arg("--commit")
        .arg(inv.full_commit)
        .arg("--crate-name")
        .arg(inv.crate_name)
        .arg("--root")
        .arg(inv.root)
        .arg("--");
    for arg in inv.rustc_args {
        cmd.arg(arg);
    }

    let output = cmd
        .output()
        .with_context(|| format!("spawn rustc analyzer {}", config.driver.display()))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "rustc analyzer {} failed ({:?})\nSTDOUT:\n{}\nSTDERR:\n{}",
            config.driver.display(),
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

pub(crate) fn call_code_analyze_rust(
    arguments: Bytes,
    storage: &Storage,
    trusted_collections: &BTreeSet<CollectionHandle>,
    rust_dep_kits: &BTreeMap<String, RustDepKit>,
    analyzer: Option<&RustcAnalyzerConfig>,
    out: &mut Out,
) -> Result<()> {
    let config = analyzer.ok_or_else(|| {
        anyhow!(
            "code_analyze_rust requires a host-configured rustc-v1 analyzer (start erlkonig serve with --rustc-analyzer <ABSOLUTE_PATH>)"
        )
    })?;
    config.validate()?;
    call_code_analyze_rust_with_runner(
        arguments,
        storage,
        trusted_collections,
        rust_dep_kits,
        config.sysroot.as_deref(),
        |inv| run_subprocess_analyzer(config, inv),
        out,
    )
}

fn call_code_analyze_rust_with_runner(
    arguments: Bytes,
    storage: &Storage,
    trusted_collections: &BTreeSet<CollectionHandle>,
    rust_dep_kits: &BTreeMap<String, RustDepKit>,
    sysroot: Option<&Path>,
    runner: impl FnOnce(&AnalyzerInvocation<'_>) -> Result<()>,
    out: &mut Out,
) -> Result<()> {
    let args: AnalyzeRustArgs = mcp::decode_arguments(arguments)?;
    if args.repo.trim().is_empty() || args.revision.trim().is_empty() {
        return Err(mcp::invalid_arguments(
            "repo and revision must be non-empty",
        ));
    }
    let root = args.root.as_deref().unwrap_or("src/lib.rs");
    validate_relative_unit_path(root)?;

    let default_crate_name = args.repo.replace('-', "_");
    let crate_name = args.crate_name.as_deref().unwrap_or(&default_crate_name);
    validate_rust_ident("crate_name", crate_name)?;

    let crate_type = args.crate_type.as_deref().unwrap_or("lib");
    if !matches!(crate_type, "lib" | "rlib" | "bin" | "cdylib" | "dylib") {
        return Err(mcp::invalid_arguments(format!(
            "unsupported crate_type {crate_type:?}"
        )));
    }
    if let Some(ed) = args.edition.as_deref()
        && !matches!(ed, "2015" | "2018" | "2021" | "2024")
    {
        return Err(mcp::invalid_arguments(format!(
            "unsupported edition {ed:?}"
        )));
    }
    if !args.extern_aliases.is_empty() && args.kit.is_none() {
        return Err(mcp::invalid_arguments(
            "extern_aliases requires kit to supply verified prebuilt dependencies",
        ));
    }
    for (alias, target_crate) in &args.extern_aliases {
        validate_rust_ident("extern_aliases key", alias)?;
        validate_rust_ident("extern_aliases target crate", target_crate)?;
    }
    for atom in &args.cfg {
        validate_cfg_atom(atom)?;
    }

    if storage
        .collection_routes()
        .and_then(|routes| routes.get(&CODE_SCOPE_ID).copied())
        .is_none()
    {
        return Err(mcp::invalid_arguments(
            "workspace has no code role; add or route a Code collection before calling code_analyze_rust",
        ));
    }

    // Resolve optional RustDepKit (host-registered or host-trusted pile kit)
    // BEFORE reading Code blobs or spawning the analyzer.
    let selected_kit: Option<(String, RustDepKit, &'static str)> = match args.kit.as_deref() {
        Some(kit_name) => {
            let (kit, source) = if let Some(host_kit) = rust_dep_kits.get(kit_name) {
                (host_kit.clone(), "host")
            } else {
                let Some(faculty_handle) = storage
                    .collection_routes()
                    .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
                else {
                    bail!(
                        "unknown Rust dependency kit {kit_name:?} (not host-registered and workspace has no faculty role)"
                    );
                };
                if !trusted_collections.contains(&faculty_handle) {
                    bail!(
                        "host has not consented to load pile-stored Rust dependency kit {kit_name:?} from untrusted collection {}; trust it first via config_set_trusted_faculty_collection",
                        format_handle(faculty_handle)
                    );
                }
                let faculty_col = storage.with_authored(|writer, runtime| {
                    let node = writer.key().id();
                    storage.open_collection_read_as(
                        writer.store(),
                        FACULTY_SCOPE_ID,
                        &node,
                        runtime,
                    )
                })?;
                let (target_triple, toolchain_version) = discover_analyzer_toolchain(sysroot)?;
                let Some((_, pile_kit)) = loaded_faculty::find_pile_rust_dep_kit(
                    storage,
                    faculty_col,
                    &target_triple,
                    &toolchain_version,
                    Some(kit_name),
                    None,
                )?
                else {
                    bail!(
                        "unknown Rust dependency kit {kit_name:?} for {target_triple}; check faculty_list for host rust_kits or pile_rust_kits"
                    );
                };
                (pile_kit, "pile")
            };
            kit.digest()
                .map_err(|e| anyhow!("validate Rust dependency kit {kit_name:?}: {e}"))?;
            for (alias, target_crate) in &args.extern_aliases {
                if !kit.direct.contains_key(target_crate) {
                    let available: Vec<&str> = kit.direct.keys().map(String::as_str).collect();
                    return Err(mcp::invalid_arguments(format!(
                        "extern_aliases[{alias:?}] names crate {target_crate:?}, which is not in kit {kit_name:?} (available direct crates: {available:?})"
                    )));
                }
            }
            Some((kit_name.to_owned(), kit, source))
        }
        None => None,
    };

    // Enforce WRITE admission on `code` and extract ONLY the selected scan.
    let scan = load_selected_scan_for_analysis(storage, &args.repo, &args.revision, root)?;

    // Build an isolated ephemeral `scratch.pile` inside a 0700 directory so the
    // analyzer never sees live `self.pile` or live signing keys.
    let scratch = ScratchDir::create("erlkonig-code-analyze")?;
    let (scratch_pile, scratch_key, scratch_col) =
        stage_ephemeral_scan_pile(scratch.path(), &args.repo, &scan)?;

    let mut rustc_args: Vec<String> = vec![format!("--crate-type={crate_type}")];
    if let Some(ed) = args.edition.as_deref()
        && ed != "2021"
    {
        rustc_args.push(format!("--edition={ed}"));
    }
    if let Some(sysroot_dir) = sysroot {
        rustc_args.push("--sysroot".to_owned());
        rustc_args.push(sysroot_dir.to_string_lossy().into_owned());
    }

    if let Some((_, ref kit, _)) = selected_kit {
        let deps_dir = scratch.path().join("kit_deps");
        fs::create_dir(&deps_dir).context("create kit_deps scratch dir")?;
        for kf in &kit.files {
            let bytes = kf
                .read_verified_bytes()
                .map_err(|e| anyhow!("verify kit artifact {:?}: {e}", kf.file_name))?;
            fs::write(deps_dir.join(&kf.file_name), bytes)
                .with_context(|| format!("stage kit artifact {:?}", kf.file_name))?;
        }
        rustc_args.push("-L".to_owned());
        rustc_args.push(format!("dependency={}", deps_dir.display()));
        for (dep_crate, file_name) in &kit.direct {
            rustc_args.push("--extern".to_owned());
            rustc_args.push(format!(
                "{dep_crate}={}",
                deps_dir.join(file_name).display()
            ));
        }
        for (alias, target_crate) in &args.extern_aliases {
            let file_name = &kit.direct[target_crate];
            rustc_args.push("--extern".to_owned());
            rustc_args.push(format!("{alias}={}", deps_dir.join(file_name).display()));
        }
    }

    for atom in &args.cfg {
        rustc_args.push("--cfg".to_owned());
        rustc_args.push(atom.clone());
    }

    let inv = AnalyzerInvocation {
        scratch_dir: scratch.path(),
        scratch_pile: &scratch_pile,
        scratch_key: &scratch_key,
        scratch_collection: scratch_col,
        repo: &args.repo,
        full_commit: &scan.full_commit,
        crate_name,
        root,
        rustc_args: &rustc_args,
    };
    runner(&inv)?;

    // Read back and strictly validate all emitted facts against `scan.known_units`
    // BEFORE committing anything to the live workspace's `code` collection.
    let extracted = read_and_validate_compiler_facts(
        &scratch_pile,
        scratch_col,
        scan.scan_id,
        &scan.known_units,
    )?;

    let staged_total = Code::with_storage(storage.clone()).record_compiler_facts(
        scan.scan_id,
        &extracted.covered_units,
        &extracted.resolutions,
        &extracted.external_resolutions,
    )?;

    let response = json!({
        "scan": format!("{:X}", scan.scan_id),
        "repo": args.repo,
        "revision": scan.full_commit,
        "crate_name": crate_name,
        "root": root,
        "covered_units": extracted.covered_units.len(),
        "total_rust_units": scan.total_rust_units,
        "local_bindings": extracted.resolutions.len(),
        "external_bindings": extracted.external_resolutions.len(),
        "staged_resolutions": staged_total,
        "kit": selected_kit.as_ref().map(|(n, _, _)| n.as_str()),
        "kit_source": selected_kit.as_ref().map(|(_, _, src)| *src),
    });
    out.text(serde_json::to_string_pretty(&response)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NodeBinding;
    use crate::init;
    use crate::node_store::NodeStore;
    use crate::paths::Layout;
    use crate::rust_faculty::RustKitFile;
    use crate::workspace::Workspace;
    use crate::workspace_dispatch::WorkspaceDispatch;
    use ed25519_dalek::SigningKey;
    use faculties::code::operations::IngestOptions;
    use faculties::out::Part;
    use std::sync::{Arc, RwLock};
    use tempfile::TempDir;
    use triblespace::core::collection::{
        CollectionStoreExt, PreparedCollectionCommit, private_policy,
    };
    use triblespace::core::repo::StorageFlush;
    use triblespace::core::signing_key_file;

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn open_session(dispatch: &WorkspaceDispatch) -> mcp::Server<'_> {
        let mut server = mcp::Server::new(&[dispatch]).unwrap();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        server
            .dispatch(Bytes::from(init.as_bytes().to_vec()))
            .unwrap();
        server
            .dispatch(Bytes::from(
                br#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#.to_vec(),
            ))
            .unwrap();
        server
    }

    fn rpc_call(
        server: &mut mcp::Server<'_>,
        id: u64,
        tool: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
            }
        });
        let raw = server
            .dispatch(Bytes::from(req.to_string().into_bytes()))
            .expect("server response")
            .expect("non-empty response");
        serde_json::from_str(&raw).expect("valid json rpc response")
    }

    fn join_content_text(resp: &serde_json::Value) -> String {
        resp["result"]["content"]
            .as_array()
            .expect("content array")
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn capture_text(f: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<String> {
        let mut texts = Vec::new();
        let mut emit = |part: Part| -> Result<()> {
            if let Part::Text { text } = part {
                texts.push(text);
            }
            Ok(())
        };
        let mut out = Out::new(&mut emit);
        f(&mut out)?;
        Ok(texts.join("\n"))
    }

    struct TestEnv {
        dir: TempDir,
        layout: Layout,
        signer: SigningKey,
        faculty_handle: CollectionHandle,
        ws_id: Id,
        shared_storage: Storage,
        storage: Storage,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new().expect("tempdir");
            let layout = Layout::new(dir.path().join("data"));
            fs::create_dir_all(&layout.dir).unwrap();
            let signer = init::prepare(&layout.bootstrap()).expect("init bootstrap");
            let shared_storage =
                Storage::shared(layout.default_pile(), Some(layout.default_key()));
            let (code_handle, faculty_handle) = shared_storage
                .with_store(|store, sk, _runtime| {
                    let code_col = store
                        .collection("analyze-code", private_policy(sk.verifying_key()))
                        .map_err(|e| anyhow!("create code col: {e:?}"))?;
                    let fac_col = store
                        .collection("analyze-faculty", private_policy(sk.verifying_key()))
                        .map_err(|e| anyhow!("create fac col: {e:?}"))?;
                    store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
                    Ok((code_col.handle(), fac_col.handle()))
                })
                .unwrap();

            let mut ws = Workspace::new("Analyze WS");
            ws.routes.insert(CODE_SCOPE_ID, code_handle);
            ws.routes.insert(FACULTY_SCOPE_ID, faculty_handle);
            let mut node = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
            let cfg = node.config().unwrap();
            let ws_id = node.put_workspace(&cfg, &ws).unwrap();
            node.close().unwrap();

            let storage = shared_storage.clone().with_collections(BTreeMap::from([
                (CODE_SCOPE_ID, code_handle),
                (FACULTY_SCOPE_ID, faculty_handle),
            ]));
            Self {
                dir,
                layout,
                signer,
                faculty_handle,
                ws_id,
                shared_storage,
                storage,
            }
        }

        fn binding(&self) -> NodeBinding {
            NodeBinding {
                pile: self.layout.default_pile(),
                key: self.layout.default_key(),
                signer: self.signer.verifying_key().to_bytes(),
            }
        }

        fn trust_faculty(&self) {
            let mut node =
                NodeStore::open(&self.layout.default_pile(), self.signer.clone()).unwrap();
            let cfg = node.config().unwrap();
            node.set_trusted_faculty_collection(&cfg, self.faculty_handle, true)
                .unwrap();
            node.close().unwrap();
        }

        fn dispatch(&self, analyzer: Option<RustcAnalyzerConfig>) -> WorkspaceDispatch {
            let pile = self.layout.default_pile();
            let signer = self.signer.clone();
            WorkspaceDispatch::with_shared_storage(
                self.binding(),
                self.shared_storage.clone(),
                move || {
                    let mut node = NodeStore::open(&pile, signer.clone())?;
                    let view = node.config()?;
                    node.close()?;
                    Ok(view)
                },
            )
            .expect("dispatch")
            .with_rustc_analyzer(Arc::new(RwLock::new(analyzer)))
        }

        fn ingest_repo(&self, name: &str, files: &[(&str, &str)]) -> (PathBuf, String) {
            let repo = self.dir.path().join(name);
            fs::create_dir_all(&repo).unwrap();
            run_git(&repo, &["init", "-b", "main"]);
            for (rel, body) in files {
                let p = repo.join(rel);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&p, body).unwrap();
            }
            run_git(&repo, &["add", "."]);
            run_git(&repo, &["commit", "-m", "initial"]);
            let commit = run_git(&repo, &["rev-parse", "HEAD"]);
            Code::with_storage(self.storage.clone())
                .ingest(&[repo.clone()], &IngestOptions::default())
                .expect("ingest repo");
            (repo, commit)
        }
    }

    #[test]
    fn shared_workspace_reads_stored_rank9_only_until_bounded_durable_maintenance() -> Result<()> {
        use crate::loaded_faculty::{
            FACULTY_SELECTION_SCOPE_ID, active_workspace_tools, prepare_scoped_host,
            publish_tool_revision, select_workspace_tool,
        };
        use faculties::storage::{stored_canonical_facts, stored_canonical_facts_view};
        use triblespace::core::budget::{Budget, Progress};

        let env = TestEnv::new();
        let storage = env.shared_storage.clone().with_collections(BTreeMap::from([
            (CODE_SCOPE_ID, env.faculty_handle),
            (FACULTY_SCOPE_ID, env.faculty_handle),
            (FACULTY_SELECTION_SCOPE_ID, env.faculty_handle),
        ]));
        let unit = entity! {
            metadata::tag: KIND_UNIT,
            code_attrs::repo: "tiny",
            code_attrs::path: "lib.rs",
            file_attrs::content: b"fn tiny() {}".to_vec(),
        };
        let unit_id = unit.root().unwrap();
        let scan = entity! {
            metadata::tag: KIND_SCAN,
            code_attrs::repo: "tiny",
            code_attrs::commit: "abcdef",
            code_attrs::holds: unit_id,
        };
        let scan_id = scan.root().unwrap();
        let col = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let col =
                storage.open_collection_write_as(writer.store(), CODE_SCOPE_ID, &node, runtime)?;
            writer.commit(col, scan)?;
            writer.commit(col, entity! { metadata::name: "unrelated" })?;
            Ok(col)
        })?;
        let revision = publish_tool_revision(
            &storage, col, "probe", "Probe", "{}", &[CODE_SCOPE_ID], "probe", None, None, &[],
        )?;
        select_workspace_tool(&storage, col, "probe", Some(revision), &[])?;
        // Commit `unit` WITHOUT running durable maintenance yet: ordinary
        // stored-only reads must NOT fold it transiently in memory.
        storage.with_authored(|writer, _| {
            writer.commit(col, unit)?;
            Ok(())
        })?;

        let indexed = storage.with_authored(|writer, _| {
            let snap = writer.store().snapshot()?;
            let attached = stored_canonical_facts(&snap, col)?
                .expect("canonical Rank9 attached");
            assert_eq!(attached.residual().len(), 1);
            let facts = stored_canonical_facts_view(&snap, col)?;
            assert!(exists!(pattern!(&facts, [{ scan_id @ code_attrs::holds: unit_id }])));
            Ok(facts.segment_count())
        })?;
        let active = active_workspace_tools(&storage)?;
        assert_eq!(active["probe"].revision_id, revision);
        let host = prepare_scoped_host(env.ws_id, &storage, &active["probe"])?;
        // Stored-only read returns the persisted Rank9 segments without adding a transient shard.
        assert_eq!(host.read_role_facts(CODE_SCOPE_ID)?.segment_count(), indexed);
        assert!(
            crate::faculty_mcp::read_code_unit_source_by_parts(
                &storage, "tiny", "abcdef", "lib.rs",
            )
            .is_err(),
            "unindexed unit must not be read via transient residual folding"
        );

        // Explicit bounded durable maintenance indexes `unit` durably.
        storage.with_authored(|writer, _| {
            let progress = writer.prepare_fact_indexes(col, Budget::SourceBytes(16 * 1024 * 1024))?;
            assert_eq!(progress, Progress::Complete);
            let snap = writer.store().snapshot()?;
            let attached = stored_canonical_facts(&snap, col)?
                .expect("canonical Rank9 attached");
            assert!(attached.residual().is_empty());
            Ok(())
        })?;

        let source = crate::faculty_mcp::read_code_unit_source_by_parts(
            &storage, "tiny", "abcdef", "lib.rs",
        )?;
        assert_eq!(source, "fn tiny() {}");
        let export = load_selected_scan_for_analysis(&storage, "tiny", "abc", "lib.rs")?;
        assert_eq!(export.scan_id, scan_id);
        assert_eq!(export.units["lib.rs"], (unit_id, source.into_bytes()));
        Ok(())
    }

    #[test]
    fn validates_identifiers_paths_and_cfg_atoms() {
        assert!(validate_rust_ident("crate_name", "my_crate_2").is_ok());
        assert!(validate_rust_ident("crate_name", "2bad").is_err());
        assert!(validate_rust_ident("crate_name", "bad-dash").is_err());
        assert!(validate_relative_unit_path("src/lib.rs").is_ok());
        assert!(validate_relative_unit_path("/etc/passwd").is_err());
        assert!(validate_relative_unit_path("../escape.rs").is_err());
        assert!(validate_cfg_atom("unix").is_ok());
        assert!(validate_cfg_atom("feature=\"json\"").is_ok());
        assert!(validate_cfg_atom("feature=unquoted").is_err());
        assert!(validate_cfg_atom("feature=\"bad\"quote\"").is_err());
    }

    #[test]
    fn refuses_unconfigured_analyzer_untrusted_pile_kit_and_spoofed_unit_id() {
        let env = TestEnv::new();
        let (_repo, commit) = env.ingest_repo(
            "tiny",
            &[
                ("src/lib.rs", "pub mod app;\n"),
                ("src/app.rs", "pub fn bad() { ext::call(); }\n"),
            ],
        );

        // 1. Unconfigured analyzer refuses loudly through live WorkspaceDispatch.
        let dispatch = env.dispatch(None);
        let mut server = open_session(&dispatch);
        let res = rpc_call(
            &mut server,
            2,
            "code_analyze_rust",
            json!({
                "workspace": format!("{:X}", env.ws_id),
                "repo": "tiny",
                "revision": commit,
            }),
        );
        assert_eq!(res["result"]["isError"], json!(true), "{res}");
        assert!(
            res["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("--rustc-analyzer"),
            "{res}"
        );

        // 2. Untrusted faculty collection refuses pile kit BEFORE spawning analyzer.
        let err = capture_text(|out| {
            call_code_analyze_rust_with_runner(
                Bytes::from(
                    br#"{"repo":"tiny","revision":"0000","kit":"pile_only_kit"}"#.to_vec(),
                ),
                &env.storage,
                &BTreeSet::new(),
                &BTreeMap::new(),
                None,
                |_| panic!("runner must not execute when faculty collection is untrusted"),
                out,
            )
        })
        .unwrap_err();
        assert!(err.to_string().contains("untrusted collection"), "{err:#}");

        // 3. Malicious analyzer emitting a spoofed unit ID outside the scan is rejected
        //    and commits NOTHING to the live code collection.
        let err = capture_text(|out| {
            call_code_analyze_rust_with_runner(
                Bytes::from(
                    json!({
                        "repo": "tiny",
                        "revision": commit,
                    })
                    .to_string()
                    .into_bytes(),
                ),
                &env.storage,
                &BTreeSet::new(),
                &BTreeMap::new(),
                None,
                |inv| {
                    // Verify live self.pile was NOT passed to the analyzer!
                    assert_ne!(inv.scratch_pile, env.layout.default_pile());
                    let spoofed_unit = genid().id;
                    let file = PileFile::open(inv.scratch_pile).unwrap();
                    let mut pile = Pile::new(file);
                    let snap = pile.snapshot().unwrap();
                    let col =
                        Collection::<SimpleArchive>::open(&snap, inv.scratch_collection).unwrap();
                    let facts: TribleSet = snap.collection(col).unwrap().view().unwrap();
                    let scan_id = find!(
                        s: Id,
                        pattern!(&facts, [{ ?s @ metadata::tag: &KIND_SCAN }])
                    )
                    .next()
                    .unwrap();
                    drop(snap);

                    let mut frag = Fragment::empty();
                    let res_core = entity! { _ @
                        metadata::tag: &KIND_RESOLUTION,
                        code_attrs::scan: &scan_id,
                        code_attrs::resolver: &RESOLVER_RUSTC_V1,
                    };
                    let res_id = res_core.root().unwrap();
                    frag += res_core;
                    frag += entity! { ExclusiveId::force_ref(&res_id) @
                        code_attrs::holds: &spoofed_unit,
                    };
                    let loaded = signing_key_file::load_any(inv.scratch_key).unwrap();
                    let mut prep = PreparedCollectionCommit::from_fragment(frag);
                    match loaded {
                        signing_key_file::LoadedKey::Legacy(sk) => {
                            prep.stage_for(&mut pile, col, &sk)
                                .unwrap()
                                .finalize()
                                .unwrap();
                        }
                        signing_key_file::LoadedKey::Typed(signer) => {
                            prep.commit_keyed(&mut pile, col, &signer).unwrap();
                        }
                    }
                    pile.close().unwrap();
                    Ok(())
                },
                out,
            )
        })
        .unwrap_err();
        assert!(err.to_string().contains("outside selected scan"), "{err:#}");

        // Live code_arch must STILL refuse (nothing was committed from the spoofed run).
        let arch_err = rpc_call(
            &mut server,
            3,
            "code_arch",
            json!({
                "workspace": format!("{:X}", env.ws_id),
                "repo": "tiny",
                "at": commit,
                "rules": [{"crate": "ext", "allow": []}]
            }),
        );
        assert_eq!(arch_err["result"]["isError"], json!(true), "{arch_err}");
    }

    #[test]
    fn isolated_scratch_pile_runner_populates_live_code_definition_and_code_arch() {
        let env = TestEnv::new();
        let (repo, commit) = env.ingest_repo(
            "demo",
            &[
                ("src/lib.rs", "pub mod importer;\npub mod app;\n"),
                (
                    "src/importer.rs",
                    "pub fn load() -> u32 {\n    fake_json::decode(1)\n}\n",
                ),
                (
                    "src/app.rs",
                    "pub fn bad() -> u32 {\n    my_json::decode(2)\n}\n",
                ),
                ("src/dead.rs", "pub fn unused() -> u32 { 0 }\n"),
            ],
        );
        // Delete repo from disk before analysis!
        fs::remove_dir_all(&repo).unwrap();
        assert!(!repo.exists());

        // Synthetic kit with one verified artifact to check staging + extern_aliases wiring.
        let fake_rlib_bytes = b"synthetic-rlib-bytes".to_vec();
        let fake_hash = *blake3::hash(&fake_rlib_bytes).as_bytes();
        let kit = RustDepKit {
            source_digest: fake_hash,
            direct: BTreeMap::from([("fake_json".to_owned(), "libfake_json.rlib".to_owned())]),
            files: vec![RustKitFile::from_bytes(
                "libfake_json.rlib",
                fake_rlib_bytes.clone(),
                fake_hash,
            )],
        };
        let host_kits = BTreeMap::from([("json_kit".to_owned(), kit)]);

        let text = capture_text(|out| {
            call_code_analyze_rust_with_runner(
                Bytes::from(
                    json!({
                        "repo": "demo",
                        "revision": commit,
                        "kit": "json_kit",
                        "extern_aliases": {"my_json": "fake_json"},
                        "cfg": ["feature=\"strict\""]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                &env.storage,
                &BTreeSet::new(),
                &host_kits,
                None,
                |inv| {
                    // 1. Live self.pile is never passed; scratch.pile exists in scratch_dir.
                    assert_ne!(inv.scratch_pile, env.layout.default_pile());
                    assert!(inv.scratch_pile.starts_with(inv.scratch_dir));

                    // 2. Kit bytes + alias --extern + --cfg were wired cleanly.
                    let extern_pairs: Vec<&str> = inv
                        .rustc_args
                        .windows(2)
                        .filter(|w| w[0] == "--extern")
                        .map(|w| w[1].as_str())
                        .collect();
                    assert!(
                        extern_pairs.iter().any(|s| {
                            s.starts_with("fake_json=") && s.ends_with("libfake_json.rlib")
                        }),
                        "missing direct kit extern: {extern_pairs:?}"
                    );
                    assert!(
                        extern_pairs.iter().any(|s| {
                            s.starts_with("my_json=") && s.ends_with("libfake_json.rlib")
                        }),
                        "missing alias extern: {extern_pairs:?}"
                    );
                    assert!(inv.rustc_args.contains(&"feature=\"strict\"".to_owned()));

                    // 3. Read units straight out of scratch.pile and write compiler facts back into scratch.pile.
                    let file = PileFile::open(inv.scratch_pile).unwrap();
                    let mut pile = Pile::new(file);
                    let snap = pile.snapshot().unwrap();
                    let col =
                        Collection::<SimpleArchive>::open(&snap, inv.scratch_collection).unwrap();
                    let facts: TribleSet = snap.collection(col).unwrap().view().unwrap();
                    let scan_id = find!(
                        s: Id,
                        pattern!(&facts, [{ ?s @ metadata::tag: &KIND_SCAN }])
                    )
                    .next()
                    .unwrap();
                    let mut by_path: BTreeMap<String, Id> = BTreeMap::new();
                    for (u, ph) in find!(
                        (u: Id, ph: TextHandle),
                        pattern!(&facts, [
                            { scan_id @ code_attrs::holds: ?u },
                            { ?u @ metadata::tag: &KIND_UNIT, code_attrs::path: ?ph }
                        ])
                    ) {
                        let p = snap.get::<View<str>, UTF8String>(ph).unwrap().to_string();
                        by_path.insert(p, u);
                    }
                    drop(snap);

                    let covered = vec![
                        by_path["src/lib.rs"],
                        by_path["src/importer.rs"],
                        by_path["src/app.rs"],
                    ];
                    let ext = vec![
                        CompilerExternalResolution {
                            site: CompilerSite {
                                unit: by_path["src/importer.rs"],
                                range: (2, 15, 2, 21),
                                role: "call".to_owned(),
                                spelling: "decode".to_owned(),
                            },
                            target: CompilerExternalTarget {
                                crate_name: "fake_json".to_owned(),
                                qualified: "fake_json::decode".to_owned(),
                                kind: "fn".to_owned(),
                            },
                        },
                        CompilerExternalResolution {
                            site: CompilerSite {
                                unit: by_path["src/app.rs"],
                                range: (2, 13, 2, 19),
                                role: "call".to_owned(),
                                spelling: "decode".to_owned(),
                            },
                            target: CompilerExternalTarget {
                                crate_name: "fake_json".to_owned(),
                                qualified: "fake_json::decode".to_owned(),
                                kind: "fn".to_owned(),
                            },
                        },
                    ];
                    let loaded = signing_key_file::load_any(inv.scratch_key).unwrap();
                    faculties::code::navigate::store::stage_compiler_facts(
                        scan_id,
                        &covered,
                        &[],
                        &ext,
                        |frag| {
                            let mut prep = PreparedCollectionCommit::from_fragment(frag);
                            match &loaded {
                                signing_key_file::LoadedKey::Legacy(sk) => {
                                    prep.stage_for(&mut pile, col, sk)
                                        .unwrap()
                                        .finalize()
                                        .unwrap();
                                }
                                signing_key_file::LoadedKey::Typed(signer) => {
                                    prep.commit_keyed(&mut pile, col, signer).unwrap();
                                }
                            }
                            Ok(())
                        },
                    )
                    .unwrap();
                    pile.close().unwrap();
                    Ok(())
                },
                out,
            )
        })
        .expect("code_analyze_rust succeeded");

        // Verify returned JSON summary.
        let summary: serde_json::Value = serde_json::from_str(&text).expect("json summary");
        assert_eq!(summary["covered_units"], json!(3));
        assert_eq!(summary["total_rust_units"], json!(4));
        assert_eq!(summary["external_bindings"], json!(2));
        assert_eq!(summary["kit"], json!("json_kit"));
        assert_eq!(summary["kit_source"], json!("host"));

        // Now query live `code_arch` (with `lean_certificate: true`) through WorkspaceDispatch!
        let dispatch = env.dispatch(None);
        let mut server = open_session(&dispatch);
        let arch = rpc_call(
            &mut server,
            10,
            "code_arch",
            json!({
                "workspace": format!("{:X}", env.ws_id),
                "repo": "demo",
                "at": commit,
                "lean_certificate": true,
                "rules": [{
                    "crate": "fake_json",
                    "allow": ["src/importer.rs"]
                }]
            }),
        );
        assert_ne!(arch["result"]["isError"], json!(true), "{arch}");
        let arch_text = join_content_text(&arch);
        assert!(
            arch_text.contains("coverage: 3/4 Rust units compiler-covered (rustc-v1)"),
            "{arch_text}"
        );
        assert!(arch_text.contains("src/dead.rs"), "{arch_text}");
        assert!(arch_text.contains("src/app.rs"), "{arch_text}");
        assert!(arch_text.contains("import CodeArchCert"), "{arch_text}");
    }

    #[test]
    #[ignore = "requires GRAPH_RUSTC_ARCH_BIN and PINNED_RUSTC_SYSROOT on Sky"]
    fn real_rustc_via_workspace_dispatch_with_pile_kit_and_lean_certificate() {
        let driver = PathBuf::from(
            std::env::var("GRAPH_RUSTC_ARCH_BIN").expect("GRAPH_RUSTC_ARCH_BIN"),
        );
        let sysroot = PathBuf::from(
            std::env::var("PINNED_RUSTC_SYSROOT").expect("PINNED_RUSTC_SYSROOT"),
        );
        let rustc_bin = sysroot.join("bin/rustc");
        let lib_dir = sysroot.join("lib");

        let env = TestEnv::new();
        env.trust_faculty();

        // 1. Build a real external crate `fake_json` as an `.rlib` with pinned rustc 1.98.0.
        let ext_dir = env.dir.path().join("ext_fake_json");
        fs::create_dir_all(&ext_dir).unwrap();
        let ext_rs = ext_dir.join("lib.rs");
        fs::write(
            &ext_rs,
            "pub struct Payload { pub n: u32 }\n\
             pub fn decode(x: u32) -> u32 { x + 10 }\n",
        )
        .unwrap();
        let ext_rlib = ext_dir.join("libfake_json.rlib");
        let out = Command::new(&rustc_bin)
            .env("LD_LIBRARY_PATH", &lib_dir)
            .args([
                "--crate-name",
                "fake_json",
                "--crate-type",
                "rlib",
                "--edition",
                "2021",
                "-o",
            ])
            .arg(&ext_rlib)
            .arg(&ext_rs)
            .output()
            .expect("compile fake_json");
        assert!(
            out.status.success(),
            "rustc fake_json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rlib_bytes = fs::read(&ext_rlib).unwrap();
        let rlib_hash = *blake3::hash(&rlib_bytes).as_bytes();
        let disk_kit = RustDepKit {
            source_digest: rlib_hash,
            direct: BTreeMap::from([("fake_json".to_owned(), "libfake_json.rlib".to_owned())]),
            files: vec![RustKitFile::from_disk(
                "libfake_json.rlib",
                ext_rlib.clone(),
                rlib_hash,
            )],
        };

        // 2. Publish `fake_json_kit` into the workspace's trusted `faculty` collection
        //    keyed to the pinned rustc 1.98.0 toolchain, then DELETE the kit directory from disk!
        let (target_triple, toolchain_version) =
            discover_analyzer_toolchain(Some(&sysroot)).expect("pinned toolchain");
        let faculty_col = env
            .storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                env.storage.open_collection_write_as(
                    writer.store(),
                    FACULTY_SCOPE_ID,
                    &node,
                    runtime,
                )
            })
            .unwrap();
        loaded_faculty::publish_rust_dep_kit(
            &env.storage,
            faculty_col,
            "fake_json_kit",
            &target_triple,
            &toolchain_version,
            &disk_kit,
        )
        .expect("publish pile kit");
        fs::remove_dir_all(&ext_dir).unwrap();
        assert!(!ext_dir.exists(), "kit dir deleted before analysis");

        // 3. Ingest `archdemo` into the workspace's `code` collection, then DELETE the repo from disk!
        let (repo, commit) = env.ingest_repo(
            "archdemo",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"archdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "src/lib.rs",
                    "pub mod importer;\npub mod reexport;\npub mod helper;\npub mod app;\n",
                ),
                ("src/importer/mod.rs", "pub mod json;\n"),
                (
                    "src/importer/json.rs",
                    "pub fn load_allowed(x: u32) -> u32 {\n    my_renamed_json::decode(x)\n}\n",
                ),
                (
                    "src/reexport.rs",
                    "pub use my_renamed_json::decode as parse_alias;\n",
                ),
                (
                    "src/helper.rs",
                    "pub fn pure_math(x: u32) -> u32 {\n    x.wrapping_mul(3)\n}\n\n\
                     pub fn leaky_wrapper(x: u32) -> u32 {\n    my_renamed_json::decode(x)\n}\n",
                ),
                (
                    "src/app.rs",
                    "pub mod fake_json {\n    pub fn decode(x: u32) -> u32 { x + 1 }\n}\n\n\
                     pub fn safe_via_importer(x: u32) -> u32 {\n    crate::importer::json::load_allowed(x)\n}\n\n\
                     pub fn safe_local_shadow(x: u32) -> u32 {\n    fake_json::decode(x)\n}\n\n\
                     pub fn bad_direct(x: u32) -> u32 {\n    my_renamed_json::decode(x)\n}\n\n\
                     pub fn bad_reexport(x: u32) -> u32 {\n    crate::reexport::parse_alias(x)\n}\n\n\
                     pub fn bad_type_use(p: my_renamed_json::Payload) -> u32 {\n    p.n\n}\n\n\
                     pub fn bad_transitive(x: u32) -> u32 {\n    crate::helper::leaky_wrapper(x)\n}\n",
                ),
                ("src/dead_cfg.rs", "pub fn dormant() -> u32 { 99 }\n"),
            ],
        );
        fs::remove_dir_all(&repo).unwrap();
        assert!(!repo.exists(), "repo deleted before analysis");

        // 4. Invoke `code_analyze_rust` over live `WorkspaceDispatch` (with ZERO host kits on disk!).
        let dispatch = env.dispatch(Some(RustcAnalyzerConfig::new(driver, Some(sysroot))));
        let mut server = open_session(&dispatch);
        let ws_hex = format!("{:X}", env.ws_id);

        let analyzed = rpc_call(
            &mut server,
            2,
            "code_analyze_rust",
            json!({
                "workspace": ws_hex,
                "repo": "archdemo",
                "revision": commit,
                "kit": "fake_json_kit",
                "extern_aliases": {"my_renamed_json": "fake_json"}
            }),
        );
        assert_ne!(analyzed["result"]["isError"], json!(true), "{analyzed}");
        let summary: serde_json::Value =
            serde_json::from_str(analyzed["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(summary["covered_units"], json!(6), "{summary}");
        assert_eq!(summary["total_rust_units"], json!(7), "{summary}");
        assert_eq!(summary["kit_source"], json!("pile"), "{summary}");

        // 5. Immediately query `code_arch` with `lean_certificate: true` on the exact same server!
        let arch = rpc_call(
            &mut server,
            3,
            "code_arch",
            json!({
                "workspace": ws_hex,
                "repo": "archdemo",
                "at": commit,
                "lean_certificate": true,
                "rules": [{
                    "crate": "fake_json",
                    "allow": ["src/importer"]
                }]
            }),
        );
        assert_ne!(arch["result"]["isError"], json!(true), "{arch}");
        let parts: Vec<&str> = arch["result"]["content"]
            .as_array()
            .expect("content array")
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect();
        let lean_idx = parts
            .iter()
            .position(|p| p.starts_with("import CodeArchCert"))
            .expect("expected Lean module part starting with `import CodeArchCert`");
        let report_body = parts[..lean_idx].join("\n");
        let lean_module = parts[lean_idx];
        assert!(
            report_body.contains("coverage: 6/7 Rust units compiler-covered (rustc-v1)"),
            "{report_body}"
        );
        assert!(report_body.contains("src/dead_cfg.rs"), "{report_body}");
        assert!(report_body.contains("bad_direct"), "{report_body}");
        assert!(report_body.contains("bad_reexport"), "{report_body}");
        assert!(report_body.contains("bad_type_use"), "{report_body}");
        assert!(report_body.contains("bad_transitive"), "{report_body}");
        assert!(!report_body.contains("safe_via_importer"), "{report_body}");
        assert!(!report_body.contains("safe_local_shadow"), "{report_body}");
        assert!(lean_module.contains("namespace ArchExport"), "{lean_module}");

        // If `LEAN_EXPORT_OUT` is set, dump the verbatim emitted Lean certificate for kernel check!
        if let Ok(out_path) = std::env::var("LEAN_EXPORT_OUT") {
            fs::write(&out_path, lean_module).expect("write LEAN_EXPORT_OUT");
        }
    }
}
