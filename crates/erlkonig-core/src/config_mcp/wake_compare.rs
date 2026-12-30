//! Read-only equal-budget Mini-vs-Nano wake preview over one frozen node snapshot.
//!
//! No model weights are loaded, no GPU/CUDA context is opened, no tokens are sampled,
//! and no pile or collection writes occur. By default only aggregate counts (`Summary`)
//! are returned; `include_private_recall=true` exposes selected journal IDs and
//! selector diagnostics privately for the resident.
use super::*;

use std::path::{Path, PathBuf};

use drive::comparison::{
    Frozen, Limits, MiniChatCodec, MiniEffort, MiniTools, NanoChatCodec, NanoTools, Preflight,
    PreviewFailure, PrivateRecall, PrivateReport, ReadGaps, ReasoningEffort,
    decode_archived_tool_body, load_indexed_mini_codec, load_indexed_nano_codec, load_mini_codec,
    load_nano_codec, parse_model_collection_handle, read_closed_moment_from_facts,
    read_model_pile_snapshot_read_only,
};
use drive::context::{ModelBudget, WakePair, WakeSelection};
use drive::tool_index::ToolPresentation;
use faculties::mcp::catalog::{Catalog, Config as CatalogConfig};
use faculties::orient::render_frozen_wake_supplemental;
use faculties::relations::{SelectorOutcome, resolve_person};
use faculties::schemas::{blockdag, compass, memory, relations, wiki};
use faculties::storage::{FactArchive, Storage, stored_facts_read};
use triblespace::core::collection::{Collection, CollectionHandle, Support};
use triblespace::core::repo::pile::PileSnapshot;

const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 1_048_576;
const DEFAULT_DOING_LIMIT: usize = 5;
const DEFAULT_TODO_LIMIT: usize = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelRef {
    /// Model collection handle (`blake3:<64-hex>` or `<64-hex>`).
    collection: String,
    /// 32-hex model root entity ID inside `collection`.
    root: String,
    /// Optional absolute path to a separate read-only model `.pile`.
    /// When omitted, reads from this node's own frozen snapshot.
    #[serde(default)]
    pile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    workspace: String,
    persona: String,
    system_prompt: String,
    memory_chars: usize,
    /// Optional strictly separate Nano journal allowance (e.g. `240_000`) reported
    /// under `hypothetical_nano_allowance` beside the primary equal-allowance preview.
    #[serde(default)]
    compare_nano_memory_chars: Option<usize>,
    mini_model: ModelRef,
    nano_model: ModelRef,
    #[serde(default)]
    about: Option<String>,
    #[serde(default)]
    archive_tip: Option<String>,
    #[serde(default)]
    resume_note: Option<String>,
    #[serde(default)]
    context_window_tokens: Option<u64>,
    #[serde(default)]
    response_floor_tokens: Option<u64>,
    #[serde(default)]
    mini_initial_token_limit: Option<usize>,
    #[serde(default)]
    nano_initial_token_limit: Option<usize>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    neutral_sealed_min_level: Option<u32>,
    #[serde(default = "default_writable")]
    writable: bool,
    #[serde(default)]
    delegate: bool,
    #[serde(default)]
    include_private_recall: bool,
}

fn default_writable() -> bool {
    true
}

fn parse_exact_id(label: &str, text: &str) -> Result<Id> {
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(mcp::invalid_arguments(format!(
            "{label} must be an exact 32-hex ID"
        )));
    }
    Id::from_hex(text).with_context(|| format!("invalid {label}"))
}

fn parse_effort(raw: Option<&str>) -> Result<(&'static str, MiniEffort, ReasoningEffort)> {
    match raw.unwrap_or("high").trim().to_ascii_lowercase().as_str() {
        "none" => Ok(("none", MiniEffort::None, ReasoningEffort::None)),
        "low" => Ok(("low", MiniEffort::Low, ReasoningEffort::Low)),
        "high" => Ok(("high", MiniEffort::High, ReasoningEffort::High)),
        "max" => Ok(("max", MiniEffort::Max, ReasoningEffort::Max)),
        other => Err(mcp::invalid_arguments(format!(
            "unsupported reasoning_effort {other:?}; expected one of: none, low, high, max"
        ))),
    }
}

