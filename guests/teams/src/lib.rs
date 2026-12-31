//! Pure-pile Microsoft Teams faculty tools (`teams_search`, `teams_read`, `teams_attachments_list`,
//! `teams_context_show`, `teams_context_set`, `teams_auth_status`) as a native
//! Rust guest.
//!
//! Leaves Graph HTTP tools (`teams_pull`, `teams_send`,
//! `teams_users_list`, `teams_presence_*`, `teams_chat_*`), Secrets-checking
//! `teams_auth_set`, binary-resource `teams_attachment_get`
//! and WeMM `teams_similar` on built-in Rust.
//!
//! Compiles `faculties/src/schemas/teams.rs` directly via `#[path]` (zero new
//! `RustDepKit` crates) and requires only the `TEAMS` collection role (never
//! `SECRETS`). Preserves exact causal receipt-DAG message state evaluation,
//! attachment alternative-name/media-type rendering, strict-complete
//! `teams_context_set` supersession, tolerant partial-cover reads, pure-Rust
//! UTC formatting matching `hifitime` 4.3.3, and byte-for-byte presentation
//! parity with hosted `faculties::teams::mcp::Teams`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use anybytes::{Bytes, View};
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::IntoBlob;
use triblespace::core::id::Id;
use triblespace::core::import::scanner;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval, U256BE},
    Fragment, Inline,
};

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/teams.rs"]
mod teams_schema;

mod archive_schema {
    use triblespace::macros::id_hex;
    use triblespace::prelude::*;
    attributes! {
        "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: inlineencodings::GenId;
        "ACF09FF3D62B73983A222313FF0C52D2" unsafe as pub content: inlineencodings::Handle<blobencodings::UTF8String>;
        "8334E282F24A4C7779C8899191B29E00" unsafe as pub attachment: inlineencodings::GenId;
        "C9132D7400892F65B637BCBE92E230FB" unsafe as pub attachment_source_id: inlineencodings::Handle<blobencodings::UTF8String>;
        "983BE64C7663D4DFBF7F227BA6D32634" unsafe as pub attachment_file: inlineencodings::GenId;
        "A8F6CF04A9B2391A26F04BC84B77217D" unsafe as pub attachment_source_pointer: inlineencodings::Handle<blobencodings::UTF8String>;
        "9ADD88D3FFD9E4F91E0DC08126D9180A" unsafe as pub attachment_name: inlineencodings::Handle<blobencodings::UTF8String>;
        "D233E7BE0E973B09BD51E768E528ACA5" unsafe as pub attachment_size_bytes: inlineencodings::U256BE;
    }
    #[allow(non_upper_case_globals)]
    pub const kind_message: Id = id_hex!("1A0841C92BBDA0A26EA9A8252D6ECD9B");
}

mod files_schema {
    use triblespace::macros::id_hex;
    use triblespace::prelude::*;
    pub const KIND_MEDIA_TYPE: Id = id_hex!("C0DA01871FCB60E8D7F0B5AC5CF4F960");
    pub mod file {
        use triblespace::prelude::*;
        attributes! {
            "AA6AB6F5E68F3A9D95681251C2B9DAFA" unsafe as pub name: inlineencodings::Handle<blobencodings::UTF8String>;
            "B300DAE46621BF56D11621BAD9C66BA5" unsafe as pub media_type: inlineencodings::GenId;
        }
    }
}

use archive_schema as archive;
use files_schema::{file as file_attrs, KIND_MEDIA_TYPE};
use teams_schema::{teams, DEFAULT_SCOPE_ID as TEAMS_SCOPE_ID};

type TextHandle = Inline<Handle<UTF8String>>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

/// IERS UTC -> TAI integer leap-second transitions since 1972-01-01, matching
/// `hifitime` 4.3.3.
const LEAP_SECONDS: &[(i32, u8, u8, i128)] = &[
    (1972, 1, 1, 10),
    (1972, 7, 1, 11),
    (1973, 1, 1, 12),
    (1974, 1, 1, 13),
    (1975, 1, 1, 14),
    (1976, 1, 1, 15),
    (1977, 1, 1, 16),
    (1978, 1, 1, 17),
    (1979, 1, 1, 18),
    (1980, 1, 1, 19),
    (1981, 7, 1, 20),
    (1982, 7, 1, 21),
    (1983, 7, 1, 22),
    (1985, 7, 1, 23),
    (1988, 1, 1, 24),
    (1990, 1, 1, 25),
    (1991, 1, 1, 26),
    (1992, 7, 1, 27),
    (1993, 7, 1, 28),
    (1994, 7, 1, 29),
    (1996, 1, 1, 30),
    (1997, 7, 1, 31),
    (1999, 1, 1, 32),
    (2006, 1, 1, 33),
    (2009, 1, 1, 34),
    (2012, 7, 1, 35),
    (2015, 7, 1, 36),
    (2017, 1, 1, 37),
];

erlkonig_guest::export_faculty! {
    "erlkonig_teams_read" => read_messages,
    "erlkonig_teams_attachments_list" => attachments_list,
    "erlkonig_teams_context_show" => context_show,
    "erlkonig_teams_context_set" => context_set,
    "erlkonig_teams_auth_status" => auth_status,
    "erlkonig_teams_search" => search,
}

// ---------------------------------------------------------------------------
// Generic helpers & pure-Rust UTC formatting
// ---------------------------------------------------------------------------

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn require_role(host: &Host, role: Id, label: &str) -> Result<(), String> {
    if !host.role_present(role)? {
        return Err(format!("workspace collection role {label} is unconfigured"));
    }
    Ok(())
}

fn read_utf8string(
    texts: &HostTexts<'_>,
    handle: TextHandle,
    field: &str,
) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|e| format!("read {field} blob {}: {e}", hex_encode(&handle.raw)))?;
    Ok(view.to_string())
}

fn text_handle(value: &str) -> TextHandle {
    value.to_owned().to_blob().get_handle()
}

fn days_from_civil_unix(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_unix_days(unix_days: i128) -> (i32, u8, u8) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i128 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u8, d as u8)
}

fn days_since_1900(year: i32, month: u8, day: u8) -> i128 {
    days_from_civil_unix(year, month, day) - UNIX_DAYS_1900_01_01
}

fn tai_ns_to_utc(tai_ns: i128) -> (i128, u32) {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns = days_since_1900(ly, lm, ld) * SECS_PER_DAY * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let utc_ns_1900 = tai_ns - offset * NANOS_PER_SECOND;
    let unix_secs = utc_ns_1900.div_euclid(NANOS_PER_SECOND) + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    let nanos = utc_ns_1900.rem_euclid(NANOS_PER_SECOND) as u32;
    (unix_secs, nanos)
}

fn interval_key(interval: Inline<NsTAIInterval>) -> i128 {
    let (lower, _): (i128, i128) = interval.try_from_inline().expect("valid TAI interval");
    lower
}

