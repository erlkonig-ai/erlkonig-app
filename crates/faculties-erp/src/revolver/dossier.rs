//! Standalone read-only historical Revolver project and document dossiers.
//!
//! Reads an ingested Revolver ERP collection directly through `find!` and
//! [`head_register`] with no Revolver server or PostgreSQL connection.
//! Every returned dossier is a reconstructed structured record from the pile:
//! it preserves EUR ledger arithmetic, line items, booked time, supplier costs
//! and payment allocations, while explicitly marking unlabelled `vlist` codes,
//! forked snapshots, and the boundary against external `Files/` scans and
//! originally issued PDF/XRechnung files (see Wiki `90b084a1`).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use anyhow::{anyhow, bail, Result};
use hifitime::Epoch;
use num_rational::Ratio;
use serde::Serialize;
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::prelude::*;

use super::schema::{
    allocation, booking, code, line, party, payment, project, purchase, purchase_line, record,
    revolver, sales, step, time, user, KIND_CODE, KIND_PAYMENT_ALLOCATION, KIND_PROJECT,
    KIND_PROJECT_STEP, KIND_PURCHASE_DOCUMENT, KIND_PURCHASE_LINE, KIND_SALES_DOCUMENT,
    KIND_SALES_LINE, KIND_TIME_LINE, KIND_USER,
};
use super::{heads, read_text, TextHandle};

/// Short boundary note attached to every reconstructed historical dossier.
pub const POST_SHUTDOWN_BOUNDARY_NOTE: &str = "Reconstructed structured record from the ERP pile (EUR ledger, frozen sales prose/addresses/VAT/terms, and external scan/attachment references only). External Revolver Files/ binary bytes (l_260.f_39..41 pict scans, files table attachments) are NOT recovered here, and this does not replace originally issued PDF/XRechnung files (Wiki 90b084a1).";

/// One external Revolver `pict` scan reference (`l_260.f_39..41`).
///
/// Explicitly distinct from recoverable attachment bytes: PostgreSQL stores
/// only the opaque `pict` ID, while the binary image/PDF file lives in
/// Revolver's external `Files/` directory outside `database.dump`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalScanReference {
    pub slot: u8,
    pub source_column: String,
    pub pict_id: i128,
    pub bytes_recovered: bool,
}

/// External Revolver attachment metadata (`attachment`, `attid`, `attinfo`).
///
/// Explicitly distinct from recoverable attachment bytes: records only the
/// database flag/group reference/label until external `Files/` bytes are
/// archived separately into content-addressed `Files`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalAttachmentMetadata {
    pub has_attachment: bool,
    pub attachment_group_id: Option<i128>,
    pub attachment_info: Option<String>,
    pub bytes_recovered: bool,
}

/// A Revolver vocabulary code resolved from the pile without guessing labels.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CodeValue {
    pub raw: String,
    pub label: Option<String>,
}

impl CodeValue {
    pub fn display(&self) -> String {
        match &self.label {
            Some(label) => format!("{label} ({})", self.raw),
            None => format!("{} (unlabelled)", self.raw),
        }
    }
}

/// Summary row for `erp source revolver projects`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectSummary {
    pub anchor: String,
    pub mandant: i128,
    pub docid: i128,
    pub number: Option<String>,
    pub name: Option<String>,
    pub customer: Option<String>,
    pub status: Option<CodeValue>,
    pub date: Option<String>,
    pub delivery_date: Option<String>,
    pub sales_total_eur: Option<String>,
    pub offers: usize,
    pub invoices: usize,
    pub time_entries: usize,
    pub forked_heads: usize,
}

/// A resolved Revolver user (`userlist`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UserLabel {
    pub userid: i128,
    pub name: String,
}

/// A resolved Revolver party (`l_256`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PartyLabel {
    pub anchor: String,
    pub number: Option<String>,
    pub name: String,
}

/// One project sub-step (`l_259_10`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectStepRow {
    pub anchor: String,
    pub position: i128,
    pub line_number: Option<String>,
    pub name: Option<String>,
    pub billing_mode: Option<CodeValue>,
    pub unit: Option<CodeValue>,
    pub quantity_planned: Option<String>,
    pub quantity_actual: Option<String>,
    pub sales_unit_price_eur: Option<String>,
    pub sales_total_eur: Option<String>,
    pub done: Option<bool>,
    pub billed: Option<bool>,
    pub notes: Option<String>,
    pub forked_heads: usize,
}

/// One line item on a sales (`l_261_12`) or purchase (`l_260_12`) document.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DocumentLineRow {
    pub anchor: String,
    pub position: i128,
    pub line_number: Option<String>,
    pub position_type: Option<CodeValue>,
    pub optional: bool,
    pub subtotal: bool,
    pub deactivated: bool,
    pub name: Option<String>,
    pub description: Option<String>,
    pub quantity: Option<String>,
    pub unit: Option<String>,
    pub unit_price_eur: Option<String>,
    pub discount_pct: Option<String>,
    pub total_eur: Option<String>,
    pub tax_class: Option<CodeValue>,
    pub article_anchor: Option<String>,
    pub project_anchor: Option<String>,
    pub step_record: Option<i128>,
    pub credit_account: Option<i128>,
    pub forked_heads: usize,
}

/// One payment allocation (`l_264_9`) joined to its payment header (`l_264`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PaymentAllocationRow {
    pub allocation_anchor: String,
    pub payment_anchor: String,
    pub payment_docid: Option<i128>,
    pub date: Option<String>,
    pub amount_eur: Option<String>,
    pub receipt_number: Option<String>,
    pub memo: Option<String>,
    pub mode: Option<CodeValue>,
    pub note: Option<String>,
    pub forked_heads: usize,
}

/// One sales document (`l_261`) with its line items and payment allocations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SalesDocumentDossier {
    pub anchor: String,
    pub mandant: i128,
    pub docid: i128,
    pub doctype: Option<CodeValue>,
    pub language: Option<String>,
    pub number: Option<String>,
    pub title: Option<String>,
    pub date: Option<String>,
    pub due_date: Option<String>,
    pub delivery_date: Option<String>,
    pub service_period: Option<String>,
    pub customer: Option<PartyLabel>,
    pub attention: Option<PartyLabel>,
    pub document_owner: Option<UserLabel>,
    pub project_anchor: Option<String>,
    pub related_document_anchor: Option<String>,
    pub related_document_number: Option<String>,
    pub customer_reference: Option<String>,
    pub delivery_method: Option<CodeValue>,
    pub division: Option<CodeValue>,
    pub e_invoice_format: Option<CodeValue>,
    pub e_invoice_order_number: Option<String>,
    pub pdf_mail_subject: Option<String>,
    pub state: Option<CodeValue>,
    pub currency: Option<CodeValue>,
    pub foreign_currency: bool,
    pub cash_sale: bool,
    pub print_query: bool,
    pub debit_account: Option<i128>,
    pub frozen_address: Option<String>,
    pub frozen_delivery_address: Option<String>,
    pub alternate_billing_address_flag: bool,
    pub frozen_alternate_billing_address: Option<String>,
    pub frozen_vat_id: Option<String>,
    pub preface: Option<String>,
    pub closing: Option<String>,
    pub preface_en: Option<String>,
    pub closing_en: Option<String>,
    pub payment_terms: Option<String>,
    pub payment_terms_en: Option<String>,
    pub payment_terms_days: Option<String>,
    pub discount_1_days: Option<String>,
    pub discount_1_rate_pct: Option<String>,
    pub discount_1_due: Option<String>,
    pub discount_2_days: Option<String>,
    pub discount_2_rate_pct: Option<String>,
    pub discount_2_due: Option<String>,
    pub net_full_eur: Option<String>,
    pub net_reduced_eur: Option<String>,
    pub net_free_eur: Option<String>,
    pub tax_full_eur: Option<String>,
    pub tax_reduced_eur: Option<String>,
    pub net_total_eur: Option<String>,
    pub tax_total_eur: Option<String>,
    pub gross_total_eur: Option<String>,
    pub outstanding_eur: Option<String>,
    pub allocated_eur: String,
    pub billable_lines_sum_eur: String,
    pub optional_lines_sum_eur: String,
    pub tax_rate_full_pct: Option<String>,
    pub tax_rate_reduced_pct: Option<String>,
    pub party_drift: Vec<String>,
    pub external_attachment: Option<ExternalAttachmentMetadata>,
    pub trashed: bool,
    pub deactivated: bool,
    pub forked_heads: usize,
    pub lines: Vec<DocumentLineRow>,
    pub allocations: Vec<PaymentAllocationRow>,
}

/// One purchase document (`l_260`) with its line items and payment allocations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PurchaseDocumentDossier {
    pub anchor: String,
    pub mandant: i128,
    pub docid: i128,
    pub doctype: Option<CodeValue>,
    pub language: Option<String>,
    pub number: Option<String>,
    pub external_number: Option<String>,
    pub date: Option<String>,
    pub due_date: Option<String>,
    pub supplier: Option<PartyLabel>,
    pub attention: Option<PartyLabel>,
    pub document_owner: Option<UserLabel>,
    pub address: Option<String>,
    pub preface: Option<String>,
    pub closing: Option<String>,
    pub state: Option<CodeValue>,
    pub currency: Option<CodeValue>,
    pub foreign_currency: bool,
    pub net_total_eur: Option<String>,
    pub tax_total_eur: Option<String>,
    pub gross_total_eur: Option<String>,
    pub outstanding_eur: Option<String>,
    pub allocated_eur: String,
    pub billable_lines_sum_eur: String,
    pub scan_refs: Vec<ExternalScanReference>,
    pub external_attachment: Option<ExternalAttachmentMetadata>,
    pub trashed: bool,
    pub deactivated: bool,
    pub forked_heads: usize,
    pub lines: Vec<DocumentLineRow>,
    pub allocations: Vec<PaymentAllocationRow>,
}

/// One time booking (`l_263_3`) joined to its time-entry header (`l_263`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TimeBookingRow {
    pub anchor: String,
    pub date: Option<String>,
    pub employee: Option<UserLabel>,
    pub activity: Option<String>,
    pub hours: Option<String>,
    pub billable: Option<bool>,
    pub extra_effort: Option<bool>,
    pub unit_price_eur: Option<String>,
    pub cost_eur: Option<String>,
    pub note: Option<String>,
    pub forked_heads: usize,
}

/// Aggregated booked time per employee on a project.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TimeByEmployee {
    pub employee: String,
    pub bookings: usize,
    pub total_hours: String,
    pub billable_hours: String,
    pub cost_eur: String,
}

/// One supplier purchase line (`l_260_12`) booked directly onto a project.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectPurchaseCostRow {
    pub purchase_anchor: String,
    pub purchase_number: Option<String>,
    pub external_number: Option<String>,
    pub date: Option<String>,
    pub supplier: Option<String>,
    pub line_number: Option<String>,
    pub name: Option<String>,
    pub total_eur: Option<String>,
    pub forked_heads: usize,
}

/// Exact rational reconciliation summary across a project's records.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectReconciliation {
    pub offers_count: usize,
    pub offers_net_eur: String,
    pub invoices_count: usize,
    pub invoices_net_eur: String,
    pub invoices_tax_eur: String,
    pub invoices_gross_eur: String,
    pub invoices_outstanding_eur: String,
    pub credit_notes_count: usize,
    pub credit_notes_net_eur: String,
    pub credit_notes_gross_eur: String,
    pub net_billed_after_credits_eur: String,
    pub allocated_payments_eur: String,
    pub bookings_count: usize,
    pub total_booked_hours: String,
    pub billable_booked_hours: String,
    pub booked_time_cost_eur: String,
    pub external_purchase_lines_count: usize,
    pub external_purchase_net_eur: String,
    pub forked_records_in_dossier: usize,
}

/// Complete standalone historical dossier for one Revolver project (`l_259`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectDossier {
    pub anchor: String,
    pub mandant: i128,
    pub docid: i128,
    pub number: Option<String>,
    pub name: Option<String>,
    pub customer: Option<PartyLabel>,
    pub contact: Option<PartyLabel>,
    pub project_responsible: Option<UserLabel>,
    pub date: Option<String>,
    pub delivery_date: Option<String>,
    pub status: Option<CodeValue>,
    pub division: Option<CodeValue>,
    pub state: Option<CodeValue>,
    pub budget_eur: Option<String>,
    pub sales_total_eur: Option<String>,
    pub purchase_total_eur: Option<String>,
    pub margin_total_eur: Option<String>,
    pub customer_reference: Option<String>,
    pub description: Option<String>,
    pub trashed: bool,
    pub deactivated: bool,
    pub forked_heads: usize,
    pub steps: Vec<ProjectStepRow>,
    pub sales_documents: Vec<SalesDocumentDossier>,
    pub time_by_employee: Vec<TimeByEmployee>,
    pub time_bookings: Vec<TimeBookingRow>,
    pub purchase_costs: Vec<ProjectPurchaseCostRow>,
    pub reconciliation: ProjectReconciliation,
    pub boundary_note: String,
}

/// Which Revolver document table an anchor belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentAnchor {
    Sales(Id),
    Purchase(Id),
}

/// Complete standalone historical dossier for one sales or purchase document.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocumentDossier {
    Sales {
        document: SalesDocumentDossier,
        boundary_note: String,
    },
    Purchase {
        document: PurchaseDocumentDossier,
        boundary_note: String,
    },
}

type HeadMap = HashMap<Id, Vec<Id>>;

fn zero_ratio() -> Ratio<i128> {
    Ratio::from_integer(0)
}

fn abs_ratio(r: Ratio<i128>) -> Ratio<i128> {
    Ratio::new(r.numer().abs(), *r.denom())
}

/// Select the deterministic canonical head snapshot for an anchor, while
/// returning the exact head count so forks are never hidden.
fn current_head(head_map: &HeadMap, anchor: Id) -> (Option<Id>, usize) {
    match head_map.get(&anchor) {
        None => (None, 0),
        Some(list) => {
            let mut sorted = list.clone();
            let count = sorted.len();
            sorted.sort();
            (sorted.into_iter().next(), count)
        }
    }
}

fn format_id(id: Id) -> String {
    format!("{id:X}")
}

fn format_date(space: &TribleSet, entity: Id, attr: &Attribute<inlineencodings::NsTAIInterval>) -> Option<String> {
    find!((value: (Epoch, Epoch)), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value.0)
        .min()
        .and_then(|epoch| {
            let (year, month, day, _, _, _, _) = epoch.to_gregorian_utc();
            (year >= 1900).then(|| format!("{year:04}-{month:02}-{day:02}"))
        })
}

fn one_text(
    space: &TribleSet,
    reader: &PileSnapshot,
    entity: Id,
    attr: &Attribute<inlineencodings::Handle<blobencodings::UTF8String>>,
) -> Option<String> {
    find!((handle: TextHandle), pattern!(space, [{ entity @ attr: ?handle }]))
        .filter_map(|(handle,)| read_text(reader, handle).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .min()
}

#[allow(deprecated)]
fn one_short(
    space: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::ShortString>,
) -> Option<String> {
    find!((value: String), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .min()
}

fn one_id(
    space: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::GenId>,
) -> Option<Id> {
    find!((value: Id), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value)
        .min()
}

fn one_i128(
    space: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::I256BE>,
) -> Option<i128> {
    find!((value: i128), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value)
        .min()
}

fn one_bool(
    space: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::Boolean>,
) -> Option<bool> {
    find!((value: bool), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value)
        .max()
}

fn one_ratio(
    space: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::R256BE>,
) -> Option<Ratio<i128>> {
    find!((value: Ratio<i128>), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value)
        .min()
}

fn one_euros(
    space: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::Currency<Euro>>,
) -> Option<Ratio<i128>> {
    find!((value: Amount<Euro>), pattern!(space, [{ entity @ attr: ?value }]))
        .map(|(value,)| value.ratio())
        .min()
}

/// Format an exact rational EUR amount without binary floating-point rounding.
/// Whole-cent amounts print with 2 decimals (`119.00 EUR`); finer exact
/// decimals print all exact digits (`11.833 EUR`); non-terminating rationals
/// print verbatim (`1/3 EUR`).
pub fn format_eur(ratio: Ratio<i128>) -> String {
    format!("{} EUR", format_exact_decimal(ratio, 2))
}

/// Format an exact rational quantity (e.g. hours) cleanly without float drift.
pub fn format_quantity(ratio: Ratio<i128>) -> String {
    format_exact_decimal(ratio, 0)
}

/// Format an exact rational proportion (e.g. `19/100` -> `"19%"`).
fn format_percent(ratio: Ratio<i128>) -> String {
    let pct = ratio * Ratio::from_integer(100);
    format!("{}%", format_exact_decimal(pct, 0))
}

fn format_exact_decimal(ratio: Ratio<i128>, min_decimals: usize) -> String {
    let sign = if *ratio.numer() < 0 { "-" } else { "" };
    let abs = abs_ratio(ratio);
    let numer = *abs.numer();
    let denom = *abs.denom();

    // Check if denom = 2^a * 5^b (terminating decimal).
    let mut reduced = denom;
    let mut twos = 0u32;
    while reduced % 2 == 0 {
        reduced /= 2;
        twos += 1;
    }
    let mut fives = 0u32;
    while reduced % 5 == 0 {
        reduced /= 5;
        fives += 1;
    }
    if reduced != 1 {
        return format!("{sign}{numer}/{denom}");
    }

    let decimals = (twos.max(fives) as usize).max(min_decimals);
    let mut scale = 1i128;
    for _ in 0..decimals {
        match scale.checked_mul(10) {
            Some(next) => scale = next,
            None => return format!("{sign}{numer}/{denom}"),
        }
    }
    let scaled = match numer.checked_mul(scale) {
        Some(value) => value / denom,
        None => return format!("{sign}{numer}/{denom}"),
    };
    if decimals == 0 {
        return format!("{sign}{scaled}");
    }
    let whole = scaled / scale;
    let frac = scaled % scale;
    let mut frac_str = format!("{frac:0width$}", width = decimals);
    while frac_str.len() > min_decimals && frac_str.ends_with('0') {
        frac_str.pop();
    }
    if frac_str.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac_str}")
    }
}