/// Collect every collection handle that serves as a workspace destination or
/// non-Models workspace route on this node. Those collections hold general
/// workspace facts and MUST read models through the indexed Rank9 path rather
/// than the legacy whole-collection `view::<TribleSet>()` union reader.
fn workspace_data_collections(view: &ConfigView) -> Result<BTreeSet<CollectionHandle>> {
    let mut collections = BTreeSet::new();
    for id in view.workspace_ids()? {
        if let Some((ws, destination)) = view.saved_workspace(id)? {
            if let Some(dest) = destination {
                collections.insert(dest);
            }
            for (&role, &root) in &ws.routes {
                if role != faculties::schemas::models::COLLECTION_SCOPE_ID {
                    collections.insert(root);
                }
            }
        }
    }
    Ok(collections)
}

/// Resolve the snapshot and whether to use the indexed Rank9 model reader for
/// one `ModelRef`:
/// - `pile: None` + workspace collection -> owner's frozen snapshot + indexed reader (required).
/// - `pile: None` + distinct dedicated Models collection -> owner's frozen snapshot + legacy reader
///   (dedicated Models collections such as Stars' `a741de5e` may lack Rank9).
/// - `pile: Some(path)` pointing to the owner's own pile -> refused (no second open, no legacy union).
/// - `pile: Some(path)` naming a workspace collection -> refused (never select legacy union on workspace).
/// - `pile: Some(path)` dedicated standalone model pile -> read-only open + legacy reader (rollback).
fn open_model_store(
    snapshot: &PileSnapshot,
    model: &ModelRef,
    collection: CollectionHandle,
    ws_collections: &BTreeSet<CollectionHandle>,
    owner_meta: &std::fs::Metadata,
) -> Result<(PileSnapshot, bool)> {
    let is_workspace_collection = ws_collections.contains(&collection);
    match &model.pile {
        None => Ok((snapshot.clone(), is_workspace_collection)),
        Some(path_str) => {
            let path = Path::new(path_str);
            if !path.is_absolute() {
                return Err(mcp::invalid_arguments(
                    "model pile path must be an absolute path",
                ));
            }
            let explicit_meta = std::fs::metadata(path)
                .with_context(|| format!("stat model pile {}", path.display()))?;
            if crate::node_store::external_import::same_backing_file(owner_meta, &explicit_meta) {
                return Err(mcp::invalid_arguments(
                    "model pile path points to this node's own pile; omit pile to use the owner's frozen snapshot",
                ));
            }
            if is_workspace_collection {
                return Err(mcp::invalid_arguments(
                    "workspace collection cannot be opened via explicit model.pile path; omit pile to use the owner's indexed workspace snapshot",
                ));
            }
            Ok((read_model_pile_snapshot_read_only(path)?, false))
        }
    }
}

struct CachedCollection {
    collection: Collection<blobencodings::SimpleArchive>,
    facts: FactArchive,
    unread: Support<blobencodings::SimpleArchive>,
}

/// Per-collection cache over ONE frozen snapshot so unified single-collection
/// workspaces (`D_private`) open Rank9 once and count each uncovered foundation
/// once rather than once per role.
struct SnapshotCache<'a> {
    snapshot: &'a PileSnapshot,
    entries: BTreeMap<CollectionHandle, CachedCollection>,
    counted_uncovered: BTreeSet<(CollectionHandle, [u8; 32])>,
    gaps: ReadGaps,
}

impl<'a> SnapshotCache<'a> {
    fn new(snapshot: &'a PileSnapshot) -> Self {
        Self {
            snapshot,
            entries: BTreeMap::new(),
            counted_uncovered: BTreeSet::new(),
            gaps: ReadGaps::default(),
        }
    }

    fn record_uncovered_pairs(&mut self, pairs: impl IntoIterator<Item = (CollectionHandle, [u8; 32])>) {
        for key in pairs {
            if self.counted_uncovered.insert(key) {
                self.gaps.uncovered_foundations += 1;
            }
        }
    }

