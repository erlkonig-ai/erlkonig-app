//! Pure-pile, Secrets-independent Profiles faculty tools (`profiles_list`,
//! `profiles_use`, `profiles_set`, `profiles_unset`, `profiles_secret_unset`,
//! `profiles_reconcile`) as a native Rust guest.
//!
//! Leaves `profiles_show` (`show_secrets` decryption), `profiles_add`
//! (`model_secret_version` Secrets existence check), and `profiles_secret_set`
//! (Secrets sealing / existence check) on built-in Rust — zero `SECRETS_ROLE`
//! dependency.
//!
//! Preserves exact open-world TribleSpace observation-DAG frontier resolution
//! (`Missing`, `Unique`, `Agreed`, `Forked`), `KIND_LIVE_RECORD` gating
//! (historical plaintext remains inert), multi-reading fork surfacing,
//! tolerant `profiles_list` (unread-foundation notes surfaced by `host_abi`),
//! strict complete-read writes via `Host::require_complete`, idempotent
//! no-op updates, and byte-for-byte parity with hosted `faculties::profiles`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, U256BE},
    Fragment, Inline, IntoInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/headspace.rs"]
mod headspace_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/cognition.rs"]
mod cognition_schema;

use cognition_schema::DEFAULT_SCOPE_ID as COGNITION_SCOPE_ID;
use headspace_schema::{
    playground_config, DEFAULT_AUTHOR, DEFAULT_AUTHOR_ROLE, DEFAULT_BASE_URL,
    DEFAULT_CHARS_PER_TOKEN, DEFAULT_CONTEXT_SAFETY_MARGIN_TOKENS, DEFAULT_CONTEXT_WINDOW_TOKENS,
    DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_MODEL, DEFAULT_POLL_MS, DEFAULT_SCOPE_ID as PROFILES_SCOPE,
    DEFAULT_STREAM, DEFAULT_SYSTEM_PROMPT, KIND_CONFIG_ID, KIND_LIVE_RECORD, KIND_MODEL_PROFILE_ID,
    KIND_PROFILE_ANCHOR_ID,
};

type TextHandle = Inline<Handle<UTF8String>>;
type CountValue = Inline<U256BE>;