fn resolve_code(space: &TribleSet, reader: &PileSnapshot, code_id: Id) -> Option<CodeValue> {
    let raw = find!(
        (raw: String),
        pattern!(space, [{ code_id @ metadata::tag: &KIND_CODE, code::code: ?raw }])
    )
    .map(|(raw,)| raw)
    .min()?;
    let label = one_text(space, reader, code_id, &metadata::name);
    Some(CodeValue { raw, label })
}

fn resolve_user(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    userid: i128,
) -> UserLabel {
    let anchor = find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_USER, user::userid: userid }])
    )
    .map(|(anchor,)| anchor)
    .min();
    let name = anchor
        .and_then(|anchor| current_head(order, anchor).0)
        .and_then(|snap| {
            let first = one_text(space, reader, snap, &user::first_name);
            let last = one_text(space, reader, snap, &user::last_name);
            let full = match (first, last) {
                (Some(f), Some(l)) => Some(format!("{f} {l}")),
                (Some(f), None) => Some(f),
                (None, Some(l)) => Some(l),
                (None, None) => None,
            };
            let login = one_text(space, reader, snap, &metadata::name);
            let initials = one_short(space, snap, &user::initials);
            match (full, initials, login) {
                (Some(full), Some(init), _) => Some(format!("{full} ({init})")),
                (Some(full), None, _) => Some(full),
                (None, Some(init), Some(login)) => Some(format!("{login} ({init})")),
                (None, None, Some(login)) => Some(login),
                (None, Some(init), None) => Some(init),
                (None, None, None) => None,
            }
        })
        .unwrap_or_else(|| format!("user #{userid}"));
    UserLabel { userid, name }
}

fn resolve_party(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    anchor: Id,
) -> PartyLabel {
    let (snap, _) = current_head(order, anchor);
    let number = snap.and_then(|s| one_short(space, s, &party::number));
    let name = snap
        .and_then(|s| {
            one_text(space, reader, s, &metadata::name)
                .or_else(|| one_text(space, reader, s, &party::company_name))
                .or_else(|| {
                    let first = one_text(space, reader, s, &party::first_name);
                    let last = one_text(space, reader, s, &party::last_name);
                    match (first, last) {
                        (Some(f), Some(l)) => Some(format!("{f} {l}")),
                        (Some(f), None) => Some(f),
                        (None, Some(l)) => Some(l),
                        (None, None) => None,
                    }
                })
        })
        .unwrap_or_else(|| format!("party {}", format_id(anchor)));
    PartyLabel {
        anchor: format_id(anchor),
        number,
        name,
    }
}

fn resolve_article_name(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    anchor: Id,
) -> String {
    current_head(order, anchor)
        .0
        .and_then(|s| one_text(space, reader, s, &metadata::name))
        .unwrap_or_else(|| format!("article {}", format_id(anchor)))
}

fn anchor_coords(space: &TribleSet, anchor: Id) -> (i128, i128) {
    let mandant = one_i128(space, anchor, &revolver::mandant).unwrap_or(0);
    let docid = one_i128(space, anchor, &revolver::record).unwrap_or(0);
    (mandant, docid)
}

fn is_non_billable_position_kind(pos_type: &Option<CodeValue>) -> bool {
    // Revolver's XRechnung SQL excludes position kinds 20 (text-only) and
    // 30 (subtotal) regardless of any Optional flag.
    matches!(pos_type.as_ref().map(|c| c.raw.as_str()), Some("20" | "30"))
}

fn is_optional_sales_line(pos_type: &Option<CodeValue>, optional_flag: bool) -> bool {
    if is_non_billable_position_kind(pos_type) {
        return false;
    }
    optional_flag || matches!(pos_type.as_ref().map(|c| c.raw.as_str()), Some("10"))
}

fn is_billable_sales_line(
    pos_type: &Option<CodeValue>,
    optional_flag: bool,
    subtotal: bool,
    deactivated: bool,
) -> bool {
    if subtotal
        || deactivated
        || is_non_billable_position_kind(pos_type)
        || is_optional_sales_line(pos_type, optional_flag)
    {
        return false;
    }
    true
}

fn read_external_attachment(
    space: &TribleSet,
    reader: &PileSnapshot,
    snap: Id,
) -> Option<ExternalAttachmentMetadata> {
    let has_attachment = one_bool(space, snap, &record::has_attachment).unwrap_or(false);
    let attachment_group_id = one_i128(space, snap, &record::attachment_group_id);
    let attachment_info = one_text(space, reader, snap, &record::attachment_info);
    if !has_attachment && attachment_group_id.is_none() && attachment_info.is_none() {
        return None;
    }
    Some(ExternalAttachmentMetadata {
        has_attachment,
        attachment_group_id,
        attachment_info,
        bytes_recovered: false,
    })
}

fn read_purchase_scan_refs(space: &TribleSet, snap: Id) -> Vec<ExternalScanReference> {
    let mut out = Vec::new();
    for (slot, col, attr) in [
        (1u8, "l_260.f_39", &purchase::scan_ref_1),
        (2u8, "l_260.f_40", &purchase::scan_ref_2),
        (3u8, "l_260.f_41", &purchase::scan_ref_3),
    ] {
        if let Some(pict_id) = one_i128(space, snap, attr) {
            out.push(ExternalScanReference {
                slot,
                source_column: col.to_owned(),
                pict_id,
                bytes_recovered: false,
            });
        }
    }
    out
}

fn detect_party_drift(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    customer_anchor: Option<Id>,
    frozen_address: Option<&str>,
    frozen_vat_id: Option<&str>,
) -> Vec<String> {
    let mut drift = Vec::new();
    let Some(cust_anchor) = customer_anchor else {
        return drift;
    };
    let Some(cust_snap) = current_head(order, cust_anchor).0 else {
        return drift;
    };
    if let Some(frozen_vat) = frozen_vat_id {
        if let Some(current_vat) = one_short(space, cust_snap, &party::vat_id) {
            let norm_f: String = frozen_vat
                .chars()
                .filter(|c| !c.is_whitespace())
                .flat_map(char::to_uppercase)
                .collect();
            let norm_c: String = current_vat
                .chars()
                .filter(|c| !c.is_whitespace())
                .flat_map(char::to_uppercase)
                .collect();
            if norm_f != norm_c {
                drift.push(format!(
                    "frozen buyer VAT ID {frozen_vat:?} (l_261.f_58) differs from current party VAT ID {current_vat:?} (l_256.f_44)"
                ));
            }
        }
    }
    if let Some(frozen_addr) = frozen_address {
        let addr_lower = frozen_addr.to_lowercase();
        let mut mismatches = Vec::new();
        for (label, value) in [
            ("company", one_text(space, reader, cust_snap, &party::company_name)),
            ("street", one_text(space, reader, cust_snap, &party::street)),
            ("postal_code", one_short(space, cust_snap, &party::postal_code)),
            ("city", one_text(space, reader, cust_snap, &party::city)),
        ] {
            if let Some(val) = value {
                if !addr_lower.contains(&val.to_lowercase()) {
                    mismatches.push(format!("{label}={val:?}"));
                }
            }
        }
        if !mismatches.is_empty() {
            drift.push(format!(
                "frozen recipient address (l_261.f_13) differs from current l_256 master record ({})",
                mismatches.join(", ")
            ));
        }
    }
    drift
}

fn is_offer_doctype(doctype: Option<&CodeValue>) -> bool {
    matches!(
        doctype.map(|c| c.raw.as_str()),
        Some("281" | "338QLUXSTJMFYSMLQQP")
    )
}

fn is_invoice_doctype(doctype: Option<&CodeValue>) -> bool {
    matches!(
        doctype.map(|c| c.raw.as_str()),
        Some("285" | "337QKSHEYMXEQUSSPAP")
    )
}

fn is_credit_note_doctype(doctype: Option<&CodeValue>) -> bool {
    matches!(doctype.map(|c| c.raw.as_str()), Some("286"))
}

fn read_allocations_for_sales(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    sales_anchor: Id,
) -> (Vec<PaymentAllocationRow>, Ratio<i128>, usize) {
    let mut rows = Vec::new();
    let mut total = zero_ratio();
    let mut forks = 0usize;

    let candidates: Vec<(Id, Id, i128)> = find!(
        (alloc_anchor: Id, pay_anchor: Id, pos: i128),
        pattern!(space, [
            { ?alloc_anchor @ metadata::tag: &KIND_PAYMENT_ALLOCATION,
              allocation::payment: ?pay_anchor,
              revolver::position: ?pos },
            { _?snap @ revolver::of: ?alloc_anchor, allocation::sales_document: sales_anchor }
        ])
    )
    .collect();

    let mut seen = HashMap::<Id, (Id, i128)>::new();
    for (alloc_anchor, pay_anchor, pos) in candidates {
        seen.entry(alloc_anchor).or_insert((pay_anchor, pos));
    }

    for (alloc_anchor, (pay_anchor, _pos)) in seen {
        let (Some(alloc_snap), alloc_heads) = current_head(order, alloc_anchor) else {
            continue;
        };
        if one_id(space, alloc_snap, &allocation::sales_document) != Some(sales_anchor) {
            continue;
        }
        if one_bool(space, alloc_snap, &record::deactivated).unwrap_or(false) {
            continue;
        }
        let (pay_snap, pay_heads) = current_head(order, pay_anchor);
        if pay_snap
            .map(|s| {
                one_bool(space, s, &record::trashed).unwrap_or(false)
                    || one_bool(space, s, &record::deactivated).unwrap_or(false)
            })
            .unwrap_or(false)
        {
            continue;
        }
        let row_forks = alloc_heads.saturating_sub(1) + pay_heads.saturating_sub(1);
        if row_forks > 0 {
            forks += 1;
        }
        let amount = one_euros(space, alloc_snap, &allocation::amount);
        if let Some(a) = amount {
            total += a;
        }
        let (_, pay_docid) = anchor_coords(space, pay_anchor);
        rows.push(PaymentAllocationRow {
            allocation_anchor: format_id(alloc_anchor),
            payment_anchor: format_id(pay_anchor),
            payment_docid: (pay_docid != 0).then_some(pay_docid),
            date: pay_snap.and_then(|s| format_date(space, s, &payment::date)),
            amount_eur: amount.map(format_eur),
            receipt_number: pay_snap
                .and_then(|s| one_text(space, reader, s, &payment::receipt_number)),
            memo: pay_snap.and_then(|s| one_text(space, reader, s, &payment::memo)),
            mode: pay_snap
                .and_then(|s| one_id(space, s, &payment::mode))
                .and_then(|c| resolve_code(space, reader, c)),
            note: one_text(space, reader, alloc_snap, &metadata::description),
            forked_heads: row_forks,
        });
    }
    rows.sort_by(|a, b| a.date.cmp(&b.date).then(a.allocation_anchor.cmp(&b.allocation_anchor)));
    (rows, total, forks)
}

fn read_allocations_for_purchase(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    purchase_anchor: Id,
) -> (Vec<PaymentAllocationRow>, Ratio<i128>, usize) {
    let mut rows = Vec::new();
    let mut total = zero_ratio();
    let mut forks = 0usize;

    let candidates: Vec<(Id, Id)> = find!(
        (alloc_anchor: Id, pay_anchor: Id),
        pattern!(space, [
            { ?alloc_anchor @ metadata::tag: &KIND_PAYMENT_ALLOCATION,
              allocation::payment: ?pay_anchor },
            { _?snap @ revolver::of: ?alloc_anchor, allocation::purchase_document: purchase_anchor }
        ])
    )
    .collect();

    let mut seen = HashMap::<Id, Id>::new();
    for (alloc_anchor, pay_anchor) in candidates {
        seen.entry(alloc_anchor).or_insert(pay_anchor);
    }

    for (alloc_anchor, pay_anchor) in seen {
        let (Some(alloc_snap), alloc_heads) = current_head(order, alloc_anchor) else {
            continue;
        };
        if one_id(space, alloc_snap, &allocation::purchase_document) != Some(purchase_anchor) {
            continue;
        }
        if one_bool(space, alloc_snap, &record::deactivated).unwrap_or(false) {
            continue;
        }
        let (pay_snap, pay_heads) = current_head(order, pay_anchor);
        if pay_snap
            .map(|s| {
                one_bool(space, s, &record::trashed).unwrap_or(false)
                    || one_bool(space, s, &record::deactivated).unwrap_or(false)
            })
            .unwrap_or(false)
        {
            continue;
        }
        let row_forks = alloc_heads.saturating_sub(1) + pay_heads.saturating_sub(1);
        if row_forks > 0 {
            forks += 1;
        }
        let amount = one_euros(space, alloc_snap, &allocation::amount);
        if let Some(a) = amount {
            total += a;
        }
        let (_, pay_docid) = anchor_coords(space, pay_anchor);
        rows.push(PaymentAllocationRow {
            allocation_anchor: format_id(alloc_anchor),
            payment_anchor: format_id(pay_anchor),
            payment_docid: (pay_docid != 0).then_some(pay_docid),
            date: pay_snap.and_then(|s| format_date(space, s, &payment::date)),
            amount_eur: amount.map(format_eur),
            receipt_number: pay_snap
                .and_then(|s| one_text(space, reader, s, &payment::receipt_number)),
            memo: pay_snap.and_then(|s| one_text(space, reader, s, &payment::memo)),
            mode: pay_snap
                .and_then(|s| one_id(space, s, &payment::mode))
                .and_then(|c| resolve_code(space, reader, c)),
            note: one_text(space, reader, alloc_snap, &metadata::description),
            forked_heads: row_forks,
        });
    }
    rows.sort_by(|a, b| a.date.cmp(&b.date).then(a.allocation_anchor.cmp(&b.allocation_anchor)));
    (rows, total, forks)
}