    fn ensure_facts(&mut self, root: CollectionHandle, label: &str) -> Result<()> {
        if self.entries.contains_key(&root) {
            return Ok(());
        }
        let collection = Collection::<blobencodings::SimpleArchive>::open(self.snapshot, root)
            .with_context(|| format!("cannot open workspace {label} collection"))?;
        let (facts, unread) = stored_facts_read(self.snapshot, collection)
            .with_context(|| format!("cannot read workspace {label} collection"))?;
        let keys: Vec<_> = unread.members().map(|m| (root, m.raw)).collect();
        self.record_uncovered_pairs(keys);
        self.entries.insert(
            root,
            CachedCollection {
                collection,
                facts,
                unread,
            },
        );
        Ok(())
    }

    fn facts_for_route(
        &mut self,
        routes: &BTreeMap<Id, CollectionHandle>,
        scope: Id,
        label: &str,
    ) -> Result<Option<CollectionHandle>> {
        let Some(&root) = routes.get(&scope) else {
            return Ok(None);
        };
        self.ensure_facts(root, label)?;
        Ok(Some(root))
    }

    fn facts(&self, root: CollectionHandle) -> &FactArchive {
        &self.entries[&root].facts
    }

    fn entry_tuple(
        &self,
        root: CollectionHandle,
    ) -> (
        Collection<blobencodings::SimpleArchive>,
        &FactArchive,
        &Support<blobencodings::SimpleArchive>,
    ) {
        let e = &self.entries[&root];
        (e.collection, &e.facts, &e.unread)
    }
}

fn build_knowledge_and_goals_pairs(
    cache: &mut SnapshotCache<'_>,
    routes: &BTreeMap<Id, CollectionHandle>,
    about: Option<&str>,
    preferred_author: Option<Id>,
    memory_budget_chars: usize,
) -> Result<Vec<WakePair>> {
    let knowledge_root = cache.facts_for_route(routes, wiki::DEFAULT_SCOPE_ID, "Knowledge")?;
    let goals_root = cache.facts_for_route(routes, compass::DEFAULT_SCOPE_ID, "Goals")?;

    let supplemental = render_frozen_wake_supplemental(
        cache.snapshot,
        knowledge_root.map(|r| cache.entry_tuple(r)),
        goals_root.map(|r| cache.entry_tuple(r)),
        about,
        preferred_author,
        memory_budget_chars,
        DEFAULT_DOING_LIMIT,
        DEFAULT_TODO_LIMIT,
    )?;

    cache.record_uncovered_pairs(supplemental.uncovered_foundations);
    cache.gaps.missing_blobs += supplemental.missing_blobs;
    cache.gaps.unavailable_attachments += supplemental.unavailable_attachments;

    Ok(supplemental
        .pairs
        .into_iter()
        .map(|(command, output)| WakePair {
            command,
            output,
            range: None,
            sealed: false,
            sealed_level: None,
            visual_impressions: Vec::new(),
        })
        .collect())
}

fn presentation_label(p: ToolPresentation) -> &'static str {
    match p {
        ToolPresentation::Indexed => "indexed",
        ToolPresentation::Full => "full",
    }
}

fn preflight_json(p: &Preflight) -> Value {
    json!({
        "memory_chars": p.memory_chars,
        "prompt_tokens": p.prompt_tokens,
        "window_tokens": p.window_tokens,
        "remaining_window_tokens": p.remaining_tokens,
        "effective_limit": p.effective_limit,
        "response_floor": p.response_floor,
        "max_prompt_tokens": p.max_prompt_tokens,
        "policy_headroom_tokens": p.policy_headroom_tokens(),
        "fits": p.fits,
        "restored_items": p.restored_items,
        "omitted_items": p.omitted_items,
        "omitted_chars": p.omitted_chars,
        "presentation": presentation_label(p.presentation),
        "tools": p.tools,
    })
}

fn ids_json(ids: &[Id]) -> Vec<String> {
    ids.iter().map(|id| format!("{id:X}")).collect()
}

fn pairs_json(pairs: &[(Id, Id)]) -> Vec<[String; 2]> {
    pairs
        .iter()
        .map(|(a, b)| [format!("{a:X}"), format!("{b:X}")])
        .collect()
}

