//! Pure-pile Body faculty tools (`body_list`, `body_intent_get`,
//! `body_intent_set`) as a native Rust guest.
//!
//! Leaves host-path `body_capture`, binary-resource `body_get`, image-presenter
//! `body_view`, host-path `body_gaze_record`, and signing-key/admission
//! `body_write_preflight` on built-in Rust.
//!
//! Compiles `faculties/src/schemas/body.rs` directly via `#[path]` (zero
//! mirrored `unsafe as` pins, zero new `RustDepKit` crates, zero `host_abi.rs`
//! changes) and preserves exact hosted semantics:
//! - `body_list`: tolerant read over resident captures sorted newest-first
//!   `(tai_ns, id)`, reading notes and only unknown modality blobs (never
//!   fetching `capture::frame` or `capture::pose`), with exact `hifitime`
//!   `ISO8601` TAI formatting (`YYYY-MM-DDTHH:MM:SS.nnnnnnnnn TAI`),
//! - `body_intent_get`: strict complete read (`OP_REQUIRE_COMPLETE`) over the
//!   maintained LWW register `(metadata::tag, metadata::created_at)` via
//!   `Host::register`, breaking equal-time ties by intrinsic event ID,
//! - `body_intent_set`: appends a timestamped literal VLA intent point record
//!   and prints its exact 12-hex prefix confirmation.

use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::ContainsConstraint;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{
    and,
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval},
    Fragment, Inline, IntoBlob, TryFromInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/body.rs"]
mod body_schema;

use body_schema::{
    capture, intent, DEFAULT_SCOPE_ID as BODY_SCOPE_ID, KIND_CAPTURE, KIND_INTENT,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

const SECS_PER_DAY: i128 = 86_400;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const SIGN_BIT: u128 = 1u128 << 127;

erlkonig_guest::export_faculty! {
    "erlkonig_body_list" => body_list,
    "erlkonig_body_intent_get" => body_intent_get,
    "erlkonig_body_intent_set" => body_intent_set,
}

fn i128_to_ordered_be(v: i128) -> [u8; 16] {
    ((v as u128) ^ SIGN_BIT).to_be_bytes()
}

fn tai_point(tai_ns: i128) -> IntervalValue {
    let be = i128_to_ordered_be(tai_ns);
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

fn point_from_interval(interval: IntervalValue) -> Result<IntervalValue, String> {
    let (lower, _) = <(i128, i128)>::try_from_inline(&interval)
        .map_err(|e| format!("invalid host clock interval: {e:?}"))?;
    Ok(tai_point(lower))
}

fn interval_key(interval: IntervalValue) -> Result<i128, String> {
    let (lower, _) = <(i128, i128)>::try_from_inline(&interval)
        .map_err(|e| format!("invalid TAI interval: {e:?}"))?;
    Ok(lower)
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

/// Format TAI nanoseconds since 1900-01-01T00:00:00 TAI identically to
/// `hifitime::efmt::Formatter::new(Epoch::from_tai_duration(dur), ISO8601)`:
/// `YYYY-MM-DDTHH:MM:SS.nnnnnnnnn TAI`.
fn format_tai_iso8601(tai_ns: i128) -> String {
    let tai_secs = tai_ns.div_euclid(NANOS_PER_SECOND);
    let nanos = tai_ns.rem_euclid(NANOS_PER_SECOND) as u32;
    let tai_days = tai_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = tai_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, mm, dd) = civil_from_unix_days(tai_days + UNIX_DAYS_1900_01_01);
    let hh = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{y:04}-{mm:02}-{dd:02}T{hh:02}:{min:02}:{s:02}.{nanos:09} TAI")
}

fn text_handle(value: &str) -> TextHandle {
    value.to_owned().to_blob().get_handle()
}

fn modality_name(handle: TextHandle) -> Option<&'static str> {
    ["vision", "audio", "touch"]
        .into_iter()
        .find(|name| text_handle(name) == handle)
}

struct CaptureSummary {
    id: Id,
    tai_ns: i128,
    modality: String,
    note: String,
}

fn body_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(BODY_SCOPE_ID);
    let texts = host.texts();

    let mut rows = Vec::new();
    for (id, modality_handle, created) in find!(
        (c: Id, m: TextHandle, t: IntervalValue),
        pattern!(&facts, [{ ?c @
            metadata::tag: &KIND_CAPTURE,
            capture::modality: ?m,
            metadata::created_at: ?t,
        }])
    ) {
        let note = match find!(h: TextHandle, pattern!(&facts, [{ id @ capture::note: ?h }])).next()
        {
            Some(handle) => texts
                .get::<View<str>, UTF8String>(handle)
                .map(|text| text.as_ref().to_owned())
                .map_err(|error| format!("read note for capture {id:X}: {error}"))?,
            None => String::new(),
        };
        let modality = match modality_name(modality_handle) {
            Some(name) => name.to_owned(),
            None => texts
                .get::<View<str>, UTF8String>(modality_handle)
                .map(|text| text.as_ref().to_owned())
                .map_err(|error| format!("read modality for capture {id:X}: {error}"))?,
        };
        rows.push(CaptureSummary {
            id,
            tai_ns: interval_key(created)?,
            modality,
            note,
        });
    }
    rows.sort_by(|a, b| (b.tai_ns, b.id).cmp(&(a.tai_ns, a.id)));

    if rows.is_empty() {
        return Ok(
            "no captures yet — `body look` keeps a frame, `body feel --keep` a touch.\n".to_owned(),
        );
    }

    let mut out = String::new();
    for row in &rows {
        let id_hex = format!("{:x}", row.id);
        let suffix = if row.note.is_empty() {
            String::new()
        } else {
            format!("  — {}", row.note)
        };
        let _ = writeln!(
            out,
            "{}  {:<6}  {}{suffix}",
            &id_hex[..12],
            row.modality,
            format_tai_iso8601(row.tai_ns)
        );
    }
    Ok(out)
}