fn build_sales_document(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    doc_anchor: Id,
) -> Result<(SalesDocumentDossier, Ratio<i128>, usize)> {
    let (Some(snap), head_count) = current_head(order, doc_anchor) else {
        bail!("sales document {} has no state snapshot", format_id(doc_anchor));
    };
    let (mandant, docid) = anchor_coords(space, doc_anchor);
    let mut forks = usize::from(head_count > 1);

    let doctype = one_id(space, snap, &record::doctype).and_then(|c| resolve_code(space, reader, c));
    let state = one_id(space, snap, &record::state).and_then(|c| resolve_code(space, reader, c));
    let currency =
        one_id(space, snap, &sales::currency).and_then(|c| resolve_code(space, reader, c));

    let mut line_rows = Vec::new();
    let mut billable_sum = zero_ratio();
    let mut optional_sum = zero_ratio();
    let line_anchors: Vec<(Id, i128)> = find!(
        (line_anchor: Id, pos: i128),
        pattern!(space, [
            { ?line_anchor @ metadata::tag: &KIND_SALES_LINE,
              line::document: doc_anchor,
              revolver::position: ?pos }
        ])
    )
    .collect();
    for (line_anchor, position) in line_anchors {
        let (Some(lsnap), lheads) = current_head(order, line_anchor) else {
            continue;
        };
        if lheads > 1 {
            forks += 1;
        }
        let position_type =
            one_id(space, lsnap, &line::position_type).and_then(|c| resolve_code(space, reader, c));
        let optional_flag = one_bool(space, lsnap, &line::optional).unwrap_or(false);
        let optional = is_optional_sales_line(&position_type, optional_flag);
        let subtotal = one_bool(space, lsnap, &record::subtotal).unwrap_or(false);
        let deactivated = one_bool(space, lsnap, &record::deactivated).unwrap_or(false);
        let total = one_euros(space, lsnap, &line::total);
        if is_billable_sales_line(&position_type, optional_flag, subtotal, deactivated) {
            if let Some(t) = total {
                billable_sum += t;
            }
        } else if optional && !subtotal && !deactivated {
            if let Some(t) = total {
                optional_sum += t;
            }
        }
        line_rows.push(DocumentLineRow {
            anchor: format_id(line_anchor),
            position,
            line_number: one_short(space, lsnap, &line::line_number),
            position_type,
            optional,
            subtotal,
            deactivated,
            name: one_text(space, reader, lsnap, &metadata::name),
            description: one_text(space, reader, lsnap, &line::description),
            quantity: one_ratio(space, lsnap, &line::quantity).map(format_quantity),
            unit: one_short(space, lsnap, &line::unit),
            unit_price_eur: one_euros(space, lsnap, &line::unit_price).map(format_eur),
            discount_pct: one_ratio(space, lsnap, &line::discount).map(format_percent),
            total_eur: total.map(format_eur),
            tax_class: one_id(space, lsnap, &line::tax_class)
                .and_then(|c| resolve_code(space, reader, c)),
            article_anchor: one_id(space, lsnap, &line::article).map(format_id),
            project_anchor: one_id(space, lsnap, &line::project).map(format_id),
            step_record: one_i128(space, lsnap, &line::step_record),
            credit_account: one_i128(space, lsnap, &line::credit_account),
            forked_heads: lheads.saturating_sub(1),
        });
    }
    line_rows.sort_by_key(|row| row.position);

    let (allocations, allocated_total, alloc_forks) =
        read_allocations_for_sales(space, reader, order, doc_anchor);
    forks += alloc_forks;

    let customer_anchor = one_id(space, snap, &sales::customer);
    let related_doc_id = one_id(space, snap, &sales::related_document);
    let related_document_number = related_doc_id.and_then(|rid| {
        current_head(order, rid)
            .0
            .and_then(|rsnap| one_short(space, rsnap, &sales::number))
    });
    let frozen_address = one_text(space, reader, snap, &sales::address);
    let frozen_vat_id = one_text(space, reader, snap, &sales::vat_id);
    let party_drift = detect_party_drift(
        space,
        reader,
        order,
        customer_anchor,
        frozen_address.as_deref(),
        frozen_vat_id.as_deref(),
    );

    let dossier = SalesDocumentDossier {
        anchor: format_id(doc_anchor),
        mandant,
        docid,
        doctype,
        language: one_text(space, reader, snap, &record::language),
        number: one_short(space, snap, &sales::number),
        title: one_text(space, reader, snap, &metadata::name),
        date: format_date(space, snap, &sales::date),
        due_date: format_date(space, snap, &sales::due_date),
        delivery_date: format_date(space, snap, &sales::delivery_date),
        service_period: one_text(space, reader, snap, &sales::service_period),
        customer: customer_anchor.map(|p| resolve_party(space, reader, order, p)),
        attention: one_id(space, snap, &sales::attention)
            .map(|p| resolve_party(space, reader, order, p)),
        document_owner: one_i128(space, snap, &sales::query_to)
            .map(|u| resolve_user(space, reader, order, u)),
        project_anchor: one_id(space, snap, &sales::project).map(format_id),
        related_document_anchor: related_doc_id.map(format_id),
        related_document_number,
        customer_reference: one_text(space, reader, snap, &sales::customer_reference),
        delivery_method: one_id(space, snap, &sales::delivery_method)
            .and_then(|c| resolve_code(space, reader, c)),
        division: one_id(space, snap, &sales::division)
            .and_then(|c| resolve_code(space, reader, c)),
        e_invoice_format: one_id(space, snap, &sales::e_invoice_format)
            .and_then(|c| resolve_code(space, reader, c)),
        e_invoice_order_number: one_text(space, reader, snap, &sales::e_invoice_order_number),
        pdf_mail_subject: one_text(space, reader, snap, &sales::pdf_mail_subject),
        state,
        currency,
        foreign_currency: one_bool(space, snap, &sales::foreign_currency).unwrap_or(false),
        cash_sale: one_bool(space, snap, &sales::cash_sale).unwrap_or(false),
        print_query: one_bool(space, snap, &sales::print_query).unwrap_or(false),
        debit_account: one_i128(space, snap, &sales::debit_account),
        frozen_address,
        frozen_delivery_address: one_text(space, reader, snap, &sales::delivery_address),
        alternate_billing_address_flag: one_bool(
            space,
            snap,
            &sales::alternate_billing_address_flag,
        )
        .unwrap_or(false),
        frozen_alternate_billing_address: one_text(
            space,
            reader,
            snap,
            &sales::alternate_billing_address,
        ),
        frozen_vat_id,
        preface: one_text(space, reader, snap, &sales::preface),
        closing: one_text(space, reader, snap, &sales::closing),
        preface_en: one_text(space, reader, snap, &sales::preface_en),
        closing_en: one_text(space, reader, snap, &sales::closing_en),
        payment_terms: one_text(space, reader, snap, &sales::payment_terms),
        payment_terms_en: one_text(space, reader, snap, &sales::payment_terms_en),
        payment_terms_days: one_ratio(space, snap, &sales::payment_terms_days)
            .map(format_quantity),
        discount_1_days: one_ratio(space, snap, &sales::discount_1_days).map(format_quantity),
        discount_1_rate_pct: one_ratio(space, snap, &sales::discount_1_rate).map(format_percent),
        discount_1_due: format_date(space, snap, &sales::discount_1_due),
        discount_2_days: one_ratio(space, snap, &sales::discount_2_days).map(format_quantity),
        discount_2_rate_pct: one_ratio(space, snap, &sales::discount_2_rate).map(format_percent),
        discount_2_due: format_date(space, snap, &sales::discount_2_due),
        net_full_eur: one_euros(space, snap, &sales::net_full).map(format_eur),
        net_reduced_eur: one_euros(space, snap, &sales::net_reduced).map(format_eur),
        net_free_eur: one_euros(space, snap, &sales::net_free).map(format_eur),
        tax_full_eur: one_euros(space, snap, &sales::tax_full).map(format_eur),
        tax_reduced_eur: one_euros(space, snap, &sales::tax_reduced).map(format_eur),
        net_total_eur: one_euros(space, snap, &sales::net_total).map(format_eur),
        tax_total_eur: one_euros(space, snap, &sales::tax_total).map(format_eur),
        gross_total_eur: one_euros(space, snap, &sales::gross_total).map(format_eur),
        outstanding_eur: one_euros(space, snap, &sales::outstanding).map(format_eur),
        allocated_eur: format_eur(allocated_total),
        billable_lines_sum_eur: format_eur(billable_sum),
        optional_lines_sum_eur: format_eur(optional_sum),
        tax_rate_full_pct: one_ratio(space, snap, &sales::tax_rate_full).map(format_percent),
        tax_rate_reduced_pct: one_ratio(space, snap, &sales::tax_rate_reduced).map(format_percent),
        party_drift,
        external_attachment: read_external_attachment(space, reader, snap),
        trashed: one_bool(space, snap, &record::trashed).unwrap_or(false),
        deactivated: one_bool(space, snap, &record::deactivated).unwrap_or(false),
        forked_heads: head_count.saturating_sub(1),
        lines: line_rows,
        allocations,
    };
    Ok((dossier, allocated_total, forks))
}

fn build_purchase_document(
    space: &TribleSet,
    reader: &PileSnapshot,
    order: &HeadMap,
    doc_anchor: Id,
) -> Result<PurchaseDocumentDossier> {
    let (Some(snap), head_count) = current_head(order, doc_anchor) else {
        bail!(
            "purchase document {} has no state snapshot",
            format_id(doc_anchor)
        );
    };
    let (mandant, docid) = anchor_coords(space, doc_anchor);

    let mut line_rows = Vec::new();
    let mut billable_sum = zero_ratio();
    let line_anchors: Vec<(Id, i128)> = find!(
        (line_anchor: Id, pos: i128),
        pattern!(space, [
            { ?line_anchor @ metadata::tag: &KIND_PURCHASE_LINE,
              purchase_line::document: doc_anchor,
              revolver::position: ?pos }
        ])
    )
    .collect();
    for (line_anchor, position) in line_anchors {
        let (Some(lsnap), lheads) = current_head(order, line_anchor) else {
            continue;
        };
        let subtotal = one_bool(space, lsnap, &record::subtotal).unwrap_or(false);
        let deactivated = one_bool(space, lsnap, &record::deactivated).unwrap_or(false);
        let total = one_euros(space, lsnap, &purchase_line::total);
        if !subtotal && !deactivated {
            if let Some(t) = total {
                billable_sum += t;
            }
        }
        line_rows.push(DocumentLineRow {
            anchor: format_id(line_anchor),
            position,
            line_number: one_short(space, lsnap, &purchase_line::line_number),
            position_type: None,
            optional: false,
            subtotal,
            deactivated,
            name: one_text(space, reader, lsnap, &metadata::name),
            description: one_text(space, reader, lsnap, &purchase_line::description),
            quantity: one_ratio(space, lsnap, &purchase_line::quantity).map(format_quantity),
            unit: one_short(space, lsnap, &purchase_line::unit),
            unit_price_eur: one_euros(space, lsnap, &purchase_line::unit_price).map(format_eur),
            discount_pct: one_ratio(space, lsnap, &purchase_line::discount).map(format_percent),
            total_eur: total.map(format_eur),
            tax_class: one_id(space, lsnap, &purchase_line::tax_class)
                .and_then(|c| resolve_code(space, reader, c)),
            article_anchor: one_id(space, lsnap, &purchase_line::article).map(format_id),
            project_anchor: one_id(space, lsnap, &purchase_line::project).map(format_id),
            step_record: one_i128(space, lsnap, &purchase_line::step_record),
            credit_account: None,
            forked_heads: lheads.saturating_sub(1),
        });
    }
    line_rows.sort_by_key(|row| row.position);

    let (allocations, allocated_total, _) =
        read_allocations_for_purchase(space, reader, order, doc_anchor);

    Ok(PurchaseDocumentDossier {
        anchor: format_id(doc_anchor),
        mandant,
        docid,
        doctype: one_id(space, snap, &record::doctype)
            .and_then(|c| resolve_code(space, reader, c)),
        language: one_text(space, reader, snap, &record::language),
        number: one_short(space, snap, &purchase::number),
        external_number: one_text(space, reader, snap, &purchase::external_number),
        date: format_date(space, snap, &purchase::date),
        due_date: format_date(space, snap, &purchase::due_date),
        supplier: one_id(space, snap, &purchase::supplier)
            .map(|p| resolve_party(space, reader, order, p)),
        attention: one_id(space, snap, &purchase::attention)
            .map(|p| resolve_party(space, reader, order, p)),
        document_owner: one_i128(space, snap, &purchase::query_to)
            .map(|u| resolve_user(space, reader, order, u)),
        address: one_text(space, reader, snap, &purchase::address),
        preface: one_text(space, reader, snap, &purchase::preface),
        closing: one_text(space, reader, snap, &purchase::closing),
        state: one_id(space, snap, &record::state).and_then(|c| resolve_code(space, reader, c)),
        currency: one_id(space, snap, &purchase::currency)
            .and_then(|c| resolve_code(space, reader, c)),
        foreign_currency: one_bool(space, snap, &purchase::foreign_currency).unwrap_or(false),
        net_total_eur: one_euros(space, snap, &purchase::net_total).map(format_eur),
        tax_total_eur: one_euros(space, snap, &purchase::tax_total).map(format_eur),
        gross_total_eur: one_euros(space, snap, &purchase::gross_total).map(format_eur),
        outstanding_eur: one_euros(space, snap, &purchase::outstanding).map(format_eur),
        allocated_eur: format_eur(allocated_total),
        billable_lines_sum_eur: format_eur(billable_sum),
        scan_refs: read_purchase_scan_refs(space, snap),
        external_attachment: read_external_attachment(space, reader, snap),
        trashed: one_bool(space, snap, &record::trashed).unwrap_or(false),
        deactivated: one_bool(space, snap, &record::deactivated).unwrap_or(false),
        forked_heads: head_count.saturating_sub(1),
        lines: line_rows,
        allocations,
    })
}

/// List Revolver projects matching an optional case-insensitive substring over
/// project number, title, or customer name.
pub fn list_projects(
    space: &TribleSet,
    reader: &PileSnapshot,
    needle: Option<&str>,
    limit: usize,
) -> Vec<ProjectSummary> {
    let order = heads(space);
    let needle = needle.map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty());

    // Pre-count linked offers, invoices and time bookings per project anchor
    // from current heads only (ephemeral scratch maps for this single call).
    let mut offer_counts: HashMap<Id, usize> = HashMap::new();
    let mut invoice_counts: HashMap<Id, usize> = HashMap::new();
    for (doc_anchor,) in find!(
        (doc_anchor: Id),
        pattern!(space, [{ ?doc_anchor @ metadata::tag: &KIND_SALES_DOCUMENT }])
    ) {
        let (Some(snap), _) = current_head(&order, doc_anchor) else {
            continue;
        };
        if one_bool(space, snap, &record::trashed).unwrap_or(false)
            || one_bool(space, snap, &record::deactivated).unwrap_or(false)
        {
            continue;
        }
        let Some(proj) = one_id(space, snap, &sales::project) else {
            continue;
        };
        let dt = one_id(space, snap, &record::doctype).and_then(|c| resolve_code(space, reader, c));
        if is_offer_doctype(dt.as_ref()) {
            *offer_counts.entry(proj).or_default() += 1;
        } else if is_invoice_doctype(dt.as_ref()) {
            *invoice_counts.entry(proj).or_default() += 1;
        }
    }

    let mut time_counts: HashMap<Id, usize> = HashMap::new();
    for (booking_anchor,) in find!(
        (booking_anchor: Id),
        pattern!(space, [{ ?booking_anchor @ metadata::tag: &KIND_TIME_LINE }])
    ) {
        let (Some(snap), _) = current_head(&order, booking_anchor) else {
            continue;
        };
        if one_bool(space, snap, &record::deactivated).unwrap_or(false) {
            continue;
        }
        if let Some(proj) = one_id(space, snap, &booking::project) {
            *time_counts.entry(proj).or_default() += 1;
        }
    }

    let mut out = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_PROJECT }])
    ) {
        let (Some(snap), head_count) = current_head(&order, anchor) else {
            continue;
        };
        if one_bool(space, snap, &record::trashed).unwrap_or(false)
            || one_bool(space, snap, &record::deactivated).unwrap_or(false)
        {
            continue;
        }
        let (mandant, docid) = anchor_coords(space, anchor);
        let number = one_short(space, snap, &project::number);
        let name = one_text(space, reader, snap, &metadata::name);
        let customer = one_id(space, snap, &project::customer)
            .map(|p| resolve_party(space, reader, &order, p).name);
        if let Some(ref q) = needle {
            let hit = number
                .as_deref()
                .is_some_and(|v| v.to_lowercase().contains(q))
                || name
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(q))
                || customer
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(q))
                || docid.to_string().contains(q);
            if !hit {
                continue;
            }
        }
        let status =
            one_id(space, snap, &project::status).and_then(|c| resolve_code(space, reader, c));
        out.push(ProjectSummary {
            anchor: format_id(anchor),
            mandant,
            docid,
            number,
            name,
            customer,
            status,
            date: format_date(space, snap, &project::date),
            delivery_date: format_date(space, snap, &project::delivery_date),
            sales_total_eur: one_euros(space, snap, &project::sales_total).map(format_eur),
            offers: offer_counts.get(&anchor).copied().unwrap_or(0),
            invoices: invoice_counts.get(&anchor).copied().unwrap_or(0),
            time_entries: time_counts.get(&anchor).copied().unwrap_or(0),
            forked_heads: head_count.saturating_sub(1),
        });
    }
    out.sort_by(|a, b| {
        b.date
            .cmp(&a.date)
            .then(b.docid.cmp(&a.docid))
            .then(a.anchor.cmp(&b.anchor))
    });
    if limit > 0 && out.len() > limit {
        out.truncate(limit);
    }
    out
}

/// Resolve a Revolver project by 32-hex anchor (or unique prefix), integer
/// `docid`, or exact order number (`l_259.f_9`). Refuses ambiguous queries.
pub fn resolve_project(space: &TribleSet, query: &str) -> Result<Id> {
    let q = query.trim();
    if q.is_empty() {
        bail!("project selector cannot be empty");
    }
    let order = heads(space);
    let q_upper = q.to_ascii_uppercase();
    let is_hex = q_upper.len() >= 6 && q_upper.bytes().all(|b| b.is_ascii_hexdigit());
    let parsed_docid = q.parse::<i128>().ok();

    let mut matches: Vec<(Id, i128, Option<String>)> = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_PROJECT }])
    ) {
        let (mandant, docid) = anchor_coords(space, anchor);
        let number = current_head(&order, anchor)
            .0
            .and_then(|s| one_short(space, s, &project::number));
        let anchor_hex = format_id(anchor);
        let hit = (is_hex && anchor_hex.starts_with(&q_upper))
            || parsed_docid == Some(docid)
            || number.as_deref() == Some(q);
        if hit {
            let _ = mandant;
            matches.push((anchor, docid, number));
        }
    }
    match matches.len() {
        0 => Err(anyhow!("no Revolver project matches {q:?}")),
        1 => Ok(matches[0].0),
        _ => {
            matches.sort_by_key(|m| m.0);
            let list: Vec<String> = matches
                .iter()
                .map(|(id, docid, num)| {
                    format!(
                        "{} (docid={}, number={})",
                        format_id(*id),
                        docid,
                        num.as_deref().unwrap_or("—")
                    )
                })
                .collect();
            bail!(
                "project selector {q:?} is ambiguous ({} matches): {}",
                matches.len(),
                list.join(", ")
            )
        }
    }
}