fn private_recall_json(recall: &PrivateRecall) -> Value {
    json!({
        "kept": ids_json(&recall.kept),
        "dropped": ids_json(&recall.dropped),
        "introduced": ids_json(&recall.introduced),
        "alternate": pairs_json(&recall.alternate),
        "coarser": pairs_json(&recall.coarser),
        "finer": pairs_json(&recall.finer),
        "unknown_span": ids_json(&recall.unknown_span),
    })
}

fn report_json(report: &PrivateReport, include_private_recall: bool) -> Value {
    let s = &report.summary;
    let mut obj = json!({
        "mini": preflight_json(&s.mini),
        "nano": preflight_json(&s.nano),
        "tools_diff": {
            "mini_only_tools": s.mini_only_tools,
            "nano_only_tools": s.nano_only_tools,
        },
        "selected_journal_entries": {
            "kept": s.kept,
            "dropped": s.dropped,
            "introduced": s.introduced,
            "alternate_pairs": s.alternate_pairs,
            "coarser_pairs": s.coarser_pairs,
            "finer_pairs": s.finer_pairs,
            "unknown_spans": s.unknown_spans,
        },
        "source_gaps": {
            "uncovered_foundations": s.source_gaps.uncovered_foundations,
            "missing_blobs": s.source_gaps.missing_blobs,
            "unavailable_attachments": s.source_gaps.unavailable_attachments,
            "unavailable_journal_summaries": s.unavailable_journal_summaries,
        },
        "diagnostic_lines": {
            "mini": s.diagnostic_lines[0],
            "nano": s.diagnostic_lines[1],
        },
    });
    if include_private_recall {
        obj["private_recall"] = private_recall_json(&report.recall);
        obj["diagnostics"] = json!({
            "mini": report.diagnostics[0],
            "nano": report.diagnostics[1],
        });
    }
    obj
}

fn strip_private_preview_error(error: anyhow::Error) -> anyhow::Error {
    if let Some(failure) = error.downcast_ref::<PreviewFailure>() {
        anyhow::anyhow!("{failure}")
    } else {
        error
    }
}

struct PreparedInputs<'a> {
    workspace_id: Id,
    effort_label: &'static str,
    mini_effort: MiniEffort,
    nano_effort: ReasoningEffort,
    prompt_budget: usize,
    budget: ModelBudget,
    archive_tip: Option<Id>,
    preferred_author: Option<Id>,
    cache: SnapshotCache<'a>,
    memory_root: CollectionHandle,
    knowledge_and_goals: Vec<WakePair>,
    moment: Vec<drive::mind::ContextItem>,
    mini_tools: MiniTools,
    nano_tools: NanoTools,
}