fn format_interval(interval: Inline<NsTAIInterval>) -> String {
    let (unix_secs, nanos) = tai_ns_to_utc(interval_key(interval));
    let days = unix_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, mm, dd) = civil_from_unix_days(days);
    let hh = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    if nanos == 0 {
        format!("{y:04}-{mm:02}-{dd:02}T{hh:02}:{min:02}:{s:02} UTC")
    } else {
        format!("{y:04}-{mm:02}-{dd:02}T{hh:02}:{min:02}:{s:02}.{nanos:09} UTC")
    }
}

fn inline_u256_to_u128(value: Inline<U256BE>) -> Result<u128, String> {
    if value.raw[..16].iter().any(|&b| b != 0) {
        return Err("Teams attachment size exceeds u128".to_owned());
    }
    let bytes: [u8; 16] = value.raw[16..32].try_into().expect("16 bytes");
    Ok(u128::from_be_bytes(bytes))
}

fn canonical_tenant(tenant: &str) -> String {
    tenant.trim().to_ascii_lowercase()
}

fn is_generic_tenant(tenant: &str) -> bool {
    matches!(
        tenant.trim().to_ascii_lowercase().as_str(),
        "common" | "organizations" | "consumers"
    )
}

fn validate_nonempty(value: &str, field: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    Ok(())
}

fn validate_tenant_selector(tenant: &str) -> Result<(), String> {
    validate_nonempty(tenant, "tenant")?;
    if is_generic_tenant(tenant) {
        return Err(
            "tenant must identify one concrete tenant, not common/organizations/consumers"
                .to_owned(),
        );
    }
    Ok(())
}

fn source_fragment(tenant: &str) -> Fragment {
    let mut source = Fragment::empty();
    let tenant = source.put::<UTF8String, _>(canonical_tenant(tenant));
    source += entity! {
        metadata::tag: teams::kind_source,
        teams::tenant_id: tenant,
    };
    source
}

fn source_id_for_tenant(tenant: &str) -> Result<Id, String> {
    validate_tenant_selector(tenant)?;
    source_fragment(tenant)
        .root()
        .ok_or_else(|| "Teams source fragment has no root".to_owned())
}

fn sole<T: Ord>(candidates: BTreeSet<T>, what: &str) -> Result<T, String> {
    let mut candidates = candidates.into_iter();
    match (candidates.next(), candidates.len()) {
        (None, _) => Err(format!("{what} is missing")),
        (Some(candidate), 0) => Ok(candidate),
        (Some(_), rest) => Err(format!(
            "{what} has {} values; refusing arbitrary selection",
            rest + 1
        )),
    }
}

// ---------------------------------------------------------------------------
// Context & Auth profile projections
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PresentationContext {
    name: Option<String>,
    boundary: Option<String>,
}

fn context_banner(context: &PresentationContext) -> String {
    let name = context
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let boundary = context
        .boundary
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let title = match name {
        Some(name) => format!("TEAMS · PRESENT AS {name} · PROFESSIONAL WORK CONTEXT"),
        None => "TEAMS · CONTEXT UNSET".to_owned(),
    };
    format!("{title}\nBOUNDARY · {}\n", boundary.unwrap_or("UNSET"))
}

fn render_context(context: &PresentationContext) -> String {
    format!(
        "present_as: {}\ncontext: professional/work-only\nboundary: {}\n",
        context.name.as_deref().unwrap_or("(unset)"),
        context.boundary.as_deref().unwrap_or("(unset)")
    )
}

fn source_ids<P: TriblePattern>(catalog: &P) -> BTreeSet<Id> {
    find!(
        source: Id,
        pattern!(catalog, [{ ?source @ metadata::tag: teams::kind_source }])
    )
    .collect()
}

fn source_label<P: TriblePattern>(
    texts: &HostTexts<'_>,
    catalog: &P,
    source: Id,
) -> Result<String, String> {
    let handle = find!(
        value: TextHandle,
        pattern!(catalog, [{ source @ metadata::tag: teams::kind_source, teams::tenant_id: ?value }])
    )
    .min()
    .ok_or_else(|| "Teams source tenant is missing".to_owned())?;
    read_utf8string(texts, handle, "Teams source tenant")
}