/// Build the complete standalone historical dossier for one Revolver project.
pub fn project_dossier(
    space: &TribleSet,
    reader: &PileSnapshot,
    project_anchor: Id,
) -> Result<ProjectDossier> {
    let order = heads(space);
    let (Some(snap), head_count) = current_head(&order, project_anchor) else {
        bail!(
            "Revolver project {} has no state snapshot",
            format_id(project_anchor)
        );
    };
    let (mandant, docid) = anchor_coords(space, project_anchor);
    let mut forked_records = usize::from(head_count > 1);

    // 1. Project steps (l_259_10).
    let mut steps = Vec::new();
    let step_anchors: Vec<(Id, i128)> = find!(
        (step_anchor: Id, pos: i128),
        pattern!(space, [
            { ?step_anchor @ metadata::tag: &KIND_PROJECT_STEP,
              step::project: project_anchor,
              revolver::position: ?pos }
        ])
    )
    .collect();
    for (step_anchor, position) in step_anchors {
        let (Some(ssnap), sheads) = current_head(&order, step_anchor) else {
            continue;
        };
        if one_bool(space, ssnap, &record::deactivated).unwrap_or(false) {
            continue;
        }
        if sheads > 1 {
            forked_records += 1;
        }
        steps.push(ProjectStepRow {
            anchor: format_id(step_anchor),
            position,
            line_number: one_short(space, ssnap, &step::line_number),
            name: one_text(space, reader, ssnap, &metadata::name),
            billing_mode: one_id(space, ssnap, &step::billing_mode)
                .and_then(|c| resolve_code(space, reader, c)),
            unit: one_id(space, ssnap, &step::unit).and_then(|c| resolve_code(space, reader, c)),
            quantity_planned: one_ratio(space, ssnap, &step::quantity_planned).map(format_quantity),
            quantity_actual: one_ratio(space, ssnap, &step::quantity_actual).map(format_quantity),
            sales_unit_price_eur: one_euros(space, ssnap, &step::sales_unit_price).map(format_eur),
            sales_total_eur: one_euros(space, ssnap, &step::sales_total).map(format_eur),
            done: one_bool(space, ssnap, &step::done),
            billed: one_bool(space, ssnap, &step::billed),
            notes: one_text(space, reader, ssnap, &step::notes),
            forked_heads: sheads.saturating_sub(1),
        });
    }
    steps.sort_by_key(|s| s.position);

    // 2. Linked sales documents (l_261 via sales::project).
    let mut sales_doc_ids: Vec<Id> = find!(
        (doc_anchor: Id),
        pattern!(space, [
            { ?doc_anchor @ metadata::tag: &KIND_SALES_DOCUMENT },
            { _?s @ revolver::of: ?doc_anchor, sales::project: project_anchor }
        ])
    )
    .map(|(id,)| id)
    .collect();
    sales_doc_ids.sort();
    sales_doc_ids.dedup();

    let mut sales_documents = Vec::new();
    let mut offers_count = 0usize;
    let mut offers_net = zero_ratio();
    let mut invoices_count = 0usize;
    let mut invoices_net = zero_ratio();
    let mut invoices_tax = zero_ratio();
    let mut invoices_gross = zero_ratio();
    let mut invoices_outstanding = zero_ratio();
    let mut credit_notes_count = 0usize;
    let mut credit_notes_net = zero_ratio();
    let mut credit_notes_gross = zero_ratio();
    let mut allocated_payments = zero_ratio();

    for doc_anchor in sales_doc_ids {
        let (Some(dsnap), _) = current_head(&order, doc_anchor) else {
            continue;
        };
        if one_id(space, dsnap, &sales::project) != Some(project_anchor) {
            continue;
        }
        if one_bool(space, dsnap, &record::trashed).unwrap_or(false)
            || one_bool(space, dsnap, &record::deactivated).unwrap_or(false)
        {
            continue;
        }
        let (doc, doc_allocated, doc_forks) =
            build_sales_document(space, reader, &order, doc_anchor)?;
        forked_records += doc_forks;
        allocated_payments += doc_allocated;

        let net = one_euros(space, dsnap, &sales::net_total).unwrap_or_else(zero_ratio);
        let tax = one_euros(space, dsnap, &sales::tax_total).unwrap_or_else(zero_ratio);
        let gross = one_euros(space, dsnap, &sales::gross_total).unwrap_or_else(zero_ratio);
        let open = one_euros(space, dsnap, &sales::outstanding).unwrap_or_else(zero_ratio);

        if is_offer_doctype(doc.doctype.as_ref()) {
            offers_count += 1;
            offers_net += net;
        } else if is_invoice_doctype(doc.doctype.as_ref()) {
            invoices_count += 1;
            invoices_net += net;
            invoices_tax += tax;
            invoices_gross += gross;
            invoices_outstanding += open;
        } else if is_credit_note_doctype(doc.doctype.as_ref()) {
            credit_notes_count += 1;
            credit_notes_net += net;
            credit_notes_gross += gross;
        }
        sales_documents.push(doc);
    }
    sales_documents.sort_by(|a, b| a.date.cmp(&b.date).then(a.docid.cmp(&b.docid)));

    // 3. Booked time (l_263_3 via booking::project joined to l_263 header).
    let booking_candidates: Vec<(Id, Id)> = find!(
        (booking_anchor: Id, entry_anchor: Id),
        pattern!(space, [
            { ?booking_anchor @ metadata::tag: &KIND_TIME_LINE,
              booking::entry: ?entry_anchor },
            { _?bs @ revolver::of: ?booking_anchor, booking::project: project_anchor }
        ])
    )
    .collect();
    let mut unique_bookings = HashMap::<Id, Id>::new();
    for (b, e) in booking_candidates {
        unique_bookings.entry(b).or_insert(e);
    }

    let mut time_bookings = Vec::new();
    let mut total_booked_hours = zero_ratio();
    let mut billable_booked_hours = zero_ratio();
    let mut booked_time_cost = zero_ratio();
    // Ephemeral scratch accumulator for this single call only.
    let mut emp_agg: BTreeMap<String, (usize, Ratio<i128>, Ratio<i128>, Ratio<i128>)> =
        BTreeMap::new();

    for (booking_anchor, entry_anchor) in unique_bookings {
        let (Some(bsnap), bheads) = current_head(&order, booking_anchor) else {
            continue;
        };
        if one_id(space, bsnap, &booking::project) != Some(project_anchor) {
            continue;
        }
        if one_bool(space, bsnap, &record::deactivated).unwrap_or(false) {
            continue;
        }
        let (esnap, eheads) = current_head(&order, entry_anchor);
        if esnap
            .map(|s| {
                one_bool(space, s, &record::trashed).unwrap_or(false)
                    || one_bool(space, s, &record::deactivated).unwrap_or(false)
            })
            .unwrap_or(false)
        {
            continue;
        }
        let row_forks = bheads.saturating_sub(1) + eheads.saturating_sub(1);
        if row_forks > 0 {
            forked_records += 1;
        }
        let date = esnap.and_then(|s| format_date(space, s, &time::date));
        let employee = esnap
            .and_then(|s| one_i128(space, s, &time::employee))
            .map(|u| resolve_user(space, reader, &order, u));
        let activity = one_id(space, bsnap, &booking::activity)
            .map(|a| resolve_article_name(space, reader, &order, a));
        // Revolver stores booked hours in `l_263_3.f_6` (`booking::quantity`, "Menge");
        // `f_11` (`booking::duration`, "Dauer (Eingabe)") is 0 on most production rows
        // and must not shadow `booking::quantity`.
        let hours = one_ratio(space, bsnap, &booking::quantity)
            .or_else(|| one_ratio(space, bsnap, &booking::duration));
        let billable = one_bool(space, bsnap, &booking::billable);
        let cost = one_euros(space, bsnap, &booking::cost);
        let emp_key = employee
            .as_ref()
            .map(|u| u.name.clone())
            .unwrap_or_else(|| "(unassigned)".to_owned());
        let entry = emp_agg
            .entry(emp_key)
            .or_insert_with(|| (0, zero_ratio(), zero_ratio(), zero_ratio()));
        entry.0 += 1;
        if let Some(h) = hours {
            total_booked_hours += h;
            entry.1 += h;
            if billable.unwrap_or(false) {
                billable_booked_hours += h;
                entry.2 += h;
            }
        }
        if let Some(c) = cost {
            booked_time_cost += c;
            entry.3 += c;
        }

        time_bookings.push(TimeBookingRow {
            anchor: format_id(booking_anchor),
            date,
            employee,
            activity,
            hours: hours.map(format_quantity),
            billable,
            extra_effort: one_bool(space, bsnap, &booking::extra_effort),
            unit_price_eur: one_euros(space, bsnap, &booking::unit_price).map(format_eur),
            cost_eur: cost.map(format_eur),
            note: one_text(space, reader, bsnap, &metadata::description),
            forked_heads: row_forks,
        });
    }
    time_bookings.sort_by(|a, b| a.date.cmp(&b.date).then(a.anchor.cmp(&b.anchor)));

    let time_by_employee: Vec<TimeByEmployee> = emp_agg
        .into_iter()
        .map(|(employee, (bookings, total_h, bill_h, cost))| TimeByEmployee {
            employee,
            bookings,
            total_hours: format_quantity(total_h),
            billable_hours: format_quantity(bill_h),
            cost_eur: format_eur(cost),
        })
        .collect();

    // 4. External purchase lines booked onto this project (l_260_12 via purchase_line::project).
    let pline_candidates: Vec<(Id, Id)> = find!(
        (pline_anchor: Id, pdoc_anchor: Id),
        pattern!(space, [
            { ?pline_anchor @ metadata::tag: &KIND_PURCHASE_LINE,
              purchase_line::document: ?pdoc_anchor },
            { _?ps @ revolver::of: ?pline_anchor, purchase_line::project: project_anchor }
        ])
    )
    .collect();
    let mut unique_plines = HashMap::<Id, Id>::new();
    for (l, d) in pline_candidates {
        unique_plines.entry(l).or_insert(d);
    }

    let mut purchase_costs = Vec::new();
    let mut external_purchase_net = zero_ratio();
    for (pline_anchor, pdoc_anchor) in unique_plines {
        let (Some(lsnap), lheads) = current_head(&order, pline_anchor) else {
            continue;
        };
        if one_id(space, lsnap, &purchase_line::project) != Some(project_anchor) {
            continue;
        }
        if one_bool(space, lsnap, &record::deactivated).unwrap_or(false)
            || one_bool(space, lsnap, &record::subtotal).unwrap_or(false)
        {
            continue;
        }
        let (psnap, pheads) = current_head(&order, pdoc_anchor);
        if psnap
            .map(|s| {
                one_bool(space, s, &record::trashed).unwrap_or(false)
                    || one_bool(space, s, &record::deactivated).unwrap_or(false)
            })
            .unwrap_or(false)
        {
            continue;
        }
        let row_forks = lheads.saturating_sub(1) + pheads.saturating_sub(1);
        if row_forks > 0 {
            forked_records += 1;
        }
        let total = one_euros(space, lsnap, &purchase_line::total);
        if let Some(t) = total {
            external_purchase_net += t;
        }
        purchase_costs.push(ProjectPurchaseCostRow {
            purchase_anchor: format_id(pdoc_anchor),
            purchase_number: psnap.and_then(|s| one_short(space, s, &purchase::number)),
            external_number: psnap
                .and_then(|s| one_text(space, reader, s, &purchase::external_number)),
            date: psnap.and_then(|s| format_date(space, s, &purchase::date)),
            supplier: psnap
                .and_then(|s| one_id(space, s, &purchase::supplier))
                .map(|p| resolve_party(space, reader, &order, p).name),
            line_number: one_short(space, lsnap, &purchase_line::line_number),
            name: one_text(space, reader, lsnap, &metadata::name),
            total_eur: total.map(format_eur),
            forked_heads: row_forks,
        });
    }
    purchase_costs.sort_by(|a, b| {
        a.date
            .cmp(&b.date)
            .then(a.purchase_anchor.cmp(&b.purchase_anchor))
    });

    // Credit notes in Revolver may carry positive or negative amounts depending
    // on entry convention; report both invoices_net and credit_notes_net
    // explicitly, and subtract abs(credit_notes_net) when computing net billed.
    let net_billed_after_credits = invoices_net - abs_ratio(credit_notes_net);

    let reconciliation = ProjectReconciliation {
        offers_count,
        offers_net_eur: format_eur(offers_net),
        invoices_count,
        invoices_net_eur: format_eur(invoices_net),
        invoices_tax_eur: format_eur(invoices_tax),
        invoices_gross_eur: format_eur(invoices_gross),
        invoices_outstanding_eur: format_eur(invoices_outstanding),
        credit_notes_count,
        credit_notes_net_eur: format_eur(credit_notes_net),
        credit_notes_gross_eur: format_eur(credit_notes_gross),
        net_billed_after_credits_eur: format_eur(net_billed_after_credits),
        allocated_payments_eur: format_eur(allocated_payments),
        bookings_count: time_bookings.len(),
        total_booked_hours: format_quantity(total_booked_hours),
        billable_booked_hours: format_quantity(billable_booked_hours),
        booked_time_cost_eur: format_eur(booked_time_cost),
        external_purchase_lines_count: purchase_costs.len(),
        external_purchase_net_eur: format_eur(external_purchase_net),
        forked_records_in_dossier: forked_records,
    };

    Ok(ProjectDossier {
        anchor: format_id(project_anchor),
        mandant,
        docid,
        number: one_short(space, snap, &project::number),
        name: one_text(space, reader, snap, &metadata::name),
        customer: one_id(space, snap, &project::customer)
            .map(|p| resolve_party(space, reader, &order, p)),
        contact: one_id(space, snap, &project::contact)
            .map(|p| resolve_party(space, reader, &order, p)),
        project_responsible: one_i128(space, snap, &project::responsible)
            .map(|u| resolve_user(space, reader, &order, u)),
        date: format_date(space, snap, &project::date),
        delivery_date: format_date(space, snap, &project::delivery_date),
        status: one_id(space, snap, &project::status)
            .and_then(|c| resolve_code(space, reader, c)),
        division: one_id(space, snap, &project::division)
            .and_then(|c| resolve_code(space, reader, c)),
        state: one_id(space, snap, &record::state).and_then(|c| resolve_code(space, reader, c)),
        budget_eur: one_euros(space, snap, &project::budget).map(format_eur),
        sales_total_eur: one_euros(space, snap, &project::sales_total).map(format_eur),
        purchase_total_eur: one_euros(space, snap, &project::purchase_total).map(format_eur),
        margin_total_eur: one_euros(space, snap, &project::margin_total).map(format_eur),
        customer_reference: one_text(space, reader, snap, &project::customer_reference),
        description: one_text(space, reader, snap, &project::description),
        trashed: one_bool(space, snap, &record::trashed).unwrap_or(false),
        deactivated: one_bool(space, snap, &record::deactivated).unwrap_or(false),
        forked_heads: head_count.saturating_sub(1),
        steps,
        sales_documents,
        time_by_employee,
        time_bookings,
        purchase_costs,
        reconciliation,
        boundary_note: POST_SHUTDOWN_BOUNDARY_NOTE.to_owned(),
    })
}

/// Resolve a Revolver sales (`l_261`) or purchase (`l_260`) document by
/// anchor ID/prefix, `docid`, or exact document number (`f_3`).
pub fn resolve_document(space: &TribleSet, query: &str) -> Result<DocumentAnchor> {
    let q = query.trim();
    if q.is_empty() {
        bail!("document selector cannot be empty");
    }
    let order = heads(space);
    let q_upper = q.to_ascii_uppercase();
    let is_hex = q_upper.len() >= 6 && q_upper.bytes().all(|b| b.is_ascii_hexdigit());
    let parsed_docid = q.parse::<i128>().ok();

    let mut matches: Vec<(DocumentAnchor, i128, Option<String>)> = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_SALES_DOCUMENT }])
    ) {
        let (_, docid) = anchor_coords(space, anchor);
        let number = current_head(&order, anchor)
            .0
            .and_then(|s| one_short(space, s, &sales::number));
        let hex = format_id(anchor);
        if (is_hex && hex.starts_with(&q_upper))
            || parsed_docid == Some(docid)
            || number.as_deref() == Some(q)
        {
            matches.push((DocumentAnchor::Sales(anchor), docid, number));
        }
    }
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_PURCHASE_DOCUMENT }])
    ) {
        let (_, docid) = anchor_coords(space, anchor);
        let number = current_head(&order, anchor)
            .0
            .and_then(|s| one_short(space, s, &purchase::number));
        let hex = format_id(anchor);
        if (is_hex && hex.starts_with(&q_upper))
            || parsed_docid == Some(docid)
            || number.as_deref() == Some(q)
        {
            matches.push((DocumentAnchor::Purchase(anchor), docid, number));
        }
    }
    match matches.len() {
        0 => Err(anyhow!("no Revolver sales or purchase document matches {q:?}")),
        1 => Ok(matches[0].0),
        _ => {
            let list: Vec<String> = matches
                .iter()
                .map(|(kind, docid, num)| {
                    let (tag, id) = match kind {
                        DocumentAnchor::Sales(id) => ("sales", *id),
                        DocumentAnchor::Purchase(id) => ("purchase", *id),
                    };
                    format!(
                        "{tag}:{} (docid={}, number={})",
                        format_id(id),
                        docid,
                        num.as_deref().unwrap_or("—")
                    )
                })
                .collect();
            bail!(
                "document selector {q:?} is ambiguous ({} matches): {}",
                matches.len(),
                list.join(", ")
            )
        }
    }
}