fn prepare_frozen_inputs<'a>(view: &'a ConfigView, args: &Request) -> Result<PreparedInputs<'a>> {
    if args.persona.trim().is_empty() {
        return Err(mcp::invalid_arguments("persona must not be empty"));
    }
    if args.system_prompt.trim().is_empty() {
        return Err(mcp::invalid_arguments("system_prompt must not be empty"));
    }
    let (effort_label, mini_effort, nano_effort) = parse_effort(args.reasoning_effort.as_deref())?;
    let window_tokens = args
        .context_window_tokens
        .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS);
    if window_tokens == 0 {
        return Err(mcp::invalid_arguments(
            "context_window_tokens must be positive",
        ));
    }
    let prompt_budget = usize::try_from(window_tokens)
        .context("context_window_tokens exceeds platform address size")?;
    let mut budget = ModelBudget::for_window(window_tokens);
    if let Some(floor) = args.response_floor_tokens {
        budget.response_floor_tokens = floor;
    }

    let workspace_id = revision(&args.workspace)?;
    let workspace = view
        .runtime_workspace(workspace_id)?
        .context("workspace is not current")?;
    let archive_tip = args
        .archive_tip
        .as_deref()
        .map(|s| parse_exact_id("archive_tip", s))
        .transpose()?;

    let snapshot = view.observed.snapshot();
    let mut cache = SnapshotCache::new(snapshot);

    let memory_root = cache
        .facts_for_route(&workspace.routes, memory::DEFAULT_SCOPE_ID, "Memory")?
        .context("workspace has no Memory route")?;

    let preferred_author = if let Some(rel_root) =
        cache.facts_for_route(&workspace.routes, relations::DEFAULT_SCOPE_ID, "Relations")?
    {
        match resolve_person(snapshot, cache.facts(rel_root), &args.persona, true)? {
            SelectorOutcome::Missing => None,
            outcome => Some(outcome.require_unique("person", &args.persona)?),
        }
    } else {
        None
    };

    let knowledge_and_goals = build_knowledge_and_goals_pairs(
        &mut cache,
        &workspace.routes,
        args.about.as_deref(),
        preferred_author,
        args.memory_chars,
    )?;

    let virtual_path = PathBuf::from("/never-opened-wake-compare.pile");
    let writable = args.writable;
    let delegate = args.delegate;
    let catalog = Catalog::with_native_storage(
        CatalogConfig::new(&virtual_path),
        Storage::shared(virtual_path, None),
    )
    .restrict_native_tools(move |name| {
        faculties::spawn::declaration::allows_tool(writable, delegate, name)
    });
    let mini_tools = drive::mini::select_workspace_tools(&catalog)?;
    let nano_tools = drive::nano::select_workspace_tools(&catalog)?;

    let moment = if let Some(tail) = archive_tip {
        let archive_root = cache
            .facts_for_route(&workspace.routes, blockdag::DEFAULT_SCOPE_ID, "Archive")?
            .context("workspace has no Archive route")?;
        read_closed_moment_from_facts(
            cache.facts(archive_root),
            snapshot,
            tail,
            &args.persona,
            &|body| {
                decode_archived_tool_body(&mini_tools, body)
                    .map_err(|_| anyhow::anyhow!("archived tool-call decode failed"))
            },
        )?
    } else {
        Vec::new()
    };

    Ok(PreparedInputs {
        workspace_id,
        effort_label,
        mini_effort,
        nano_effort,
        prompt_budget,
        budget,
        archive_tip,
        preferred_author,
        cache,
        memory_root,
        knowledge_and_goals,
        moment,
        mini_tools,
        nano_tools,
    })
}

fn finish_compare(
    args: &Request,
    prep: &PreparedInputs<'_>,
    mini_codec: &MiniChatCodec,
    nano_codec: &NanoChatCodec,
) -> Result<Value> {
    let selection = WakeSelection {
        about: args.about.clone(),
        preferred_author: prep.preferred_author,
        neutral_sealed_min_level: args.neutral_sealed_min_level.or(Some(1)),
        legacy_orient: false,
        visual_impression_model_root: None,
        visual_impression_hidden: None,
    };

    let frozen = Frozen {
        memory: prep.cache.facts(prep.memory_root),
        reader: prep.cache.snapshot,
        selection: &selection,
        scores: None,
        system: &args.system_prompt,
        persona: &args.persona,
        knowledge_and_goals: &prep.knowledge_and_goals,
        moment: &prep.moment,
        resume_note: args.resume_note.as_deref(),
        gaps: prep.cache.gaps,
    };

    let mini_limits = Limits {
        memory_chars: args.memory_chars,
        budget: prep.budget,
        initial_token_limit: args.mini_initial_token_limit,
    };
    let equal_nano_limits = Limits {
        memory_chars: args.memory_chars,
        budget: prep.budget,
        initial_token_limit: args.nano_initial_token_limit,
    };

    let equal_report = frozen
        .compare(
            mini_codec,
            mini_limits,
            nano_codec,
            &prep.nano_tools,
            prep.nano_effort,
            equal_nano_limits,
        )
        .map_err(strip_private_preview_error)?;

    let hypothetical_nano = if let Some(hyp_chars) = args.compare_nano_memory_chars {
        let hyp_limits = Limits {
            memory_chars: hyp_chars,
            budget: prep.budget,
            initial_token_limit: args.nano_initial_token_limit,
        };
        let hyp_report = frozen
            .compare(
                mini_codec,
                mini_limits,
                nano_codec,
                &prep.nano_tools,
                prep.nano_effort,
                hyp_limits,
            )
            .map_err(strip_private_preview_error)?;
        let mut hyp_obj = report_json(&hyp_report, args.include_private_recall);
        // Knowledge beliefs/topic readings and Goals stay fixed at the primary allowance
        // so the hypothetical arm isolates journal allowance; surface both topic-reading
        // allowances (`min(40_000, budget_chars / 2)`) explicitly so small-allowance diffs
        // (e.g. 8_000 -> 0) are never confused with a separately rendered wake.
        hyp_obj["knowledge_and_goals_fixed_at_primary_allowance"] = json!(true);
        hyp_obj["primary_topic_allowance_chars"] = json!(40_000usize.min(args.memory_chars / 2));
        hyp_obj["hypothetical_topic_allowance_chars"] = json!(40_000usize.min(hyp_chars / 2));
        Some(hyp_obj)
    } else {
        None
    };

    Ok(json!({
        "workspace": format!("{:X}", prep.workspace_id),
        "persona": args.persona,
        "archive_tip": prep.archive_tip.map(|id| format!("{id:X}")),
        "reasoning_effort": prep.effort_label,
        "include_private_recall": args.include_private_recall,
        "private_recall_omitted": !args.include_private_recall,
        "equal_allowance": report_json(&equal_report, args.include_private_recall),
        "hypothetical_nano_allowance": hypothetical_nano,
    }))
}

