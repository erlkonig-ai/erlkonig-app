//! Pure-pile Voice routing faculty tools (`voice_route`, `voice_route_set`) as
//! a native Rust guest.
//!
//! Leaves `voice_synthesize` (model asset routing and TTS synthesis) on
//! built-in Rust.
//!
//! Compiles `faculties/src/schemas/voice.rs` directly via `#[path]` (zero new
//! `RustDepKit` crates, zero `unsafe as` pins) and operates strictly on the
//! `VOICE` collection role. Preserves exact `KIND_LIVE_RECORD` gating,
//! latest-generation replacement with exact-timestamp tie union, non-fatal
//! missing device blob skipping via `OP_TRY_GET_BLOB`, built-in default
//! fallbacks, fail-closed `say` privacy classification warnings, and
//! byte-for-byte presentation parity with hosted `faculties::voice::mcp::Voice`.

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