/// Build the standalone historical dossier for one sales or purchase document.
pub fn document_dossier(
    space: &TribleSet,
    reader: &PileSnapshot,
    anchor: DocumentAnchor,
) -> Result<DocumentDossier> {
    let order = heads(space);
    match anchor {
        DocumentAnchor::Sales(id) => {
            let (document, _, _) = build_sales_document(space, reader, &order, id)?;
            Ok(DocumentDossier::Sales {
                document,
                boundary_note: POST_SHUTDOWN_BOUNDARY_NOTE.to_owned(),
            })
        }
        DocumentAnchor::Purchase(id) => {
            let document = build_purchase_document(space, reader, &order, id)?;
            Ok(DocumentDossier::Purchase {
                document,
                boundary_note: POST_SHUTDOWN_BOUNDARY_NOTE.to_owned(),
            })
        }
    }
}

/// Render a human-readable historical project dossier.
pub fn format_project_dossier(d: &ProjectDossier) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "PROJECT {} · {} (docid {}, mandant {}, anchor {})",
        d.number.as_deref().unwrap_or("—"),
        d.name.as_deref().unwrap_or("(unnamed)"),
        d.docid,
        d.mandant,
        d.anchor
    );
    if let Some(c) = &d.customer {
        let _ = writeln!(
            out,
            "  customer:            {} (no. {}, anchor {})",
            c.name,
            c.number.as_deref().unwrap_or("—"),
            c.anchor
        );
    }
    if let Some(c) = &d.contact {
        let _ = writeln!(out, "  contact:             {}", c.name);
    }
    if let Some(u) = &d.project_responsible {
        let _ = writeln!(
            out,
            "  project_responsible: {} (userid {}, l_259.f_5)",
            u.name, u.userid
        );
    }
    let _ = writeln!(
        out,
        "  dates:               order={}  delivery={}",
        d.date.as_deref().unwrap_or("—"),
        d.delivery_date.as_deref().unwrap_or("—")
    );
    let _ = writeln!(
        out,
        "  status / division:   {} / {}",
        d.status
            .as_ref()
            .map(CodeValue::display)
            .unwrap_or_else(|| "—".to_owned()),
        d.division
            .as_ref()
            .map(CodeValue::display)
            .unwrap_or_else(|| "—".to_owned())
    );
    let _ = writeln!(
        out,
        "  project totals:      budget={}  sales_total={}  purchase_total={}  margin={}",
        d.budget_eur.as_deref().unwrap_or("—"),
        d.sales_total_eur.as_deref().unwrap_or("—"),
        d.purchase_total_eur.as_deref().unwrap_or("—"),
        d.margin_total_eur.as_deref().unwrap_or("—")
    );
    if let Some(ref desc) = d.description {
        let _ = writeln!(out, "  description:         {desc}");
    }
    if d.forked_heads > 0 {
        let _ = writeln!(
            out,
            "  WARNING: project anchor has {} extra forked head snapshot(s)",
            d.forked_heads
        );
    }

    if !d.steps.is_empty() {
        let _ = writeln!(out, "\nSTEPS ({}):", d.steps.len());
        for s in &d.steps {
            let _ = writeln!(
                out,
                "  {:<6} {:<36} planned={} actual={} total={} billing={} done={} billed={}",
                s.line_number.as_deref().unwrap_or("—"),
                s.name.as_deref().unwrap_or("(unnamed)"),
                s.quantity_planned.as_deref().unwrap_or("—"),
                s.quantity_actual.as_deref().unwrap_or("—"),
                s.sales_total_eur.as_deref().unwrap_or("—"),
                s.billing_mode
                    .as_ref()
                    .map(CodeValue::display)
                    .unwrap_or_else(|| "—".to_owned()),
                s.done.map(|b| b.to_string()).unwrap_or_else(|| "—".into()),
                s.billed
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| "—".into()),
            );
        }
    }

    let _ = writeln!(out, "\nSALES DOCUMENTS ({}):", d.sales_documents.len());
    for doc in &d.sales_documents {
        let _ = write!(out, "{}", format_sales_document_body(doc, "  "));
    }

    let _ = writeln!(
        out,
        "\nTIME BOOKED ({} entries, {} total h, {} billable h, cost {}):",
        d.reconciliation.bookings_count,
        d.reconciliation.total_booked_hours,
        d.reconciliation.billable_booked_hours,
        d.reconciliation.booked_time_cost_eur
    );
    for emp in &d.time_by_employee {
        let _ = writeln!(
            out,
            "  {:<28} {:>4} entries  total={:<8} h  billable={:<8} h  cost={}",
            emp.employee, emp.bookings, emp.total_hours, emp.billable_hours, emp.cost_eur
        );
    }

    if !d.purchase_costs.is_empty() {
        let _ = writeln!(
            out,
            "\nEXTERNAL PURCHASE COSTS ({} lines, net {}):",
            d.reconciliation.external_purchase_lines_count,
            d.reconciliation.external_purchase_net_eur
        );
        for pc in &d.purchase_costs {
            let _ = writeln!(
                out,
                "  {}  {:<12} {:<28} {:<30} {}",
                pc.date.as_deref().unwrap_or("—"),
                pc.purchase_number.as_deref().unwrap_or("—"),
                pc.supplier.as_deref().unwrap_or("—"),
                pc.name.as_deref().unwrap_or("—"),
                pc.total_eur.as_deref().unwrap_or("—")
            );
        }
    }

    let r = &d.reconciliation;
    let _ = writeln!(out, "\nRECONCILIATION:");
    let _ = writeln!(
        out,
        "  offers ({}):        net={}",
        r.offers_count, r.offers_net_eur
    );
    let _ = writeln!(
        out,
        "  invoices ({}):      net={}  tax={}  gross={}  revolver_open={}",
        r.invoices_count,
        r.invoices_net_eur,
        r.invoices_tax_eur,
        r.invoices_gross_eur,
        r.invoices_outstanding_eur
    );
    if r.credit_notes_count > 0 {
        let _ = writeln!(
            out,
            "  credit notes ({}):  net={}  gross={}  net_after_credits={}",
            r.credit_notes_count,
            r.credit_notes_net_eur,
            r.credit_notes_gross_eur,
            r.net_billed_after_credits_eur
        );
    }
    let _ = writeln!(out, "  allocated payments: {}", r.allocated_payments_eur);
    if r.forked_records_in_dossier > 0 {
        let _ = writeln!(
            out,
            "  forked records:     {} (more than one un-superseded snapshot)",
            r.forked_records_in_dossier
        );
    }
    let _ = writeln!(out, "\nNOTE: {}", d.boundary_note);
    out
}

fn format_sales_document_body(doc: &SalesDocumentDossier, indent: &str) -> String {
    let mut out = String::new();
    let kind = doc
        .doctype
        .as_ref()
        .map(CodeValue::display)
        .unwrap_or_else(|| "Sales document".to_owned());
    let _ = writeln!(
        out,
        "{indent}[{kind}] no={}  date={}  due={}  title={}  (docid={}, anchor={})",
        doc.number.as_deref().unwrap_or("—"),
        doc.date.as_deref().unwrap_or("—"),
        doc.due_date.as_deref().unwrap_or("—"),
        doc.title.as_deref().unwrap_or("—"),
        doc.docid,
        doc.anchor
    );
    if doc.forked_heads > 0 {
        let _ = writeln!(
            out,
            "{indent}  WARNING: sales document anchor has {} extra forked head snapshot(s)",
            doc.forked_heads
        );
    }
    if let Some(owner) = &doc.document_owner {
        let _ = writeln!(
            out,
            "{indent}  document_owner: {} (userid {}, l_261.f_24)",
            owner.name, owner.userid
        );
    }
    if let Some(ref rel_anchor) = doc.related_document_anchor {
        let _ = writeln!(
            out,
            "{indent}  related_doc:    {} (anchor {}, l_261.f_21)",
            doc.related_document_number.as_deref().unwrap_or("—"),
            rel_anchor
        );
    }
    if let Some(ref period) = doc.service_period {
        let _ = writeln!(out, "{indent}  service_period: {period} (l_261.f_62*)");
    }
    if let Some(ref vat) = doc.frozen_vat_id {
        let _ = writeln!(out, "{indent}  frozen_vat_id:  {vat} (l_261.f_58)");
    }
    if let Some(ref addr) = doc.frozen_address {
        let flat = addr.replace('\n', " / ");
        let _ = writeln!(out, "{indent}  frozen_address: {flat} (l_261.f_13)");
    }
    if doc.alternate_billing_address_flag || doc.frozen_alternate_billing_address.is_some() {
        let flat = doc
            .frozen_alternate_billing_address
            .as_deref()
            .unwrap_or("—")
            .replace('\n', " / ");
        let _ = writeln!(
            out,
            "{indent}  alt_bill_addr:  {flat} (active={})",
            doc.alternate_billing_address_flag
        );
    }
    if let Some(ref deliv) = doc.frozen_delivery_address {
        let flat = deliv.replace('\n', " / ");
        let _ = writeln!(out, "{indent}  delivery_addr:  {flat} (l_261.f_19)");
    }
    for note in &doc.party_drift {
        let _ = writeln!(out, "{indent}  PARTY DRIFT:    {note}");
    }
    if let Some(ref terms) = doc.payment_terms {
        let flat = terms.replace('\n', " / ");
        let _ = writeln!(out, "{indent}  payment_terms:  {flat} (l_261.f_43)");
    }
    if doc.net_full_eur.is_some()
        || doc.net_reduced_eur.is_some()
        || doc.net_free_eur.is_some()
        || doc.tax_full_eur.is_some()
        || doc.tax_reduced_eur.is_some()
    {
        let _ = writeln!(
            out,
            "{indent}  vat_breakdown:  net_full={}  net_red={}  net_free={}  tax_full={}  tax_red={}",
            doc.net_full_eur.as_deref().unwrap_or("—"),
            doc.net_reduced_eur.as_deref().unwrap_or("—"),
            doc.net_free_eur.as_deref().unwrap_or("—"),
            doc.tax_full_eur.as_deref().unwrap_or("—"),
            doc.tax_reduced_eur.as_deref().unwrap_or("—"),
        );
    }
    let _ = writeln!(
        out,
        "{indent}  totals: net={}  tax={}  gross={}  open={}  allocated={}  billable_lines_sum={}  optional_lines_sum={}",
        doc.net_total_eur.as_deref().unwrap_or("—"),
        doc.tax_total_eur.as_deref().unwrap_or("—"),
        doc.gross_total_eur.as_deref().unwrap_or("—"),
        doc.outstanding_eur.as_deref().unwrap_or("—"),
        doc.allocated_eur,
        doc.billable_lines_sum_eur,
        doc.optional_lines_sum_eur
    );
    if let Some(ref att) = doc.external_attachment {
        let _ = writeln!(
            out,
            "{indent}  external_attachment (metadata only, bytes NOT recovered): has_attachment={}  attid={}  info={}",
            att.has_attachment,
            att.attachment_group_id
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_owned()),
            att.attachment_info.as_deref().unwrap_or("—"),
        );
    }
    for l in &doc.lines {
        let flag = if l.subtotal {
            " [SUBTOTAL]"
        } else if l.deactivated {
            " [DEACTIVATED]"
        } else if is_non_billable_position_kind(&l.position_type) {
            " [NON-BILLABLE]"
        } else if l.optional {
            " [OPTIONAL]"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "{indent}  line {:<5} {:<34} qty={} {}  unit={}  total={}{flag}",
            l.line_number.as_deref().unwrap_or("—"),
            l.name.as_deref().unwrap_or("—"),
            l.quantity.as_deref().unwrap_or("—"),
            l.unit.as_deref().unwrap_or(""),
            l.unit_price_eur.as_deref().unwrap_or("—"),
            l.total_eur.as_deref().unwrap_or("—"),
        );
    }
    for a in &doc.allocations {
        let _ = writeln!(
            out,
            "{indent}  payment {}  amount={}  receipt={}  memo={}",
            a.date.as_deref().unwrap_or("—"),
            a.amount_eur.as_deref().unwrap_or("—"),
            a.receipt_number.as_deref().unwrap_or("—"),
            a.memo.as_deref().unwrap_or("—")
        );
    }
    out
}

