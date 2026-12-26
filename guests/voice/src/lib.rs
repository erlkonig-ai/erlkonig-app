//! Voice routing, voiceprint listing and retirement operate on stored facts.
//! Synthesis and enrollment (host files) stay on the built-in host.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, U256BE},
    Fragment, Inline, IntoInline,
};

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/voice.rs"]
mod voice_schema;

use voice_schema::{
    route, CHANNEL_SAY, CHANNEL_SHOUT, COLLECTION_SCOPE_ID as VOICE_SCOPE_ID, KIND_LIVE_RECORD,
    KIND_ROUTE,
};

type TextHandle = Inline<Handle<UTF8String>>;

const DEFAULT_SAY_DEVICES: &[&str] = &["AirPods Max", "AirPods Pro", "AirPods", "Headphones"];
const DEFAULT_SHOUT_DEVICES: &[&str] = &[
    "Reachy Mini Audio",
    "Studio Display Speakers",
    "MacBook Pro Speakers",
];

erlkonig_guest::export_faculty! {
    "erlkonig_voice_route" => voice_route,
    "erlkonig_voice_route_set" => voice_route_set,
    "erlkonig_voice_voiceprint_list" => voiceprint_list,
    "erlkonig_voice_voiceprint_retire" => voiceprint_retire,
}