fn context_head_ids<P: TriblePattern>(catalog: &P, source: Id) -> BTreeSet<Id> {
    let contexts: BTreeSet<Id> = find!(
        context: Id,
        pattern!(catalog, [{
            ?context @
            metadata::tag: teams::kind_context,
            teams::source: source,
        }])
    )
    .collect();
    let superseded: BTreeSet<Id> = find!(
        predecessor: Id,
        pattern!(catalog, [{
            _?successor @
            metadata::tag: teams::kind_context,
            teams::source: source,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    contexts.difference(&superseded).copied().collect()
}

fn load_context<P: TriblePattern>(
    texts: &HostTexts<'_>,
    catalog: &P,
    source_id: Id,
) -> Result<PresentationContext, String> {
    let Some(context_id) = context_head_ids(catalog, source_id)
        .into_iter()
        .max_by_key(|head| {
            let created = find!(
                created: Inline<NsTAIInterval>,
                pattern!(catalog, [{ *head @ metadata::created_at: ?created }])
            )
            .map(interval_key)
            .max();
            (created, std::cmp::Reverse(*head))
        })
    else {
        return Ok(PresentationContext::default());
    };
    let name = find!(
        name: TextHandle,
        pattern!(catalog, [{ context_id @ metadata::name: ?name }])
    )
    .min()
    .map(|handle| read_utf8string(texts, handle, "Teams presentation name"))
    .transpose()?;
    let boundary = find!(
        boundary: TextHandle,
        pattern!(catalog, [{ context_id @ metadata::description: ?boundary }])
    )
    .min()
    .map(|handle| read_utf8string(texts, handle, "Teams presentation boundary"))
    .transpose()?;
    Ok(PresentationContext { name, boundary })
}

struct AuthProfileRecord {
    client_id: TextHandle,
    user_id: TextHandle,
    scopes: TextHandle,
    client_secret_version: Option<Id>,
    delegated_token_version: Option<Id>,
}

enum AuthProfileHead {
    Missing,
    Unique(Id),
    Forked(Vec<Id>),
}

fn auth_profile_sources<P: TriblePattern>(catalog: &P) -> BTreeSet<Id> {
    find!(
        source: Id,
        pattern!(catalog, [{
            _?profile @
            metadata::tag: teams::kind_auth_profile,
            teams::source: ?source,
        }])
    )
    .collect()
}

fn auth_profile_head<P: TriblePattern>(catalog: &P, source: Id) -> AuthProfileHead {
    let profiles: BTreeSet<Id> = find!(
        profile: Id,
        pattern!(catalog, [{
            ?profile @
            metadata::tag: teams::kind_auth_profile,
            teams::source: source,
        }])
    )
    .collect();
    let superseded: BTreeSet<Id> = find!(
        predecessor: Id,
        pattern!(catalog, [{
            _?successor @
            metadata::tag: teams::kind_auth_profile,
            teams::source: source,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    let heads: Vec<Id> = profiles.difference(&superseded).copied().collect();
    match heads.as_slice() {
        [] => AuthProfileHead::Missing,
        [id] => AuthProfileHead::Unique(*id),
        _ => AuthProfileHead::Forked(heads),
    }
}

fn auth_profile<P: TriblePattern>(catalog: &P, id: Id) -> Result<AuthProfileRecord, String> {
    let (_, client_id, user_id, scopes) = find!(
        (source: Id, client_id: TextHandle, user_id: TextHandle, scopes: TextHandle),
        pattern!(catalog, [{
            id @
            teams::source: ?source,
            teams::auth_client_id: ?client_id,
            teams::auth_user_id: ?user_id,
            teams::auth_scopes: ?scopes,
        }])
    )
    .min()
    .ok_or_else(|| {
        format!("Teams auth profile {id:x} lacks its source, client id, user id, or scopes")
    })?;
    Ok(AuthProfileRecord {
        client_id,
        user_id,
        scopes,
        client_secret_version: find!(
            value: Id,
            pattern!(catalog, [{ id @ teams::auth_client_secret_version: ?value }])
        )
        .min(),
        delegated_token_version: find!(
            value: Id,
            pattern!(catalog, [{ id @ teams::auth_delegated_token_version: ?value }])
        )
        .min(),
    })
}

// ---------------------------------------------------------------------------
// Causal receipt-DAG message state & attachment projections
// ---------------------------------------------------------------------------

struct ObservationOrder {
    message: Id,
    modified: i128,
    deleted: bool,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum CausalEvent {
    Observed(Id),
    Removed(Id),
}

#[derive(Default)]
struct PageEvents {
    observations: Vec<(i128, Id)>,
    removed: bool,
}

#[derive(Clone, Default)]
struct CausalMessageState {
    modified: Option<i128>,
    seen: BTreeSet<CausalEvent>,
    current: BTreeSet<CausalEvent>,
}

impl CausalMessageState {
    fn advance(&mut self, modified: Option<i128>) {
        if modified > self.modified {
            self.modified = modified;
            self.seen
                .retain(|event| matches!(event, CausalEvent::Removed(_)));
            self.current
                .retain(|event| matches!(event, CausalEvent::Removed(_)));
        }
    }

    fn apply_page(&mut self, receipt: Id, page: &PageEvents) {
        let newest = page
            .observations
            .iter()
            .map(|(modified, _)| *modified)
            .max();
        let newer = newest > self.modified;
        self.advance(newest);
        if newer || page.removed {
            self.current.clear();
        }
        for (modified, observation) in &page.observations {
            let event = CausalEvent::Observed(*observation);
            if Some(*modified) == self.modified && self.seen.insert(event) {
                self.current.insert(event);
            }
        }
        if page.removed {
            let event = CausalEvent::Removed(receipt);
            self.seen.insert(event);
            self.current.insert(event);
        }
    }

    fn merge(&mut self, mut other: Self) {
        let modified = self.modified.max(other.modified);
        self.advance(modified);
        other.advance(modified);
        self.current
            .retain(|event| other.current.contains(event) || !other.seen.contains(event));
        for event in other.current {
            if !self.seen.contains(&event) {
                self.current.insert(event);
            }
        }
        self.seen.extend(other.seen);
    }
}

fn merge_causal_states(
    target: &mut BTreeMap<Id, CausalMessageState>,
    parent: BTreeMap<Id, CausalMessageState>,
) {
    for (message, incoming) in parent {
        target.entry(message).or_default().merge(incoming);
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum MessageVersion {
    Present(Id),
    Deleted(Id),
    Removed,
}

fn receipt_ids<P: TriblePattern>(catalog: &P, source: Id) -> BTreeSet<Id> {
    let mut receipts: BTreeSet<Id> = find!(
        receipt: Id,
        pattern!(catalog, [{
            ?receipt @
            metadata::tag: teams::kind_coverage,
            teams::source: source,
        }])
    )
    .collect();
    receipts.extend(find!(
        receipt: Id,
        pattern!(catalog, [{
            ?receipt @
            metadata::tag: teams::kind_legacy_snapshot,
            teams::source: source,
        }])
    ));
    receipts
}

fn coverage_head_ids<P: TriblePattern>(catalog: &P, source: Id) -> BTreeSet<Id> {
    let receipts = receipt_ids(catalog, source);
    let superseded: BTreeSet<Id> = find!(
        predecessor: Id,
        pattern!(catalog, [{
            _?successor @
            teams::source: source,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    receipts.difference(&superseded).copied().collect()
}

fn current_message_states<P: TriblePattern>(
    catalog: &P,
    source: Id,
) -> BTreeMap<Id, BTreeSet<MessageVersion>> {
    let deleted_handle = text_handle("deleted");
    let mut observations = BTreeMap::new();
    for (observation, message, modified) in find!(
        (observation: Id, message: Id, modified: Inline<NsTAIInterval>),
        pattern!(catalog, [{
            ?observation @
            metadata::tag: teams::kind_message_observation,
            teams::message: ?message,
            teams::modified_at: ?modified,
        }])
    ) {
        let states: BTreeSet<TextHandle> = find!(
            value: TextHandle,
            pattern!(catalog, [{ observation @ teams::message_state: ?value }])
        )
        .collect();
        if states.is_empty() {
            continue;
        }
        observations.insert(
            observation,
            ObservationOrder {
                message,
                modified: interval_key(modified),
                deleted: states.contains(&deleted_handle),
            },
        );
    }
    let tombstones: BTreeMap<Id, Id> = find!(
        (tombstone: Id, message: Id),
        pattern!(catalog, [{
            ?tombstone @
            metadata::tag: teams::kind_message_tombstone,
            teams::message: ?message,
        }])
    )
    .collect();

    let receipts = receipt_ids(catalog, source);
    let mut predecessors = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut successors = BTreeMap::<Id, BTreeSet<Id>>::new();
    for receipt in &receipts {
        let resident: BTreeSet<Id> = find!(
            value: Id,
            pattern!(catalog, [{ receipt @ metadata::supersedes: ?value }])
        )
        .filter(|predecessor| predecessor != receipt && receipts.contains(predecessor))
        .collect();
        for predecessor in &resident {
            successors.entry(*predecessor).or_default().insert(*receipt);
        }
        predecessors.insert(*receipt, resident);
    }

    let mut waiting: BTreeMap<Id, usize> = predecessors
        .iter()
        .map(|(receipt, before)| (*receipt, before.len()))
        .collect();
    let mut ready: BTreeSet<Id> = receipts
        .iter()
        .filter(|receipt| waiting[*receipt] == 0)
        .copied()
        .collect();
    let mut remaining_children: BTreeMap<Id, usize> = successors
        .iter()
        .map(|(receipt, after)| (*receipt, after.len()))
        .collect();
    let mut states = BTreeMap::<Id, BTreeMap<Id, CausalMessageState>>::new();

    while let Some(receipt) = ready.pop_first().or_else(|| waiting.keys().next().copied()) {
        waiting.remove(&receipt);
        for successor in successors.get(&receipt).into_iter().flatten() {
            if let Some(count) = waiting.get_mut(successor) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(*successor);
                }
            }
        }

        let mut state: Option<BTreeMap<Id, CausalMessageState>> = None;
        for predecessor in &predecessors[&receipt] {
            let remaining = remaining_children
                .get_mut(predecessor)
                .expect("predecessor child count was collected");
            *remaining -= 1;
            let parent = if *remaining == 0 {
                states.remove(predecessor)
            } else {
                states.get(predecessor).cloned()
            };
            let Some(parent) = parent else { continue };
            match &mut state {
                None => state = Some(parent),
                Some(state) => merge_causal_states(state, parent),
            }
        }
        let mut state = state.unwrap_or_default();

        let mut pages = BTreeMap::<Id, PageEvents>::new();
        for event in find!(
            value: Id,
            pattern!(catalog, [{ receipt @ teams::coverage_observation: ?value }])
        ) {
            if let Some(observation) = observations.get(&event) {
                pages
                    .entry(observation.message)
                    .or_default()
                    .observations
                    .push((observation.modified, event));
            } else if let Some(message) = tombstones.get(&event) {
                pages.entry(*message).or_default().removed = true;
            }
        }
        for (message, page) in pages {
            state.entry(message).or_default().apply_page(receipt, &page);
        }
        states.insert(receipt, state);
    }

    let mut current = BTreeMap::new();
    for head in coverage_head_ids(catalog, source) {
        if let Some(state) = states.remove(&head) {
            merge_causal_states(&mut current, state);
        }
    }
    current
        .into_iter()
        .map(|(message, state)| {
            let versions = state
                .current
                .into_iter()
                .map(|event| match event {
                    CausalEvent::Observed(observation) => {
                        if observations[&observation].deleted {
                            MessageVersion::Deleted(observation)
                        } else {
                            MessageVersion::Present(observation)
                        }
                    }
                    CausalEvent::Removed(_) => MessageVersion::Removed,
                })
                .collect();
            (message, versions)
        })
        .collect()
}

#[derive(Clone, Eq, PartialEq)]
struct ReadVersion {
    author: Option<Id>,
    author_names: BTreeSet<TextHandle>,
    deleted: bool,
    created_at: Inline<NsTAIInterval>,
    modified_at: Inline<NsTAIInterval>,
    created_at_key: i128,
    content: Option<TextHandle>,
    attachments: BTreeSet<Id>,
}

struct ReadMessage {
    message_id: Id,
    chat_id: Id,
    versions: Vec<Option<(ReadVersion, Id)>>,
}

impl ReadMessage {
    fn live(&self) -> impl Iterator<Item = &ReadVersion> {
        self.versions
            .iter()
            .flatten()
            .map(|(version, _)| version)
            .filter(|version| !version.deleted)
    }
}

fn read_message_observation<P: TriblePattern>(
    catalog: &P,
    observation_id: Id,
    deleted: bool,
) -> Result<ReadVersion, String> {
    let created_at = find!(
        created: Inline<NsTAIInterval>,
        pattern!(catalog, [{ observation_id @ metadata::created_at: ?created }])
    )
    .min_by_key(|created| (interval_key(*created), *created));
    let content = find!(
        content: TextHandle,
        pattern!(catalog, [{ observation_id @ archive::content: ?content }])
    )
    .min();
    let author_names: BTreeSet<TextHandle> = find!(
        name: TextHandle,
        pattern!(catalog, [{ observation_id @ teams::author_name: ?name }])
    )
    .collect();
    if !deleted && (created_at.is_none() || content.is_none()) {
        return Err(format!(
            "present Teams observation {observation_id:x} lacks created time or content"
        ));
    }
    let modified_at = find!(
        modified: Inline<NsTAIInterval>,
        pattern!(catalog, [{ observation_id @ teams::modified_at: ?modified }])
    )
    .min_by_key(|modified| (interval_key(*modified), *modified))
    .ok_or_else(|| "Teams message modified time is missing".to_owned())?;
    let created_at = created_at.unwrap_or(modified_at);
    let attachments: BTreeSet<Id> = find!(
        attachment: Id,
        pattern!(catalog, [{ observation_id @ archive::attachment: ?attachment }])
    )
    .collect();
    let author = find!(
        value: Id,
        pattern!(catalog, [{ observation_id @ archive::author: ?value }])
    )
    .min();
    Ok(ReadVersion {
        author,
        author_names,
        deleted,
        created_at,
        modified_at,
        created_at_key: interval_key(created_at),
        content,
        attachments,
    })
}

fn message_chat_pairs<P: TriblePattern>(
    catalog: &P,
    source_id: Id,
) -> impl Iterator<Item = (Id, Id)> + '_ {
    find!(
        (message: Id, chat: Id),
        pattern!(catalog, [
            {
                ?message @
                metadata::tag: archive::kind_message,
                teams::chat: ?chat,
                teams::message_id: _?external,
            },
            {
                ?chat @
                metadata::tag: teams::kind_chat,
                teams::source: source_id,
            }
        ])
    )
}

fn current_messages<P: TriblePattern>(
    catalog: &P,
    source_id: Id,
) -> Result<Vec<ReadMessage>, String> {
    let mut message_chats = BTreeMap::<Id, Id>::new();
    for (message, chat) in message_chat_pairs(catalog, source_id) {
        message_chats
            .entry(message)
            .and_modify(|v| *v = (*v).min(chat))
            .or_insert(chat);
    }
    let mut result = Vec::new();
    for (message, versions) in current_message_states(catalog, source_id) {
        let chat = message_chats.get(&message).copied().ok_or_else(|| {
            format!("Teams causal state names message {message:x} outside source {source_id:x}")
        })?;
        let mut distinct: Vec<Option<(ReadVersion, Id)>> = Vec::new();
        for version in versions {
            // Keep the first observation for raw forward extraction. Raw JSON
            // and observation identity do not distinguish visible versions.
            let record = match version {
                MessageVersion::Present(id) | MessageVersion::Deleted(id) => {
                    let deleted = matches!(version, MessageVersion::Deleted(_));
                    Some((read_message_observation(catalog, id, deleted)?, id))
                }
                MessageVersion::Removed => None,
            };
            if !distinct
                .iter()
                .any(|kept| kept.as_ref().map(|(v, _)| v) == record.as_ref().map(|(v, _)| v))
            {
                distinct.push(record);
            }
        }
        result.push(ReadMessage {
            message_id: message,
            chat_id: chat,
            versions: distinct,
        });
    }
    Ok(result)
}

fn load_chat_map<P: TriblePattern>(
    texts: &HostTexts<'_>,
    catalog: &P,
    source_id: Id,
) -> Result<HashMap<Id, String>, String> {
    let mut map = HashMap::new();
    for (chat_id, handle) in find!(
        (chat: Id, chat_id: TextHandle),
        pattern!(catalog, [{
            ?chat @
            metadata::tag: teams::kind_chat,
            teams::source: source_id,
            teams::chat_id: ?chat_id,
        }])
    ) {
        let value = read_utf8string(texts, handle, "Teams chat id")?;
        map.insert(chat_id, value);
    }
    Ok(map)
}

fn load_message_external_map<P: TriblePattern>(
    texts: &HostTexts<'_>,
    catalog: &P,
    source_id: Id,
) -> Result<HashMap<Id, String>, String> {
    let mut map = HashMap::new();
    for (message_id, handle) in find!(
        (message: Id, external: TextHandle),
        pattern!(catalog, [
            {
                ?message @
                metadata::tag: archive::kind_message,
                teams::chat: _?chat,
                teams::message_id: ?external,
            },
            {
                _?chat @
                metadata::tag: teams::kind_chat,
                teams::source: source_id,
            }
        ])
    ) {
        let value = read_utf8string(texts, handle, "Teams message id")?;
        map.insert(message_id, value);
    }
    Ok(map)
}

fn filter_external_ids(
    requested: Option<&str>,
    map: &HashMap<Id, String>,
    kind: &str,
) -> Result<Option<HashSet<Id>>, String> {
    let Some(requested) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let ids: HashSet<Id> = map
        .iter()
        .filter_map(|(id, external)| (external == requested).then_some(*id))
        .collect();
    if ids.is_empty() {
        return Err(format!("No {kind} found for id {requested}"));
    }
    Ok(Some(ids))
}

fn attachment_reference(source_kind: Option<&str>, source_id: &str) -> String {
    match source_kind {
        Some(kind @ ("attachment" | "hosted-content")) => format!("{kind}:{source_id}"),
        _ => source_id.to_owned(),
    }
}

fn with_alternatives(shown: Option<&str>, others: &[String], noun: &str) -> String {
    let shown = shown.unwrap_or("-");
    match others.len() {
        0 => shown.to_owned(),
        1 => format!("{shown} (+1 other {noun}: {})", others[0]),
        count => format!("{shown} (+{count} other {noun}s: {})", others.join(", ")),
    }
}

struct AttachmentRow {
    attachment_id: Id,
    message_id: Id,
    chat_id: Id,
    created_at: Inline<NsTAIInterval>,
    created_at_key: i128,
    source_id: TextHandle,
    source_kind: Option<TextHandle>,
    source_pointers: BTreeSet<TextHandle>,
    name: Option<TextHandle>,
    other_names: BTreeSet<TextHandle>,
    media_type: Option<TextHandle>,
    other_media_types: BTreeSet<TextHandle>,
    size: Option<Inline<U256BE>>,
}

// ---------------------------------------------------------------------------
// Exported MCP tools
// ---------------------------------------------------------------------------

fn attachments_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tenant", "chat_id", "message_id", "limit", "descending"])?;
    let tenant = host.string("tenant")?;
    let chat_id = host.string("chat_id")?;
    let message_id = host.string("message_id")?;
    let limit_i64 = host.integer("limit")?.unwrap_or(20);
    if limit_i64 < 0 {
        return Err("limit must be non-negative".to_owned());
    }
    let limit = limit_i64 as usize;
    let descending = host.flag("descending")?.unwrap_or(false);
    if let Some(ref t) = tenant {
        validate_tenant_selector(t)?;
    }

    require_role(host, TEAMS_SCOPE_ID, "teams")?;
    let facts = host.facts(TEAMS_SCOPE_ID);
    let texts = host.texts();

    let source = match tenant.as_deref() {
        Some(t) => source_id_for_tenant(t)?,
        None => sole(
            source_ids(&facts),
            "Teams archive source (select a tenant when more than one exists)",
        )?,
    };
    let context = load_context(&texts, &facts, source)?;
    let chat_map = load_chat_map(&texts, &facts, source)?;
    let message_map = load_message_external_map(&texts, &facts, source)?;
    let chat_filter = filter_external_ids(chat_id.as_deref(), &chat_map, "chat")?;
    let message_filter = filter_external_ids(message_id.as_deref(), &message_map, "message")?;

    let mut rows = Vec::new();
    for message in current_messages(&facts, source)? {
        if chat_filter
            .as_ref()
            .is_some_and(|filter| !filter.contains(&message.chat_id))
            || message_filter
                .as_ref()
                .is_some_and(|filter| !filter.contains(&message.message_id))
        {
            continue;
        }
        let mut occurrences = BTreeMap::<Id, (i128, Inline<NsTAIInterval>)>::new();
        for version in message.live() {
            for &attachment_id in &version.attachments {
                let sent = (version.created_at_key, version.created_at);
                occurrences
                    .entry(attachment_id)
                    .and_modify(|kept| *kept = (*kept).min(sent))
                    .or_insert(sent);
            }
        }
        for (attachment_id, (created_at_key, created_at)) in occurrences {
            let Some(source_id) = find!(
                value: TextHandle,
                pattern!(&facts, [{ attachment_id @ archive::attachment_source_id: ?value }])
            )
            .min() else {
                continue;
            };
            let source_kind = find!(
                value: TextHandle,
                pattern!(&facts, [{ attachment_id @ teams::attachment_kind: ?value }])
            )
            .min();
            let source_pointers: BTreeSet<TextHandle> = find!(
                value: TextHandle,
                pattern!(&facts, [{ attachment_id @ archive::attachment_source_pointer: ?value }])
            )
            .collect();
            let file_id = find!(
                file: Id,
                pattern!(&facts, [{ attachment_id @ archive::attachment_file: ?file }])
            )
            .min();
            let occurrence_names: BTreeSet<TextHandle> = find!(
                value: TextHandle,
                pattern!(&facts, [{ attachment_id @ archive::attachment_name: ?value }])
            )
            .collect();
            let mut names = if occurrence_names.is_empty() {
                file_id
                    .map(|fid| {
                        find!(
                            value: TextHandle,
                            pattern!(&facts, [{ fid @ file_attrs::name: ?value }])
                        )
                        .collect::<BTreeSet<_>>()
                    })
                    .unwrap_or_default()
            } else {
                occurrence_names
            };
            let mut media_types = file_id
                .map(|fid| {
                    find!(
                        value: TextHandle,
                        pattern!(&facts, [
                            { fid @ file_attrs::media_type: _?media_type },
                            { _?media_type @
                                metadata::tag: &KIND_MEDIA_TYPE,
                                metadata::name: ?value,
                            }
                        ])
                    )
                    .collect::<BTreeSet<_>>()
                })
                .unwrap_or_default();
            let size = find!(
                value: Inline<U256BE>,
                pattern!(&facts, [{ attachment_id @ archive::attachment_size_bytes: ?value }])
            )
            .min();
            rows.push(AttachmentRow {
                attachment_id,
                message_id: message.message_id,
                chat_id: message.chat_id,
                created_at,
                created_at_key,
                source_id,
                source_kind,
                source_pointers,
                name: names.pop_first(),
                other_names: names,
                media_type: media_types.pop_first(),
                other_media_types: media_types,
                size,
            });
        }
    }

    rows.sort_by(|left, right| {
        left.created_at_key
            .cmp(&right.created_at_key)
            .then_with(|| left.attachment_id.cmp(&right.attachment_id))
    });
    let total = rows.len();
    if limit > 0 && total > limit {
        rows = rows.split_off(total - limit);
        host.note(&format!(
            "showing newest {limit} of {total} Teams attachment(s); pass a larger limit or limit=0 for all"
        ));
    }
    if descending {
        rows.reverse();
    }

    let mut out = context_banner(&context);
    for row in rows {
        let chat = chat_map
            .get(&row.chat_id)
            .cloned()
            .unwrap_or_else(|| format!("{}", row.chat_id));
        let msg = message_map
            .get(&row.message_id)
            .cloned()
            .unwrap_or_else(|| format!("{}", row.message_id));
        let source_id_text = read_utf8string(&texts, row.source_id, "Teams attachment source id")?;
        let source_kind_text = row
            .source_kind
            .map(|h| read_utf8string(&texts, h, "Teams attachment kind"))
            .transpose()?;
        let mut source_pointers = row
            .source_pointers
            .into_iter()
            .map(|h| read_utf8string(&texts, h, "Teams attachment pointer"))
            .collect::<Result<Vec<_>, String>>()?;
        source_pointers.sort();
        source_pointers.dedup();
        let name = row
            .name
            .map(|h| read_utf8string(&texts, h, "Teams attachment name"))
            .transpose()?;
        let other_names = row
            .other_names
            .into_iter()
            .map(|h| read_utf8string(&texts, h, "Teams attachment name"))
            .collect::<Result<Vec<_>, String>>()?;
        let media_type = row
            .media_type
            .map(|h| read_utf8string(&texts, h, "Teams attachment media type"))
            .transpose()?;
        let other_media_types = row
            .other_media_types
            .into_iter()
            .map(|h| read_utf8string(&texts, h, "Teams attachment media type"))
            .collect::<Result<Vec<_>, String>>()?;
        let size = row.size.map(inline_u256_to_u128).transpose()?;

        let _ = writeln!(
            out,
            "[{}] ({}) msg={} attachment={} name={} mime={} size={} source={}",
            format_interval(row.created_at),
            chat,
            msg,
            attachment_reference(source_kind_text.as_deref(), &source_id_text),
            with_alternatives(name.as_deref(), &other_names, "name"),
            with_alternatives(media_type.as_deref(), &other_media_types, "media type"),
            size.map(|s| s.to_string()).as_deref().unwrap_or("-"),
            if source_pointers.is_empty() {
                "-".to_owned()
            } else {
                source_pointers.join(" | ")
            }
        );
    }
    Ok(out)
}

fn context_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tenant"])?;
    let tenant = host.string("tenant")?;
    if let Some(ref t) = tenant {
        validate_tenant_selector(t)?;
    }

    require_role(host, TEAMS_SCOPE_ID, "teams")?;
    let facts = host.facts(TEAMS_SCOPE_ID);
    let texts = host.texts();

    let source = match tenant.as_deref() {
        Some(t) => source_id_for_tenant(t)?,
        None => sole(
            source_ids(&facts),
            "Teams source (select a tenant when more than one exists)",
        )?,
    };
    let context = load_context(&texts, &facts, source)?;
    Ok(render_context(&context))
}

fn context_set(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tenant", "present_as", "boundary"])?;
    let tenant = host
        .string("tenant")?
        .ok_or_else(|| "missing required argument `tenant`".to_owned())?;
    let present_as = host
        .string("present_as")?
        .ok_or_else(|| "missing required argument `present_as`".to_owned())?;
    let boundary = host
        .string("boundary")?
        .ok_or_else(|| "missing required argument `boundary`".to_owned())?;

    validate_tenant_selector(&tenant)?;
    validate_nonempty(&present_as, "present_as")?;
    validate_nonempty(&boundary, "boundary")?;

    // Hosted `context_set` runs under a strict complete session so no unread
    // context head is missed before superseding.
    host.require_complete(TEAMS_SCOPE_ID)?;
    let facts = host.facts(TEAMS_SCOPE_ID);

    let source_id = source_id_for_tenant(&tenant)?;
    let supersedes = context_head_ids(&facts, source_id);
    let now = host.now_tai()?;
    let present_as_trimmed = present_as.trim();
    let boundary_trimmed = boundary.trim();

    let mut fragment = source_fragment(&tenant);
    let mut ctx_frag = Fragment::empty();
    let name_handle = ctx_frag.put::<UTF8String, _>(present_as_trimmed.to_owned());
    let boundary_handle = ctx_frag.put::<UTF8String, _>(boundary_trimmed.to_owned());
    ctx_frag += entity! {
        metadata::tag: teams::kind_context,
        teams::source: source_id,
        metadata::created_at: now,
        metadata::supersedes*: supersedes,
        metadata::name: name_handle,
        metadata::description: boundary_handle,
    };
    let context_id = ctx_frag
        .root()
        .ok_or_else(|| "context fragment has no root".to_owned())?;
    fragment += ctx_frag;

    host.stage_fragment(TEAMS_SCOPE_ID, &fragment)?;

    let ctx = PresentationContext {
        name: Some(present_as_trimmed.to_owned()),
        boundary: Some(boundary_trimmed.to_owned()),
    };
    Ok(format!(
        "context_id: {context_id:x}\n{}",
        render_context(&ctx)
    ))
}

fn auth_status(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tenant"])?;
    let tenant = host.string("tenant")?;
    if let Some(ref t) = tenant {
        validate_tenant_selector(t)?;
    }

    require_role(host, TEAMS_SCOPE_ID, "teams")?;
    let facts = host.facts(TEAMS_SCOPE_ID);
    let texts = host.texts();

    let all_sources = auth_profile_sources(&facts);
    let banner_source = match tenant.as_deref() {
        Some(t) => Some(source_id_for_tenant(t)?),
        None => (all_sources.len() == 1).then(|| *all_sources.first().unwrap()),
    };
    let context = banner_source
        .map(|s| load_context(&texts, &facts, s))
        .transpose()?
        .unwrap_or_default();

    let mut out = context_banner(&context);
    let sources = match tenant.as_deref() {
        Some(t) => BTreeSet::from([source_id_for_tenant(t)?]),
        None => all_sources,
    };
    if sources.is_empty() {
        let _ = writeln!(out, "auth_profile: (unset)");
        return Ok(out);
    }
    for source in sources {
        let label = source_label(&texts, &facts, source)
            .unwrap_or_else(|_| format!("unknown-source-{source:x}"));
        let _ = writeln!(out, "tenant: {label}");
        match auth_profile_head(&facts, source) {
            AuthProfileHead::Missing => {
                let _ = writeln!(out, "auth_profile: (unset)");
            }
            AuthProfileHead::Forked(heads) => {
                let _ = writeln!(out, "auth_profile: FORKED {heads:?}");
            }
            AuthProfileHead::Unique(profile) => {
                let record = auth_profile(&facts, profile)?;
                let _ = writeln!(out, "auth_profile: {profile:x}");
                let _ = writeln!(
                    out,
                    "client_id: {}",
                    read_utf8string(&texts, record.client_id, "Teams client id")?
                );
                let _ = writeln!(
                    out,
                    "user_id: {}",
                    read_utf8string(&texts, record.user_id, "Teams user id")?
                );
                let _ = writeln!(
                    out,
                    "scopes: {}",
                    read_utf8string(&texts, record.scopes, "Teams scopes")?
                );
                let _ = writeln!(
                    out,
                    "client_secret_version: {}",
                    record
                        .client_secret_version
                        .map(|id| format!("{id:x}"))
                        .unwrap_or_else(|| "(unset)".to_owned())
                );
                let _ = writeln!(
                    out,
                    "delegated_token_version: {}",
                    record
                        .delegated_token_version
                        .map(|id| format!("{id:x}"))
                        .unwrap_or_else(|| "(unset)".to_owned())
                );
            }
        }
    }
    Ok(out)
}

// Use the same Gregorian parser as the host. The kit exposes Epoch as
// the clock's return type, without re-exporting hifitime. No clock read.
fn since_key(value: &str) -> Result<i128, String> {
    fn parse_as<T: std::str::FromStr>(_: fn() -> T, text: &str) -> Option<T> {
        text.parse().ok()
    }
    let invalid = || format!("invalid timestamp: {value}");
    if !["JD", "MJD", "SEC"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
    {
        if let Some(epoch) = parse_as(triblespace::core::clock::epoch_now, value) {
            return Ok(epoch.to_tai_duration().total_nanoseconds());
        }
    }
    // Graph also accepts variable-width components and subsecond fields.
    graph_time(value).ok_or_else(invalid)
}

fn graph_time(value: &str) -> Option<i128> {
    let (date, time) = value.split_once('T')?;
    let mut parts = date.splitn(3, '-');
    let year = parts.next()?.parse::<i32>().ok()?;
    let month = parts.next()?.parse::<u8>().ok()?;
    let day = parts.next()?.parse::<u8>().ok()?;
    let days = days_from_civil_unix(year, month, day);
    if civil_from_unix_days(days) != (year, month, day) {
        return None;
    }
    let time = time.trim();
    let (time, offset) = if let Some(t) = time.strip_suffix('Z') {
        (t, 0)
    } else if let Some(i) = time.rfind(['+', '-']) {
        let (hours, minutes) = time[i + 1..].split_once(':')?;
        let sign = if time.as_bytes()[i] == b'-' { -1 } else { 1 };
        let seconds = i128::from(hours.parse::<i32>().ok()?) * 3600
            + i128::from(minutes.parse::<i32>().ok()?) * 60;
        (&time[..i], sign * seconds)
    } else {
        (time, 0)
    };
    let (hms, fraction) = time.trim().split_once('.').unwrap_or((time.trim(), ""));
    let mut parts = hms.splitn(3, ':');
    let hour = parts.next()?.parse::<u8>().ok()?;
    let minute = parts.next()?.parse::<u8>().ok()?;
    let second = parts.next()?.parse::<u8>().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let nanos = fraction
        .bytes()
        .take(9)
        .take_while(u8::is_ascii_digit)
        .enumerate()
        .map(|(i, b)| i128::from(b - b'0') * 10i128.pow(8 - i as u32))
        .sum::<i128>();
    let utc = (days - UNIX_DAYS_1900_01_01) * SECS_PER_DAY
        + i128::from(hour) * 3600
        + i128::from(minute) * 60
        + i128::from(second);
    let leap = LEAP_SECONDS
        .iter()
        .rev()
        .find(|&&(y, m, d, _)| days_since_1900(y, m, d) * SECS_PER_DAY <= utc)
        .map_or(0, |row| row.3);
    Some((utc + leap - offset) * NANOS_PER_SECOND + nanos)
}

// Reject a malformed document as a whole, including unselected fields.
// Match the native JSON reader's finite numbers and nesting limit.
fn json_document(mut bytes: Bytes) -> Option<Bytes> {
    fn check(cursor: &mut Bytes, depth: usize) -> Result<(), scanner::ScanError> {
        match cursor.as_ref().first() {
            Some(b'{' | b'[') if depth >= 127 => {
                Err(scanner::ScanError::Syntax("nesting limit".into()))
            }
            Some(b'{') => scanner::object(cursor, (), |(), _, b| check(b, depth + 1)),
            Some(b'[') => scanner::array(cursor, (), |(), b| check(b, depth + 1)),
            Some(b'-' | b'0'..=b'9') => scanner::parse_f64(cursor).map(|_| ()),
            _ => scanner::skip_value(cursor),
        }
    }
    std::str::from_utf8(bytes.as_ref()).ok()?;
    scanner::skip_ws(&mut bytes);
    let mut cursor = bytes.clone();
    check(&mut cursor, 0).ok()?;
    scanner::skip_ws(&mut cursor);
    cursor.is_empty().then_some(bytes)
}

fn field(mut object: Bytes, name: &str) -> Option<Bytes> {
    scanner::object(&mut object, None, |old, key, cursor| {
        if key.as_ref() == name.as_bytes() {
            scanner::take_value(cursor).map(Some)
        } else {
            scanner::skip_value(cursor)?;
            Ok(old)
        }
    })
    .ok()
    .flatten()
}

fn string(mut value: Bytes) -> Option<String> {
    let bytes = scanner::parse_string(&mut value).ok()?;
    let text = std::str::from_utf8(bytes.as_ref()).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn forward(attachment: Bytes) -> Option<(Option<String>, String, String)> {
    if !string(field(attachment.clone(), "contentType")?)?
        .eq_ignore_ascii_case("forwardedMessageReference")
    {
        return None;
    }
    let id = field(attachment.clone(), "id").and_then(string);
    let raw = string(field(attachment, "content")?)?;
    let parsed = json_document(Bytes::from(raw.as_bytes().to_vec()));
    let content = parsed
        .clone()
        .and_then(|v| field(v, "originalMessageContent"))
        .and_then(string);
    let (sender, text) = match (parsed, content) {
        (Some(obj), Some(text)) => {
            let sender = field(obj.clone(), "originalSender")
                .or_else(|| field(obj, "originalMessageSender"))
                .and_then(|s| {
                    let display = field(s.clone(), "user")
                        .and_then(|u| field(u, "displayName"))
                        .or_else(|| field(s.clone(), "displayName"));
                    string(display.unwrap_or(s))
                });
            (sender, text)
        }
        _ => (None, raw),
    };
    let label = match sender {
        Some(sender) => format!("[forwarded from {sender}: {text}]"),
        None => format!("[forwarded: {text}]"),
    };
    Some((id, text, label))
}

fn with_forwards(mut body: String, raw: Bytes) -> String {
    let Some(mut array) = json_document(raw).and_then(|doc| field(doc, "attachments")) else {
        return body;
    };
    let _ = scanner::array(&mut array, (), |(), cursor| {
        if let Some((id, text, label)) = forward(scanner::take_value(cursor)?) {
            if let Some(id) = id {
                for suffix in ["></attachment>", "/>", " />"] {
                    let placeholder = format!("<attachment id=\"{id}\"{suffix}");
                    if body.contains(&placeholder) {
                        body = body.replacen(&placeholder, &label, 1);
                        return Ok(());
                    }
                }
            }
            if !body.contains(&text) {
                if !body.trim().is_empty() {
                    body.push('\n');
                }
                body.push_str(&label);
            }
        }
        Ok(())
    });
    body
}

fn read_messages(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tenant", "chat_id", "since", "limit", "descending"])?;
    let tenant = host.string("tenant")?;
    let chat_id = host.string("chat_id")?;
    let since = host
        .string("since")?
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(since_key)
        .transpose()?;
    let limit = usize::try_from(host.integer("limit")?.unwrap_or(20))
        .map_err(|_| "limit must be non-negative")?;
    let descending = host.flag("descending")?.unwrap_or(false);
    require_role(host, TEAMS_SCOPE_ID, "teams")?;
    let facts = host.facts(TEAMS_SCOPE_ID);
    let texts = host.texts();
    let source = match tenant.as_deref() {
        Some(t) => source_id_for_tenant(t)?,
        None => sole(
            source_ids(&facts),
            "Teams archive source (select a tenant when more than one exists)",
        )?,
    };
    let mut out = context_banner(&load_context(&texts, &facts, source)?);
    let chats = load_chat_map(&texts, &facts, source)?;
    let filter = filter_external_ids(chat_id.as_deref(), &chats, "chat")?;
    // The limit counts logical messages, never their competing versions.
    let mut rows = Vec::new();
    for message in current_messages(&facts, source)? {
        if filter
            .as_ref()
            .is_some_and(|ids| !ids.contains(&message.chat_id))
        {
            continue;
        }
        let Some(sent) = message.live().map(|v| v.created_at_key).min() else {
            continue;
        };
        if since.is_none_or(|start| sent >= start) {
            rows.push((sent, message));
        }
    }
    rows.sort_by_key(|(sent, message)| (*sent, message.message_id));
    let total = rows.len();
    if limit > 0 && total > limit {
        rows = rows.split_off(total - limit);
        host.note(&format!(
            "showing newest {limit} of {total} Teams message(s); pass a larger limit or limit=0 for all"
        ));
    }
    if descending {
        rows.reverse();
    }
    for (_, message) in rows {
        let chat = chats
            .get(&message.chat_id)
            .cloned()
            .unwrap_or_else(|| message.chat_id.to_string());
        let count = message.versions.len();
        for (index, version) in message.versions.into_iter().enumerate() {
            let mut created = "time unknown".to_owned();
            let mut modified = created.clone();
            let mut names = BTreeSet::new();
            let mut body = "(deleted)".to_owned();
            if let Some((v, id)) = version {
                created = format_interval(v.created_at);
                modified = format_interval(v.modified_at);
                if !v.deleted {
                    if let Some(content) = v.content {
                        body = read_utf8string(&texts, content, "Teams message content")?;
                        let raw = find!(h: TextHandle, pattern!(&facts, [{ id @ teams::message_raw: ?h }])).min();
                        if let Some(handle) = raw {
                            if let Some(bytes) =
                                texts.try_get_raw(handle.raw).map_err(|e| e.to_string())?
                            {
                                body = with_forwards(body, bytes);
                            }
                        }
                    }
                }
                for name in v.author_names {
                    names.insert(read_utf8string(&texts, name, "Teams author display name")?);
                }
            }
            if names.is_empty() {
                names.insert("unknown".to_owned());
            }
            let author = names.into_iter().collect::<Vec<_>>().join(" / ");
            let conflict = if count > 1 {
                format!(
                    " [CONFLICTING {}/{count} of message {:x}, modified {modified}]",
                    index + 1,
                    message.message_id
                )
            } else {
                String::new()
            };
            let _ = writeln!(out, "[{created}]{conflict} ({chat}) {author}: {body}");
        }
    }
    Ok(out)
}

fn search(host: &Host) -> Result<String, String> {
    host.only_arguments(&["query", "literal", "limit", "tenant"])?;
    require_role(host, TEAMS_SCOPE_ID, "teams")?;
    let facts = host.facts(TEAMS_SCOPE_ID);
    let texts = host.texts();
    let sources = match host.string("tenant")? {
        Some(tenant) => BTreeSet::from([source_id_for_tenant(&tenant)?]),
        None => source_ids(&facts),
    };
    struct Entry {
        message: Id,
        chat: String,
        author: String,
        created: Option<Inline<NsTAIInterval>>,
        content: TextHandle,
        observation: Id,
    }
    let mut entries = Vec::new();
    for source in sources {
        let mut chats = BTreeMap::new();
        for (chat, handle) in find!(
            (chat: Id, h: TextHandle),
            pattern!(&facts, [{ ?chat @ metadata::tag: teams::kind_chat,
                teams::source: source, teams::chat_id: ?h }])
        ) {
            chats.entry(chat).or_insert_with(|| {
                read_utf8string(&texts, handle, "Teams chat id").unwrap_or_default()
            });
        }
        let mut messages = BTreeMap::new();
        for (message, chat) in message_chat_pairs(&facts, source) {
            messages.entry(message).or_insert(chat);
        }
        for (message, versions) in current_message_states(&facts, source) {
            let Some(chat) = messages.get(&message) else {
                continue;
            };
            let mut seen = BTreeSet::new();
            for version in versions {
                let MessageVersion::Present(observation) = version else {
                    continue;
                };
                let Some(content) = find!(h: TextHandle,
                    pattern!(&facts, [{ observation @ archive::content: ?h }]))
                .min() else {
                    continue;
                };
                let created = find!(t: Inline<NsTAIInterval>,
                    pattern!(&facts, [{ observation @ metadata::created_at: ?t }]))
                .min_by_key(|t| (interval_key(*t), *t))
                .or_else(|| {
                    find!(t: Inline<NsTAIInterval>,
                        pattern!(&facts, [{ observation @ teams::modified_at: ?t }]))
                    .min_by_key(|t| (interval_key(*t), *t))
                });
                let names: BTreeSet<_> = find!(h: TextHandle,
                    pattern!(&facts, [{ observation @ teams::author_name: ?h }]))
                .filter_map(|h| read_utf8string(&texts, h, "Teams author display name").ok())
                .collect();
                let author = if names.is_empty() {
                    "unknown".to_owned()
                } else {
                    names.into_iter().collect::<Vec<_>>().join(" / ")
                };
                if seen.insert((content, author.clone(), created)) {
                    entries.push((
                        content.raw,
                        Entry {
                            message,
                            observation,
                            content,
                            created,
                            author,
                            chat: chats
                                .get(chat)
                                .cloned()
                                .unwrap_or_else(|| format!("{chat:x}")),
                        },
                    ));
                }
            }
        }
    }
    let hits = host.search_versions(
        TEAMS_SCOPE_ID,
        archive::content.id(),
        "Teams",
        entries,
        |v| {
            (
                std::cmp::Reverse(v.created.map_or(0, interval_key)),
                v.message,
                v.content,
                v.author.clone(),
                v.created,
            )
        },
    )?;
    let mut out = String::new();
    for (entry, score) in hits {
        let mut body = read_utf8string(&texts, entry.content, "Teams message content")?;
        let id = entry.observation;
        let raw = find!(h: TextHandle, pattern!(&facts, [{ id @ teams::message_raw: ?h }])).min();
        if let Some(bytes) = raw.and_then(|h| texts.try_get_raw(h.raw).ok().flatten()) {
            body = with_forwards(body, bytes);
        }
        let time = entry
            .created
            .map(format_interval)
            .unwrap_or_else(|| "time unknown".into());
        let score = score.map(|s| format!("{s:.3}  ")).unwrap_or_default();
        writeln!(
            out,
            "{score}[{time}] ({}) {}: {body}",
            entry.chat, entry.author
        )
        .unwrap();
    }
    Ok(out)
}