/// Render a human-readable standalone document dossier.
pub fn format_document_dossier(d: &DocumentDossier) -> String {
    let mut out = String::new();
    match d {
        DocumentDossier::Sales {
            document,
            boundary_note,
        } => {
            let _ = write!(out, "{}", format_sales_document_body(document, ""));
            if let Some(c) = &document.customer {
                let _ = writeln!(out, "customer: {} (no. {})", c.name, c.number.as_deref().unwrap_or("—"));
            }
            if let Some(p) = &document.project_anchor {
                let _ = writeln!(out, "project:  {p}");
            }
            if let Some(ref fmt) = document.e_invoice_format {
                let _ = writeln!(
                    out,
                    "e_invoice: format={}  order_ref={}  mail_subject={}",
                    fmt.display(),
                    document.e_invoice_order_number.as_deref().unwrap_or("—"),
                    document.pdf_mail_subject.as_deref().unwrap_or("—")
                );
            }
            if let Some(ref text) = document.preface {
                let _ = writeln!(out, "\nPREFACE (l_261.f_4):\n{text}");
            }
            if let Some(ref text) = document.closing {
                let _ = writeln!(out, "\nCLOSING (l_261.f_5):\n{text}");
            }
            if let Some(ref text) = document.preface_en {
                let _ = writeln!(out, "\nPREFACE EN (l_261.f_63*):\n{text}");
            }
            if let Some(ref text) = document.closing_en {
                let _ = writeln!(out, "\nCLOSING EN (l_261.f_64*):\n{text}");
            }
            let _ = writeln!(out, "\nNOTE: {boundary_note}");
        }
        DocumentDossier::Purchase {
            document,
            boundary_note,
        } => {
            let kind = document
                .doctype
                .as_ref()
                .map(CodeValue::display)
                .unwrap_or_else(|| "Purchase document".to_owned());
            let _ = writeln!(
                out,
                "[{kind}] no={}  ext={}  date={}  due={}  (docid={}, anchor={})",
                document.number.as_deref().unwrap_or("—"),
                document.external_number.as_deref().unwrap_or("—"),
                document.date.as_deref().unwrap_or("—"),
                document.due_date.as_deref().unwrap_or("—"),
                document.docid,
                document.anchor
            );
            if let Some(s) = &document.supplier {
                let _ = writeln!(out, "  supplier: {}", s.name);
            }
            if document.forked_heads > 0 {
                let _ = writeln!(
                    out,
                    "  WARNING: purchase document anchor has {} extra forked head snapshot(s)",
                    document.forked_heads
                );
            }
            let _ = writeln!(
                out,
                "  totals: net={}  tax={}  gross={}  open={}  allocated={}  billable_lines_sum={}{}",
                document.net_total_eur.as_deref().unwrap_or("—"),
                document.tax_total_eur.as_deref().unwrap_or("—"),
                document.gross_total_eur.as_deref().unwrap_or("—"),
                document.outstanding_eur.as_deref().unwrap_or("—"),
                document.allocated_eur,
                document.billable_lines_sum_eur,
                if document.foreign_currency {
                    "  [FOREIGN CURRENCY — house EUR shown; FW columns uningested]"
                } else {
                    ""
                }
            );
            if !document.scan_refs.is_empty() {
                let refs: Vec<String> = document
                    .scan_refs
                    .iter()
                    .map(|r| format!("scan_{}={} ({})", r.slot, r.pict_id, r.source_column))
                    .collect();
                let _ = writeln!(
                    out,
                    "  external_scan_refs (IDs only — binary files live outside database.dump, bytes NOT recovered): {}",
                    refs.join(", ")
                );
            }
            if let Some(ref att) = document.external_attachment {
                let _ = writeln!(
                    out,
                    "  external_attachment (metadata only, bytes NOT recovered): has_attachment={}  attid={}  info={}",
                    att.has_attachment,
                    att.attachment_group_id
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".to_owned()),
                    att.attachment_info.as_deref().unwrap_or("—"),
                );
            }
            for l in &document.lines {
                let _ = writeln!(
                    out,
                    "  line {:<5} {:<34} qty={} {}  unit={}  total={}",
                    l.line_number.as_deref().unwrap_or("—"),
                    l.name.as_deref().unwrap_or("—"),
                    l.quantity.as_deref().unwrap_or("—"),
                    l.unit.as_deref().unwrap_or(""),
                    l.unit_price_eur.as_deref().unwrap_or("—"),
                    l.total_eur.as_deref().unwrap_or("—"),
                );
            }
            for a in &document.allocations {
                let _ = writeln!(
                    out,
                    "  payment {}  amount={}  receipt={}  memo={}",
                    a.date.as_deref().unwrap_or("—"),
                    a.amount_eur.as_deref().unwrap_or("—"),
                    a.receipt_number.as_deref().unwrap_or("—"),
                    a.memo.as_deref().unwrap_or("—")
                );
            }
            let _ = writeln!(out, "\nNOTE: {boundary_note}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::access::{initialize_collection, initialize_signer};
    use crate::revolver::{
        columns_of, ingest, parse_timestamp, read_snapshot, Options, Source, SLICE,
    };
    use triblespace::core::collection::records::CollectionHandle;

    use super::*;

    fn row_for(table: &str, values: &[(&str, &str)]) -> String {
        let fields: Vec<&str> = columns_of(table)
            .unwrap()
            .iter()
            .map(|column| {
                values
                    .iter()
                    .find(|(name, _)| name == column)
                    .map_or("\\N", |(_, value)| *value)
            })
            .collect();
        format!("{}\n", fields.join("\t"))
    }

    struct DossierFixture {
        _dir: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        snapshot_dir: PathBuf,
        collection: CollectionHandle,
    }

    impl DossierFixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let pile = dir.path().join("revolver.pile");
            let key = dir.path().join("revolver.key");
            let snapshot_dir = dir.path().join("snapshot");
            fs::File::create(&pile).unwrap();
            fs::create_dir_all(&snapshot_dir).unwrap();
            initialize_signer(&pile, Some(&key)).unwrap();
            let collection = initialize_collection(&pile, Some(&key)).unwrap();
            for table in SLICE {
                fs::write(snapshot_dir.join(format!("{table}.copy")), "").unwrap();
            }
            Self {
                _dir: dir,
                pile,
                key,
                snapshot_dir,
                collection,
            }
        }

        fn table(&self, table: &str, body: &str) -> &Self {
            fs::write(self.snapshot_dir.join(format!("{table}.copy")), body).unwrap();
            self
        }

        fn ingest_at(&self, stamp: &str) {
            let source = Source::Files {
                directory: self.snapshot_dir.clone(),
            };
            let options = Options {
                observed: parse_timestamp(stamp).unwrap(),
                ..Options::default()
            };
            ingest(
                &self.pile,
                Some(&self.key),
                self.collection,
                &source,
                &options,
            )
            .unwrap();
        }
    }

    #[test]
    fn standalone_project_dossier_reconstructs_quote_time_invoice_purchase_and_payment() {
        let f = DossierFixture::new();
        f.table(
            "userlist",
            &[
                row_for(
                    "userlist",
                    &[
                        ("userid", "7"),
                        ("name", "m.mueller"),
                        ("initials", "MM"),
                        ("first_name", "Maja"),
                        ("last_name", "Müller"),
                    ],
                ),
                row_for(
                    "userlist",
                    &[
                        ("userid", "12"),
                        ("name", "j.schmidt"),
                        ("initials", "JS"),
                        ("first_name", "Jan"),
                        ("last_name", "Schmidt"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_256",
            &[
                row_for(
                    "l_256",
                    &[
                        ("company", "1"),
                        ("docid", "100"),
                        ("doctype", "257"),
                        ("f_1", "Nordlicht GmbH"),
                        ("f_3", "Nordlicht GmbH"),
                        ("f_62", "K-100"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_256",
                    &[
                        ("company", "1"),
                        ("docid", "200"),
                        ("doctype", "257"),
                        ("f_1", "Druckerei Weser"),
                        ("f_3", "Druckerei Weser"),
                        ("f_62", "L-200"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_262",
            &row_for(
                "l_262",
                &[
                    ("company", "1"),
                    ("docid", "50"),
                    ("f_1", "Design / Konzeption"),
                    ("f_2", "DES"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_259",
            &row_for(
                "l_259",
                &[
                    ("company", "1"),
                    ("docid", "500"),
                    ("f_1", "Brand Refresh 2026"),
                    ("f_3", "100"),
                    ("f_4", "9STCTJQFSQXULCMM"),
                    ("f_5", "7"),
                    ("f_6", "2026-06-30"),
                    ("f_7", "Corporate identity update"),
                    ("f_9", "P-2026-042"),
                    ("f_11", "5000000"),
                    ("f_11_c", "64"),
                    ("f_12", "2026-05-01"),
                    ("f_23", "4500000"),
                    ("f_23_c", "64"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_259_10",
            &row_for(
                "l_259_10",
                &[
                    ("parent", "500"),
                    ("itemid", "1"),
                    ("numtext", "1.1"),
                    ("f_1", "Design & Workshop"),
                    ("f_9", "t"),
                    ("f_12", "20"),
                    ("f_13", "18.5"),
                    ("f_28", "TIME"),
                    ("f_34", "t"),
                    ("f_36", "120000"),
                    ("f_36_c", "64"),
                    ("f_37", "2220000"),
                    ("f_37_c", "64"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_261",
            &[
                // Offer (doctype 281)
                row_for(
                    "l_261",
                    &[
                        ("company", "1"),
                        ("docid", "700"),
                        ("doctype", "281"),
                        ("f_1", "100"),
                        ("f_2", "2026-04-28"),
                        ("f_3", "AN-2026-042"),
                        ("f_7", "64"),
                        ("f_8", "4500000"),
                        ("f_8_c", "64"),
                        ("f_9", "855000"),
                        ("f_9_c", "64"),
                        ("f_10", "5355000"),
                        ("f_10_c", "64"),
                        ("f_24", "7"),
                        ("f_25", "0002-11-30"),
                        ("f_28", "500"),
                        ("f_39", "19"),
                        ("f_44", "Angebot Brand Refresh"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                // Invoice (doctype 285)
                row_for(
                    "l_261",
                    &[
                        ("company", "1"),
                        ("docid", "701"),
                        ("doctype", "285"),
                        ("f_1", "100"),
                        ("f_2", "2026-07-02"),
                        ("f_3", "RE-2026-088"),
                        ("f_7", "64"),
                        ("f_8", "4220000"),
                        ("f_8_c", "64"),
                        ("f_9", "801800"),
                        ("f_9_c", "64"),
                        ("f_10", "5021800"),
                        ("f_10_c", "64"),
                        ("f_17", "0"),
                        ("f_17_c", "64"),
                        ("f_24", "12"),
                        ("f_25", "2026-07-16"),
                        ("f_28", "500"),
                        ("f_39", "19"),
                        ("f_44", "Rechnung Brand Refresh"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_261_12",
            &[
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "701"),
                        ("itemid", "1"),
                        ("numtext", "1"),
                        ("f_1", "0"),
                        ("f_3", "Design (nach Aufwand)"),
                        ("f_5", "18.5"),
                        ("f_6", "Std."),
                        ("f_8", "120000"),
                        ("f_8_c", "64"),
                        ("f_9", "2220000"),
                        ("f_9_c", "64"),
                        ("f_11", "2"),
                        ("subtotal", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "701"),
                        ("itemid", "2"),
                        ("numtext", "2"),
                        ("f_1", "0"),
                        ("f_3", "Styleguide Pauschale"),
                        ("f_5", "1"),
                        ("f_6", "Psch."),
                        ("f_8", "2000000"),
                        ("f_8_c", "64"),
                        ("f_9", "2000000"),
                        ("f_9_c", "64"),
                        ("f_11", "2"),
                        ("subtotal", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                // Subtotal row must NOT be double-counted in billable_lines_sum_eur!
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "701"),
                        ("itemid", "3"),
                        ("numtext", ""),
                        ("f_1", "30"),
                        ("f_3", "Zwischensumme"),
                        ("f_9", "4220000"),
                        ("f_9_c", "64"),
                        ("subtotal", "t"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_263",
            &row_for(
                "l_263",
                &[
                    ("company", "1"),
                    ("docid", "800"),
                    ("f_1", "7"),
                    ("f_2", "2026-05-14"),
                    ("f_4", "120000"),
                    ("f_4_c", "64"),
                    ("f_5", "20"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_263_3",
            &[
                row_for(
                    "l_263_3",
                    &[
                        ("parent", "800"),
                        ("itemid", "1"),
                        ("f_3", "500"),
                        ("f_4", "50"),
                        ("f_5", "Workshop + Entwurf"),
                        ("f_6", "18.5"),
                        ("f_7", "t"),
                        ("f_8", "2220000"),
                        ("f_8_c", "64"),
                        ("f_9", "120000"),
                        ("f_9_c", "64"),
                        ("f_11", "18.5"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_263_3",
                    &[
                        ("parent", "800"),
                        ("itemid", "2"),
                        ("f_3", "500"),
                        ("f_4", "50"),
                        ("f_5", "Interne Abstimmung"),
                        ("f_6", "1.5"),
                        ("f_7", "f"),
                        ("f_8", "180000"),
                        ("f_8_c", "64"),
                        ("f_9", "120000"),
                        ("f_9_c", "64"),
                        ("f_11", "1.5"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_260",
            &row_for(
                "l_260",
                &[
                    ("company", "1"),
                    ("docid", "900"),
                    ("f_1", "200"),
                    ("f_2", "2026-06-10"),
                    ("f_3", "EK-2026-011"),
                    ("f_7", "64"),
                    ("f_8", "450000"),
                    ("f_8_c", "64"),
                    ("f_9", "85500"),
                    ("f_9_c", "64"),
                    ("f_10", "535500"),
                    ("f_10_c", "64"),
                    ("f_18", "DW-991"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_260_12",
            &row_for(
                "l_260_12",
                &[
                    ("parent", "900"),
                    ("itemid", "1"),
                    ("numtext", "1"),
                    ("f_3", "Andrucke"),
                    ("f_4", "500"),
                    ("f_5", "1"),
                    ("f_8", "450000"),
                    ("f_8_c", "64"),
                    ("f_9", "450000"),
                    ("f_9_c", "64"),
                    ("subtotal", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_264",
            &row_for(
                "l_264",
                &[
                    ("company", "1"),
                    ("docid", "1000"),
                    ("doctype", "299"),
                    ("f_2", "2026-07-10"),
                    ("f_3", "Überweisung Nordlicht"),
                    ("f_4", "5021800"),
                    ("f_4_c", "64"),
                    ("f_10", "100"),
                    ("f_11", "BK-2026-07"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_264_9",
            &row_for(
                "l_264_9",
                &[
                    ("parent", "1000"),
                    ("itemid", "1"),
                    ("f_1", "5021800"),
                    ("f_1_c", "64"),
                    ("f_2", "701"),
                    ("deactivated", "f"),
                ],
            ),
        );

        f.ingest_at("2026-08-20 10:00:00");

        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();

        let listed = list_projects(&snap.facts, &snap.reader, Some("nordlicht"), 20);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].number.as_deref(), Some("P-2026-042"));
        assert_eq!(listed[0].offers, 1);
        assert_eq!(listed[0].invoices, 1);
        assert_eq!(listed[0].time_entries, 2);

        let anchor = resolve_project(&snap.facts, "P-2026-042").unwrap();
        assert_eq!(resolve_project(&snap.facts, "500").unwrap(), anchor);

        let dossier = project_dossier(&snap.facts, &snap.reader, anchor).unwrap();
        assert_eq!(
            dossier.status.as_ref().map(CodeValue::display).as_deref(),
            Some("9STCTJQFSQXULCMM (unlabelled)")
        );
        assert_eq!(
            dossier
                .project_responsible
                .as_ref()
                .map(|u| u.name.as_str()),
            Some("Maja Müller (MM)")
        );
        assert_eq!(dossier.steps.len(), 1);
        assert_eq!(dossier.sales_documents.len(), 2);

        // Offer due_date was 0002-11-30 (unset sentinel) -> must be None.
        let offer = &dossier.sales_documents[0];
        assert_eq!(offer.number.as_deref(), Some("AN-2026-042"));
        assert_eq!(offer.due_date, None);

        // Invoice separates document_owner (Jan Schmidt, f_24) from project_responsible (Maja Müller, f_5)
        // and excludes the subtotal row from billable_lines_sum_eur.
        let inv = &dossier.sales_documents[1];
        assert_eq!(inv.number.as_deref(), Some("RE-2026-088"));
        assert_eq!(
            inv.document_owner.as_ref().map(|u| u.name.as_str()),
            Some("Jan Schmidt (JS)")
        );
        assert_eq!(inv.billable_lines_sum_eur, "4220.00 EUR");
        assert_eq!(inv.allocated_eur, "5021.80 EUR");
        assert_eq!(inv.lines.len(), 3);

        // Reconciliation exact rational arithmetic
        assert_eq!(dossier.reconciliation.offers_count, 1);
        assert_eq!(dossier.reconciliation.offers_net_eur, "4500.00 EUR");
        assert_eq!(dossier.reconciliation.invoices_count, 1);
        assert_eq!(dossier.reconciliation.invoices_net_eur, "4220.00 EUR");
        assert_eq!(dossier.reconciliation.invoices_gross_eur, "5021.80 EUR");
        assert_eq!(dossier.reconciliation.allocated_payments_eur, "5021.80 EUR");
        assert_eq!(dossier.reconciliation.total_booked_hours, "20");
        assert_eq!(dossier.reconciliation.billable_booked_hours, "18.5");
        assert_eq!(dossier.reconciliation.booked_time_cost_eur, "2400.00 EUR");
        assert_eq!(dossier.reconciliation.external_purchase_lines_count, 1);
        assert_eq!(dossier.reconciliation.external_purchase_net_eur, "450.00 EUR");

        // Standalone document resolution works for both sales & purchase documents.
        let sales_ref = resolve_document(&snap.facts, "RE-2026-088").unwrap();
        let sales_doc = document_dossier(&snap.facts, &snap.reader, sales_ref).unwrap();
        assert!(matches!(sales_doc, DocumentDossier::Sales { .. }));
        let sales_text = format_document_dossier(&sales_doc);
        assert!(sales_text.contains("[SUBTOTAL]"));
        assert!(sales_text.contains("90b084a1"));

        let purch_ref = resolve_document(&snap.facts, "EK-2026-011").unwrap();
        let purch_doc = document_dossier(&snap.facts, &snap.reader, purch_ref).unwrap();
        assert!(matches!(purch_doc, DocumentDossier::Purchase { .. }));
        let rendered = format_project_dossier(&dossier);
        assert!(rendered.contains("PROJECT P-2026-042"));
        assert!(rendered.contains("9STCTJQFSQXULCMM (unlabelled)"));
        assert!(rendered.contains("Maja Müller (MM)"));
        assert!(rendered.contains("Jan Schmidt (JS)"));
    }

    #[test]
    fn ambiguous_project_and_document_selectors_refuse_loudly() {
        let f = DossierFixture::new();
        f.table(
            "l_259",
            &[
                row_for(
                    "l_259",
                    &[
                        ("company", "1"),
                        ("docid", "601"),
                        ("f_1", "Alpha"),
                        ("f_9", "SHARED-NO"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_259",
                    &[
                        ("company", "1"),
                        ("docid", "602"),
                        ("f_1", "Beta"),
                        ("f_9", "SHARED-NO"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_261",
            &[
                row_for(
                    "l_261",
                    &[
                        ("company", "1"),
                        ("docid", "750"),
                        ("doctype", "285"),
                        ("f_3", "DUP-DOC"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_261",
                    &[
                        ("company", "1"),
                        ("docid", "751"),
                        ("doctype", "281"),
                        ("f_3", "DUP-DOC"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.ingest_at("2026-08-20 10:00:00");
        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();

        let proj_err = resolve_project(&snap.facts, "SHARED-NO").unwrap_err();
        assert!(proj_err.to_string().contains("ambiguous"));
        assert!(proj_err.to_string().contains("601"));
        assert!(proj_err.to_string().contains("602"));

        let doc_err = resolve_document(&snap.facts, "DUP-DOC").unwrap_err();
        assert!(doc_err.to_string().contains("ambiguous"));
        assert!(doc_err.to_string().contains("750"));
        assert!(doc_err.to_string().contains("751"));
    }

    #[test]
    fn forked_snapshots_are_reported_loudly_in_dossier() {
        let f = DossierFixture::new();
        f.table(
            "l_259",
            &row_for(
                "l_259",
                &[
                    ("company", "1"),
                    ("docid", "901"),
                    ("f_1", "Original Title"),
                    ("f_9", "P-FORK"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        // Two different snapshots at the identical observation timestamp create a genuine fork.
        f.ingest_at("2026-08-20 10:00:00");
        f.table(
            "l_259",
            &row_for(
                "l_259",
                &[
                    ("company", "1"),
                    ("docid", "901"),
                    ("f_1", "Competing Title"),
                    ("f_9", "P-FORK"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.ingest_at("2026-08-20 10:00:00");

        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        let anchor = resolve_project(&snap.facts, "901").unwrap();
        let dossier = project_dossier(&snap.facts, &snap.reader, anchor).unwrap();
        assert_eq!(dossier.forked_heads, 1);
        assert_eq!(dossier.reconciliation.forked_records_in_dossier, 1);
        let text = format_project_dossier(&dossier);
        assert!(text.contains("extra forked head snapshot"));
    }

    #[test]
    fn exact_decimal_formatting_preserves_subcent_and_nonterminating_rationals() {
        assert_eq!(format_eur(Ratio::new(119_000, 1_000)), "119.00 EUR");
        assert_eq!(format_eur(Ratio::new(11_833, 1_000)), "11.833 EUR");
        assert_eq!(format_eur(Ratio::new(-250, 100)), "-2.50 EUR");
        assert_eq!(format_eur(Ratio::new(1, 3)), "1/3 EUR");
        assert_eq!(format_quantity(Ratio::new(37, 2)), "18.5");
        assert_eq!(format_quantity(Ratio::new(20, 1)), "20");
    }

    #[test]
    fn issued_sales_document_frozen_fields_survive_party_master_drift_and_optional_lines_stay_separate()
    {
        let f = DossierFixture::new();
        // Initial party master record at issue time (2024-03-01, Bremen).
        f.table(
            "l_256",
            &row_for(
                "l_256",
                &[
                    ("company", "1"),
                    ("docid", "10"),
                    ("doctype", "257"),
                    ("f_1", "Nordlicht Studio GmbH"),
                    ("f_3", "Nordlicht Studio GmbH"),
                    ("f_12", "1"),
                    ("f_14", "Alte Straße 10"),
                    ("f_15", "DE"),
                    ("f_16", "28195"),
                    ("f_17", "Bremen"),
                    ("f_44", "DE111111111"),
                    ("f_62", "K-100"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_259",
            &row_for(
                "l_259",
                &[
                    ("company", "1"),
                    ("docid", "50"),
                    ("doctype", "259"),
                    ("f_1", "Relaunch 2024"),
                    ("f_3", "10"),
                    ("f_9", "P-2024-050"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_262",
            &row_for(
                "l_262",
                &[
                    ("company", "1"),
                    ("docid", "30"),
                    ("doctype", "262"),
                    ("f_1", "Design-Tagessatz"),
                    ("f_2", "ART-DESIGN"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        // Previously issued offer AN-2024-050 (with an Optional line via f_31qyplxkljclxakpcj = t)
        // and issued invoice RE-2024-050 linked back to AN-2024-050 via f_21.
        f.table(
            "l_261",
            &[
                row_for(
                    "l_261",
                    &[
                        ("company", "1"),
                        ("docid", "800"),
                        ("doctype", "281"),
                        ("state", "8"),
                        ("doclanguage", "de"),
                        ("f_1", "10"),
                        ("f_2", "2024-02-15"),
                        ("f_3", "AN-2024-050"),
                        ("f_4", "Sehr geehrte Damen und Herren, anbei unser Angebot."),
                        ("f_5", "Wir freuen uns auf die Zusammenarbeit."),
                        ("f_7", "64"),
                        ("f_8", "1000000"),
                        ("f_8_c", "64"),
                        ("f_9", "190000"),
                        ("f_9_c", "64"),
                        ("f_10", "1190000"),
                        ("f_10_c", "64"),
                        ("f_13", "Nordlicht Studio GmbH\\nAlte Straße 10\\n28195 Bremen"),
                        ("f_28", "50"),
                        ("f_39", "19"),
                        ("f_44", "Angebot Relaunch"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_261",
                    &[
                        ("company", "1"),
                        ("docid", "801"),
                        ("doctype", "285"),
                        ("state", "8"),
                        ("doclanguage", "de"),
                        ("attachment", "t"),
                        ("attid", "701"),
                        ("attinfo", "signed_scope.pdf"),
                        ("f_1", "10"),
                        ("f_2", "2024-03-01"),
                        ("f_3", "RE-2024-050"),
                        ("f_4", "Vielen Dank für Ihren Auftrag."),
                        ("f_5", "Mit freundlichen Grüßen, DESIGN WORKS"),
                        ("f_7", "64"),
                        ("f_8", "1100000"),
                        ("f_8_c", "64"),
                        ("f_9", "197000"),
                        ("f_9_c", "64"),
                        ("f_10", "1297000"),
                        ("f_10_c", "64"),
                        ("f_13", "Nordlicht Studio GmbH\\nAlte Straße 10\\n28195 Bremen"),
                        ("f_17", "0"),
                        ("f_17_c", "64"),
                        ("f_18", "PO-2024-77"),
                        ("f_19", "Nordlicht Lager\\nHafenweg 4\\n28195 Bremen"),
                        ("f_20", "EMAIL"),
                        ("f_21", "800"),
                        ("f_23", "t"),
                        ("f_25", "2024-03-15"),
                        ("f_27", "8400"),
                        ("f_28", "50"),
                        ("f_30", "f"),
                        ("f_31", "14"),
                        ("f_32", "7"),
                        ("f_33", "2"),
                        ("f_36", "1000000"),
                        ("f_36_c", "64"),
                        ("f_37", "100000"),
                        ("f_37_c", "64"),
                        ("f_39", "19"),
                        ("f_40", "7"),
                        ("f_41", "190000"),
                        ("f_41_c", "64"),
                        ("f_42", "7000"),
                        ("f_42_c", "64"),
                        ("f_43", "Zahlbar innerhalb von 14 Tagen netto, 2% Skonto bei Zahlung in 7 Tagen."),
                        ("f_44", "Schlussrechnung Relaunch"),
                        ("f_58", "DE111111111"),
                        ("f_61tjjlcxmhhapefcj", "2024-03-08"),
                        ("f_61kqpmymujkhhqfse", "BRAND"),
                        ("f_62qfhyucullxcuxjsu", "01.02.2024 - 29.02.2024"),
                        ("f_68lxlkxqqsukqqyjj", "t"),
                        ("f_69lxlkxstjfqlklyy", "Nordlicht Buchhaltung\\nPostfach 12\\n28001 Bremen"),
                        ("f_63qyusmqfpjucquhxp", "Thank you for your order."),
                        ("f_64qyusmqhpjxpfkcjc", "Best regards, DESIGN WORKS"),
                        ("f_65qyustfqcjhtulpmt", "Payable within 14 days net."),
                        ("f_102qspfqcqtluptapkx", "XRECHNUNG"),
                        ("f_pdfmailbetreff", "Rechnung RE-2024-050"),
                        ("f_xrechnungabnummer", "AB-991"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.table(
            "l_261_12",
            &[
                // Offer line 1: firm 1,000.00 EUR
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "800"),
                        ("itemid", "1"),
                        ("deactivated", "f"),
                        ("numtext", "1"),
                        ("f_1", "0"),
                        ("f_2", "30"),
                        ("f_3", "Konzept & Design"),
                        ("f_5", "1"),
                        ("f_6", "Psch."),
                        ("f_8", "1000000"),
                        ("f_8_c", "64"),
                        ("f_9", "1000000"),
                        ("f_9_c", "64"),
                        ("f_11", "2"),
                        ("f_16", "8400"),
                        ("f_27", "50"),
                        ("f_28", "12"),
                        ("f_31qyplxkljclxakpcj", "f"),
                    ],
                ),
                // Offer line 2: OPTIONAL 500.00 EUR (must NOT enter billable_lines_sum_eur!)
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "800"),
                        ("itemid", "2"),
                        ("deactivated", "f"),
                        ("numtext", "2"),
                        ("f_1", "0"),
                        ("f_3", "Optionale Fotoproduktion"),
                        ("f_5", "1"),
                        ("f_6", "Psch."),
                        ("f_8", "500000"),
                        ("f_8_c", "64"),
                        ("f_9", "500000"),
                        ("f_9_c", "64"),
                        ("f_11", "2"),
                        ("f_31qyplxkljclxakpcj", "t"),
                    ],
                ),
                // Invoice line 1 (19% full, 1,000.00 EUR) + line 2 (7% reduced, 100.00 EUR)
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "801"),
                        ("itemid", "1"),
                        ("deactivated", "f"),
                        ("numtext", "1"),
                        ("f_1", "0"),
                        ("f_2", "30"),
                        ("f_3", "Konzept & Design"),
                        ("f_5", "1"),
                        ("f_6", "Psch."),
                        ("f_8", "1000000"),
                        ("f_8_c", "64"),
                        ("f_9", "1000000"),
                        ("f_9_c", "64"),
                        ("f_11", "2"),
                        ("f_16", "8400"),
                        ("f_27", "50"),
                        ("f_28", "12"),
                    ],
                ),
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "801"),
                        ("itemid", "2"),
                        ("deactivated", "f"),
                        ("numtext", "2"),
                        ("f_1", "0"),
                        ("f_3", "Nutzungsrechte Druck"),
                        ("f_5", "1"),
                        ("f_6", "Psch."),
                        ("f_8", "100000"),
                        ("f_8_c", "64"),
                        ("f_9", "100000"),
                        ("f_9_c", "64"),
                        ("f_11", "1"),
                        ("f_16", "8300"),
                        ("f_27", "50"),
                    ],
                ),
            ]
            .concat(),
        );
        f.ingest_at("2024-03-02 10:00:00");

        // Later (2026-08-01), the customer master record in l_256 changes legal name,
        // address (moved to Hamburg), and VAT ID — while the issued 2024 invoice stays frozen.
        f.table(
            "l_256",
            &row_for(
                "l_256",
                &[
                    ("company", "1"),
                    ("docid", "10"),
                    ("doctype", "257"),
                    ("f_1", "Nordlicht Holding GmbH"),
                    ("f_3", "Nordlicht Holding GmbH"),
                    ("f_12", "1"),
                    ("f_14", "Neue Allee 99"),
                    ("f_15", "DE"),
                    ("f_16", "20095"),
                    ("f_17", "Hamburg"),
                    ("f_44", "DE999999999"),
                    ("f_62", "K-100"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.ingest_at("2026-08-01 10:00:00");

        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();

        // 1. Issued invoice RE-2024-050 reconstructs its frozen 2024 Bremen address & VAT ID
        //    and explicitly flags master-record drift against current l_256 (Hamburg / DE999999999).
        let inv_ref = resolve_document(&snap.facts, "RE-2024-050").unwrap();
        let inv_dossier = document_dossier(&snap.facts, &snap.reader, inv_ref).unwrap();
        let DocumentDossier::Sales { document: inv, .. } = &inv_dossier else {
            panic!("expected sales document");
        };
        assert_eq!(inv.customer.as_ref().map(|c| c.name.as_str()), Some("Nordlicht Holding GmbH"));
        assert_eq!(
            inv.frozen_address.as_deref(),
            Some("Nordlicht Studio GmbH\nAlte Straße 10\n28195 Bremen")
        );
        assert_eq!(
            inv.frozen_delivery_address.as_deref(),
            Some("Nordlicht Lager\nHafenweg 4\n28195 Bremen")
        );
        assert!(inv.alternate_billing_address_flag);
        assert_eq!(
            inv.frozen_alternate_billing_address.as_deref(),
            Some("Nordlicht Buchhaltung\nPostfach 12\n28001 Bremen")
        );
        assert_eq!(inv.frozen_vat_id.as_deref(), Some("DE111111111"));
        assert_eq!(inv.service_period.as_deref(), Some("01.02.2024 - 29.02.2024"));
        assert_eq!(inv.related_document_number.as_deref(), Some("AN-2024-050"));
        assert_eq!(inv.preface.as_deref(), Some("Vielen Dank für Ihren Auftrag."));
        assert_eq!(inv.closing.as_deref(), Some("Mit freundlichen Grüßen, DESIGN WORKS"));
        assert_eq!(inv.preface_en.as_deref(), Some("Thank you for your order."));
        assert_eq!(inv.payment_terms_days.as_deref(), Some("14"));
        assert_eq!(inv.discount_1_days.as_deref(), Some("7"));
        assert_eq!(inv.discount_1_rate_pct.as_deref(), Some("2%"));
        assert_eq!(inv.discount_1_due.as_deref(), Some("2024-03-08"));
        assert_eq!(inv.net_full_eur.as_deref(), Some("1000.00 EUR"));
        assert_eq!(inv.net_reduced_eur.as_deref(), Some("100.00 EUR"));
        assert_eq!(inv.tax_full_eur.as_deref(), Some("190.00 EUR"));
        assert_eq!(inv.tax_reduced_eur.as_deref(), Some("7.00 EUR"));
        assert_eq!(inv.billable_lines_sum_eur, "1100.00 EUR");
        assert_eq!(inv.e_invoice_order_number.as_deref(), Some("AB-991"));
        assert_eq!(inv.pdf_mail_subject.as_deref(), Some("Rechnung RE-2024-050"));
        assert_eq!(inv.debit_account, Some(8400));
        assert_eq!(inv.language.as_deref(), Some("de"));

        // Line links preserved.
        assert!(inv.lines[0].article_anchor.is_some());
        assert!(inv.lines[0].project_anchor.is_some());
        assert_eq!(inv.lines[0].step_record, Some(12));
        assert_eq!(inv.lines[0].credit_account, Some(8400));

        // Party drift surfaced explicitly for both VAT ID and address.
        assert_eq!(inv.party_drift.len(), 2, "drift={:?}", inv.party_drift);
        assert!(inv.party_drift[0].contains("DE111111111"));
        assert!(inv.party_drift[0].contains("DE999999999"));
        assert!(inv.party_drift[1].contains("Neue Allee 99"));
        assert!(inv.party_drift[1].contains("Hamburg"));

        // External attachment metadata stays strictly non-bytes.
        let att = inv.external_attachment.as_ref().expect("attachment metadata");
        assert!(att.has_attachment);
        assert_eq!(att.attachment_group_id, Some(701));
        assert_eq!(att.attachment_info.as_deref(), Some("signed_scope.pdf"));
        assert!(!att.bytes_recovered);

        let rendered_inv = format_document_dossier(&inv_dossier);
        assert!(rendered_inv.contains("PARTY DRIFT:"));
        assert!(rendered_inv.contains("bytes NOT recovered"));
        assert!(rendered_inv.contains("AN-2024-050"));
        assert!(rendered_inv.contains("PREFACE (l_261.f_4):"));
        assert!(rendered_inv.contains("Vielen Dank für Ihren Auftrag."));
        assert!(rendered_inv.contains("CLOSING (l_261.f_5):"));
        assert!(rendered_inv.contains("e_invoice: format=XRECHNUNG"));

        // 2. Offer AN-2024-050 excludes its Optional line from billable_lines_sum_eur
        //    and reports it separately in optional_lines_sum_eur.
        let offer_ref = resolve_document(&snap.facts, "AN-2024-050").unwrap();
        let offer_dossier = document_dossier(&snap.facts, &snap.reader, offer_ref).unwrap();
        let DocumentDossier::Sales { document: offer, .. } = &offer_dossier else {
            panic!("expected offer");
        };
        assert_eq!(offer.billable_lines_sum_eur, "1000.00 EUR");
        assert_eq!(offer.optional_lines_sum_eur, "500.00 EUR");
        assert!(!offer.lines[0].optional);
        assert!(offer.lines[1].optional);
        let rendered_offer = format_document_dossier(&offer_dossier);
        assert!(rendered_offer.contains("[OPTIONAL]"));
    }

    #[test]
    fn purchase_scan_references_stay_distinct_from_recoverable_attachment_bytes() {
        let f = DossierFixture::new();
        f.table(
            "l_256",
            &row_for(
                "l_256",
                &[
                    ("company", "1"),
                    ("docid", "20"),
                    ("doctype", "257"),
                    ("f_1", "Druckerei Elbe GmbH"),
                    ("f_3", "Druckerei Elbe GmbH"),
                    ("f_12", "2"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_260",
            &row_for(
                "l_260",
                &[
                    ("company", "1"),
                    ("docid", "900"),
                    ("doctype", "275"),
                    ("doclanguage", "de"),
                    ("attachment", "t"),
                    ("attid", "802"),
                    ("attinfo", "supplier_invoice.pdf"),
                    ("f_1", "20"),
                    ("f_2", "2026-06-10"),
                    ("f_3", "EK-2026-900"),
                    ("f_4", "Eingangsrechnung Druckauflage"),
                    ("f_7", "64"),
                    ("f_8", "450000"),
                    ("f_8_c", "64"),
                    ("f_9", "85500"),
                    ("f_9_c", "64"),
                    ("f_10", "535500"),
                    ("f_10_c", "64"),
                    ("f_18", "ELBE-4412"),
                    ("f_39", "91001"),
                    ("f_40", "91002"),
                    ("f_41", "0"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.ingest_at("2026-08-20 10:00:00");

        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        let doc_ref = resolve_document(&snap.facts, "EK-2026-900").unwrap();
        let dossier = document_dossier(&snap.facts, &snap.reader, doc_ref).unwrap();
        let DocumentDossier::Purchase { document: doc, .. } = &dossier else {
            panic!("expected purchase document");
        };
        assert_eq!(doc.scan_refs.len(), 2, "zero pict_id must be omitted");
        assert_eq!(doc.scan_refs[0].slot, 1);
        assert_eq!(doc.scan_refs[0].source_column, "l_260.f_39");
        assert_eq!(doc.scan_refs[0].pict_id, 91001);
        assert!(!doc.scan_refs[0].bytes_recovered);
        assert_eq!(doc.scan_refs[1].slot, 2);
        assert_eq!(doc.scan_refs[1].source_column, "l_260.f_40");
        assert_eq!(doc.scan_refs[1].pict_id, 91002);
        assert!(!doc.scan_refs[1].bytes_recovered);

        let att = doc.external_attachment.as_ref().expect("attachment metadata");
        assert!(att.has_attachment);
        assert_eq!(att.attachment_group_id, Some(802));
        assert_eq!(att.attachment_info.as_deref(), Some("supplier_invoice.pdf"));
        assert!(!att.bytes_recovered);

        let rendered = format_document_dossier(&dossier);
        assert!(rendered.contains("external_scan_refs"));
        assert!(rendered.contains("scan_1=91001 (l_260.f_39)"));
        assert!(rendered.contains("bytes NOT recovered"));
        let json = serde_json::to_string(&dossier).unwrap();
        assert!(json.contains("\"bytes_recovered\":false"));
    }

    #[test]
    fn optional_flagged_text_and_subtotal_positions_never_enter_optional_sum_and_known_zero_vat_buckets_stay_distinct()
    {
        let f = DossierFixture::new();
        // Rich 72-column sales document with explicit 0.00 EUR reduced/free VAT buckets
        // and non-billable position kinds (20 text-only, 30 subtotal) carrying Optional=true
        // while subtotal=false.
        f.table(
            "l_261",
            &row_for(
                "l_261",
                &[
                    ("company", "1"),
                    ("docid", "910"),
                    ("doctype", "281"),
                    ("f_3", "AN-2024-910"),
                    ("f_7", "64"),
                    ("f_8", "1000000"),
                    ("f_8_c", "64"),
                    ("f_9", "190000"),
                    ("f_9_c", "64"),
                    ("f_10", "1190000"),
                    ("f_10_c", "64"),
                    ("f_36", "1000000"),
                    ("f_36_c", "64"),
                    ("f_37", "0"),
                    ("f_37_c", "64"),
                    ("f_38", "0"),
                    ("f_38_c", "64"),
                    ("f_41", "190000"),
                    ("f_41_c", "64"),
                    ("f_42", "0"),
                    ("f_42_c", "64"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_261_12",
            &[
                // Line 1: ordinary billable line (1,000.00 EUR)
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "910"),
                        ("itemid", "1"),
                        ("deactivated", "f"),
                        ("subtotal", "f"),
                        ("numtext", "1"),
                        ("f_1", "0"),
                        ("f_3", "Konzept"),
                        ("f_5", "1"),
                        ("f_8", "1000000"),
                        ("f_8_c", "64"),
                        ("f_9", "1000000"),
                        ("f_9_c", "64"),
                        ("f_31qyplxkljclxakpcj", "f"),
                    ],
                ),
                // Line 2: genuine optional line (500.00 EUR)
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "910"),
                        ("itemid", "2"),
                        ("deactivated", "f"),
                        ("subtotal", "f"),
                        ("numtext", "2"),
                        ("f_1", "0"),
                        ("f_3", "Optionale Erweiterung"),
                        ("f_5", "1"),
                        ("f_8", "500000"),
                        ("f_8_c", "64"),
                        ("f_9", "500000"),
                        ("f_9_c", "64"),
                        ("f_31qyplxkljclxakpcj", "t"),
                    ],
                ),
                // Line 3: text-only position (kind 20) with Optional=true, subtotal=false, non-zero total
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "910"),
                        ("itemid", "3"),
                        ("deactivated", "f"),
                        ("subtotal", "f"),
                        ("numtext", "3"),
                        ("f_1", "20"),
                        ("f_3", "Hinweiszeile"),
                        ("f_9", "250000"),
                        ("f_9_c", "64"),
                        ("f_31qyplxkljclxakpcj", "t"),
                    ],
                ),
                // Line 4: subtotal position (kind 30) with Optional=true, subtotal=false, non-zero total
                row_for(
                    "l_261_12",
                    &[
                        ("parent", "910"),
                        ("itemid", "4"),
                        ("deactivated", "f"),
                        ("subtotal", "f"),
                        ("numtext", "4"),
                        ("f_1", "30"),
                        ("f_3", "Zwischensumme"),
                        ("f_9", "1000000"),
                        ("f_9_c", "64"),
                        ("f_31qyplxkljclxakpcj", "t"),
                    ],
                ),
            ]
            .concat(),
        );
        f.ingest_at("2024-06-01 10:00:00");

        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        let doc_ref = resolve_document(&snap.facts, "AN-2024-910").unwrap();
        let dossier = document_dossier(&snap.facts, &snap.reader, doc_ref).unwrap();
        let DocumentDossier::Sales { document: doc, .. } = &dossier else {
            panic!("expected sales document");
        };

        assert_eq!(doc.billable_lines_sum_eur, "1000.00 EUR");
        assert_eq!(
            doc.optional_lines_sum_eur, "500.00 EUR",
            "optional-flagged kind 20/30 lines must never enter optional_lines_sum_eur"
        );
        assert!(!doc.lines[0].optional);
        assert!(doc.lines[1].optional);
        assert!(!doc.lines[2].optional);
        assert!(!doc.lines[3].optional);

        // Recorded zero VAT buckets stay known 0.00 EUR, distinct from unavailable None.
        assert_eq!(doc.net_full_eur.as_deref(), Some("1000.00 EUR"));
        assert_eq!(doc.net_reduced_eur.as_deref(), Some("0.00 EUR"));
        assert_eq!(doc.net_free_eur.as_deref(), Some("0.00 EUR"));
        assert_eq!(doc.tax_full_eur.as_deref(), Some("190.00 EUR"));
        assert_eq!(doc.tax_reduced_eur.as_deref(), Some("0.00 EUR"));

        let rendered = format_document_dossier(&dossier);
        assert!(rendered.contains("Hinweiszeile"));
        assert!(rendered.contains("[NON-BILLABLE]"));
        assert!(rendered.contains("[OPTIONAL]"));
        assert!(rendered.contains("net_red=0.00 EUR"));
        assert!(rendered.contains("net_free=0.00 EUR"));

        // Companion 29-column legacy V1 capture lacks f_36..38,41..42 -> dossier must
        // report them as None (unavailable), cleanly distinct from known 0.00 EUR above.
        let f_v1 = DossierFixture::new();
        let v1_row: Vec<&str> = crate::revolver::L_261_COLUMNS_V1
            .iter()
            .map(|c| match *c {
                "docid" => "911",
                "company" => "1",
                "doctype" => "285",
                "f_3" => "RE-2023-911",
                "f_7" => "64",
                "f_8" => "1000000",
                "f_8_c" => "64",
                "f_9" => "190000",
                "f_9_c" => "64",
                "f_10" => "1190000",
                "f_10_c" => "64",
                "trashed" => "f",
                "deactivated" => "f",
                _ => "\\N",
            })
            .collect();
        f_v1.table("l_261", &format!("{}\n", v1_row.join("\t")));
        f_v1.ingest_at("2023-12-01 10:00:00");
        let snap_v1 = read_snapshot(&f_v1.pile, Some(&f_v1.key), f_v1.collection).unwrap();
        let v1_ref = resolve_document(&snap_v1.facts, "RE-2023-911").unwrap();
        let v1_dossier = document_dossier(&snap_v1.facts, &snap_v1.reader, v1_ref).unwrap();
        let DocumentDossier::Sales { document: v1_doc, .. } = &v1_dossier else {
            panic!("expected sales document");
        };
        assert_eq!(v1_doc.net_total_eur.as_deref(), Some("1000.00 EUR"));
        assert_eq!(v1_doc.net_full_eur, None);
        assert_eq!(v1_doc.net_reduced_eur, None);
        assert_eq!(v1_doc.net_free_eur, None);
        assert_eq!(v1_doc.tax_full_eur, None);
        assert_eq!(v1_doc.tax_reduced_eur, None);
    }

    #[test]
    fn narrow_v1_replay_over_forked_rich_heads_preserves_fork_and_never_mixes_pairings() {
        let f = DossierFixture::new();

        // 1. Two competing equal-time rich 72-column heads at 2024-02-01:
        //    Head 1: (address "Alpha Str 1, Bremen", vat_id "DE-ZZZ")
        //    Head 2: (address "Beta Str 2, Hamburg", vat_id "DE-YYY")
        f.table(
            "l_261",
            &row_for(
                "l_261",
                &[
                    ("company", "1"),
                    ("docid", "920"),
                    ("doctype", "285"),
                    ("f_3", "RE-2024-920"),
                    ("f_7", "64"),
                    ("f_8", "100000"),
                    ("f_8_c", "64"),
                    ("f_9", "19000"),
                    ("f_9_c", "64"),
                    ("f_10", "119000"),
                    ("f_10_c", "64"),
                    ("f_13", "Alpha Str 1, Bremen"),
                    ("f_17", "119000"),
                    ("f_17_c", "64"),
                    ("f_58", "DE-ZZZ"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.ingest_at("2024-02-01 10:00:00");

        f.table(
            "l_261",
            &row_for(
                "l_261",
                &[
                    ("company", "1"),
                    ("docid", "920"),
                    ("doctype", "285"),
                    ("f_3", "RE-2024-920"),
                    ("f_7", "64"),
                    ("f_8", "100000"),
                    ("f_8_c", "64"),
                    ("f_9", "19000"),
                    ("f_9_c", "64"),
                    ("f_10", "119000"),
                    ("f_10_c", "64"),
                    ("f_13", "Beta Str 2, Hamburg"),
                    ("f_17", "119000"),
                    ("f_17_c", "64"),
                    ("f_58", "DE-YYY"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.ingest_at("2024-02-01 10:00:00");

        let assert_intact_fork = |f: &DossierFixture, expected_outstanding: Option<&str>| {
            let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
            let doc_ref = resolve_document(&snap.facts, "RE-2024-920").unwrap();
            let DocumentAnchor::Sales(doc_anchor) = doc_ref else {
                panic!("expected sales anchor");
            };
            let head_map = heads(&snap.facts);
            let current = head_map.get(&doc_anchor).expect("heads");
            assert_eq!(current.len(), 2, "fork must stay visible (2 heads)");

            // Verify every individual head snapshot carries ONLY an authentic source pairing
            // — never the chimera ("Alpha Str 1, Bremen", "DE-YYY") or ("Beta Str 2, Hamburg", "DE-ZZZ").
            let mut pairings: Vec<(Option<String>, Option<String>)> = current
                .iter()
                .map(|&h| {
                    (
                        one_text(&snap.facts, &snap.reader, h, &sales::address),
                        one_text(&snap.facts, &snap.reader, h, &sales::vat_id),
                    )
                })
                .collect();
            pairings.sort();
            assert_eq!(
                pairings,
                vec![
                    (Some("Alpha Str 1, Bremen".to_owned()), Some("DE-ZZZ".to_owned())),
                    (Some("Beta Str 2, Hamburg".to_owned()), Some("DE-YYY".to_owned())),
                ],
                "every head must keep its original (address, vat_id) pairing intact"
            );

            let dossier = document_dossier(&snap.facts, &snap.reader, doc_ref).unwrap();
            let DocumentDossier::Sales { document: doc, .. } = &dossier else {
                panic!("expected sales dossier");
            };
            assert_eq!(doc.forked_heads, 1, "dossier must report the fork loudly");
            assert_eq!(doc.outstanding_eur.as_deref(), expected_outstanding);
            let shown = (doc.frozen_address.as_deref(), doc.frozen_vat_id.as_deref());
            assert!(
                shown == (Some("Alpha Str 1, Bremen"), Some("DE-ZZZ"))
                    || shown == (Some("Beta Str 2, Hamburg"), Some("DE-YYY")),
                "dossier mixed attributes across forked heads: {shown:?}"
            );
            let rendered = format_document_dossier(&dossier);
            assert!(rendered.contains("extra forked head snapshot"));
        };

        assert_intact_fork(&f, Some("119.00 EUR"));

        // 2. Later narrow 29-column V1 capture with UNCHANGED V1 fields -> zero new
        //    snapshots, fork & intact pairings preserved.
        let v1_row = |outstanding: &str| -> String {
            let cols: Vec<&str> = crate::revolver::L_261_COLUMNS_V1
                .iter()
                .map(|c| match *c {
                    "docid" => "920",
                    "company" => "1",
                    "doctype" => "285",
                    "f_3" => "RE-2024-920",
                    "f_7" => "64",
                    "f_8" => "100000",
                    "f_8_c" => "64",
                    "f_9" => "19000",
                    "f_9_c" => "64",
                    "f_10" => "119000",
                    "f_10_c" => "64",
                    "f_17" => outstanding,
                    "f_17_c" => "64",
                    "trashed" => "f",
                    "deactivated" => "f",
                    _ => "\\N",
                })
                .collect();
            format!("{}\n", cols.join("\t"))
        };
        f.table("l_261", &v1_row("119000"));
        let report_same = ingest(
            &f.pile,
            Some(&f.key),
            f.collection,
            &Source::Files {
                directory: f.snapshot_dir.clone(),
            },
            &Options {
                batch: 1,
                observed: parse_timestamp("2024-03-01 10:00:00").unwrap(),
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(report_same.changed(), 0);
        assert_intact_fork(&f, Some("119.00 EUR"));

        // 3. Later narrow 29-column V1 capture where a V1-observed field (f_17) changes
        //    to 0 -> emits two parallel successor snapshots at 2024-04-01, updating f_17
        //    while keeping BOTH intact pairings and forked_heads == 1!
        f.table("l_261", &v1_row("0"));
        let report_updated = ingest(
            &f.pile,
            Some(&f.key),
            f.collection,
            &Source::Files {
                directory: f.snapshot_dir.clone(),
            },
            &Options {
                batch: 1,
                observed: parse_timestamp("2024-04-01 10:00:00").unwrap(),
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(report_updated.changed(), 1);
        assert_intact_fork(&f, Some("0.00 EUR"));

        // 4. SQL NULL on f_17 clears outstanding to None while preserving both pairings.
        f.table("l_261", &v1_row("\\N"));
        let report_null = ingest(
            &f.pile,
            Some(&f.key),
            f.collection,
            &Source::Files {
                directory: f.snapshot_dir.clone(),
            },
            &Options {
                batch: 1,
                observed: parse_timestamp("2024-05-01 10:00:00").unwrap(),
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(report_null.changed(), 1);
        assert_intact_fork(&f, None);
    }

    #[test]
    fn dossier_reads_booking_quantity_when_duration_is_zero() {
        let f = DossierFixture::new();
        f.table(
            "userlist",
            &row_for(
                "userlist",
                &[
                    ("userid", "7"),
                    ("name", "m.mueller"),
                    ("initials", "MM"),
                    ("first_name", "Maja"),
                    ("last_name", "Müller"),
                ],
            ),
        );
        f.table(
            "l_256",
            &row_for(
                "l_256",
                &[
                    ("company", "1"),
                    ("docid", "100"),
                    ("doctype", "257"),
                    ("f_1", "Nordlicht GmbH"),
                    ("f_3", "Nordlicht GmbH"),
                    ("f_62", "K-100"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_259",
            &row_for(
                "l_259",
                &[
                    ("company", "1"),
                    ("docid", "500"),
                    ("f_1", "Real-shape hours project"),
                    ("f_3", "100"),
                    ("f_9", "P-500"),
                    ("f_12", "2026-06-01"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_262",
            &row_for(
                "l_262",
                &[
                    ("company", "1"),
                    ("docid", "50"),
                    ("f_1", "Design"),
                    ("f_2", "DES"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        f.table(
            "l_263",
            &row_for(
                "l_263",
                &[
                    ("company", "1"),
                    ("docid", "800"),
                    ("f_1", "7"),
                    ("f_2", "2026-06-05"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            ),
        );
        // Real Revolver l_263_3 rows store booked hours in f_6 (Menge) while f_11
        // (Dauer Eingabe) is 0 on 97% of production rows.
        f.table(
            "l_263_3",
            &[
                row_for(
                    "l_263_3",
                    &[
                        ("parent", "800"),
                        ("itemid", "1"),
                        ("f_3", "500"),
                        ("f_4", "50"),
                        ("f_5", "Konzept"),
                        ("f_6", "18.5"),
                        ("f_7", "t"),
                        ("f_8", "2220000"),
                        ("f_8_c", "64"),
                        ("f_11", "0"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_263_3",
                    &[
                        ("parent", "800"),
                        ("itemid", "2"),
                        ("f_3", "500"),
                        ("f_4", "50"),
                        ("f_5", "Intern"),
                        ("f_6", "1.5"),
                        ("f_7", "f"),
                        ("f_8", "180000"),
                        ("f_8_c", "64"),
                        ("f_11", "0"),
                        ("deactivated", "f"),
                    ],
                ),
            ]
            .concat(),
        );
        f.ingest_at("2026-08-20 10:00:00");

        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        let anchor = resolve_project(&snap.facts, "500").unwrap();
        let dossier = project_dossier(&snap.facts, &snap.reader, anchor).unwrap();
        assert_eq!(dossier.reconciliation.bookings_count, 2);
        assert_eq!(
            dossier.reconciliation.total_booked_hours, "20",
            "f_11 = 0 must not shadow booked hours in f_6 (booking::quantity)"
        );
        assert_eq!(
            dossier.reconciliation.billable_booked_hours, "18.5",
            "billable booked hours must come from f_6 when f_11 is 0"
        );
        assert_eq!(dossier.time_by_employee.len(), 1);
        assert_eq!(dossier.time_by_employee[0].total_hours, "20");
        assert_eq!(dossier.time_by_employee[0].billable_hours, "18.5");
    }
}