fn require_role(host: &Host, role: Id, label: &str) -> Result<(), String> {
    if !host.role_present(role)? {
        return Err(format!("workspace collection role {label} is unconfigured"));
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DeviceClass {
    Private,
    Reachy,
    Speaker,
}

/// Fail-closed device classification matching `faculties::voice::routing::classify`.
fn classify(name: &str) -> DeviceClass {
    let n = name.to_lowercase();
    const SPEAKER_MARKERS: &[&str] = &["pill", "speaker", "soundlink", "sonos", "homepod"];
    if SPEAKER_MARKERS.iter().any(|h| n.contains(h)) {
        return DeviceClass::Speaker;
    }
    const PRIVATE_HINTS: &[&str] = &[
        "airpods",
        "headphone",
        "headset",
        "earbud",
        "earphone",
        "earpod",
        "ear pod",
        "in-ear",
        "beats",
        "buds",
        " wf-",
        " wh-",
        "powerbeats",
    ];
    if PRIVATE_HINTS.iter().any(|h| n.contains(h)) {
        return DeviceClass::Private;
    }
    if n.contains("reachy") {
        return DeviceClass::Reachy;
    }
    DeviceClass::Speaker
}

fn try_load_text(texts: &HostTexts<'_>, handle: TextHandle) -> Option<String> {
    let raw = texts.try_get_raw(handle.raw).ok()??;
    std::str::from_utf8(raw.as_ref()).ok().map(str::to_owned)
}

fn load_route<P: TriblePattern>(texts: &HostTexts<'_>, facts: &P, channel: &str) -> Vec<String> {
    let rows: Vec<(i128, u64, String)> = find!(
        (
            _id: Id,
            device: TextHandle,
            priority: u64,
            updated_at: (i128, i128)
        ),
        pattern!(facts, [{
            ?_id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_ROUTE,
                route::channel: channel.to_owned(),
                route::device: ?device,
                route::priority: ?priority,
                metadata::updated_at: ?updated_at,
        }])
    )
    .filter_map(|(_, device, priority, updated_at)| {
        if updated_at.0 != updated_at.1 {
            return None;
        }
        let text = try_load_text(texts, device)?;
        Some((updated_at.0, priority, text))
    })
    .collect();

    let Some(latest_gen) = rows.iter().map(|(k, _, _)| *k).max() else {
        let defaults = match channel {
            CHANNEL_SAY => DEFAULT_SAY_DEVICES,
            _ => DEFAULT_SHOUT_DEVICES,
        };
        return defaults.iter().map(|s| (*s).to_owned()).collect();
    };
    let mut entries: Vec<(u64, String)> = rows
        .into_iter()
        .filter(|(k, _, _)| *k == latest_gen)
        .map(|(_, p, d)| (p, d))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    entries.into_iter().map(|(_, d)| d).collect()
}

fn voice_route(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    require_role(host, VOICE_SCOPE_ID, "voice")?;
    let facts = host.facts(VOICE_SCOPE_ID);
    let texts = host.texts();

    let mut out = String::new();
    for channel in [CHANNEL_SAY, CHANNEL_SHOUT] {
        let devices = load_route(&texts, &facts, channel);
        let _ = writeln!(
            out,
            "{channel} policy (priority order): {}",
            devices.join(" → ")
        );
    }
    Ok(out)
}

fn voice_route_set(host: &Host) -> Result<String, String> {
    host.only_arguments(&["channel", "devices"])?;
    let channel_raw = host
        .string("channel")?
        .ok_or_else(|| "missing required argument `channel`".to_owned())?;
    let channel = match channel_raw.as_str() {
        CHANNEL_SAY => CHANNEL_SAY,
        CHANNEL_SHOUT => CHANNEL_SHOUT,
        _ => {
            return Err(format!("unknown channel {channel_raw:?}; use say or shout"));
        }
    };
    let devices = host
        .optional_strings_at(&["devices"])?
        .ok_or_else(|| "missing required argument `devices`".to_owned())?;
    if devices.is_empty() {
        return Err("a route needs at least one device pattern".to_owned());
    }
    if devices.iter().any(|name| name.trim().is_empty()) {
        return Err("device patterns must not be empty".to_owned());
    }

    require_role(host, VOICE_SCOPE_ID, "voice")?;
    let set_time = host.now_tai()?;
    let mut generation = Fragment::empty();
    for (index, dev) in devices.iter().enumerate() {
        let priority: Inline<U256BE> = (index as u64).to_inline();
        generation += entity! {
            metadata::tag: &KIND_LIVE_RECORD,
            metadata::tag: &KIND_ROUTE,
            metadata::updated_at: set_time,
            route::channel: channel,
            route::device: dev.as_str(),
            route::priority: priority,
        };
    }
    host.stage_fragment(VOICE_SCOPE_ID, &generation)?;

    let mut out = String::new();
    if channel == CHANNEL_SAY {
        for pattern in &devices {
            if classify(pattern) != DeviceClass::Private {
                let _ = writeln!(
                    out,
                    "warning: {pattern:?} is not classified private and cannot route say to a speaker"
                );
            }
        }
    }
    let _ = writeln!(out, "{channel} policy set: {}", devices.join(" → "));
    Ok(out)
}

// Relations re-exports the Archive author attribute. As in the Relations
// guest, expose just that declaration without pulling in the search index.
mod schemas {
    pub mod archive {
        pub mod archive {
            use triblespace::prelude::*;
            attributes! {
                /// Generic author relation from `faculties/src/schemas/archive.rs`.
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: inlineencodings::GenId;
            }
        }
    }
}

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

use relations_schema::{
    lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS, KIND_PERSON_ID, KIND_PERSON_LIFECYCLE,
    KIND_PERSON_PROFILE,
};
use triblespace::prelude::blobencodings::RawBytes;
use voice_schema::{voiceprint, KIND_VOICEPRINT, KIND_VOICEPRINT_RETIRE};

// Only edges within the selected track remove heads. A fork has several heads.
fn heads(facts: &impl TriblePattern, nodes: BTreeSet<Id>) -> BTreeSet<Id> {
    let mut result = nodes.clone();
    for child in nodes {
        for parent in find!(p: Id, pattern!(facts, [{ child @ metadata::supersedes: ?p }])) {
            result.remove(&parent);
        }
    }
    result
}

fn profiles(facts: &impl TriblePattern, person: Id, tag: Id) -> BTreeSet<Id> {
    heads(
        facts,
        find!(id: Id, pattern!(facts, [{ ?id @
            metadata::tag: tag, profile::of: person, metadata::name: _?label,
        }]))
        .collect(),
    )
}

fn name(facts: &impl TriblePattern, id: Id) -> Option<TextHandle> {
    find!(v: TextHandle, pattern!(facts, [{ id @ metadata::name: ?v }])).min_by_key(|v| v.raw)
}

fn display(host: &Host, person: Id) -> Result<String, String> {
    let fallback = format!("{person:x}");
    if !host.role_present(RELATIONS)? {
        return Ok(fallback);
    }
    let facts = host.facts(RELATIONS);
    let tags: BTreeSet<_> =
        find!(tag: Id, pattern!(&facts, [{ person @ metadata::tag: ?tag }])).collect();
    for (anchor, tag) in [
        (KIND_PERSON_ID, KIND_PERSON_PROFILE),
        (
            relations_schema::KIND_ORGANISATION,
            relations_schema::KIND_ORGANISATION_PROFILE,
        ),
    ] {
        if tags.contains(&anchor) {
            let ids = profiles(&facts, person, tag);
            if ids.len() == 1 {
                if let Some(label) = name(&facts, *ids.first().unwrap())
                    .and_then(|h| try_load_text(&host.texts(), h))
                {
                    return Ok(if label.trim().is_empty() {
                        fallback
                    } else {
                        label
                    });
                }
            }
        }
    }
    let ids = heads(
        &facts,
        find!(id: Id, pattern!(&facts, [{ ?id @
            metadata::tag: relations_schema::KIND_GROUP_SNAPSHOT,
            relations_schema::group::snapshot_of: person, metadata::name: _?name,
        }]))
        .collect(),
    );
    Ok(ids
        .first()
        .filter(|_| ids.len() == 1)
        .and_then(|id| name(&facts, *id))
        .and_then(|h| try_load_text(&host.texts(), h))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback))
}

fn resolve_person(host: &Host, selector: &str) -> Result<Id, String> {
    if selector.is_empty() {
        return Err("person must not be empty".into());
    }
    if !host.role_present(RELATIONS)? {
        return Id::from_hex(selector).ok_or_else(|| {
            format!("Relations role is not configured in this workspace; pass a 32-hex person ID instead of {selector:?}")
        });
    }
    host.require_complete(RELATIONS)?;
    let facts = host.facts(RELATIONS);
    let key = selector.to_ascii_lowercase();
    let exact = key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit());
    let mut found = Vec::new();
    let anchors: BTreeSet<_> =
        find!(id: Id, pattern!(&facts, [{ ?id @ metadata::tag: KIND_PERSON_ID }])).collect();
    for person in anchors {
        let mut matched = format!("{person:x}").starts_with(&key);
        if exact && !matched {
            continue;
        }
        let current = profiles(&facts, person, KIND_PERSON_PROFILE);
        if current.is_empty() {
            return Err(format!("person {person:x} has no profile snapshot"));
        }
        for &id in &current {
            if matched {
                break;
            }
            let aliases = find!(v: TextHandle, pattern!(&facts, [{ id @ profile::alias: ?v }]));
            for h in name(&facts, id).into_iter().chain(aliases) {
                let text = try_load_text(&host.texts(), h)
                    .ok_or_else(|| format!("unreadable Relations name for {person:x}"))?;
                if text.trim().eq_ignore_ascii_case(selector) {
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            continue;
        }
        // A retired person can still have a voiceprint. Require a settled
        // lifecycle, but accept either verdict, just like person_state.
        let life = heads(
            &facts,
            find!(id: Id, pattern!(&facts, [{ ?id @
                metadata::tag: KIND_PERSON_LIFECYCLE,
                lifecycle::of: person,
                lifecycle::retired: _?retired,
            }]))
            .collect(),
        );
        if current.len() != 1 || life.len() != 1 {
            return Err(format!("unsettled Relations person {person:x}"));
        }
        found.push(person);
    }
    match found.as_slice() {
        [] => Err(format!("no person matches {selector:?} in Relations")),
        [person] => Ok(*person),
        _ => {
            let ids = found
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!("multiple persons match '{selector}': {ids}"))
        }
    }
}

// Listing considers all live nodes. A retirement supersedes only the
// selected person's heads, including concurrent retirement markers.
fn voiceprint_heads(facts: &impl TriblePattern, selected: Option<Id>) -> BTreeSet<Id> {
    let mut nodes = BTreeSet::new();
    for tag in [KIND_VOICEPRINT, KIND_VOICEPRINT_RETIRE] {
        for (id, person) in find!((id: Id, person: Id), pattern!(facts, [{ ?id @
            metadata::tag: KIND_LIVE_RECORD, metadata::tag: tag, voiceprint::person: ?person,
        }])) {
            if selected.is_none_or(|p| p == person) {
                nodes.insert(id);
            }
        }
    }
    heads(facts, nodes)
}

fn active_rows(
    facts: &impl TriblePattern,
) -> Vec<(
    Id,
    Id,
    Inline<Handle<RawBytes>>,
    f64,
    TextHandle,
    (i128, i128),
)> {
    let current = voiceprint_heads(facts, None);
    let mut rows: Vec<_> = find!(
        (id: Id, person: Id, data: Inline<Handle<RawBytes>>, score: f64,
         format: TextHandle, created: (i128, i128)),
        pattern!(facts, [{ ?id @
            metadata::tag: KIND_LIVE_RECORD,
            metadata::tag: KIND_VOICEPRINT,
            voiceprint::person: ?person,
            voiceprint::data: ?data,
            voiceprint::min_score: ?score,
            voiceprint::format: ?format,
            metadata::created_at: ?created,
        }])
    )
    .filter(|(id, _, _, score, _, t)| current.contains(id) && score.is_finite() && t.0 == t.1)
    .collect();
    rows.sort_by_key(|r| (r.1, r.0));
    rows
}

fn voiceprint_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    require_role(host, VOICE_SCOPE_ID, "voice")?;
    let texts = host.texts();
    let mut out = String::new();
    for (id, person, data, score, format, created) in active_rows(&host.facts(VOICE_SCOPE_ID)) {
        let Some(raw) = texts.try_get_raw(format.raw).map_err(|e| e.to_string())? else {
            host.note(&format!("Voice voiceprint {id:X} format could not be read: no provider supplied the requested blob"));
            continue;
        };
        let format = match raw.view::<str>() {
            Ok(text) => text.to_string(),
            Err(error) => {
                host.note(&format!(
                    "Voice voiceprint {id:X} format could not be read: Conversion error: {error}"
                ));
                continue;
            }
        };
        let Some(bytes) = texts.try_get_raw(data.raw).map_err(|e| e.to_string())? else {
            host.note(&format!("Voice voiceprint {id:X} data could not be read: no provider supplied the requested blob"));
            continue;
        };
        let label = display(host, person)?;
        let (y, m, d, h, mi, s) =
            tai_ns_to_gregorian_utc(created.0.clamp(i64::MIN as i128, i64::MAX as i128));
        let _ = writeln!(
            out,
            "{id:x}  person={person:x} ({label})  format={format}  min_score={score:.4}  bytes={}  created_at={y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z",
            bytes.len()
        );
    }
    if out.is_empty() {
        out.push_str("No active voiceprints enrolled.\n");
    }
    Ok(out)
}

