//! Native agency project, quote, time-entry, and customer-invoice-draft schema
//! over the existing ERP collection.
//!
//! Reuses canonical `revolver::schema` and `finance::civil_day` encodings
//! wherever semantics match, avoids `ShortString`, and never assigns an
//! official invoice number to a draft.
//!
//! Every new constant and attribute anchor below was minted with installed
//! `trible genid` on 2026-12-08.

use crate::finance::civil_day::CivilDay;
use triblespace::macros::id_hex;
use triblespace::prelude::*;

/// One immutable customer quote (Angebot) revision for a project.
pub const KIND_QUOTE: Id = id_hex!("00D1B2F1F8627DCDC4072F526079F86A");
/// One quoted position on a [`KIND_QUOTE`].
pub const KIND_QUOTE_LINE: Id = id_hex!("9F144971CF31AC2F0516B81D533DDD0F");
/// One native booked time entry for a project.
pub const KIND_TIME_RECORD: Id = id_hex!("7CC9D052070A8A1A3764BC78925879D6");
/// One explicitly draft-only customer invoice calculation (no official invoice number).
pub const KIND_INVOICE_DRAFT: Id = id_hex!("7CFD99356101146780925D9602FBD7A8");
/// One itemized line on a [`KIND_INVOICE_DRAFT`].
pub const KIND_DRAFT_LINE: Id = id_hex!("975A757B1FC11F9B445A445CFD2F7748");
/// One explicitly draft-only credit note / Storno calculation (minted 2026-12-09).
pub const KIND_CREDIT_NOTE_DRAFT: Id = id_hex!("25E6E934636CC12A03170020D3162327");
/// One credited line on a [`KIND_CREDIT_NOTE_DRAFT`] (minted 2026-12-09).
pub const KIND_CREDIT_LINE: Id = id_hex!("3343BE2F2BADC7F2B5789240CA76177D");
/// Persisted per-VAT-rate cumulative-rounded tax bucket on a [`KIND_CREDIT_NOTE_DRAFT`] (minted 2026-12-09).
pub const KIND_CREDIT_TAX_BUCKET: Id = id_hex!("96557F38D7E9DAE25BB379958CD9EA38");

/// Quote position billed at its quoted fixed quantity and price (Pauschal / Festpreis).
pub const BILLING_FIXED: Id = id_hex!("07120864922888EB58060B10015357A4");
/// Quote position billed from actual billable booked time entries (Nach Aufwand).
pub const BILLING_TIME_AND_MATERIALS: Id = id_hex!("50A0EE87C129D14A1BCFB644EF586DC8");
/// Non-priced descriptive/heading/section quote line (quantity 0, price 0; minted 2026-12-09).
pub const BILLING_NOTE: Id = id_hex!("6E8829260EFC3C6F6FB32BF8CE6320C7");

attributes! {
    /// Human-readable customer label when no opaque party entity ID is supplied.
    "62D5363CA2D39227F55C1D4AD8F524E8" as pub customer_label: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Project code or human reference string (UTF8String, never ShortString).
    "E9BDEF30CD0001B945B14775D8ABF811" as pub project_ref: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Gregorian civil date (`YYYY-MM-DD`) of a quote, time record, or invoice draft.
    "33895629C22A30858B501CC8FD12FAF5" as pub civil_date: CivilDay;
    /// Exact [`KIND_QUOTE_LINE`] referenced by a booked time record or draft line.
    "154285CE94A8D717BB279697B942DC30" as pub quote_line: inlineencodings::GenId;
    /// Billing mode on a quote or draft line ([`BILLING_FIXED`], [`BILLING_TIME_AND_MATERIALS`], or [`BILLING_NOTE`]).
    "611A41DCC40F81F88E64C0408B35CE35" as pub billing_mode: inlineencodings::GenId;
    /// Unit wording on a quote or draft line (e.g. `"Std."`, `"Pauschal"`).
    "909F0A47C6D39ACA2773C77A4B43D010" as pub unit_label: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Exact rational VAT proportion on a line (e.g. `19/100` for 19%, `7/100` for 7%, `0/1` for 0%).
    "6126D46D56A4748C9E806FC4AE87432A" as pub tax_rate: inlineencodings::R256BE;
    /// Explicit [`KIND_QUOTE`] revision used to derive a [`KIND_INVOICE_DRAFT`].
    "EF85C77E31E769563E5AFC4437370BD8" as pub draft_source_quote: inlineencodings::GenId;
    /// Explicit [`KIND_TIME_RECORD`] included in a [`KIND_INVOICE_DRAFT`] or [`KIND_DRAFT_LINE`].
    "2A5368FC381B330E360E6D4B1667F34D" as pub draft_source_time: inlineencodings::GenId;
    /// Persona/employee ID who performed booked time, distinct from the recording actor (`board::by`).
    "AF72F7A6B17E2C414D869B1474867407" as pub performer: inlineencodings::GenId;
    /// Optional working label for a draft; explicitly not an official sequential invoice number.
    "1B34F5AF4C62FF4D24946E69E5932AA3" as pub draft_label: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Source [`KIND_INVOICE_DRAFT`] cancelled or partially credited by a [`KIND_CREDIT_NOTE_DRAFT`] (minted 2026-12-09).
    "BE3A956220AC0EE4AF0F217B045360CC" as pub credit_source_draft: inlineencodings::GenId;
    /// Exact [`KIND_DRAFT_LINE`] credited by a [`KIND_CREDIT_LINE`] (minted 2026-12-09).
    "D59C273430133E710DF67B4352FFB13F" as pub credit_source_draft_line: inlineencodings::GenId;
}