fn body_intent_get(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    host.require_complete(BODY_SCOPE_ID)?;

    let facts = host.facts(BODY_SCOPE_ID);
    let intents = host.register(BODY_SCOPE_ID, metadata::tag.id(), metadata::created_at.id());
    let winner = find!(
        (id: Id, created_at: IntervalValue, text: TextHandle),
        and!(
            intents.has(id),
            pattern!(&facts, [{ ?id @
                metadata::tag: &KIND_INTENT,
                metadata::created_at: ?created_at,
                intent::text: ?text,
            }])
        )
    )
    .min_by_key(|(_, created_at, text)| (*created_at, *text));

    let Some((id, _, text_handle)) = winner else {
        return Ok("(no intent yet — gemma hasn't reasoned anything)\n".to_owned());
    };
    let text = host
        .texts()
        .get::<View<str>, UTF8String>(text_handle)
        .map_err(|error| format!("read latest intent {id:X}: {error}"))?;
    Ok(format!("{}\n", text.as_ref()))
}

fn body_intent_set(host: &Host) -> Result<String, String> {
    host.only_arguments(&["text"])?;
    let text = host
        .string("text")?
        .ok_or_else(|| "missing required argument \"text\"".to_owned())?;
    let created = point_from_interval(host.now_tai()?)?;

    let mut fragment = Fragment::empty();
    let text_handle = fragment.put::<UTF8String, _>(text.clone());
    let intent_entity = entity! {
        metadata::tag: &KIND_INTENT,
        metadata::created_at: created,
        intent::text: text_handle,
    };
    let id = intent_entity
        .root()
        .expect("intent has one intrinsic root");
    fragment += intent_entity;

    host.stage_fragment(BODY_SCOPE_ID, &fragment)?;
    let id_hex = format!("{id:x}");
    Ok(format!("  intent {} set: {text}\n", &id_hex[..12]))
}