fn voiceprint_retire(host: &Host) -> Result<String, String> {
    host.only_arguments(&["person"])?;
    let selector = host
        .string("person")?
        .ok_or("missing required argument person")?;
    let person = resolve_person(host, selector.trim())?;
    let label = display(host, person)?;
    host.require_complete(VOICE_SCOPE_ID)?;
    let facts = host.facts(VOICE_SCOPE_ID);
    if !active_rows(&facts).iter().any(|row| row.1 == person) {
        return Ok(format!(
            "No active voiceprint found for {person:x} ({label}).\n"
        ));
    }
    let predecessors = voiceprint_heads(&facts, Some(person));
    let now = host.now_tai()?;
    let fragment = entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_VOICEPRINT_RETIRE,
        voiceprint::person: &person,
        metadata::supersedes*: predecessors,
        metadata::created_at: now,
    };
    let id = fragment
        .root()
        .ok_or("Voice voiceprint retire has no root")?;
    host.stage_fragment(VOICE_SCOPE_ID, &fragment)?;
    Ok(format!(
        "Retired voiceprint heads for {person:x} ({label}) via {id:x}\n"
    ))
}

// As in the Zooid guest, the default kit has no direct hifitime dependency.
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
/// IERS UTC -> TAI integer leap-second transitions since 1972-01-01.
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

/// Convert TAI nanoseconds since 1900-01-01T00:00:00 TAI into UTC Gregorian
/// `(year, month, day, hour, minute, second)`, matching `hifitime::Epoch::to_gregorian_utc()`.
fn tai_ns_to_gregorian_utc(tai_ns: i128) -> (i32, u8, u8, u8, u8, u8) {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns = days_since_1900(ly, lm, ld) * SECS_PER_DAY * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let utc_secs_1900 = (tai_ns - offset * NANOS_PER_SECOND).div_euclid(NANOS_PER_SECOND);
    let unix_secs = utc_secs_1900 + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    let unix_days = unix_secs.div_euclid(SECS_PER_DAY);
    let rem = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, mo, d) = civil_from_unix_days(unix_days);
    let h = (rem / 3600) as u8;
    let mi = ((rem % 3600) / 60) as u8;
    let s = (rem % 60) as u8;
    (y, mo, d, h, mi, s)
}