erlkonig_guest::export_faculty! {
    "erlkonig_profiles_list" => list,
    "erlkonig_profiles_use" => use_profile,
    "erlkonig_profiles_set" => set_profile_field,
    "erlkonig_profiles_unset" => unset_profile_field,
    "erlkonig_profiles_secret_unset" => secret_unset,
    "erlkonig_profiles_reconcile" => reconcile,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProfileValue {
    anchor: Id,
    name: String,
    model: String,
    base_url: String,
    model_secret_version: Option<Id>,
    reasoning_effort: Option<String>,
    stream: bool,
    context_window_tokens: u64,
    max_output_tokens: u64,
    context_safety_margin_tokens: u64,
    chars_per_token: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ConfigValue {
    active_profile: Id,
    system_prompt: String,
    cognition_scope: Id,
    author: String,
    author_role: String,
    persona: Option<Id>,
    poll_ms: u64,
    tavily_secret_version: Option<Id>,
    exa_secret_version: Option<Id>,
    exec_default_cwd: Option<String>,
    exec_sandbox_profile: Option<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Snapshot<T> {
    id: Id,
    value: T,
    predecessors: Vec<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Resolution<T> {
    Missing,
    Unique(Snapshot<T>),
    Agreed(Vec<Snapshot<T>>),
    Forked(Vec<Snapshot<T>>),
}

impl<T> Resolution<T> {
    fn head_ids(&self) -> Vec<Id> {
        match self {
            Self::Missing => Vec::new(),
            Self::Unique(snapshot) => vec![snapshot.id],
            Self::Agreed(snapshots) | Self::Forked(snapshots) => {
                snapshots.iter().map(|snapshot| snapshot.id).collect()
            }
        }
    }

    fn settled_value(&self, label: &str) -> Result<Option<&T>, String> {
        match self {
            Self::Missing => Ok(None),
            Self::Unique(snapshot) => Ok(Some(&snapshot.value)),
            Self::Agreed(snapshots) => Ok(snapshots.first().map(|snapshot| &snapshot.value)),
            Self::Forked(snapshots) => Err(format!(
                "{label} is forked across heads {}",
                format_ids(snapshots.iter().map(|snapshot| snapshot.id))
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SecretRole {
    Model,
    Tavily,
    Exa,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CurrentProfileRow {
    id: Id,
    anchor: Id,
    name: TextHandle,
    model: TextHandle,
    base_url: TextHandle,
    stream: u64,
    context_window_tokens: u64,
    max_output_tokens: u64,
    context_safety_margin_tokens: u64,
    chars_per_token: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CurrentConfigRow {
    id: Id,
    active_profile: Id,
    system_prompt: TextHandle,
    cognition_scope: Id,
    author: TextHandle,
    author_role: TextHandle,
    poll_ms: u64,
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn format_ids(ids: impl IntoIterator<Item = Id>) -> String {
    ids.into_iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_snapshot_ids(ids: impl IntoIterator<Item = Id>) -> String {
    ids.into_iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn bool_count(value: bool) -> CountValue {
    if value { 1u64 } else { 0u64 }.to_inline()
}

fn optional_variants<T: Copy + Ord>(values: impl IntoIterator<Item = T>) -> Vec<Option<T>> {
    let values: BTreeSet<_> = values.into_iter().collect();
    if values.is_empty() {
        vec![None]
    } else {
        values.into_iter().map(Some).collect()
    }
}

fn load_text_from(reader: &impl BlobStoreGet, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = reader.get(handle).map_err(|err| {
        format!(
            "read Profiles text payload {}: {err}",
            hex_encode(&handle.raw)
        )
    })?;
    Ok(view.to_string())
}

fn direct_predecessors<P>(facts: &P, id: Id) -> Vec<Id>
where
    P: TriblePattern + ?Sized,
{
    sorted_ids(find!(
        predecessor: Id,
        pattern!(facts, [{ id @ metadata::supersedes: ?predecessor }])
    ))
}

fn typed_frontier<P>(facts: &P, candidates: &BTreeSet<Id>) -> BTreeSet<Id>
where
    P: TriblePattern + ?Sized,
{
    let mut superseded = BTreeSet::new();
    for successor in candidates {
        superseded.extend(
            find!(
                predecessor: Id,
                pattern!(facts, [{ successor @ metadata::supersedes: ?predecessor }])
            )
            .filter(|predecessor| candidates.contains(predecessor)),
        );
    }
    candidates.difference(&superseded).copied().collect()
}

fn resolve_variants<T: Clone + Eq>(snapshots: Vec<Snapshot<T>>) -> Resolution<T> {
    match snapshots.as_slice() {
        [] => Resolution::Missing,
        [snapshot] => Resolution::Unique(snapshot.clone()),
        _ if snapshots
            .iter()
            .all(|snapshot| snapshot.value == snapshots[0].value) =>
        {
            Resolution::Agreed(snapshots)
        }
        _ => Resolution::Forked(snapshots),
    }
}

fn current_profile_rows<P>(facts: &P, anchor: Id) -> BTreeSet<CurrentProfileRow>
where
    P: TriblePattern + ?Sized,
{
    find!(
        (
            id: Id,
            name: TextHandle,
            model: TextHandle,
            base_url: TextHandle,
            stream: u64,
            context_window_tokens: u64,
            max_output_tokens: u64,
            context_safety_margin_tokens: u64,
            chars_per_token: u64
        ),
        pattern!(facts, [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_MODEL_PROFILE_ID,
                playground_config::model_profile_id: &anchor,
                metadata::name: ?name,
                playground_config::model_name: ?model,
                playground_config::model_base_url: ?base_url,
                playground_config::model_stream: ?stream,
                playground_config::model_context_window_tokens: ?context_window_tokens,
                playground_config::model_max_output_tokens: ?max_output_tokens,
                playground_config::model_context_safety_margin_tokens: ?context_safety_margin_tokens,
                playground_config::model_chars_per_token: ?chars_per_token,
        }])
    )
    .filter_map(
        |(
            id,
            name,
            model,
            base_url,
            stream,
            context_window_tokens,
            max_output_tokens,
            context_safety_margin_tokens,
            chars_per_token,
        )| {
            (stream <= 1).then_some(CurrentProfileRow {
                id,
                anchor,
                name,
                model,
                base_url,
                stream,
                context_window_tokens,
                max_output_tokens,
                context_safety_margin_tokens,
                chars_per_token,
            })
        },
    )
    .collect()
}

fn profile_readings<P>(
    reader: &impl BlobStoreGet,
    facts: &P,
    rows: &BTreeSet<CurrentProfileRow>,
    id: Id,
) -> Result<Vec<Snapshot<ProfileValue>>, String>
where
    P: TriblePattern + ?Sized,
{
    let mut snapshots = Vec::new();
    let predecessors = direct_predecessors(facts, id);
    let model_secrets = optional_variants(find!(
        value: Id,
        pattern!(facts, [{ id @ playground_config::model_secret_version: ?value }])
    ));
    let reasoning_efforts = optional_variants(find!(
        value: TextHandle,
        pattern!(facts, [{ id @ playground_config::model_reasoning_effort: ?value }])
    ));
    for row in rows.iter().filter(|row| row.id == id) {
        let name = load_text_from(reader, row.name)?;
        let model = load_text_from(reader, row.model)?;
        let base_url = load_text_from(reader, row.base_url)?;
        for model_secret_version in &model_secrets {
            for reasoning_effort in &reasoning_efforts {
                let value = ProfileValue {
                    anchor: row.anchor,
                    name: name.clone(),
                    model: model.clone(),
                    base_url: base_url.clone(),
                    model_secret_version: *model_secret_version,
                    reasoning_effort: reasoning_effort
                        .map(|handle| load_text_from(reader, handle))
                        .transpose()?,
                    stream: row.stream == 1,
                    context_window_tokens: row.context_window_tokens,
                    max_output_tokens: row.max_output_tokens,
                    context_safety_margin_tokens: row.context_safety_margin_tokens,
                    chars_per_token: row.chars_per_token,
                };
                let snapshot = Snapshot {
                    id,
                    value,
                    predecessors: predecessors.clone(),
                };
                if !snapshots.contains(&snapshot) {
                    snapshots.push(snapshot);
                }
            }
        }
    }
    Ok(snapshots)
}

fn current_profile<P>(
    reader: &impl BlobStoreGet,
    facts: &P,
    anchor: Id,
) -> Result<Resolution<ProfileValue>, String>
where
    P: TriblePattern + ?Sized,
{
    let rows = current_profile_rows(facts, anchor);
    let candidates = rows.iter().map(|row| row.id).collect::<BTreeSet<_>>();
    let mut snapshots = Vec::new();
    for id in typed_frontier(facts, &candidates) {
        for snapshot in profile_readings(reader, facts, &rows, id)? {
            if !snapshots.contains(&snapshot) {
                snapshots.push(snapshot);
            }
        }
    }
    Ok(resolve_variants(snapshots))
}

fn current_profiles<P>(
    reader: &impl BlobStoreGet,
    facts: &P,
) -> Result<BTreeMap<Id, Resolution<ProfileValue>>, String>
where
    P: TriblePattern + ?Sized,
{
    let declared = find!(
        anchor: Id,
        pattern!(facts, [{
            ?anchor @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_PROFILE_ANCHOR_ID,
        }])
    );
    let referenced = find!(
        anchor: Id,
        pattern!(facts, [{
            _?snapshot @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_MODEL_PROFILE_ID,
                playground_config::model_profile_id: ?anchor,
        }])
    );
    declared
        .chain(referenced)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|anchor| current_profile(reader, facts, anchor).map(|profile| (anchor, profile)))
        .collect()
}

fn current_config_rows<P>(facts: &P) -> BTreeSet<CurrentConfigRow>
where
    P: TriblePattern + ?Sized,
{
    find!(
        (
            id: Id,
            active_profile: Id,
            system_prompt: TextHandle,
            cognition_scope: Id,
            author: TextHandle,
            author_role: TextHandle,
            poll_ms: u64
        ),
        pattern!(facts, [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_CONFIG_ID,
                playground_config::active_model_profile_id: ?active_profile,
                playground_config::system_prompt: ?system_prompt,
                playground_config::cognition_scope: ?cognition_scope,
                playground_config::author: ?author,
                playground_config::author_role: ?author_role,
                playground_config::poll_ms: ?poll_ms,
        }])
    )
    .map(
        |(id, active_profile, system_prompt, cognition_scope, author, author_role, poll_ms)| {
            CurrentConfigRow {
                id,
                active_profile,
                system_prompt,
                cognition_scope,
                author,
                author_role,
                poll_ms,
            }
        },
    )
    .collect()
}

fn config_readings<P>(
    reader: &impl BlobStoreGet,
    facts: &P,
    rows: &BTreeSet<CurrentConfigRow>,
    id: Id,
) -> Result<Vec<Snapshot<ConfigValue>>, String>
where
    P: TriblePattern + ?Sized,
{
    let mut snapshots = Vec::new();
    let predecessors = direct_predecessors(facts, id);
    let personas = optional_variants(find!(
        value: Id,
        pattern!(facts, [{ id @ playground_config::persona_id: ?value }])
    ));
    let tavily_secrets = optional_variants(find!(
        value: Id,
        pattern!(facts, [{ id @ playground_config::tavily_secret_version: ?value }])
    ));
    let exa_secrets = optional_variants(find!(
        value: Id,
        pattern!(facts, [{ id @ playground_config::exa_secret_version: ?value }])
    ));
    let exec_cwds = optional_variants(find!(
        value: TextHandle,
        pattern!(facts, [{ id @ playground_config::exec_default_cwd: ?value }])
    ));
    let sandbox_profiles = optional_variants(find!(
        value: Id,
        pattern!(facts, [{ id @ playground_config::exec_sandbox_profile: ?value }])
    ));
    for row in rows.iter().filter(|row| row.id == id) {
        let system_prompt = load_text_from(reader, row.system_prompt)?;
        let author = load_text_from(reader, row.author)?;
        let author_role = load_text_from(reader, row.author_role)?;
        for persona in &personas {
            for tavily_secret_version in &tavily_secrets {
                for exa_secret_version in &exa_secrets {
                    for exec_cwd in &exec_cwds {
                        for exec_sandbox_profile in &sandbox_profiles {
                            let value = ConfigValue {
                                active_profile: row.active_profile,
                                system_prompt: system_prompt.clone(),
                                cognition_scope: row.cognition_scope,
                                author: author.clone(),
                                author_role: author_role.clone(),
                                persona: *persona,
                                poll_ms: row.poll_ms,
                                tavily_secret_version: *tavily_secret_version,
                                exa_secret_version: *exa_secret_version,
                                exec_default_cwd: exec_cwd
                                    .map(|handle| load_text_from(reader, handle))
                                    .transpose()?,
                                exec_sandbox_profile: *exec_sandbox_profile,
                            };
                            let snapshot = Snapshot {
                                id,
                                value,
                                predecessors: predecessors.clone(),
                            };
                            if !snapshots.contains(&snapshot) {
                                snapshots.push(snapshot);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(snapshots)
}

fn current_config<P>(
    reader: &impl BlobStoreGet,
    facts: &P,
) -> Result<Resolution<ConfigValue>, String>
where
    P: TriblePattern + ?Sized,
{
    let rows = current_config_rows(facts);
    let candidates = rows.iter().map(|row| row.id).collect::<BTreeSet<_>>();
    let mut snapshots = Vec::new();
    for id in typed_frontier(facts, &candidates) {
        for snapshot in config_readings(reader, facts, &rows, id)? {
            if !snapshots.contains(&snapshot) {
                snapshots.push(snapshot);
            }
        }
    }
    Ok(resolve_variants(snapshots))
}

fn snapshot_ids<P>(facts: &P) -> BTreeSet<Id>
where
    P: TriblePattern + ?Sized,
{
    let anchors = find!(
        anchor: Id,
        pattern!(facts, [{
            _?snapshot @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_MODEL_PROFILE_ID,
                playground_config::model_profile_id: ?anchor,
        }])
    )
    .collect::<BTreeSet<_>>();
    let mut ids = current_config_rows(facts)
        .into_iter()
        .map(|row| row.id)
        .collect::<BTreeSet<_>>();
    for anchor in anchors {
        ids.extend(
            current_profile_rows(facts, anchor)
                .into_iter()
                .map(|row| row.id),
        );
    }
    ids
}

fn resolve_id_prefix(input: &str, candidates: impl IntoIterator<Item = Id>) -> Result<Id, String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("empty id".to_owned());
    }
    if trimmed.len() == 32 {
        return Id::from_hex(&trimmed).ok_or_else(|| format!("invalid id '{trimmed}'"));
    }
    let mut matches = BTreeSet::new();
    for id in candidates {
        if format!("{id:x}").starts_with(&trimmed) {
            matches.insert(id);
        }
    }
    match matches.len() {
        0 => Err(format!("no id starts with '{trimmed}'")),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => Err(format!(
            "{n} matches for prefix '{trimmed}'; provide a longer prefix"
        )),
    }
}

fn default_profile(anchor: Id, name: impl Into<String>) -> ProfileValue {
    ProfileValue {
        anchor,
        name: name.into(),
        model: DEFAULT_MODEL.to_owned(),
        base_url: DEFAULT_BASE_URL.to_owned(),
        model_secret_version: None,
        reasoning_effort: None,
        stream: DEFAULT_STREAM,
        context_window_tokens: DEFAULT_CONTEXT_WINDOW_TOKENS,
        max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        context_safety_margin_tokens: DEFAULT_CONTEXT_SAFETY_MARGIN_TOKENS,
        chars_per_token: DEFAULT_CHARS_PER_TOKEN,
    }
}

fn default_config(active_profile: Id) -> ConfigValue {
    ConfigValue {
        active_profile,
        system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
        cognition_scope: COGNITION_SCOPE_ID,
        author: DEFAULT_AUTHOR.to_owned(),
        author_role: DEFAULT_AUTHOR_ROLE.to_owned(),
        persona: None,
        poll_ms: DEFAULT_POLL_MS,
        tavily_secret_version: None,
        exa_secret_version: None,
        exec_default_cwd: Some("/workspace".to_owned()),
        exec_sandbox_profile: None,
    }
}

fn required_trimmed(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() || value.trim() != value || value.bytes().any(|byte| byte == 0) {
        return Err(format!(
            "Profiles {field} is empty, contains NUL, or has surrounding whitespace"
        ));
    }
    Ok(())
}

fn non_nul(value: &str, field: &str) -> Result<(), String> {
    if value.bytes().any(|byte| byte == 0) {
        return Err(format!("Profiles {field} contains NUL"));
    }
    Ok(())
}

fn validate_profile_value(value: &ProfileValue) -> Result<(), String> {
    required_trimmed(&value.name, "profile name")?;
    required_trimmed(&value.model, "model name")?;
    required_trimmed(&value.base_url, "model base URL")?;
    if let Some(value) = value.reasoning_effort.as_deref() {
        required_trimmed(value, "reasoning effort")?;
    }
    Ok(())
}

fn validate_config_value(value: &ConfigValue) -> Result<(), String> {
    non_nul(&value.system_prompt, "system prompt")?;
    required_trimmed(&value.author, "author")?;
    required_trimmed(&value.author_role, "author role")?;
    if let Some(value) = value.exec_default_cwd.as_deref() {
        non_nul(value, "execution cwd")?;
    }
    Ok(())
}

fn profile_snapshot_fragment(
    value: &ProfileValue,
    predecessors: &[Id],
) -> Result<(Fragment, Id), String> {
    validate_profile_value(value)?;
    let predecessors = sorted_ids(predecessors.iter().copied());
    let mut fragment = Fragment::empty();
    let name = fragment.put(value.name.clone());
    let model = fragment.put(value.model.clone());
    let base_url = fragment.put(value.base_url.clone());
    let reasoning_effort = value
        .reasoning_effort
        .clone()
        .map(|value| fragment.put(value));
    fragment += entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_MODEL_PROFILE_ID,
        playground_config::model_profile_id: &value.anchor,
        metadata::name: name,
        playground_config::model_name: model,
        playground_config::model_base_url: base_url,
        playground_config::model_secret_version?: value.model_secret_version,
        playground_config::model_reasoning_effort?: reasoning_effort,
        playground_config::model_stream: bool_count(value.stream),
        playground_config::model_context_window_tokens: value.context_window_tokens.to_inline(),
        playground_config::model_max_output_tokens: value.max_output_tokens.to_inline(),
        playground_config::model_context_safety_margin_tokens: value.context_safety_margin_tokens.to_inline(),
        playground_config::model_chars_per_token: value.chars_per_token.to_inline(),
        metadata::supersedes*: predecessors.iter(),
    };
    let id = fragment
        .root()
        .ok_or_else(|| "profile snapshot has no unique intrinsic root".to_owned())?;
    Ok((fragment, id))
}

fn config_snapshot_fragment(
    value: &ConfigValue,
    predecessors: &[Id],
) -> Result<(Fragment, Id), String> {
    validate_config_value(value)?;
    let predecessors = sorted_ids(predecessors.iter().copied());
    let mut fragment = Fragment::empty();
    let system_prompt = fragment.put(value.system_prompt.clone());
    let author = fragment.put(value.author.clone());
    let author_role = fragment.put(value.author_role.clone());
    let exec_default_cwd = value
        .exec_default_cwd
        .clone()
        .map(|value| fragment.put(value));
    fragment += entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_CONFIG_ID,
        playground_config::active_model_profile_id: &value.active_profile,
        playground_config::system_prompt: system_prompt,
        playground_config::cognition_scope: &value.cognition_scope,
        playground_config::author: author,
        playground_config::author_role: author_role,
        playground_config::persona_id?: value.persona,
        playground_config::poll_ms: value.poll_ms.to_inline(),
        playground_config::tavily_secret_version?: value.tavily_secret_version,
        playground_config::exa_secret_version?: value.exa_secret_version,
        playground_config::exec_default_cwd?: exec_default_cwd,
        playground_config::exec_sandbox_profile?: value.exec_sandbox_profile,
        metadata::supersedes*: predecessors.iter(),
    };
    let id = fragment
        .root()
        .ok_or_else(|| "config snapshot has no unique intrinsic root".to_owned())?;
    Ok((fragment, id))
}

fn settled_config(config: &Resolution<ConfigValue>) -> Result<Option<&ConfigValue>, String> {
    config.settled_value("Profiles config")
}

fn require_profile(
    profile: &Resolution<ProfileValue>,
    anchor: Id,
) -> Result<&ProfileValue, String> {
    profile
        .settled_value(&format!("profile {anchor:x}"))?
        .ok_or_else(|| format!("profile {anchor:x} has no snapshot"))
}

fn resolution_is_unique_value<T: Eq>(resolution: &Resolution<T>, intended: &T) -> bool {
    matches!(resolution, Resolution::Unique(snapshot) if &snapshot.value == intended)
}

fn resolve_profile_selector<P>(
    reader: &impl BlobStoreGet,
    facts: &P,
    raw: &str,
) -> Result<Id, String>
where
    P: TriblePattern + ?Sized,
{
    if let Some(id) = Id::from_hex(raw.trim()) {
        let profile = current_profile(reader, facts, id)?;
        require_profile(&profile, id)?;
        return Ok(id);
    }
    let needle = raw.trim().to_ascii_lowercase();
    let mut matches = Vec::new();
    for (anchor, resolution) in current_profiles(reader, facts)? {
        let profile = match resolution {
            Resolution::Unique(snapshot) => Some(snapshot.value),
            Resolution::Agreed(snapshots) => {
                snapshots.first().map(|snapshot| snapshot.value.clone())
            }
            Resolution::Missing | Resolution::Forked(_) => None,
        };
        if profile.is_some_and(|profile| profile.name.to_ascii_lowercase() == needle) {
            matches.push(anchor);
        }
    }
    match matches.as_slice() {
        [] => Err(format!("unknown profile {raw:?}")),
        [id] => Ok(*id),
        _ => Err(format!(
            "profile name {raw:?} is ambiguous; use the full anchor id"
        )),
    }
}

fn write_secret_line(out: &mut String, role: &str, version: Option<Id>) {
    let _ = writeln!(
        out,
        "  {role}_secret_version = {}",
        version
            .map(|id| format!("\"{id:x}\""))
            .unwrap_or_else(|| "null".to_owned())
    );
    let _ = writeln!(
        out,
        "  {role}_api_key = {}",
        match version {
            None => "null",
            Some(_) => "\"<redacted>\"",
        }
    );
}

fn write_profile(out: &mut String, anchor: Option<Id>, profile: &ProfileValue) {
    let _ = writeln!(
        out,
        "  profile_id = {}",
        anchor
            .map(|id| format!("\"{id:x}\""))
            .unwrap_or_else(|| "null".to_owned())
    );
    let _ = writeln!(out, "  profile_name = \"{}\"", profile.name);
    let _ = writeln!(out, "  model = \"{}\"", profile.model);
    let _ = writeln!(out, "  base_url = \"{}\"", profile.base_url);
    write_secret_line(out, "model", profile.model_secret_version);
    let _ = writeln!(
        out,
        "  reasoning_effort = {}",
        profile
            .reasoning_effort
            .as_deref()
            .map(|value| format!("\"{value}\""))
            .unwrap_or_else(|| "null".to_owned())
    );
    let _ = writeln!(out, "  stream = {}", profile.stream);
    let _ = writeln!(
        out,
        "  context_window_tokens = {}",
        profile.context_window_tokens
    );
    let _ = writeln!(out, "  max_output_tokens = {}", profile.max_output_tokens);
    let _ = writeln!(
        out,
        "  context_safety_margin_tokens = {}",
        profile.context_safety_margin_tokens
    );
    let _ = writeln!(out, "  chars_per_token = {}", profile.chars_per_token);
}

fn write_profile_resolutions(
    out: &mut String,
    config: &Resolution<ConfigValue>,
    profiles: &BTreeMap<Id, Resolution<ProfileValue>>,
) {
    let active = match config {
        Resolution::Unique(snapshot) => Some(snapshot.value.active_profile),
        Resolution::Agreed(snapshots) => snapshots
            .first()
            .map(|snapshot| snapshot.value.active_profile),
        Resolution::Missing | Resolution::Forked(_) => None,
    };
    match config {
        Resolution::Missing => {
            let _ = writeln!(out, "config\t<missing>");
        }
        Resolution::Unique(snapshot) => {
            let _ = writeln!(
                out,
                "config\t{:x}\tactive={:x}",
                snapshot.id, snapshot.value.active_profile
            );
        }
        Resolution::Agreed(snapshots) => {
            let _ = writeln!(
                out,
                "config\t<agreed:{}>\theads={}",
                snapshots.len(),
                format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id))
            );
        }
        Resolution::Forked(snapshots) => {
            let _ = writeln!(
                out,
                "config\t<forked:{}>\theads={}",
                snapshots.len(),
                format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id))
            );
            for snapshot in snapshots {
                let _ = writeln!(
                    out,
                    "  head\t{:x}\tactive={:x}",
                    snapshot.id, snapshot.value.active_profile
                );
            }
        }
    }

    let mut rows = Vec::new();
    for (&anchor, resolution) in profiles {
        let marker = if active == Some(anchor) { '*' } else { ' ' };
        match resolution {
            Resolution::Unique(snapshot) => rows.push((
                snapshot.value.name.to_ascii_lowercase(),
                format!(
                    "{marker} {}\t{anchor:x}\tsnapshot={:x}",
                    snapshot.value.name, snapshot.id
                ),
            )),
            Resolution::Agreed(snapshots) => {
                let profile = &snapshots[0].value;
                rows.push((
                    profile.name.to_ascii_lowercase(),
                    format!(
                        "{marker} {}\t{anchor:x}\t[agreed:{}]\theads={}",
                        profile.name,
                        snapshots.len(),
                        format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id))
                    ),
                ));
            }
            Resolution::Forked(snapshots) => {
                let names: BTreeSet<_> = snapshots
                    .iter()
                    .map(|snapshot| snapshot.value.name.as_str())
                    .collect();
                rows.push((
                    String::new(),
                    format!(
                        "! <forked:{}>\t{anchor:x}\theads={}\t{}",
                        snapshots.len(),
                        format_snapshot_ids(snapshots.iter().map(|snapshot| snapshot.id)),
                        names.into_iter().collect::<Vec<_>>().join(" | ")
                    ),
                ));
            }
            Resolution::Missing => rows.push((String::new(), format!("! <missing>\t{anchor:x}"))),
        }
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    for (_, row) in rows {
        let _ = writeln!(out, "{row}");
    }
}

fn render_profiles(
    config_resolution: &Resolution<ConfigValue>,
    profiles: &BTreeMap<Id, Resolution<ProfileValue>>,
) -> Result<String, String> {
    let mut out = String::new();
    let _ = writeln!(out, "active:");
    let Some(config) = settled_config(config_resolution)? else {
        let profile = default_profile(Id::new([1; 16]).unwrap(), "default");
        write_profile(&mut out, None, &profile);
        let _ = writeln!(out, "  tavily_secret_version = null");
        let _ = writeln!(out, "  tavily_api_key = null");
        let _ = writeln!(out, "  exa_secret_version = null");
        let _ = writeln!(out, "  exa_api_key = null");
        let _ = writeln!(out);
        let _ = writeln!(out, "profiles:");
        write_profile_resolutions(&mut out, config_resolution, profiles);
        return Ok(out);
    };
    let profile = profiles
        .get(&config.active_profile)
        .ok_or_else(|| format!("unknown profile {:x}", config.active_profile))?;
    let profile = require_profile(profile, config.active_profile)?;
    write_profile(&mut out, Some(config.active_profile), profile);
    write_secret_line(&mut out, "tavily", config.tavily_secret_version);
    write_secret_line(&mut out, "exa", config.exa_secret_version);
    let _ = writeln!(out);
    let _ = writeln!(out, "profiles:");
    write_profile_resolutions(&mut out, config_resolution, profiles);
    Ok(out)
}

fn require_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

fn require_bool(host: &Host, name: &str) -> Result<bool, String> {
    host.flag(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

fn require_u64(host: &Host, name: &str) -> Result<u64, String> {
    let raw = host
        .integer(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))?;
    u64::try_from(raw)
        .map_err(|_| format!("argument `{name}` must be a non-negative integer, got {raw}"))
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(PROFILES_SCOPE);
    let texts = host.texts();
    let config = current_config(&texts, &facts)?;
    let profiles = current_profiles(&texts, &facts)?;
    let mut out = String::new();
    write_profile_resolutions(&mut out, &config, &profiles);
    Ok(out)
}

fn use_profile(host: &Host) -> Result<String, String> {
    host.only_arguments(&["profile"])?;
    let selector = require_string(host, "profile")?;
    host.require_complete(PROFILES_SCOPE)?;
    let facts = host.facts(PROFILES_SCOPE);
    let texts = host.texts();

    let anchor = resolve_profile_selector(&texts, &facts, &selector)?;
    let profile = current_profile(&texts, &facts, anchor)?;
    require_profile(&profile, anchor)?;
    let config_resolution = current_config(&texts, &facts)?;
    let profiles = current_profiles(&texts, &facts)?;
    let existing = settled_config(&config_resolution)?;
    if existing.is_some_and(|config| config.active_profile == anchor) {
        return render_profiles(&config_resolution, &profiles);
    }
    let mut config = existing.cloned().unwrap_or_else(|| default_config(anchor));
    config.active_profile = anchor;
    let predecessors = config_resolution.head_ids();
    let (fragment, new_id) = config_snapshot_fragment(&config, &predecessors)?;
    host.stage_fragment(PROFILES_SCOPE, &fragment)?;

    let next_config = Resolution::Unique(Snapshot {
        id: new_id,
        value: config,
        predecessors: sorted_ids(predecessors),
    });
    render_profiles(&next_config, &profiles)
}

fn set_profile_field(host: &Host) -> Result<String, String> {
    host.only_arguments(&["field", "value"])?;
    let field = require_string(host, "field")?;
    enum ProfileEdit {
        Model(String),
        BaseUrl(String),
        ReasoningEffort(String),
        Stream(bool),
        ContextWindowTokens(u64),
        MaxOutputTokens(u64),
        PromptSafetyMarginTokens(u64),
        PromptCharsPerToken(u64),
    }
    let edit = match field.as_str() {
        "model" => ProfileEdit::Model(require_string(host, "value")?),
        "base-url" => ProfileEdit::BaseUrl(require_string(host, "value")?),
        "reasoning-effort" => ProfileEdit::ReasoningEffort(require_string(host, "value")?),
        "stream" => ProfileEdit::Stream(require_bool(host, "value")?),
        "context-window-tokens" => ProfileEdit::ContextWindowTokens(require_u64(host, "value")?),
        "max-output-tokens" => ProfileEdit::MaxOutputTokens(require_u64(host, "value")?),
        "prompt-safety-margin-tokens" => {
            ProfileEdit::PromptSafetyMarginTokens(require_u64(host, "value")?)
        }
        "prompt-chars-per-token" => ProfileEdit::PromptCharsPerToken(require_u64(host, "value")?),
        _ => return Err(format!("unknown profile field `{field}`")),
    };

    host.require_complete(PROFILES_SCOPE)?;
    let facts = host.facts(PROFILES_SCOPE);
    let texts = host.texts();

    let config_resolution = current_config(&texts, &facts)?;
    let config = settled_config(&config_resolution)?
        .ok_or_else(|| "Profiles has no active configuration; add a profile first".to_owned())?;
    let active_anchor = config.active_profile;
    let profile = current_profile(&texts, &facts, active_anchor)?;
    let current = require_profile(&profile, active_anchor)?;
    let mut changed = current.clone();
    match edit {
        ProfileEdit::Model(value) => changed.model = value,
        ProfileEdit::BaseUrl(value) => changed.base_url = value,
        ProfileEdit::ReasoningEffort(value) => {
            changed.reasoning_effort = Some(value.trim().to_owned())
        }
        ProfileEdit::Stream(value) => changed.stream = value,
        ProfileEdit::ContextWindowTokens(value) => changed.context_window_tokens = value,
        ProfileEdit::MaxOutputTokens(value) => changed.max_output_tokens = value,
        ProfileEdit::PromptSafetyMarginTokens(value) => {
            changed.context_safety_margin_tokens = value
        }
        ProfileEdit::PromptCharsPerToken(value) => changed.chars_per_token = value,
    }
    let mut profiles = current_profiles(&texts, &facts)?;
    if changed == *current {
        return render_profiles(&config_resolution, &profiles);
    }
    let predecessors = profile.head_ids();
    let (fragment, new_id) = profile_snapshot_fragment(&changed, &predecessors)?;
    host.stage_fragment(PROFILES_SCOPE, &fragment)?;

    profiles.insert(
        active_anchor,
        Resolution::Unique(Snapshot {
            id: new_id,
            value: changed,
            predecessors: sorted_ids(predecessors),
        }),
    );
    render_profiles(&config_resolution, &profiles)
}

fn unset_profile_field(host: &Host) -> Result<String, String> {
    host.only_arguments(&["field"])?;
    let field = require_string(host, "field")?;
    if field != "reasoning-effort" {
        return Err(format!("unknown optional profile field `{field}`"));
    }

    host.require_complete(PROFILES_SCOPE)?;
    let facts = host.facts(PROFILES_SCOPE);
    let texts = host.texts();

    let config_resolution = current_config(&texts, &facts)?;
    let config = settled_config(&config_resolution)?
        .ok_or_else(|| "Profiles has no active configuration; add a profile first".to_owned())?;
    let active_anchor = config.active_profile;
    let profile = current_profile(&texts, &facts, active_anchor)?;
    let current = require_profile(&profile, active_anchor)?;
    let mut changed = current.clone();
    changed.reasoning_effort = None;

    let mut profiles = current_profiles(&texts, &facts)?;
    if changed == *current {
        return render_profiles(&config_resolution, &profiles);
    }
    let predecessors = profile.head_ids();
    let (fragment, new_id) = profile_snapshot_fragment(&changed, &predecessors)?;
    host.stage_fragment(PROFILES_SCOPE, &fragment)?;

    profiles.insert(
        active_anchor,
        Resolution::Unique(Snapshot {
            id: new_id,
            value: changed,
            predecessors: sorted_ids(predecessors),
        }),
    );
    render_profiles(&config_resolution, &profiles)
}

fn secret_unset(host: &Host) -> Result<String, String> {
    host.only_arguments(&["role"])?;
    let role_raw = require_string(host, "role")?;
    let role = match role_raw.as_str() {
        "model" => SecretRole::Model,
        "tavily" => SecretRole::Tavily,
        "exa" => SecretRole::Exa,
        _ => return Err(format!("unknown secret role `{role_raw}`")),
    };

    host.require_complete(PROFILES_SCOPE)?;
    let facts = host.facts(PROFILES_SCOPE);
    let texts = host.texts();

    let config_resolution = current_config(&texts, &facts)?;
    let config = settled_config(&config_resolution)?
        .ok_or_else(|| "Profiles has no active configuration; add a profile first".to_owned())?;
    let profile_resolution = current_profile(&texts, &facts, config.active_profile)?;
    let profile = require_profile(&profile_resolution, config.active_profile)?;

    let (fragment, current) = match role {
        SecretRole::Model => {
            let mut changed = profile.clone();
            let current = changed.model_secret_version;
            changed.model_secret_version = None;
            let (fragment, _) =
                profile_snapshot_fragment(&changed, &profile_resolution.head_ids())?;
            (fragment, current)
        }
        SecretRole::Tavily | SecretRole::Exa => {
            let mut changed = config.clone();
            let current = match role {
                SecretRole::Tavily => {
                    let cur = changed.tavily_secret_version;
                    changed.tavily_secret_version = None;
                    cur
                }
                SecretRole::Exa => {
                    let cur = changed.exa_secret_version;
                    changed.exa_secret_version = None;
                    cur
                }
                SecretRole::Model => unreachable!(),
            };
            let (fragment, _) = config_snapshot_fragment(&changed, &config_resolution.head_ids())?;
            (fragment, current)
        }
    };

    if current.is_none() {
        return Ok(format!("{role:?} credential is already unset\n"));
    }
    host.stage_fragment(PROFILES_SCOPE, &fragment)?;
    Ok(format!("{role:?} credential unset\n"))
}

fn reconcile(host: &Host) -> Result<String, String> {
    host.only_arguments(&["snapshot"])?;
    let raw = require_string(host, "snapshot")?;

    host.require_complete(PROFILES_SCOPE)?;
    let facts = host.facts(PROFILES_SCOPE);
    let texts = host.texts();

    let chosen = resolve_id_prefix(&raw, snapshot_ids(&facts))?;
    let config_rows = current_config_rows(&facts);
    let configs = if config_rows.iter().any(|row| row.id == chosen) {
        config_readings(&texts, &facts, &config_rows, chosen)?
    } else {
        Vec::new()
    };
    let mut matching_profiles = Vec::new();
    for anchor in find!(
        anchor: Id,
        pattern!(&facts, [{
            chosen @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_MODEL_PROFILE_ID,
                playground_config::model_profile_id: ?anchor,
        }])
    )
    .collect::<BTreeSet<_>>()
    {
        let rows = current_profile_rows(&facts, anchor);
        matching_profiles.extend(profile_readings(&texts, &facts, &rows, chosen)?);
    }

    let mut config_resolution = current_config(&texts, &facts)?;
    let mut profiles = current_profiles(&texts, &facts)?;

    match (configs.as_slice(), matching_profiles.as_slice()) {
        ([], []) => return Err(format!("unknown Profiles snapshot {chosen:x}")),
        ([snapshot], []) => {
            if !resolution_is_unique_value(&config_resolution, &snapshot.value) {
                let predecessors = config_resolution.head_ids();
                let (fragment, new_id) = config_snapshot_fragment(&snapshot.value, &predecessors)?;
                host.stage_fragment(PROFILES_SCOPE, &fragment)?;
                config_resolution = Resolution::Unique(Snapshot {
                    id: new_id,
                    value: snapshot.value.clone(),
                    predecessors: sorted_ids(predecessors),
                });
            }
        }
        ([], [snapshot]) => {
            let anchor = snapshot.value.anchor;
            let current = current_profile(&texts, &facts, anchor)?;
            if !resolution_is_unique_value(&current, &snapshot.value) {
                let predecessors = current.head_ids();
                let (fragment, new_id) = profile_snapshot_fragment(&snapshot.value, &predecessors)?;
                host.stage_fragment(PROFILES_SCOPE, &fragment)?;
                profiles.insert(
                    anchor,
                    Resolution::Unique(Snapshot {
                        id: new_id,
                        value: snapshot.value.clone(),
                        predecessors: sorted_ids(predecessors),
                    }),
                );
            }
        }
        _ => {
            return Err(format!(
                "Profiles snapshot {chosen:x} has {} readings; choose a snapshot with one complete value",
                configs.len() + matching_profiles.len()
            ));
        }
    }

    render_profiles(&config_resolution, &profiles)
}