pub(super) fn inspect(
    view: &ConfigView,
    args: Request,
    owner_meta: &std::fs::Metadata,
) -> Result<Value> {
    let mini_collection = parse_model_collection_handle(&args.mini_model.collection)
        .map_err(|e| mcp::invalid_arguments(format!("invalid mini_model.collection: {e}")))?;
    let mini_root = parse_exact_id("mini_model.root", &args.mini_model.root)?;
    let nano_collection = parse_model_collection_handle(&args.nano_model.collection)
        .map_err(|e| mcp::invalid_arguments(format!("invalid nano_model.collection: {e}")))?;
    let nano_root = parse_exact_id("nano_model.root", &args.nano_model.root)?;

    let ws_collections = workspace_data_collections(view)?;
    let prep = prepare_frozen_inputs(view, &args)?;
    let (mini_store, mini_indexed) = open_model_store(
        prep.cache.snapshot,
        &args.mini_model,
        mini_collection,
        &ws_collections,
        owner_meta,
    )?;
    let mini_codec = if mini_indexed {
        load_indexed_mini_codec(
            &mini_store,
            mini_collection,
            mini_root,
            prep.mini_tools.clone(),
            prep.mini_effort,
            prep.prompt_budget,
        )?
    } else {
        load_mini_codec(
            &mini_store,
            mini_collection,
            mini_root,
            prep.mini_tools.clone(),
            prep.mini_effort,
            prep.prompt_budget,
        )?
    };
    let (nano_store, nano_indexed) = open_model_store(
        prep.cache.snapshot,
        &args.nano_model,
        nano_collection,
        &ws_collections,
        owner_meta,
    )?;
    let nano_codec = if nano_indexed {
        load_indexed_nano_codec(
            &nano_store,
            nano_collection,
            nano_root,
            prep.prompt_budget,
        )?
    } else {
        load_nano_codec(
            &nano_store,
            nano_collection,
            nano_root,
            prep.prompt_budget,
        )?
    };
    finish_compare(&args, &prep, &mini_codec, &nano_codec)
}

#[cfg(test)]
pub(super) fn inspect_with_synthetic_codecs(view: &ConfigView, args: Request) -> Result<Value> {
    let prep = prepare_frozen_inputs(view, &args)?;
    let (mini_codec, nano_codec) = drive::comparison::synthetic_byte_codecs(
        prep.mini_tools.clone(),
        prep.mini_effort,
        prep.prompt_budget,
    )?;
    finish_compare(&args, &prep, &mini_codec, &nano_codec)
}

#[cfg(test)]
pub(super) fn preview_knowledge_and_goals_pairs(
    view: &ConfigView,
    args: &Request,
) -> Result<Vec<(String, String)>> {
    let prep = prepare_frozen_inputs(view, args)?;
    Ok(prep
        .knowledge_and_goals
        .into_iter()
        .map(|p| (p.command, p.output))
        .collect())
}
