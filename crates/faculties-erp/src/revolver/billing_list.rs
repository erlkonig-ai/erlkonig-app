//! Read-only billing lists over an ingested Revolver collection.
//!
//! The lists describe evidence recorded in Revolver, never what it implies.
//! The meaning of the customer-added project status codes in `l_259.f_4` is
//! not recoverable, so the raw code is shown and never interpreted.
//!
//! 1. *Past due with a balance recorded*: sales invoices (`l_261` doctype
//!    285) with a positive `f_17` "Offener Betrag" and a set `f_25` due date
//!    before the day. Payment is unverified: the payment allocations
//!    (`l_264_9.f_2`/`f_1`) are compared with `f_17`, and that comparison is
//!    from the same source, so agreement does not establish that the invoice
//!    is unpaid.
//! 2. *Offer with no invoice recorded*: projects with an offer (doctype 281,
//!    or a 338 cost estimate shown with its own label) on `f_28` and no
//!    invoice on the project. An order confirmation (283), a draft invoice
//!    (337) or a credit note (286) is shown on the row as a signal.
//! 3. *Work recorded, no invoice recorded*: a billable booking with non-zero
//!    hours (`l_263_3.f_7`/`f_6`, dated by its parent `l_263.f_2`) or a
//!    delivery date (`l_259.f_6`) before the day, and no invoice on the
//!    project. Non-billable or zero-hour bookings are counted beside it.
//! 4. *Summe Verkauf above invoiced net*: at least one invoice, and a set
//!    `f_23` "Summe Verkauf" greater than the invoices' net minus credit notes.
//!
//! *As-of.* The lists read one source snapshot: documents, balances,
//! allocations and project states are as recorded when the source was
//! observed (reported as `source_observed_*`), whatever their own date.
//! `--as-of` is compared only with due dates, booking dates and delivery
//! dates (strictly before the day).
//!
//! *Forks and unknowns.* Every head snapshot of a record is one observation,
//! and its values are only read together. A row is *definite* when every
//! record that decides it has exactly one live head with one value per
//! deciding field; otherwise the row is listed separately as forked or
//! unknown, with each observation shown, and is never added to a total. An
//! absent amount is unknown, not zero (the importer preserves recorded `0.00 EUR`
//! separately from SQL NULL for sales totals and payment allocations); a past-due
//! invoice with an absent `f_17` is listed under `past_due_forked_or_unknown`,
//! while a recorded `0.00 EUR` is treated as no positive balance recorded.
//!
//! *Recorded decisions (private scratch inspection).* Any attributed billing-lead
//! decisions in the same collection are attached per row without hiding leads or
//! emitting a management-facing "Agreed" status label.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{bail, Result};
use hifitime::Epoch;
use num_rational::Ratio;
use serde::Serialize;
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;

use super::decisions::{decisions_for_space, DecisionsReport, LeadDecision, LeadKind};
use super::dossier::format_eur;
use super::schema::{
    allocation, booking, code, party, project, record, revolver, sales, time, user,
    KIND_PAYMENT_ALLOCATION, KIND_PROJECT, KIND_SALES_DOCUMENT, KIND_TIME_LINE, KIND_USER,
};
use super::{heads, read_text, TextHandle};

const DOCTYPE_OFFER: &str = "281";
const DOCTYPE_ORDER_CONFIRMATION: &str = "283";
const DOCTYPE_INVOICE: &str = "285";
const DOCTYPE_CREDIT_NOTE: &str = "286";
const DOCTYPE_DRAFT_INVOICE: &str = "337QKSHEYMXEQUSSPAP";
const DOCTYPE_COST_ESTIMATE: &str = "338QLUXSTJMFYSMLQQP";
const UNASSIGNED: &str = "unassigned";

/// What `--as-of` is compared with, stated in every output.
pub const AS_OF_SCOPE: &str = "--as-of is compared only with due dates, booking dates and \
delivery dates (strictly before the day); documents, balances, allocations and project \
states are as recorded when the source was observed, whatever their own date";

type Euros = Ratio<i128>;

fn kind_label(doctype: &str) -> String {
    let label = match doctype {
        DOCTYPE_OFFER => "offer (Angebot)",
        DOCTYPE_ORDER_CONFIRMATION => "order confirmation (Auftragsbestätigung)",
        "284" => "delivery note (Lieferschein)",
        DOCTYPE_INVOICE => "invoice (Rechnung)",
        DOCTYPE_CREDIT_NOTE => "credit note (Gutschrift)",
        DOCTYPE_DRAFT_INVOICE => "draft invoice (Rechnungsentwurf)",
        DOCTYPE_COST_ESTIMATE => "cost estimate (Kostenvoranschlag)",
        _ => return format!("doctype {doctype}"),
    };
    label.to_owned()
}

fn offer_like(doctype: &str) -> bool {
    doctype == DOCTYPE_OFFER || doctype == DOCTYPE_COST_ESTIMATE
}

fn invoice_family(doctype: &str) -> bool {
    doctype == DOCTYPE_INVOICE || doctype == DOCTYPE_CREDIT_NOTE
}

/// A project as it appears on a billing row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProjectRef {
    pub anchor: String,
    pub docid: Option<i128>,
    pub number: Vec<String>,
    pub name: Vec<String>,
    pub customer: Vec<String>,
    /// Raw `l_259.f_4` codes. Their meanings are not known; never labelled.
    pub status_raw: Vec<String>,
    /// Head snapshots beyond the first; values above are joined over all heads.
    pub forked_heads: usize,
}

/// One head snapshot of a sales document: values read together.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DocObservation {
    pub snapshot: String,
    /// Trashed or deactivated in this observation.
    pub trashed: bool,
    pub kind: Vec<String>,
    pub number: Vec<String>,
    pub date: Vec<String>,
    pub due_date: Vec<String>,
    pub gross_eur: Vec<String>,
    pub net_eur: Vec<String>,
    /// `l_261.f_17` Offener Betrag; empty = no positive balance recorded.
    pub outstanding_eur: Vec<String>,
    /// Project numbers (or anchors) named by `f_28` in this observation.
    pub projects: Vec<String>,
    pub customer: Vec<String>,
    pub document_owner: Vec<String>,
}

/// A sales document with each of its head observations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DocumentSignal {
    pub anchor: String,
    pub docid: Option<i128>,
    pub observations: Vec<DocObservation>,
}

/// One head observation of a payment allocation: destination and amount together.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AllocationObservation {
    pub trashed: bool,
    pub destinations: Vec<String>,
    pub amount_eur: Vec<String>,
}

/// A payment allocation that is not a single unambiguous amount to one document.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UncertainAllocation {
    pub allocation: String,
    /// The parent payment has several heads, or some are trashed.
    pub payment_forked: bool,
    pub observations: Vec<AllocationObservation>,
}

/// Recorded per-author billing-lead decisions and any conflict for one `(subject, kind)` lead.
///
/// Preserves per-subject attribution and disagreement without synthesizing an `Agreed` status
/// or pooling distinct subjects (such as a project and its sibling offers).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SubjectDecisions {
    pub subject: String,
    pub subject_label: String,
    pub kind: LeadKind,
    pub recorded_decisions: Vec<LeadDecision>,
    pub decision_disagreement: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PastDueRow {
    pub invoice: DocumentSignal,
    /// The single recorded `f_17`, on definite rows.
    pub outstanding_eur: Option<String>,
    pub due_date: Option<String>,
    /// Sum of the unambiguous live `l_264_9.f_1` allocations to this invoice.
    pub allocated_eur: String,
    pub allocations: usize,
    /// Allocations naming this invoice whose destination or amount is not single.
    pub uncertain_allocations: Vec<UncertainAllocation>,
    /// Single gross minus the unambiguous allocations, when comparable.
    pub gross_minus_allocated_eur: Option<String>,
    /// "agrees", "differs", or "not comparable: <why>". Both sides are Revolver
    /// records, so agreement does not establish that the invoice is unpaid.
    pub allocation_check: String,
    pub projects: Vec<ProjectRef>,
    pub chaser: String,
    /// Why the row is not definite; empty on definite rows.
    pub uncertain: Vec<String>,
    /// Recorded per-author billing-lead decisions per `(subject, kind)` for private scratch inspection (no Agreed label).
    pub decision_subjects: Vec<SubjectDecisions>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OfferRow {
    pub project: ProjectRef,
    pub offers: Vec<DocumentSignal>,
    /// `l_259.f_9` values (project number; shown, not a criterion).
    pub project_f9: Vec<String>,
    /// `l_259.f_12` values (project date; shown, not a criterion).
    pub project_f12: Vec<String>,
    /// Other documents on the project, each as a recorded signal.
    pub signals: Vec<String>,
    pub offered_gross_eur: Option<String>,
    pub document_owner: Vec<String>,
    pub chaser: String,
    pub uncertain: Vec<String>,
    /// Recorded per-author billing-lead decisions per `(subject, kind)` — kept distinct for the project and each offer.
    pub decision_subjects: Vec<SubjectDecisions>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkRow {
    pub project: ProjectRef,
    /// Billable bookings with non-zero hours, dated before the day.
    pub billable_bookings_before_as_of: usize,
    pub last_booking_date: Option<String>,
    /// Non-billable or zero-hour bookings dated before the day.
    pub other_bookings_before_as_of: usize,
    /// Bookings whose record is forked or has several values.
    pub uncertain_bookings: usize,
    pub delivery_date: Vec<String>,
    /// `l_259.f_23` Summe Verkauf.
    pub sales_total_eur: Vec<String>,
    pub invoices: usize,
    pub credit_notes: usize,
    /// Invoices or credit notes on this project that are forked or have ambiguous doctype/project.
    pub uncertain_invoices: usize,
    /// Invoices minus credit notes; absent when any amount is unknown or any invoice is forked.
    pub invoiced_gross_eur: Option<String>,
    pub invoiced_net_eur: Option<String>,
    /// Summe Verkauf minus invoiced net, on definite rows with a single f_23.
    pub remaining_eur: Option<String>,
    pub signals: Vec<String>,
    pub document_owner: Vec<String>,
    pub chaser: String,
    pub uncertain: Vec<String>,
    /// Recorded per-author billing-lead decisions per `(subject, kind)` for private scratch inspection (no Agreed label).
    pub decision_subjects: Vec<SubjectDecisions>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ListTotal {
    /// Definite rows.
    pub rows: usize,
    pub total_eur: String,
    /// Definite rows without a single known amount, left out of the total.
    pub rows_outside_total: usize,
    /// Forked or unknown rows, listed separately and never totalled.
    pub forked_or_unknown_rows: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BillingLists {
    pub as_of: String,
    pub as_of_scope: String,
    /// Observation stamps of the head snapshots read (earliest, latest).
    pub source_observed_earliest: Option<String>,
    pub source_observed_latest: Option<String>,
    pub past_due_total: ListTotal,
    pub offer_total: ListTotal,
    pub work_total: ListTotal,
    pub above_net_total: ListTotal,
    pub past_due_with_balance: Vec<PastDueRow>,
    pub past_due_forked_or_unknown: Vec<PastDueRow>,
    pub offer_without_invoice: Vec<OfferRow>,
    pub offer_forked_or_unknown: Vec<OfferRow>,
    pub work_without_invoice: Vec<WorkRow>,
    pub work_forked_or_unknown: Vec<WorkRow>,
    pub sales_total_above_invoiced_net: Vec<WorkRow>,
    pub above_net_forked_or_unknown: Vec<WorkRow>,
    /// Diagnostics emitted while reading billing-lead decision records.
    pub decision_diagnostics: Vec<String>,
}

/// Validate an `--as-of` day as a real calendar `YYYY-MM-DD`.
pub fn parse_as_of(day: &str) -> Result<String> {
    let day = day.trim();
    let bytes = day.as_bytes();
    let shape = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    if !shape {
        bail!("--as-of {day:?} is not YYYY-MM-DD");
    }
    let year: u32 = day[0..4].parse()?;
    let month: u32 = day[5..7].parse()?;
    let dom: u32 = day[8..10].parse()?;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => bail!("--as-of {day:?} is not a calendar day"),
    };
    if !(1..=days).contains(&dom) {
        bail!("--as-of {day:?} is not a calendar day");
    }
    Ok(day.to_owned())
}

fn hex(id: Id) -> String {
    format!("{id:X}")
}

fn zero() -> Euros {
    Ratio::from_integer(0)
}

// ---- multi-valued readers over a set of snapshots ----

fn texts(
    space: &TribleSet,
    reader: &impl BlobStoreGet,
    snaps: &[Id],
    attr: &Attribute<inlineencodings::Handle<blobencodings::UTF8String>>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for &s in snaps {
        for (h,) in find!((h: TextHandle), pattern!(space, [{ s @ attr: ?h }])) {
            if let Ok(t) = read_text(reader, h) {
                let t = t.trim().to_owned();
                if !t.is_empty() {
                    out.insert(t);
                }
            }
        }
    }
    out.into_iter().collect()
}

#[allow(deprecated)]
fn shorts(
    space: &TribleSet,
    snaps: &[Id],
    attr: &Attribute<inlineencodings::ShortString>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for &s in snaps {
        for (v,) in find!((v: String), pattern!(space, [{ s @ attr: ?v }])) {
            let v = v.trim().to_owned();
            if !v.is_empty() {
                out.insert(v);
            }
        }
    }
    out.into_iter().collect()
}

fn ids(space: &TribleSet, snaps: &[Id], attr: &Attribute<inlineencodings::GenId>) -> Vec<Id> {
    let mut out = BTreeSet::new();
    for &s in snaps {
        for (v,) in find!((v: Id), pattern!(space, [{ s @ attr: ?v }])) {
            out.insert(v);
        }
    }
    out.into_iter().collect()
}

fn ints(space: &TribleSet, snaps: &[Id], attr: &Attribute<inlineencodings::I256BE>) -> Vec<i128> {
    let mut out = BTreeSet::new();
    for &s in snaps {
        for (v,) in find!((v: i128), pattern!(space, [{ s @ attr: ?v }])) {
            out.insert(v);
        }
    }
    out.into_iter().collect()
}

fn ratios(space: &TribleSet, snap: Id, attr: &Attribute<inlineencodings::R256BE>) -> Vec<Euros> {
    let mut out = BTreeSet::new();
    for (v,) in find!((v: Ratio<i128>), pattern!(space, [{ snap @ attr: ?v }])) {
        out.insert(v);
    }
    out.into_iter().collect()
}

fn flag(space: &TribleSet, snap: Id, attr: &Attribute<inlineencodings::Boolean>) -> bool {
    find!((v: bool), pattern!(space, [{ snap @ attr: ?v }])).any(|(v,)| v)
}

fn trashed(space: &TribleSet, snap: Id) -> bool {
    flag(space, snap, &record::trashed) || flag(space, snap, &record::deactivated)
}

fn euros(
    space: &TribleSet,
    snaps: &[Id],
    attr: &Attribute<inlineencodings::Currency<Euro>>,
) -> Vec<Euros> {
    let mut out = BTreeSet::new();
    for &s in snaps {
        for (v,) in find!((v: Amount<Euro>), pattern!(space, [{ s @ attr: ?v }])) {
            out.insert(v.ratio());
        }
    }
    out.into_iter().collect()
}

fn day_of(epoch: Epoch) -> Option<String> {
    let (y, m, d, _, _, _, _) = epoch.to_gregorian_utc();
    (y >= 1900).then(|| format!("{y:04}-{m:02}-{d:02}"))
}

fn stamp_of(epoch: Epoch) -> String {
    let (y, m, d, h, mi, s, _) = epoch.to_gregorian_utc();
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn dates(
    space: &TribleSet,
    snaps: &[Id],
    attr: &Attribute<inlineencodings::NsTAIInterval>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for &s in snaps {
        for (v,) in find!((v: (Epoch, Epoch)), pattern!(space, [{ s @ attr: ?v }])) {
            if let Some(d) = day_of(v.0) {
                out.insert(d);
            }
        }
    }
    out.into_iter().collect()
}

#[allow(deprecated)]
fn code_raws(
    space: &TribleSet,
    snaps: &[Id],
    attr: &Attribute<inlineencodings::GenId>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for c in ids(space, snaps, attr) {
        for (raw,) in find!((raw: String), pattern!(space, [{ c @ code::code: ?raw }])) {
            out.insert(raw);
        }
    }
    out.into_iter().collect()
}

fn fmt_all(values: &[Euros]) -> Vec<String> {
    values.iter().copied().map(format_eur).collect()
}

fn single<T: Clone>(values: &[T]) -> Option<T> {
    match values {
        [v] => Some(v.clone()),
        _ => None,
    }
}

/// Context shared by the lists for one call.
struct Ctx<'a, R> {
    space: &'a TribleSet,
    reader: &'a R,
    heads: HashMap<Id, Vec<Id>>,
}

impl<'a, R: BlobStoreGet> Ctx<'a, R> {
    fn all_heads(&self, anchor: Id) -> &[Id] {
        self.heads.get(&anchor).map_or(&[], Vec::as_slice)
    }

    /// One live head and nothing else: the record is read as one observation.
    fn sure_head(&self, anchor: Id) -> Option<Id> {
        match self.all_heads(anchor) {
            [h] if !trashed(self.space, *h) => Some(*h),
            _ => None,
        }
    }

    fn all_trashed(&self, anchor: Id) -> bool {
        let heads = self.all_heads(anchor);
        !heads.is_empty() && heads.iter().all(|&h| trashed(self.space, h))
    }

    fn live_heads(&self, anchor: Id) -> Vec<Id> {
        self.all_heads(anchor)
            .iter()
            .copied()
            .filter(|&s| !trashed(self.space, s))
            .collect()
    }

    fn docid(&self, anchor: Id) -> Option<i128> {
        find!((v: i128), pattern!(self.space, [{ anchor @ revolver::record: ?v }]))
            .map(|(v,)| v)
            .min()
    }

    fn observed_range(&self) -> (Option<String>, Option<String>) {
        let mut lo: Option<Epoch> = None;
        let mut hi: Option<Epoch> = None;
        for snaps in self.heads.values() {
            for &s in snaps {
                for ((start, _),) in find!(
                    (at: (Epoch, Epoch)),
                    pattern!(self.space, [{ s @ metadata::created_at: ?at }])
                ) {
                    lo = Some(lo.map_or(start, |l| l.min(start)));
                    hi = Some(hi.map_or(start, |h| h.max(start)));
                }
            }
        }
        (lo.map(stamp_of), hi.map(stamp_of))
    }

    fn user_label(&self, userid: i128) -> String {
        let mut names = BTreeSet::new();
        for (anchor,) in find!(
            (anchor: Id),
            pattern!(self.space, [{ ?anchor @ metadata::tag: &KIND_USER, user::userid: userid }])
        ) {
            let snaps = self.all_heads(anchor).to_vec();
            let first = texts(self.space, self.reader, &snaps, &user::first_name);
            let last = texts(self.space, self.reader, &snaps, &user::last_name);
            let full = [first.join("/"), last.join("/")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let login = texts(self.space, self.reader, &snaps, &metadata::name).join("/");
            let name = if !full.is_empty() { full } else { login };
            if !name.is_empty() {
                names.insert(name);
            }
        }
        if names.is_empty() {
            format!("user #{userid} (not in userlist)")
        } else {
            format!(
                "{} (#{userid})",
                names.into_iter().collect::<Vec<_>>().join(" / ")
            )
        }
    }

    fn owners(&self, snaps: &[Id]) -> Vec<String> {
        ints(self.space, snaps, &sales::query_to)
            .into_iter()
            .filter(|&u| u != 0)
            .map(|u| self.user_label(u))
            .collect()
    }

    fn party_label(&self, anchor: Id) -> String {
        let snaps = self.all_heads(anchor).to_vec();
        let mut names = texts(self.space, self.reader, &snaps, &metadata::name);
        if names.is_empty() {
            names = texts(self.space, self.reader, &snaps, &party::company_name);
        }
        if names.is_empty() {
            let first = texts(self.space, self.reader, &snaps, &party::first_name).join("/");
            let last = texts(self.space, self.reader, &snaps, &party::last_name).join("/");
            let full = format!("{first} {last}").trim().to_owned();
            if !full.is_empty() {
                names.push(full);
            }
        }
        let numbers = shorts(self.space, &snaps, &party::number);
        let name = if names.is_empty() {
            format!("party {}", hex(anchor))
        } else {
            names.join(" / ")
        };
        if numbers.is_empty() {
            name
        } else {
            format!("{name} [{}]", numbers.join("/"))
        }
    }

    fn project_number(&self, anchor: Id) -> String {
        let n = shorts(self.space, self.all_heads(anchor), &project::number);
        if n.is_empty() {
            format!("project {}", hex(anchor))
        } else {
            n.join("|")
        }
    }

    fn project_ref(&self, anchor: Id) -> ProjectRef {
        let snaps = self.all_heads(anchor).to_vec();
        ProjectRef {
            anchor: hex(anchor),
            docid: self.docid(anchor),
            number: shorts(self.space, &snaps, &project::number),
            name: texts(self.space, self.reader, &snaps, &metadata::name),
            customer: ids(self.space, &snaps, &project::customer)
                .into_iter()
                .map(|p| self.party_label(p))
                .collect(),
            status_raw: code_raws(self.space, &snaps, &project::status),
            forked_heads: snaps.len().saturating_sub(1),
        }
    }

    fn document_signal(&self, doc: &Doc) -> DocumentSignal {
        let observations = doc
            .heads
            .iter()
            .map(|h| {
                let s = [h.snap];
                DocObservation {
                    snapshot: hex(h.snap),
                    trashed: h.trashed,
                    kind: h.doctypes.iter().map(|d| kind_label(d)).collect(),
                    number: shorts(self.space, &s, &sales::number),
                    date: dates(self.space, &s, &sales::date),
                    due_date: h.due.clone(),
                    gross_eur: fmt_all(&h.gross),
                    net_eur: fmt_all(&h.net),
                    outstanding_eur: fmt_all(&h.outstanding),
                    projects: h.projects.iter().map(|&p| self.project_number(p)).collect(),
                    customer: ids(self.space, &s, &sales::customer)
                        .into_iter()
                        .map(|p| self.party_label(p))
                        .collect(),
                    document_owner: self.owners(&s),
                }
            })
            .collect();
        DocumentSignal {
            anchor: hex(doc.anchor),
            docid: self.docid(doc.anchor),
            observations,
        }
    }

    fn doc_name(&self, doc: &Doc) -> String {
        let snaps: Vec<Id> = doc.heads.iter().map(|h| h.snap).collect();
        let n = shorts(self.space, &snaps, &sales::number);
        if n.is_empty() {
            format!("document {}", hex(doc.anchor))
        } else {
            n.join("|")
        }
    }

    fn project_subject_label(&self, anchor: Id) -> String {
        let n = shorts(self.space, self.all_heads(anchor), &project::number);
        if n.is_empty() {
            "project".to_owned()
        } else {
            format!("project {}", n.join("|"))
        }
    }

    fn doc_subject_label(&self, doc: &Doc) -> String {
        let snaps: Vec<Id> = doc.heads.iter().map(|h| h.snap).collect();
        let n = shorts(self.space, &snaps, &sales::number);
        if n.is_empty() {
            "document".to_owned()
        } else {
            n.join("|")
        }
    }
}

/// One head snapshot of a sales document.
struct DocHead {
    snap: Id,
    trashed: bool,
    doctypes: Vec<String>,
    projects: Vec<Id>,
    gross: Vec<Euros>,
    net: Vec<Euros>,
    outstanding: Vec<Euros>,
    due: Vec<String>,
}

impl DocHead {
    fn is(&self, doctype: &str) -> bool {
        self.doctypes.iter().any(|d| d == doctype)
    }
}

/// A sales document with all of its head snapshots.
struct Doc {
    anchor: Id,
    heads: Vec<DocHead>,
}

impl Doc {
    /// The single live observation with one doctype and at most one project.
    fn sure(&self) -> Option<&DocHead> {
        match self.heads.as_slice() {
            [h] if !h.trashed && h.doctypes.len() == 1 && h.projects.len() <= 1 => Some(h),
            _ => None,
        }
    }

    fn live(&self) -> impl Iterator<Item = &DocHead> {
        self.heads.iter().filter(|h| !h.trashed)
    }

    fn forked_reason(&self, name: &str) -> String {
        if self.heads.len() > 1 {
            format!("{name} has {} head observations", self.heads.len())
        } else {
            format!("{name} has several doctypes or projects in one observation")
        }
    }
}

fn sales_documents(ctx: &Ctx<'_, impl BlobStoreGet>) -> Vec<Doc> {
    let mut out = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(ctx.space, [{ ?anchor @ metadata::tag: &KIND_SALES_DOCUMENT }])
    ) {
        if ctx.all_trashed(anchor) {
            continue;
        }
        let heads: Vec<DocHead> = ctx
            .all_heads(anchor)
            .iter()
            .map(|&snap| {
                let s = [snap];
                DocHead {
                    snap,
                    trashed: trashed(ctx.space, snap),
                    doctypes: code_raws(ctx.space, &s, &record::doctype),
                    projects: ids(ctx.space, &s, &sales::project),
                    gross: euros(ctx.space, &s, &sales::gross_total),
                    net: euros(ctx.space, &s, &sales::net_total),
                    outstanding: euros(ctx.space, &s, &sales::outstanding),
                    due: dates(ctx.space, &s, &sales::due_date),
                }
            })
            .collect();
        if heads.is_empty() {
            continue;
        }
        out.push(Doc { anchor, heads });
    }
    out
}

/// Payment allocations per sales document.
#[derive(Default)]
struct Allocations {
    /// Unambiguous live allocations: (sum, count).
    sure: HashMap<Id, (Euros, usize)>,
    /// Allocations naming the document whose destination or amount is not single.
    unsure: HashMap<Id, Vec<UncertainAllocation>>,
}

fn allocations_by_document(ctx: &Ctx<'_, impl BlobStoreGet>, docs: &HashMap<Id, String>) -> Allocations {
    let mut out = Allocations::default();
    let mut seen = HashSet::new();
    for (alloc, pay) in find!(
        (alloc: Id, pay: Id),
        pattern!(ctx.space, [{ ?alloc @ metadata::tag: &KIND_PAYMENT_ALLOCATION, allocation::payment: ?pay }])
    ) {
        if !seen.insert(alloc) {
            continue;
        }
        if ctx.all_trashed(pay) || ctx.all_trashed(alloc) {
            continue;
        }
        let payment_sure = ctx.all_heads(pay).is_empty() || ctx.sure_head(pay).is_some();
        let heads = ctx.all_heads(alloc);
        if let (true, Some(h)) = (payment_sure, ctx.sure_head(alloc)) {
            let dest = ids(ctx.space, &[h], &allocation::sales_document);
            let amount = euros(ctx.space, &[h], &allocation::amount);
            if let (Some(d), Some(a)) = (single(&dest), single(&amount)) {
                let entry = out.sure.entry(d).or_insert((zero(), 0));
                entry.0 += a;
                entry.1 += 1;
                continue;
            }
        }
        let mut named = BTreeSet::new();
        let observations = heads
            .iter()
            .map(|&h| {
                let dest = ids(ctx.space, &[h], &allocation::sales_document);
                let dead = trashed(ctx.space, h);
                if !dead {
                    named.extend(dest.iter().copied());
                }
                AllocationObservation {
                    trashed: dead,
                    destinations: dest
                        .iter()
                        .map(|d| docs.get(d).cloned().unwrap_or_else(|| hex(*d)))
                        .collect(),
                    amount_eur: fmt_all(&euros(ctx.space, &[h], &allocation::amount)),
                }
            })
            .collect();
        let entry = UncertainAllocation {
            allocation: hex(alloc),
            payment_forked: !payment_sure,
            observations,
        };
        for d in named {
            out.unsure.entry(d).or_default().push(entry.clone());
        }
    }
    out
}

/// Bookings per project relative to the day.
#[derive(Default, Clone)]
struct Work {
    billable: usize,
    last: Option<String>,
    other: usize,
    unsure: usize,
}

fn bookings_before(ctx: &Ctx<'_, impl BlobStoreGet>, as_of: &str) -> HashMap<Id, Work> {
    let mut entry_day: HashMap<Id, (bool, Vec<String>)> = HashMap::new();
    let mut out: HashMap<Id, Work> = HashMap::new();
    for (line,) in find!(
        (line: Id),
        pattern!(ctx.space, [{ ?line @ metadata::tag: &KIND_TIME_LINE }])
    ) {
        if ctx.all_trashed(line) {
            continue;
        }
        let entries: Vec<Id> = find!((e: Id), pattern!(ctx.space, [{ line @ booking::entry: ?e }]))
            .map(|(e,)| e)
            .collect();
        let mut entry_sure = entries.len() == 1;
        let mut days = Vec::new();
        for e in entries {
            let (sure, d) = entry_day.entry(e).or_insert_with(|| {
                let sure = ctx.sure_head(e).is_some();
                (sure, dates(ctx.space, &ctx.live_heads(e), &time::date))
            });
            entry_sure &= *sure && d.len() == 1;
            days.extend(d.iter().cloned());
        }
        let Some(before) = days.iter().filter(|d| d.as_str() < as_of).max().cloned() else {
            continue;
        };
        match (entry_sure, ctx.sure_head(line)) {
            (true, Some(h)) => {
                let projects = ids(ctx.space, &[h], &booking::project);
                let Some(p) = single(&projects) else {
                    for p in projects {
                        out.entry(p).or_default().unsure += 1;
                    }
                    continue;
                };
                let hours = ratios(ctx.space, h, &booking::quantity);
                let billable = flag(ctx.space, h, &booking::billable);
                let w = out.entry(p).or_default();
                match single(&hours) {
                    Some(q) if billable && q != zero() => {
                        w.billable += 1;
                        if w.last.as_ref().is_none_or(|l| before > *l) {
                            w.last = Some(before);
                        }
                    }
                    _ if hours.len() > 1 => w.unsure += 1,
                    _ => w.other += 1,
                }
            }
            _ => {
                for p in ids(ctx.space, &ctx.live_heads(line), &booking::project) {
                    out.entry(p).or_default().unsure += 1;
                }
            }
        }
    }
    out
}

/// Documents touching one project.
#[derive(Default)]
struct ProjectDocs<'d> {
    sure: Vec<&'d Doc>,
    unsure: Vec<&'d Doc>,
}

impl<'d> ProjectDocs<'d> {
    fn sure_of(&self, f: impl Fn(&str) -> bool) -> Vec<&'d Doc> {
        self.sure
            .iter()
            .copied()
            .filter(|d| d.sure().is_some_and(|h| f(&h.doctypes[0])))
            .collect()
    }

    /// Unsure documents with a live observation of this kind on project `p`.
    fn unsure_could_be(&self, p: Id, f: impl Fn(&str) -> bool) -> Vec<&'d Doc> {
        self.unsure
            .iter()
            .copied()
            .filter(|d| {
                d.live()
                    .any(|h| h.projects.contains(&p) && h.doctypes.iter().any(|t| f(t)))
            })
            .collect()
    }
}

fn sum_single(docs: &[&Doc], amount: impl Fn(&DocHead) -> &Vec<Euros>) -> Option<Euros> {
    let mut s = zero();
    for d in docs {
        s += single(amount(d.sure()?))?;
    }
    Some(s)
}

fn subject_decisions(
    report: &DecisionsReport,
    subjects: &[(Id, String)],
    kind: LeadKind,
) -> Vec<SubjectDecisions> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (anchor, label) in subjects {
        if !seen.insert(*anchor) {
            continue;
        }
        let review = report.review_for(*anchor, kind);
        if review.latest_by_author.is_empty() && review.disagreement_reason.is_none() {
            continue;
        }
        out.push(SubjectDecisions {
            subject: review.subject,
            subject_label: label.clone(),
            kind: review.kind,
            recorded_decisions: review.latest_by_author,
            decision_disagreement: review.disagreement_reason,
        });
    }
    out
}

/// Compute the billing lists for `as_of` (`YYYY-MM-DD`, exclusive).
pub fn billing_lists(
    space: &TribleSet,
    reader: &impl BlobStoreGet,
    as_of: &str,
) -> Result<BillingLists> {
    let as_of = parse_as_of(as_of)?;
    let ctx = Ctx {
        space,
        reader,
        heads: heads(space),
    };
    let (source_observed_earliest, source_observed_latest) = ctx.observed_range();
    let decisions_report = decisions_for_space(space, reader);
    let docs = sales_documents(&ctx);
    let names: HashMap<Id, String> = docs.iter().map(|d| (d.anchor, ctx.doc_name(d))).collect();
    let allocations = allocations_by_document(&ctx, &names);

    // ---- 1. past due with a balance recorded (or absent f_17 on a past-due invoice) ----
    let mut past_due = Vec::new();
    let mut past_due_unsure = Vec::new();
    for doc in &docs {
        let has_positive_balance = doc.live().any(|h| {
            h.is(DOCTYPE_INVOICE)
                && h.outstanding.iter().any(|v| *v > zero())
                && h.due.iter().any(|d| d.as_str() < as_of.as_str())
        });
        let has_absent_balance = doc.live().any(|h| {
            h.is(DOCTYPE_INVOICE)
                && h.outstanding.is_empty()
                && h.due.iter().any(|d| d.as_str() < as_of.as_str())
        });
        if !has_positive_balance && !has_absent_balance {
            continue;
        }
        let sure = doc.sure().filter(|h| h.is(DOCTYPE_INVOICE));
        let open = sure.and_then(|h| single(&h.outstanding));
        let due = sure.and_then(|h| single(&h.due));
        let mut uncertain = Vec::new();
        if let Some(h) = sure {
            if h.outstanding.is_empty() {
                uncertain.push("outstanding amount (f_17) is not recorded".into());
            } else if open.is_none() {
                uncertain.push("several outstanding amounts in one observation".into());
            }
            if due.is_none() {
                uncertain.push("several due dates in one observation".into());
            }
        } else {
            uncertain.push(doc.forked_reason(&names[&doc.anchor]));
        }
        let (allocated, n_alloc) = allocations
            .sure
            .get(&doc.anchor)
            .copied()
            .unwrap_or((zero(), 0));
        let unsure_alloc = allocations
            .unsure
            .get(&doc.anchor)
            .cloned()
            .unwrap_or_default();
        let gross = sure.and_then(|h| single(&h.gross));
        let expected = gross.map(|g| g - allocated);
        let allocation_check = match (open, expected) {
            _ if !unsure_alloc.is_empty() => {
                "not comparable: an allocation naming this invoice is forked or has an unknown amount"
                    .to_owned()
            }
            (None, _) => {
                "not comparable: outstanding amount not recorded or not single".to_owned()
            }
            (_, None) => "not comparable: gross not recorded or not single".to_owned(),
            (Some(a), Some(b)) if a == b => "agrees".to_owned(),
            _ => "differs".to_owned(),
        };
        let mut project_ids = BTreeSet::new();
        for h in doc.live() {
            project_ids.extend(h.projects.iter().copied());
        }
        let decision_subjects = subject_decisions(
            &decisions_report,
            &[(doc.anchor, ctx.doc_subject_label(doc))],
            LeadKind::Invoice,
        );
        let row = PastDueRow {
            invoice: ctx.document_signal(doc),
            outstanding_eur: open.filter(|_| uncertain.is_empty()).map(format_eur),
            due_date: due.filter(|_| uncertain.is_empty()),
            allocated_eur: format_eur(allocated),
            allocations: n_alloc,
            uncertain_allocations: unsure_alloc,
            gross_minus_allocated_eur: expected.map(format_eur),
            allocation_check,
            projects: project_ids
                .into_iter()
                .map(|p| ctx.project_ref(p))
                .collect(),
            chaser: UNASSIGNED.to_owned(),
            uncertain,
            decision_subjects,
        };
        if row.uncertain.is_empty() {
            past_due.push((row, open));
        } else {
            past_due_unsure.push(row);
        }
    }
    past_due.sort_by(|a, b| {
        a.0.due_date
            .cmp(&b.0.due_date)
            .then(a.0.invoice.anchor.cmp(&b.0.invoice.anchor))
    });
    past_due_unsure.sort_by(|a, b| a.invoice.anchor.cmp(&b.invoice.anchor));
    let past_due_total = total(past_due.iter().map(|p| p.1), past_due_unsure.len());
    let past_due: Vec<PastDueRow> = past_due.into_iter().map(|p| p.0).collect();

    // Documents per project.
    let mut by_project: HashMap<Id, ProjectDocs> = HashMap::new();
    for doc in &docs {
        match doc.sure() {
            Some(h) => {
                if let Some(&p) = h.projects.first() {
                    by_project.entry(p).or_default().sure.push(doc);
                }
            }
            None => {
                let mut touched = BTreeSet::new();
                for h in doc.live() {
                    touched.extend(h.projects.iter().copied());
                }
                for p in touched {
                    by_project.entry(p).or_default().unsure.push(doc);
                }
            }
        }
    }
    let bookings = bookings_before(&ctx, &as_of);
    let empty_docs = ProjectDocs::default();

    let mut offers_rows = Vec::new();
    let mut offers_unsure = Vec::new();
    let mut work_rows = Vec::new();
    let mut work_unsure = Vec::new();
    let mut above_rows = Vec::new();
    let mut above_unsure = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_PROJECT }])
    ) {
        if ctx.all_trashed(anchor) || ctx.all_heads(anchor).is_empty() {
            continue;
        }
        let live = ctx.live_heads(anchor);
        let project_sure = ctx.sure_head(anchor).is_some();
        let pd = by_project.get(&anchor).unwrap_or(&empty_docs);
        let sure_offers = pd.sure_of(offer_like);
        let sure_invoices = pd.sure_of(|t| t == DOCTYPE_INVOICE);
        let sure_credits = pd.sure_of(|t| t == DOCTYPE_CREDIT_NOTE);
        let unsure_offers = pd.unsure_could_be(anchor, offer_like);
        let unsure_invoices = pd.unsure_could_be(anchor, invoice_family);
        let unsure_any_invoice = pd.unsure_could_be(anchor, |t| t == DOCTYPE_INVOICE);

        let mut signals = Vec::new();
        for (t, what) in [
            (DOCTYPE_ORDER_CONFIRMATION, "order confirmation recorded"),
            (DOCTYPE_DRAFT_INVOICE, "draft invoice recorded"),
            (DOCTYPE_CREDIT_NOTE, "credit note recorded"),
            (DOCTYPE_COST_ESTIMATE, "cost estimate recorded"),
        ] {
            for d in pd.sure_of(|x| x == t) {
                signals.push(format!("{what} ({})", names[&d.anchor]));
            }
            for d in pd.unsure_could_be(anchor, |x| x == t) {
                signals.push(format!(
                    "{what} in some observations ({})",
                    names[&d.anchor]
                ));
            }
        }
        let mut base_unsure = Vec::new();
        if !project_sure {
            base_unsure.push(format!(
                "project has {} head observations",
                ctx.all_heads(anchor).len()
            ));
        }
        let owners = || {
            let mut set = BTreeSet::new();
            for d in pd.sure.iter().chain(pd.unsure.iter()) {
                for h in d.live() {
                    set.extend(ctx.owners(&[h.snap]));
                }
            }
            set.into_iter().collect::<Vec<_>>()
        };

        // ---- 2. offer with no invoice recorded ----
        let offers_definite = project_sure
            && !sure_offers.is_empty()
            && unsure_offers.is_empty()
            && sure_invoices.is_empty()
            && unsure_any_invoice.is_empty();
        let offers_possible =
            (!sure_offers.is_empty() || !unsure_offers.is_empty()) && sure_invoices.is_empty();
        if offers_definite || offers_possible {
            let mut uncertain = base_unsure.clone();
            if !offers_definite {
                for d in unsure_offers.iter().chain(unsure_any_invoice.iter()) {
                    let r = d.forked_reason(&names[&d.anchor]);
                    if !uncertain.contains(&r) {
                        uncertain.push(r);
                    }
                }
            }
            let amount = if offers_definite {
                sum_single(&sure_offers, |h| &h.gross)
            } else {
                None
            };
            let mut shown: Vec<&Doc> = sure_offers.clone();
            for d in &unsure_offers {
                if !shown.iter().any(|s| s.anchor == d.anchor) {
                    shown.push(d);
                }
            }
            let mut offer_subjects = vec![(anchor, ctx.project_subject_label(anchor))];
            offer_subjects.extend(shown.iter().map(|d| (d.anchor, ctx.doc_subject_label(d))));
            let decision_subjects =
                subject_decisions(&decisions_report, &offer_subjects, LeadKind::Offer);
            let row = OfferRow {
                project: ctx.project_ref(anchor),
                offers: shown.iter().map(|d| ctx.document_signal(d)).collect(),
                project_f9: shorts(space, &live, &project::number),
                project_f12: dates(space, &live, &project::date),
                signals: signals.clone(),
                offered_gross_eur: amount.map(format_eur),
                document_owner: owners(),
                chaser: UNASSIGNED.to_owned(),
                uncertain,
                decision_subjects,
            };
            if offers_definite {
                offers_rows.push((row, amount));
            } else {
                offers_unsure.push(row);
            }
        }

        // ---- 3. work recorded, no invoice recorded; 4. Summe Verkauf above invoiced net ----
        let delivery = dates(space, &live, &project::delivery_date);
        let work = bookings.get(&anchor).cloned().unwrap_or_default();
        let delivered_sure =
            project_sure && single(&delivery).is_some_and(|d| d.as_str() < as_of.as_str());
        let delivered_possible = delivery.iter().any(|d| d.as_str() < as_of.as_str());
        let worked_sure = delivered_sure || work.billable > 0;
        let worked_possible = worked_sure || delivered_possible || work.unsure > 0;
        let sales_total = euros(space, &live, &project::sales_total);
        let gross = if unsure_invoices.is_empty() {
            sum_single(&sure_invoices, |h| &h.gross)
                .zip(sum_single(&sure_credits, |h| &h.gross))
                .map(|(i, c)| i - c)
        } else {
            None
        };
        let net = if unsure_invoices.is_empty() {
            sum_single(&sure_invoices, |h| &h.net)
                .zip(sum_single(&sure_credits, |h| &h.net))
                .map(|(i, c)| i - c)
        } else {
            None
        };
        let work_decision_subjects = subject_decisions(
            &decisions_report,
            &[(anchor, ctx.project_subject_label(anchor))],
            LeadKind::Work,
        );
        let make_row = |uncertain: Vec<String>, remaining: Option<Euros>| WorkRow {
            project: ctx.project_ref(anchor),
            billable_bookings_before_as_of: work.billable,
            last_booking_date: work.last.clone(),
            other_bookings_before_as_of: work.other,
            uncertain_bookings: work.unsure,
            delivery_date: delivery.clone(),
            sales_total_eur: fmt_all(&sales_total),
            invoices: sure_invoices.len(),
            credit_notes: sure_credits.len(),
            uncertain_invoices: unsure_invoices.len(),
            invoiced_gross_eur: gross.map(format_eur),
            invoiced_net_eur: net.map(format_eur),
            remaining_eur: remaining.map(format_eur),
            signals: signals.clone(),
            document_owner: owners(),
            chaser: UNASSIGNED.to_owned(),
            uncertain,
            decision_subjects: work_decision_subjects.clone(),
        };

        let no_invoice_definite = project_sure
            && worked_sure
            && sure_invoices.is_empty()
            && unsure_any_invoice.is_empty();
        let no_invoice_possible = worked_possible && sure_invoices.is_empty();
        if no_invoice_definite {
            let remaining = single(&sales_total);
            work_rows.push((make_row(Vec::new(), remaining), remaining));
        } else if no_invoice_possible {
            let mut uncertain = base_unsure.clone();
            for d in &unsure_any_invoice {
                uncertain.push(d.forked_reason(&names[&d.anchor]));
            }
            if !worked_sure {
                if work.unsure > 0 {
                    uncertain.push(format!(
                        "{} booking(s) forked or with several values",
                        work.unsure
                    ));
                }
                if delivered_possible && !delivered_sure {
                    uncertain.push("delivery date not single".to_owned());
                }
            }
            work_unsure.push(make_row(uncertain, None));
        }

        if !sure_invoices.is_empty() || !unsure_any_invoice.is_empty() {
            if sales_total.is_empty() {
                continue;
            }
            let decidable = project_sure && unsure_invoices.is_empty();
            match (decidable, net, single(&sales_total)) {
                (true, Some(n), Some(t)) => {
                    if t > n {
                        above_rows.push((make_row(Vec::new(), Some(t - n)), Some(t - n)));
                    }
                }
                _ => {
                    let mut uncertain = base_unsure.clone();
                    for d in &unsure_invoices {
                        uncertain.push(d.forked_reason(&names[&d.anchor]));
                    }
                    if unsure_invoices.is_empty() && net.is_none() {
                        uncertain.push(
                            "an invoice or credit note net is not recorded or not single"
                                .to_owned(),
                        );
                    }
                    if sales_total.len() > 1 {
                        uncertain.push("several Summe Verkauf values".to_owned());
                    }
                    above_unsure.push(make_row(uncertain, None));
                }
            }
        }
    }
    offers_rows.sort_by(|a, b| {
        let newest = |r: &OfferRow| {
            r.offers
                .iter()
                .flat_map(|o| o.observations.iter().flat_map(|x| x.date.iter()))
                .max()
                .cloned()
        };
        newest(&b.0)
            .cmp(&newest(&a.0))
            .then(a.0.project.anchor.cmp(&b.0.project.anchor))
    });
    offers_unsure.sort_by(|a, b| a.project.anchor.cmp(&b.project.anchor));
    let offer_total = total(offers_rows.iter().map(|p| p.1), offers_unsure.len());
    let offer_without_invoice = offers_rows.into_iter().map(|p| p.0).collect();

    work_unsure.sort_by(|a, b| a.project.anchor.cmp(&b.project.anchor));
    above_unsure.sort_by(|a, b| a.project.anchor.cmp(&b.project.anchor));
    let (work_total, work_without_invoice) = finish_work(work_rows, work_unsure.len());
    let (above_net_total, sales_total_above_invoiced_net) =
        finish_work(above_rows, above_unsure.len());

    Ok(BillingLists {
        as_of,
        as_of_scope: AS_OF_SCOPE.to_owned(),
        source_observed_earliest,
        source_observed_latest,
        past_due_total,
        offer_total,
        work_total,
        above_net_total,
        past_due_with_balance: past_due,
        past_due_forked_or_unknown: past_due_unsure,
        offer_without_invoice,
        offer_forked_or_unknown: offers_unsure,
        work_without_invoice,
        work_forked_or_unknown: work_unsure,
        sales_total_above_invoiced_net,
        above_net_forked_or_unknown: above_unsure,
        decision_diagnostics: decisions_report.diagnostics,
    })
}

/// What a past-due answer covers and what it does not establish.
pub const PAST_DUE_SCOPE: &str = "Sales invoices (l_261 doctype 285) whose Revolver record shows a \
positive Offener Betrag (f_17) and a due date (f_25) strictly before as_of, plus past-due invoices \
whose f_17 is not recorded. The balance and the payment allocations compared with it are both \
Revolver's own records as observed when the source was read, so a row shows what Revolver \
recorded: it never establishes that an invoice is unpaid, paid or settled. Forked or unknown rows \
are listed apart and never totalled. source_observed_* are the earliest and latest stamps on the \
observations read; a legacy observation recorded without a stamp is still read and listed but adds \
no stamp, so absent stamps do not show that the workspace holds no Revolver records.";

/// The past-due list of one Revolver source, bounded for a hosted caller.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PastDue {
    pub as_of: String,
    pub as_of_scope: String,
    pub scope: String,
    pub source_observed_earliest: Option<String>,
    pub source_observed_latest: Option<String>,
    /// Over every row, shown or not.
    pub total: ListTotal,
    /// Most rows returned per list.
    pub limit: usize,
    /// Definite rows, earliest due date first.
    pub definite: Vec<PastDueRow>,
    pub definite_not_shown: usize,
    pub forked_or_unknown: Vec<PastDueRow>,
    pub forked_or_unknown_not_shown: usize,
    pub decision_diagnostics: Vec<String>,
    pub decision_diagnostics_not_shown: usize,
}

fn keep_first<T>(rows: &mut Vec<T>, limit: usize) -> usize {
    let dropped = rows.len().saturating_sub(limit);
    rows.truncate(limit);
    dropped
}

/// The past-due list of [`billing_lists`], each list cut to `limit` rows with
/// the number left out stated beside it.
pub fn past_due(
    space: &TribleSet,
    reader: &impl BlobStoreGet,
    as_of: &str,
    limit: usize,
) -> Result<PastDue> {
    let lists = billing_lists(space, reader, as_of)?;
    let mut definite = lists.past_due_with_balance;
    let mut forked_or_unknown = lists.past_due_forked_or_unknown;
    let mut decision_diagnostics = lists.decision_diagnostics;
    Ok(PastDue {
        as_of: lists.as_of,
        as_of_scope: lists.as_of_scope,
        scope: PAST_DUE_SCOPE.to_owned(),
        source_observed_earliest: lists.source_observed_earliest,
        source_observed_latest: lists.source_observed_latest,
        total: lists.past_due_total,
        limit,
        definite_not_shown: keep_first(&mut definite, limit),
        definite,
        forked_or_unknown_not_shown: keep_first(&mut forked_or_unknown, limit),
        forked_or_unknown,
        decision_diagnostics_not_shown: keep_first(&mut decision_diagnostics, limit),
        decision_diagnostics,
    })
}

fn finish_work(
    mut pairs: Vec<(WorkRow, Option<Euros>)>,
    unsure: usize,
) -> (ListTotal, Vec<WorkRow>) {
    pairs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then(b.0.last_booking_date.cmp(&a.0.last_booking_date))
            .then(a.0.project.anchor.cmp(&b.0.project.anchor))
    });
    let t = total(pairs.iter().map(|p| p.1), unsure);
    (t, pairs.into_iter().map(|p| p.0).collect())
}

fn total(amounts: impl Iterator<Item = Option<Euros>>, unsure: usize) -> ListTotal {
    let mut rows = 0;
    let mut outside = 0;
    let mut sum = zero();
    for a in amounts {
        rows += 1;
        match a {
            Some(v) => sum += v,
            None => outside += 1,
        }
    }
    ListTotal {
        rows,
        total_eur: format_eur(sum),
        rows_outside_total: outside,
        forked_or_unknown_rows: unsure,
    }
}

fn or_dash(values: &[String]) -> String {
    if values.is_empty() {
        "—".to_owned()
    } else {
        values.join(" | ")
    }
}

fn project_line(p: &ProjectRef) -> String {
    format!(
        "{} {} — {} — status {}{}",
        or_dash(&p.number),
        or_dash(&p.name),
        or_dash(&p.customer),
        if p.status_raw.is_empty() {
            "—".to_owned()
        } else {
            format!("{} (raw, meaning unknown)", p.status_raw.join(" | "))
        },
        if p.forked_heads > 0 {
            format!(" — {} head observations", p.forked_heads + 1)
        } else {
            String::new()
        },
    )
}

fn write_doc(out: &mut String, indent: &str, d: &DocumentSignal) {
    let many = d.observations.len() > 1;
    for (i, o) in d.observations.iter().enumerate() {
        let _ = writeln!(
            out,
            "{indent}{}{} {} dated {} due {}  net {}  gross {}  open (f_17) {}  project {}{}",
            if many {
                format!("observation {}: ", i + 1)
            } else {
                String::new()
            },
            or_dash(&o.kind),
            or_dash(&o.number),
            or_dash(&o.date),
            or_dash(&o.due_date),
            or_dash(&o.net_eur),
            or_dash(&o.gross_eur),
            or_dash(&o.outstanding_eur),
            or_dash(&o.projects),
            if o.trashed { "  (trashed)" } else { "" },
        );
        let _ = writeln!(
            out,
            "{indent}  customer {}; document owner {}",
            or_dash(&o.customer),
            or_dash(&o.document_owner)
        );
    }
}

fn write_uncertain(out: &mut String, reasons: &[String]) {
    if !reasons.is_empty() {
        let _ = writeln!(out, "    forked or unknown: {}", reasons.join("; "));
    }
}

fn write_decisions(out: &mut String, subjects: &[SubjectDecisions]) {
    if subjects.is_empty() {
        let _ = writeln!(out, "    decisions: unreviewed");
        return;
    }
    for s in subjects {
        let target = format!("{} on {} [{}]", s.kind.as_str(), s.subject_label, s.subject);
        for d in &s.recorded_decisions {
            let author_label = match d.author_id.as_deref() {
                Some(id) => format!("{} [{id}]", d.author),
                None => d.author.clone(),
            };
            let informant = if d.informants.is_empty() {
                String::new()
            } else {
                format!(" (context from {})", d.informants.join(", "))
            };
            let amount = d
                .confirmed_outstanding_eur
                .as_deref()
                .map(|a| format!(" ({a})"))
                .unwrap_or_default();
            let at = d.decided_at.as_deref().unwrap_or("—");
            let _ = writeln!(
                out,
                "    decision ({target}): {}{} at {}: {}{} — basis: {}",
                author_label,
                informant,
                at,
                d.verdict.as_str(),
                amount,
                d.bases.join(" | ")
            );
        }
        if let Some(reason) = &s.decision_disagreement {
            let _ = writeln!(out, "    decision conflict ({target}): {reason}");
        }
    }
}

fn write_past_due(out: &mut String, r: &PastDueRow) {
    let _ = writeln!(out, "  invoice:");
    write_doc(out, "    ", &r.invoice);
    let _ = writeln!(
        out,
        "    allocations in Revolver: {} in {}, gross − allocated {}; f_17 vs allocations: {}",
        r.allocated_eur,
        r.allocations,
        r.gross_minus_allocated_eur.as_deref().unwrap_or("—"),
        r.allocation_check
    );
    for a in &r.uncertain_allocations {
        for (i, o) in a.observations.iter().enumerate() {
            let _ = writeln!(
                out,
                "      allocation {} observation {}: to {} amount {}{}{}",
                a.allocation,
                i + 1,
                or_dash(&o.destinations),
                or_dash(&o.amount_eur),
                if o.trashed { " (trashed)" } else { "" },
                if a.payment_forked {
                    " (payment record forked)"
                } else {
                    ""
                },
            );
        }
    }
    for p in &r.projects {
        let _ = writeln!(out, "    project {}", project_line(p));
    }
    let _ = writeln!(out, "    chaser {}", r.chaser);
    write_decisions(out, &r.decision_subjects);
    write_uncertain(out, &r.uncertain);
}

fn write_offer(out: &mut String, r: &OfferRow) {
    let _ = writeln!(out, "  {}", project_line(&r.project));
    for o in &r.offers {
        write_doc(out, "    ", o);
    }
    let _ = writeln!(
        out,
        "    signals: f_9 {}, f_12 {}{}; owner {}; chaser {}",
        or_dash(&r.project_f9),
        or_dash(&r.project_f12),
        if r.signals.is_empty() {
            String::new()
        } else {
            format!(", {}", r.signals.join(", "))
        },
        or_dash(&r.document_owner),
        r.chaser
    );
    write_decisions(out, &r.decision_subjects);
    write_uncertain(out, &r.uncertain);
}

fn write_work(out: &mut String, r: &WorkRow) {
    let _ = writeln!(out, "  {}", project_line(&r.project));
    let uncertain_inv = if r.uncertain_invoices > 0 {
        format!(", {} forked/unknown invoice/credit", r.uncertain_invoices)
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "    f_23 {}  invoiced net {} (gross {}) in {} invoice(s), {} credit note(s){}  remaining {}",
        or_dash(&r.sales_total_eur),
        r.invoiced_net_eur.as_deref().unwrap_or("unknown"),
        r.invoiced_gross_eur.as_deref().unwrap_or("unknown"),
        r.invoices,
        r.credit_notes,
        uncertain_inv,
        r.remaining_eur.as_deref().unwrap_or("—")
    );
    let _ = writeln!(
        out,
        "    signals: billable bookings before as-of {} (last {}), other bookings {}, uncertain bookings {}, delivery date {}{}; owner {}; chaser {}",
        r.billable_bookings_before_as_of,
        r.last_booking_date.as_deref().unwrap_or("—"),
        r.other_bookings_before_as_of,
        r.uncertain_bookings,
        or_dash(&r.delivery_date),
        if r.signals.is_empty() {
            String::new()
        } else {
            format!(", {}", r.signals.join(", "))
        },
        or_dash(&r.document_owner),
        r.chaser
    );
    write_decisions(out, &r.decision_subjects);
    write_uncertain(out, &r.uncertain);
}

/// Human-readable rendering; `limit` rows per section (0 = all).
pub fn format_billing_lists(lists: &BillingLists, limit: usize) -> String {
    let take = |n: usize| if limit == 0 { n } else { n.min(limit) };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Billing lists from Revolver records observed {} (earliest head {}); as of {}.",
        lists.source_observed_latest.as_deref().unwrap_or("—"),
        lists.source_observed_earliest.as_deref().unwrap_or("—"),
        lists.as_of
    );
    let _ = writeln!(out, "{}.", AS_OF_SCOPE);
    let _ = writeln!(
        out,
        "Rows describe what Revolver records, not what it implies; chaser unassigned throughout."
    );
    if let Some(latest) = &lists.source_observed_latest {
        if lists.as_of.as_str() > &latest[..10] {
            let _ = writeln!(
                out,
                "Note: as-of is after the source observation; payments, invoices and work after {} are not in these records.",
                &latest[..10]
            );
        }
    }

    let section = |out: &mut String, title: &str, t: &ListTotal, what: &str| {
        let _ = writeln!(
            out,
            "\n{title}: {} definite rows, {what} {} ({} rows outside total); {} forked or unknown rows, not totalled",
            t.rows, t.total_eur, t.rows_outside_total, t.forked_or_unknown_rows
        );
    };

    section(
        &mut out,
        "1. Past due with a balance recorded in Revolver, payment unverified",
        &lists.past_due_total,
        "f_17 total",
    );
    for r in lists
        .past_due_with_balance
        .iter()
        .take(take(lists.past_due_with_balance.len()))
    {
        write_past_due(&mut out, r);
    }
    if !lists.past_due_forked_or_unknown.is_empty() {
        let _ = writeln!(out, "  -- forked or unknown --");
    }
    for r in lists
        .past_due_forked_or_unknown
        .iter()
        .take(take(lists.past_due_forked_or_unknown.len()))
    {
        write_past_due(&mut out, r);
    }

    section(
        &mut out,
        "2. Offer with no invoice recorded",
        &lists.offer_total,
        "offered gross",
    );
    for r in lists
        .offer_without_invoice
        .iter()
        .take(take(lists.offer_without_invoice.len()))
    {
        write_offer(&mut out, r);
    }
    if !lists.offer_forked_or_unknown.is_empty() {
        let _ = writeln!(out, "  -- forked or unknown --");
    }
    for r in lists
        .offer_forked_or_unknown
        .iter()
        .take(take(lists.offer_forked_or_unknown.len()))
    {
        write_offer(&mut out, r);
    }

    for (title, t, rows, unsure) in [
        (
            "3. Work recorded (billable bookings or delivery date before as-of), no invoice recorded",
            &lists.work_total,
            &lists.work_without_invoice,
            &lists.work_forked_or_unknown,
        ),
        (
            "4. Summe Verkauf (f_23) above invoiced net recorded",
            &lists.above_net_total,
            &lists.sales_total_above_invoiced_net,
            &lists.above_net_forked_or_unknown,
        ),
    ] {
        section(&mut out, title, t, "remaining (f_23 − invoiced net)");
        for r in rows.iter().take(take(rows.len())) {
            write_work(&mut out, r);
        }
        if !unsure.is_empty() {
            let _ = writeln!(out, "  -- forked or unknown --");
        }
        for r in unsure.iter().take(take(unsure.len())) {
            write_work(&mut out, r);
        }
    }
    if !lists.decision_diagnostics.is_empty() {
        let _ = writeln!(out, "\nDecision diagnostics:");
        for note in &lists.decision_diagnostics {
            let _ = writeln!(out, "  - {note}");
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
                    .map_or("\\N", |(_, v)| *v)
            })
            .collect();
        format!("{}\n", fields.join("\t"))
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        snapshot_dir: PathBuf,
        collection: CollectionHandle,
    }

    impl Fixture {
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

        fn table(&self, table: &str, rows: &[String]) {
            fs::write(
                self.snapshot_dir.join(format!("{table}.copy")),
                rows.concat(),
            )
            .unwrap();
        }

        fn ingest(&self) {
            let source = Source::Files {
                directory: self.snapshot_dir.clone(),
            };
            let options = Options {
                observed: parse_timestamp("2026-08-13 09:00:01").unwrap(),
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

    fn user(id: &str, first: &str, last: &str) -> String {
        row_for(
            "userlist",
            &[
                ("userid", id),
                ("name", first),
                ("first_name", first),
                ("last_name", last),
            ],
        )
    }

    fn customer(docid: &str, name: &str, number: &str) -> String {
        row_for(
            "l_256",
            &[
                ("company", "1"),
                ("docid", docid),
                ("doctype", "257"),
                ("f_1", name),
                ("f_3", name),
                ("f_62", number),
                ("trashed", "f"),
                ("deactivated", "f"),
            ],
        )
    }

    /// A project; `number`/`date`/`delivery`/`sales_total` empty means unset.
    fn project(
        docid: &str,
        number: &str,
        date: &str,
        delivery: &str,
        sales_total: &str,
        status: &str,
    ) -> String {
        let mut v = vec![
            ("company", "1"),
            ("docid", docid),
            ("doctype", "266"),
            ("f_1", "Projekt"),
            ("f_3", "100"),
            ("f_4", status),
            ("trashed", "f"),
            ("deactivated", "f"),
        ];
        if !number.is_empty() {
            v.push(("f_9", number));
        }
        if !date.is_empty() {
            v.push(("f_12", date));
        }
        v.push((
            "f_6",
            if delivery.is_empty() {
                "0002-11-30"
            } else {
                delivery
            },
        ));
        if !sales_total.is_empty() {
            v.push(("f_23", sales_total));
            v.push(("f_23_c", "64"));
        }
        row_for("l_259", &v)
    }

    #[allow(clippy::too_many_arguments)]
    fn sales(
        docid: &str,
        doctype: &str,
        number: &str,
        project: &str,
        net: &str,
        gross: &str,
        open: &str,
        due: &str,
        owner: &str,
    ) -> String {
        row_for(
            "l_261",
            &[
                ("company", "1"),
                ("docid", docid),
                ("doctype", doctype),
                ("f_1", "100"),
                ("f_2", "2026-06-01"),
                ("f_3", number),
                ("f_7", "64"),
                ("f_8", net),
                ("f_8_c", "64"),
                ("f_10", gross),
                ("f_10_c", "64"),
                ("f_17", open),
                ("f_17_c", "64"),
                ("f_24", owner),
                ("f_25", due),
                ("f_28", project),
                ("trashed", "f"),
                ("deactivated", "f"),
            ],
        )
    }

    fn fixture() -> Fixture {
        let f = Fixture::new();
        f.table(
            "userlist",
            &[user("7", "Maja", "Müller"), user("12", "Jan", "Schmidt")],
        );
        f.table("l_256", &[customer("100", "Nordlicht GmbH", "K-100")]);
        f.table(
            "l_259",
            &[
                project("500", "P-500", "2026-05-01", "", "", "9STCTJQFSQXULCMM"),
                project("510", "P-510", "2026-07-01", "", "", "5"),
                project("520", "P-520", "2026-07-01", "", "", "5"),
                project("530", "P-530", "2026-07-01", "2026-07-31", "", "1"),
                project("540", "P-540", "2026-07-01", "", "300000", "1"),
                project("545", "P-545", "2026-07-01", "", "", "1"),
                project("550", "P-550", "2026-07-01", "", "1000000", "2"),
                project("560", "P-560", "2026-07-01", "", "400000", "2"),
                project("565", "P-565", "2026-07-01", "", "450000", "2"),
            ],
        );
        f.table(
            "l_261",
            &[
                // Overdue, agrees: 1190 gross, 600 allocated, 590 open.
                sales(
                    "701",
                    "285",
                    "RE-701",
                    "500",
                    "1000000",
                    "1190000",
                    "590000",
                    "2026-07-16",
                    "12",
                ),
                // Paid: open 0.
                sales(
                    "702",
                    "285",
                    "RE-702",
                    "500",
                    "200000",
                    "238000",
                    "0",
                    "2026-06-01",
                    "12",
                ),
                // Open, due date unset.
                sales(
                    "703",
                    "285",
                    "RE-703",
                    "500",
                    "100000",
                    "119000",
                    "119000",
                    "0002-11-30",
                    "12",
                ),
                // Overdue, disagrees: 476 gross, 100 allocated, but 476 open.
                sales(
                    "704",
                    "285",
                    "RE-704",
                    "500",
                    "400000",
                    "476000",
                    "476000",
                    "2026-08-01",
                    "12",
                ),
                // Open, not yet due.
                sales(
                    "705",
                    "285",
                    "RE-705",
                    "500",
                    "84030",
                    "100000",
                    "100000",
                    "2026-09-01",
                    "12",
                ),
                // Offer, no invoice: waiting.
                sales(
                    "711",
                    "281",
                    "AN-711",
                    "510",
                    "500000",
                    "595000",
                    "0",
                    "0002-11-30",
                    "7",
                ),
                // Offer and invoice: not waiting.
                sales(
                    "721",
                    "281",
                    "AN-721",
                    "520",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "7",
                ),
                sales(
                    "722",
                    "285",
                    "RE-722",
                    "520",
                    "100000",
                    "119000",
                    "0",
                    "2026-07-01",
                    "7",
                ),
                // Partly invoiced against net 400 (f_23 1000).
                sales(
                    "751",
                    "285",
                    "RE-751",
                    "550",
                    "400000",
                    "476000",
                    "0",
                    "2026-07-01",
                    "7",
                ),
                // Fully invoiced: f_23 400 = net 400.
                sales(
                    "761",
                    "285",
                    "RE-761",
                    "560",
                    "400000",
                    "476000",
                    "0",
                    "2026-07-01",
                    "7",
                ),
                // f_23 450 above net 400, below gross 476.
                sales(
                    "766",
                    "285",
                    "RE-766",
                    "565",
                    "400000",
                    "476000",
                    "0",
                    "2026-07-01",
                    "7",
                ),
            ],
        );
        f.table(
            "l_263",
            &[
                row_for(
                    "l_263",
                    &[
                        ("company", "1"),
                        ("docid", "800"),
                        ("f_1", "7"),
                        ("f_2", "2026-08-01"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_263",
                    &[
                        ("company", "1"),
                        ("docid", "801"),
                        ("f_1", "7"),
                        ("f_2", "2026-08-20"),
                        ("trashed", "f"),
                        ("deactivated", "f"),
                    ],
                ),
            ],
        );
        f.table(
            "l_263_3",
            &[
                row_for(
                    "l_263_3",
                    &[
                        ("parent", "800"),
                        ("itemid", "1"),
                        ("f_3", "540"),
                        ("f_6", "2"),
                        ("f_7", "t"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_263_3",
                    &[
                        ("parent", "801"),
                        ("itemid", "1"),
                        ("f_3", "545"),
                        ("f_6", "2"),
                        ("f_7", "t"),
                        ("deactivated", "f"),
                    ],
                ),
            ],
        );
        f.table(
            "l_264",
            &[row_for(
                "l_264",
                &[
                    ("company", "1"),
                    ("docid", "1000"),
                    ("doctype", "299"),
                    ("f_2", "2026-07-10"),
                    ("f_4", "938000"),
                    ("f_4_c", "64"),
                    ("f_10", "100"),
                    ("trashed", "f"),
                    ("deactivated", "f"),
                ],
            )],
        );
        f.table(
            "l_264_9",
            &[
                row_for(
                    "l_264_9",
                    &[
                        ("parent", "1000"),
                        ("itemid", "1"),
                        ("f_1", "600000"),
                        ("f_1_c", "64"),
                        ("f_2", "701"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_264_9",
                    &[
                        ("parent", "1000"),
                        ("itemid", "2"),
                        ("f_1", "238000"),
                        ("f_1_c", "64"),
                        ("f_2", "702"),
                        ("deactivated", "f"),
                    ],
                ),
                row_for(
                    "l_264_9",
                    &[
                        ("parent", "1000"),
                        ("itemid", "3"),
                        ("f_1", "100000"),
                        ("f_1_c", "64"),
                        ("f_2", "704"),
                        ("deactivated", "f"),
                    ],
                ),
            ],
        );
        f.ingest();
        f
    }

    fn lists() -> BillingLists {
        let f = fixture();
        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        billing_lists(&snap.facts, &snap.reader, "2026-08-13").unwrap()
    }

    fn numbers(p: &ProjectRef) -> String {
        p.number.join("|")
    }

    #[test]
    fn overdue_lists_open_past_due_invoices_and_shows_allocation_disagreement() {
        let l = lists();
        let got: Vec<String> = l
            .past_due_with_balance
            .iter()
            .map(|r| r.invoice.observations[0].number.join("|"))
            .collect();
        assert_eq!(
            got,
            vec!["RE-701", "RE-704"],
            "paid, unset-due and not-yet-due invoices stay out"
        );
        let r701 = &l.past_due_with_balance[0];
        assert_eq!(r701.outstanding_eur.as_deref(), Some("590.00 EUR"));
        assert_eq!(r701.allocated_eur, "600.00 EUR");
        assert_eq!(
            r701.gross_minus_allocated_eur.as_deref(),
            Some("590.00 EUR")
        );
        assert_eq!(r701.allocation_check, "agrees");
        assert_eq!(
            r701.invoice.observations[0].document_owner,
            vec!["Jan Schmidt (#12)"]
        );
        assert_eq!(r701.chaser, "unassigned");
        let p = &r701.projects[0];
        assert_eq!(numbers(p), "P-500");
        assert_eq!(p.status_raw, vec!["9STCTJQFSQXULCMM"]);
        let r704 = &l.past_due_with_balance[1];
        assert_eq!(r704.outstanding_eur.as_deref(), Some("476.00 EUR"));
        assert_eq!(
            r704.gross_minus_allocated_eur.as_deref(),
            Some("376.00 EUR")
        );
        assert_eq!(
            r704.allocation_check, "differs",
            "a disagreement is shown, not resolved"
        );
        assert_eq!(l.past_due_total.total_eur, "1066.00 EUR");
        assert_eq!(l.past_due_total.rows_outside_total, 0);
        let text = format_billing_lists(&l, 0);
        assert!(text.contains("f_17 vs allocations: differs"));
        assert!(text.contains("raw, meaning unknown"));
    }

    #[test]
    fn waiting_lists_offers_on_projects_without_invoice() {
        let l = lists();
        let got: Vec<String> = l
            .offer_without_invoice
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            got,
            vec!["P-510"],
            "a project with an offer and an invoice is not waiting"
        );
        let r = &l.offer_without_invoice[0];
        assert_eq!(r.offered_gross_eur.as_deref(), Some("595.00 EUR"));
        assert_eq!(r.project_f9, vec!["P-510"], "f_9 is shown, not a criterion");
        assert_eq!(r.document_owner, vec!["Maja Müller (#7)"]);
        assert_eq!(l.offer_total.total_eur, "595.00 EUR");
    }

    #[test]
    fn ready_splits_work_without_invoice_from_partly_invoiced_against_net() {
        let l = lists();
        let none: Vec<String> = l
            .work_without_invoice
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            none,
            vec!["P-540", "P-530"],
            "booking after the day does not count"
        );
        assert_eq!(l.work_without_invoice[0].billable_bookings_before_as_of, 1);
        assert_eq!(
            l.work_without_invoice[0].last_booking_date.as_deref(),
            Some("2026-08-01")
        );
        assert_eq!(
            l.work_without_invoice[0].remaining_eur.as_deref(),
            Some("300.00 EUR")
        );
        assert_eq!(l.work_without_invoice[1].delivery_date, vec!["2026-07-31"]);
        assert_eq!(
            l.work_without_invoice[1].remaining_eur, None,
            "f_23 unset: no remaining amount"
        );
        assert_eq!(l.work_total.total_eur, "300.00 EUR");
        assert_eq!(l.work_total.rows_outside_total, 1);

        let part: Vec<String> = l
            .sales_total_above_invoiced_net
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            part,
            vec!["P-550", "P-565"],
            "compared with invoiced net; fully invoiced stays out"
        );
        assert_eq!(
            l.sales_total_above_invoiced_net[0].remaining_eur.as_deref(),
            Some("600.00 EUR")
        );
        assert_eq!(
            l.sales_total_above_invoiced_net[1].remaining_eur.as_deref(),
            Some("50.00 EUR")
        );
        assert_eq!(
            l.sales_total_above_invoiced_net[1]
                .invoiced_gross_eur
                .as_deref(),
            Some("476.00 EUR")
        );
        assert_eq!(l.above_net_total.total_eur, "650.00 EUR");
    }

    #[test]
    fn as_of_must_be_a_day() {
        assert!(parse_as_of("2026-08-13").is_ok());
        assert!(parse_as_of("13.08.2026").is_err());
        assert!(parse_as_of("2026-13-01").is_err());
    }

    // ---- review of 892fa67: forks, unknowns, as-of scope, evidence labels ----

    fn doc_row(
        docid: &str,
        doctype: &str,
        number: &str,
        project: &str,
        net: &str,
        gross: &str,
        open: &str,
        due: &str,
        date: &str,
    ) -> String {
        row_for(
            "l_261",
            &[
                ("company", "1"),
                ("docid", docid),
                ("doctype", doctype),
                ("f_1", "100"),
                ("f_2", date),
                ("f_3", number),
                ("f_7", "64"),
                ("f_8", net),
                ("f_8_c", "64"),
                ("f_10", gross),
                ("f_10_c", "64"),
                ("f_17", open),
                ("f_17_c", "64"),
                ("f_24", "7"),
                ("f_25", due),
                ("f_28", project),
                ("trashed", "f"),
                ("deactivated", "f"),
            ],
        )
    }

    fn payment(docid: &str) -> String {
        row_for(
            "l_264",
            &[
                ("company", "1"),
                ("docid", docid),
                ("doctype", "299"),
                ("f_2", "2026-07-10"),
                ("f_4", "100000"),
                ("f_4_c", "64"),
                ("f_10", "100"),
                ("trashed", "f"),
                ("deactivated", "f"),
            ],
        )
    }

    fn alloc(parent: &str, item: &str, amount: &str, doc: &str) -> String {
        row_for(
            "l_264_9",
            &[
                ("parent", parent),
                ("itemid", item),
                ("f_1", amount),
                ("f_1_c", "64"),
                ("f_2", doc),
                ("deactivated", "f"),
            ],
        )
    }

    fn time_entry(docid: &str, day: &str) -> String {
        row_for(
            "l_263",
            &[
                ("company", "1"),
                ("docid", docid),
                ("f_1", "7"),
                ("f_2", day),
                ("trashed", "f"),
                ("deactivated", "f"),
            ],
        )
    }

    fn booking_row(parent: &str, project: &str, hours: &str, billable: &str) -> String {
        row_for(
            "l_263_3",
            &[
                ("parent", parent),
                ("itemid", "1"),
                ("f_3", project),
                ("f_6", hours),
                ("f_7", billable),
                ("deactivated", "f"),
            ],
        )
    }

    fn base(f: &Fixture) {
        f.table("userlist", &[user("7", "Maja", "Müller")]);
        f.table("l_256", &[customer("100", "Nordlicht GmbH", "K-100")]);
    }

    fn read(f: &Fixture) -> BillingLists {
        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        billing_lists(&snap.facts, &snap.reader, "2026-08-13").unwrap()
    }

    /// Review 1: an unknown or competing invoice net never becomes a definite remaining amount.
    #[test]
    fn unknown_or_competing_invoice_net_stays_outside_remaining_total() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[
                project("900", "P-900", "2026-07-01", "", "1000000", "2"),
                project("910", "P-910", "2026-07-01", "", "1000000", "2"),
            ],
        );
        let unknown_net = doc_row(
            "901",
            "285",
            "RE-901",
            "900",
            "\\N",
            "\\N",
            "0",
            "2026-07-01",
            "2026-06-01",
        );
        f.table(
            "l_261",
            &[
                unknown_net.clone(),
                doc_row(
                    "911",
                    "285",
                    "RE-911",
                    "910",
                    "400000",
                    "476000",
                    "0",
                    "2026-07-01",
                    "2026-06-01",
                ),
            ],
        );
        f.ingest();
        f.table(
            "l_261",
            &[
                unknown_net,
                doc_row(
                    "911",
                    "285",
                    "RE-911",
                    "910",
                    "1000000",
                    "1190000",
                    "0",
                    "2026-07-01",
                    "2026-06-01",
                ),
            ],
        );
        f.ingest();
        let l = read(&f);
        assert_eq!(
            l.above_net_total.total_eur, "0.00 EUR",
            "no definite remaining amount"
        );
        for r in &l.sales_total_above_invoiced_net {
            assert_eq!(
                r.remaining_eur, None,
                "{:?}: unknown or forked net gives no remaining amount",
                r.project.number
            );
        }
        let shown: Vec<String> = l
            .above_net_forked_or_unknown
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            shown.len(),
            2,
            "both stay visible as forked or unknown: {shown:?}"
        );
        assert!(shown.contains(&"P-900".to_owned()) && shown.contains(&"P-910".to_owned()));
        assert_eq!(l.above_net_total.forked_or_unknown_rows, 2);
    }

    /// Review 2: competing or unknown allocation amounts never count as agreement.
    #[test]
    fn competing_or_unknown_allocations_never_agree() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("500", "P-500", "2026-05-01", "", "", "1")],
        );
        f.table(
            "l_261",
            &[
                doc_row(
                    "920",
                    "285",
                    "RE-920",
                    "500",
                    "84030",
                    "100000",
                    "80000",
                    "2026-07-01",
                    "2026-06-01",
                ),
                doc_row(
                    "921",
                    "285",
                    "RE-921",
                    "500",
                    "84030",
                    "100000",
                    "100000",
                    "2026-07-01",
                    "2026-06-01",
                ),
                doc_row(
                    "922",
                    "285",
                    "RE-922",
                    "500",
                    "84030",
                    "100000",
                    "80000",
                    "2026-07-01",
                    "2026-06-01",
                ),
                doc_row(
                    "923",
                    "285",
                    "RE-923",
                    "500",
                    "84030",
                    "100000",
                    "60000",
                    "2026-07-01",
                    "2026-06-01",
                ),
            ],
        );
        f.table("l_264", &[payment("1000")]);
        f.table(
            "l_264_9",
            &[
                alloc("1000", "1", "20000", "920"),
                alloc("1000", "2", "\\N", "921"),
                alloc("1000", "3", "20000", "922"),
            ],
        );
        f.ingest();
        f.table(
            "l_264_9",
            &[
                alloc("1000", "1", "40000", "920"),
                alloc("1000", "2", "\\N", "921"),
                alloc("1000", "3", "40000", "923"),
            ],
        );
        f.ingest();
        let l = read(&f);
        let got: Vec<(String, bool)> = l
            .past_due_with_balance
            .iter()
            .map(|r| {
                (
                    r.invoice.observations[0].number.join("|"),
                    r.allocation_check == "agrees",
                )
            })
            .collect();
        let r920 = l
            .past_due_with_balance
            .iter()
            .find(|r| r.invoice.observations[0].number == ["RE-920"])
            .unwrap();
        assert_eq!(
            r920.allocated_eur, "0.00 EUR",
            "a forked amount is not summed"
        );
        let amounts: Vec<Vec<String>> = r920.uncertain_allocations[0]
            .observations
            .iter()
            .map(|o| o.amount_eur.clone())
            .collect();
        assert_eq!(
            amounts.len(),
            2,
            "each observed amount stays visible: {amounts:?}"
        );
        assert!(
            amounts.contains(&vec!["20.00 EUR".to_owned()])
                && amounts.contains(&vec!["40.00 EUR".to_owned()])
        );
        let r923 = l
            .past_due_with_balance
            .iter()
            .find(|r| r.invoice.observations[0].number == ["RE-923"])
            .unwrap();
        let to: Vec<(Vec<String>, Vec<String>)> = r923.uncertain_allocations[0]
            .observations
            .iter()
            .map(|o| (o.destinations.clone(), o.amount_eur.clone()))
            .collect();
        assert!(
            to.contains(&(vec!["RE-923".to_owned()], vec!["40.00 EUR".to_owned()])),
            "destination kept with its amount: {to:?}"
        );
        assert!(
            to.contains(&(vec!["RE-922".to_owned()], vec!["20.00 EUR".to_owned()])),
            "destination kept with its amount: {to:?}"
        );
        for (number, agrees) in &got {
            assert!(
                !agrees,
                "{number}: agreement needs complete, unambiguous allocation evidence"
            );
        }
        assert_eq!(got.len(), 4, "all four stay visible: {got:?}");
    }

    /// Review 3: classify on one observation; a fork is shown, not merged.
    #[test]
    fn forked_invoice_heads_are_classified_per_observation() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[
                project("930", "P-930", "2026-05-01", "", "", "1"),
                project("932", "P-932", "2026-05-01", "", "", "1"),
            ],
        );
        // Observation A: paid and past due. Observation B: open, due next month.
        f.table(
            "l_261",
            &[
                doc_row(
                    "931",
                    "285",
                    "RE-931",
                    "930",
                    "84030",
                    "100000",
                    "0",
                    "2026-07-01",
                    "2026-06-01",
                ),
                doc_row(
                    "933",
                    "285",
                    "RE-933",
                    "932",
                    "84030",
                    "100000",
                    "100000",
                    "2026-07-01",
                    "2026-06-01",
                ),
            ],
        );
        f.ingest();
        f.table(
            "l_261",
            &[
                doc_row(
                    "931",
                    "285",
                    "RE-931",
                    "930",
                    "84030",
                    "100000",
                    "100000",
                    "2026-09-15",
                    "2026-06-01",
                ),
                doc_row(
                    "933",
                    "281",
                    "RE-933",
                    "932",
                    "84030",
                    "100000",
                    "0",
                    "0002-11-30",
                    "2026-06-01",
                ),
            ],
        );
        f.ingest();
        let l = read(&f);
        assert!(
            !l.past_due_with_balance
                .iter()
                .chain(l.past_due_forked_or_unknown.iter())
                .any(|r| r
                    .invoice
                    .observations
                    .iter()
                    .any(|o| o.number == ["RE-931"])),
            "neither observation of RE-931 is past due with a balance"
        );
        assert_eq!(
            l.past_due_forked_or_unknown.len(),
            1,
            "RE-933 is shown as forked"
        );
        assert_eq!(
            l.past_due_forked_or_unknown[0].invoice.observations.len(),
            2
        );
        assert!(
            l.offer_without_invoice.is_empty(),
            "a forked document is not a definite offer"
        );
        assert_eq!(l.offer_forked_or_unknown.len(), 1);
        assert_eq!(
            l.past_due_total.total_eur, "0.00 EUR",
            "a forked invoice is not in the definite total"
        );
        assert!(format_billing_lists(&l, 0).contains("forked or unknown"));
    }

    /// Review 4: the outputs say what --as-of fences; impossible days are refused.
    #[test]
    fn as_of_scope_is_stated_and_impossible_days_refused() {
        assert!(parse_as_of("2026-02-31").is_err());
        assert!(parse_as_of("2026-02-29").is_err());
        assert!(parse_as_of("2024-02-29").is_ok());
        assert!(parse_as_of("2026-04-31").is_err());
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("940", "P-940", "2026-05-01", "", "", "1")],
        );
        f.table(
            "l_261",
            &[
                doc_row(
                    "941",
                    "281",
                    "AN-941",
                    "940",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "2026-06-01",
                ),
                doc_row(
                    "942",
                    "285",
                    "RE-942",
                    "940",
                    "100000",
                    "119000",
                    "119000",
                    "2026-10-01",
                    "2026-09-01",
                ),
            ],
        );
        f.ingest();
        let l = read(&f);
        let text = format_billing_lists(&l, 0);
        assert!(text.contains("observed 2026-08-13 09:00:01"), "{text}");
        assert!(
            text.contains("as recorded when the source was observed"),
            "{text}"
        );
        let json = serde_json::to_value(&l).unwrap();
        assert_eq!(json["source_observed_latest"], "2026-08-13 09:00:01");
        assert!(json["as_of_scope"]
            .as_str()
            .unwrap()
            .contains("due dates, booking dates and delivery dates"));
    }

    /// Labels describe evidence; other doctypes and bookings are signals.
    #[test]
    fn labels_describe_evidence_and_other_doctypes_are_signals() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[
                project("950", "P-950", "2026-05-01", "", "", "1"),
                project("951", "P-951", "2026-05-01", "", "", "1"),
                project("952", "P-952", "2026-05-01", "", "", "1"),
                project("960", "P-960", "2026-05-01", "", "1000000", "1"),
                project("970", "P-970", "2026-05-01", "", "", "1"),
            ],
        );
        f.table(
            "l_261",
            &[
                doc_row(
                    "953",
                    "281",
                    "AN-953",
                    "952",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "2026-06-01",
                ),
                doc_row(
                    "954",
                    "283",
                    "AB-954",
                    "952",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "2026-06-10",
                ),
                doc_row(
                    "961",
                    "285",
                    "RE-961",
                    "960",
                    "1000000",
                    "1190000",
                    "0",
                    "2026-07-01",
                    "2026-06-01",
                ),
                doc_row(
                    "962",
                    "286",
                    "GS-962",
                    "960",
                    "300000",
                    "357000",
                    "0",
                    "0002-11-30",
                    "2026-06-15",
                ),
                doc_row(
                    "971",
                    "281",
                    "AN-971",
                    "970",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "2026-06-01",
                ),
                doc_row(
                    "972",
                    "337QKSHEYMXEQUSSPAP",
                    "RE-ENTWURF",
                    "970",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "2026-06-20",
                ),
            ],
        );
        f.table(
            "l_263",
            &[
                time_entry("800", "2026-08-01"),
                time_entry("801", "2026-08-01"),
            ],
        );
        f.table(
            "l_263_3",
            &[
                booking_row("800", "950", "2", "f"),
                booking_row("801", "951", "0", "t"),
            ],
        );
        f.ingest();
        let l = read(&f);
        let text = format_billing_lists(&l, 0);
        for implied in [
            "Waiting on approval",
            "Ready to invoice",
            "Overdue invoices",
        ] {
            assert!(
                !text.contains(implied),
                "label implies more than the evidence: {implied}"
            );
        }
        assert!(text.contains("payment unverified"));
        assert!(text.contains("Offer with no invoice recorded"));
        assert!(text.contains("Work recorded"));
        assert!(text.contains("order confirmation recorded"));
        assert!(text.contains("draft invoice recorded"));
        let ready: Vec<String> = l
            .work_without_invoice
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert!(
            !ready.contains(&"P-950".to_owned()),
            "a non-billable booking is not work recorded"
        );
        assert!(
            !ready.contains(&"P-951".to_owned()),
            "a zero-hour booking is not work recorded"
        );
        let part: Vec<(String, Option<String>)> = l
            .sales_total_above_invoiced_net
            .iter()
            .map(|r| (numbers(&r.project), r.remaining_eur.clone()))
            .collect();
        assert_eq!(
            part,
            vec![("P-960".to_owned(), Some("300.00 EUR".to_owned()))],
            "credit notes reduce invoiced net"
        );
    }

    #[test]
    fn absent_f17_is_listed_as_unknown_while_recorded_zero_is_settled() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("700", "P-700", "2026-05-01", "", "", "1")],
        );
        f.table(
            "l_261",
            &[
                // Settled past-due invoice with recorded f_17 = 0.00 EUR -> skipped.
                doc_row(
                    "701",
                    "285",
                    "RE-701-ZERO",
                    "700",
                    "100000",
                    "119000",
                    "0",
                    "2026-07-01",
                    "2026-06-01",
                ),
                // Past-due invoice with SQL NULL f_17 -> unknown, must be listed in past_due_forked_or_unknown.
                doc_row(
                    "702",
                    "285",
                    "RE-702-NULL",
                    "700",
                    "100000",
                    "119000",
                    "\\N",
                    "2026-07-01",
                    "2026-06-01",
                ),
                // Future-due invoice with SQL NULL f_17 -> not past due yet, skipped.
                doc_row(
                    "703",
                    "285",
                    "RE-703-FUTURE",
                    "700",
                    "100000",
                    "119000",
                    "\\N",
                    "2026-09-01",
                    "2026-08-01",
                ),
            ],
        );
        f.ingest();
        let l = read(&f);
        assert!(l.past_due_with_balance.is_empty());
        assert_eq!(
            l.past_due_forked_or_unknown.len(),
            1,
            "absent f_17 on past-due invoice must appear in past_due_forked_or_unknown"
        );
        assert_eq!(
            l.past_due_forked_or_unknown[0].invoice.observations[0].number,
            vec!["RE-702-NULL".to_owned()]
        );
        assert!(
            l.past_due_forked_or_unknown[0]
                .uncertain
                .iter()
                .any(|u| u.contains("f_17") || u.contains("outstanding")),
            "uncertain reason must name missing outstanding balance: {:?}",
            l.past_due_forked_or_unknown[0].uncertain
        );
    }

    #[test]
    fn credit_only_project_never_enters_sales_above_invoiced_net() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("710", "P-710-CREDIT-ONLY", "2026-05-01", "2026-07-01", "1000000", "1")],
        );
        f.table(
            "l_261",
            &[doc_row(
                "711",
                "286",
                "GS-711",
                "710",
                "200000",
                "238000",
                "0",
                "0002-11-30",
                "2026-07-05",
            )],
        );
        f.ingest();
        let l = read(&f);
        assert_eq!(
            l.work_without_invoice.len(),
            1,
            "credit-only project with work/delivery stays in work_without_invoice"
        );
        assert!(
            l.sales_total_above_invoiced_net.is_empty() && l.above_net_forked_or_unknown.is_empty(),
            "credit-only project with zero invoices must never enter sales_total_above_invoiced_net"
        );
    }

    #[test]
    fn mixed_definite_and_forked_offers_stay_out_of_definite_subtotal() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("720", "P-720-MIXED-OFFER", "2026-05-01", "", "", "1")],
        );
        let offer_definite = doc_row(
            "721",
            "281",
            "AN-721",
            "720",
            "1000000",
            "1190000",
            "0",
            "0002-11-30",
            "2026-06-01",
        );
        f.table(
            "l_261",
            &[
                offer_definite.clone(),
                doc_row(
                    "722",
                    "281",
                    "AN-722",
                    "720",
                    "500000",
                    "595000",
                    "0",
                    "0002-11-30",
                    "2026-06-10",
                ),
            ],
        );
        f.ingest();
        f.table(
            "l_261",
            &[
                offer_definite,
                doc_row(
                    "722",
                    "281",
                    "AN-722",
                    "720",
                    "750000",
                    "892500",
                    "0",
                    "0002-11-30",
                    "2026-06-10",
                ),
            ],
        );
        f.ingest();
        let l = read(&f);
        assert!(
            l.offer_without_invoice.is_empty(),
            "project with one definite + one forked offer must not be reported as definite"
        );
        assert_eq!(l.offer_total.rows, 0);
        assert_eq!(l.offer_total.total_eur, "0.00 EUR");
        assert_eq!(l.offer_forked_or_unknown.len(), 1);
        assert_eq!(l.offer_forked_or_unknown[0].offered_gross_eur, None);
        assert!(
            l.offer_forked_or_unknown[0]
                .uncertain
                .iter()
                .any(|u| u.contains("AN-722")),
            "forked offer must be named in uncertain reasons: {:?}",
            l.offer_forked_or_unknown[0].uncertain
        );
    }

    #[test]
    fn sole_forked_invoice_does_not_report_zero_invoices_or_zero_eur() {
        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("730", "P-730-SOLE-FORK", "2026-05-01", "2026-07-01", "1000000", "2")],
        );
        f.table(
            "l_261",
            &[doc_row(
                "731",
                "285",
                "RE-731",
                "730",
                "400000",
                "476000",
                "0",
                "2026-07-20",
                "2026-07-05",
            )],
        );
        f.ingest();
        f.table(
            "l_261",
            &[doc_row(
                "731",
                "285",
                "RE-731",
                "730",
                "800000",
                "952000",
                "0",
                "2026-07-20",
                "2026-07-05",
            )],
        );
        f.ingest();
        let l = read(&f);
        assert_eq!(l.above_net_forked_or_unknown.len(), 1);
        let row = &l.above_net_forked_or_unknown[0];
        assert_eq!(
            row.invoiced_net_eur, None,
            "sole forked invoice must not display as 0.00 EUR invoiced net"
        );
        assert_eq!(
            row.invoiced_gross_eur, None,
            "sole forked invoice must not display as 0.00 EUR invoiced gross"
        );
        assert_eq!(
            row.uncertain_invoices, 1,
            "sole forked invoice must be counted in uncertain_invoices"
        );
        let text = format_billing_lists(&l, 0);
        assert!(text.contains("unknown") && text.contains("1 forked/unknown"));
    }

    #[test]
    fn billing_lists_surface_recorded_decisions_and_conflicts_without_agreed_label() {
        use crate::revolver::decisions::{decide, DecisionRequest, Verdict};

        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[
                project("740", "P-740-INV", "2026-05-01", "", "", "1"),
                project("741", "P-741-OFFER", "2026-05-01", "", "", "1"),
                project("742", "P-742-WORK", "2026-05-01", "2026-07-01", "500000", "1"),
            ],
        );
        f.table(
            "l_261",
            &[
                doc_row(
                    "745",
                    "285",
                    "RE-745",
                    "740",
                    "100000",
                    "119000",
                    "119000",
                    "2026-07-01",
                    "2026-06-01",
                ),
                doc_row(
                    "746",
                    "281",
                    "AN-746",
                    "741",
                    "200000",
                    "238000",
                    "0",
                    "0002-11-30",
                    "2026-06-05",
                ),
            ],
        );
        f.ingest();

        // Initially all leads are unreviewed.
        let before = read(&f);
        assert_eq!(before.past_due_with_balance.len(), 1);
        assert!(before.past_due_with_balance[0].decision_subjects.is_empty());
        assert!(before.offer_without_invoice[0].decision_subjects.is_empty());
        assert!(before.work_without_invoice[0].decision_subjects.is_empty());
        assert!(format_billing_lists(&before, 0).contains("decisions: unreviewed"));

        let inv_anchor = Id::from_hex(&before.past_due_with_balance[0].invoice.anchor).unwrap();
        let offer_proj_anchor = Id::from_hex(&before.offer_without_invoice[0].project.anchor).unwrap();
        let work_proj_anchor = Id::from_hex(&before.work_without_invoice[0].project.anchor).unwrap();

        let ts = |s: &str| parse_timestamp(s).unwrap();
        // Single-author decision on invoice.
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: inv_anchor,
                kind: LeadKind::Invoice,
                verdict: Verdict::PaidElsewhere,
                confirmed_outstanding: None,
                author: "Marcel".to_owned(),
                author_id: None,
                informant: None,
                basis: "checked DATEV".to_owned(),
                decided_at: ts("2026-08-14 09:00:00"),
            },
        )
        .unwrap();
        // Offer decision with informant.
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: offer_proj_anchor,
                kind: LeadKind::Offer,
                verdict: Verdict::Dropped,
                confirmed_outstanding: None,
                author: "liora-gpt".to_owned(),
                author_id: None,
                informant: Some("Anna".to_owned()),
                basis: "asked Anna on Teams".to_owned(),
                decided_at: ts("2026-08-14 09:05:00"),
            },
        )
        .unwrap();
        // Conflicting decisions on work project.
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: work_proj_anchor,
                kind: LeadKind::Work,
                verdict: Verdict::StillToInvoice,
                confirmed_outstanding: None,
                author: "Marcel".to_owned(),
                author_id: None,
                informant: None,
                basis: "hours still billable".to_owned(),
                decided_at: ts("2026-08-14 09:10:00"),
            },
        )
        .unwrap();
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: work_proj_anchor,
                kind: LeadKind::Work,
                verdict: Verdict::IntentionallyUnbilled,
                confirmed_outstanding: None,
                author: "Michaela".to_owned(),
                author_id: None,
                informant: None,
                basis: "goodwill waiver".to_owned(),
                decided_at: ts("2026-08-14 09:15:00"),
            },
        )
        .unwrap();

        let after = read(&f);
        // Leads stay visible; decisions never hide rows.
        assert_eq!(after.past_due_with_balance.len(), 1);
        assert_eq!(after.past_due_with_balance[0].decision_subjects.len(), 1);
        let inv_subj = &after.past_due_with_balance[0].decision_subjects[0];
        assert_eq!(inv_subj.subject, before.past_due_with_balance[0].invoice.anchor);
        assert_eq!(inv_subj.kind, LeadKind::Invoice);
        assert_eq!(inv_subj.recorded_decisions.len(), 1);
        assert_eq!(inv_subj.recorded_decisions[0].verdict, Verdict::PaidElsewhere);
        assert_eq!(inv_subj.decision_disagreement, None);

        assert_eq!(after.offer_without_invoice.len(), 1);
        assert_eq!(after.offer_without_invoice[0].decision_subjects.len(), 1);
        let offer_subj = &after.offer_without_invoice[0].decision_subjects[0];
        assert_eq!(offer_subj.subject, before.offer_without_invoice[0].project.anchor);
        assert_eq!(offer_subj.kind, LeadKind::Offer);
        assert_eq!(offer_subj.recorded_decisions.len(), 1);
        assert_eq!(
            offer_subj.recorded_decisions[0].informants,
            vec!["Anna".to_owned()]
        );

        assert_eq!(after.work_without_invoice.len(), 1);
        assert_eq!(after.work_without_invoice[0].decision_subjects.len(), 1);
        let work_subj = &after.work_without_invoice[0].decision_subjects[0];
        assert_eq!(work_subj.subject, before.work_without_invoice[0].project.anchor);
        assert_eq!(work_subj.kind, LeadKind::Work);
        assert_eq!(work_subj.recorded_decisions.len(), 2);
        assert_eq!(
            work_subj.decision_disagreement.as_deref(),
            Some("verdicts differ")
        );

        let text = format_billing_lists(&after, 0);
        assert!(text.contains(&inv_subj.subject) && text.contains("paid-elsewhere"));
        assert!(text.contains(&offer_subj.subject) && text.contains("asked Anna on Teams"));
        assert!(
            text.contains(&format!(
                "decision conflict (work on project P-742-WORK [{}]): verdicts differ",
                work_subj.subject
            )),
            "expected subject-scoped work conflict in text:\n{text}"
        );
        assert!(
            !text.to_ascii_lowercase().contains("agreed"),
            "private scratch billing list must not emit an Agreed label:\n{text}"
        );
    }

    #[test]
    fn sibling_offers_with_different_verdicts_are_compatible_and_text_preserves_subject_ids() {
        use crate::revolver::decisions::{decide, DecisionRequest, Verdict};

        let f = Fixture::new();
        base(&f);
        f.table(
            "l_259",
            &[project("750", "P-750-SIBLING-OFFERS", "2026-05-01", "", "", "1")],
        );
        f.table(
            "l_261",
            &[
                doc_row(
                    "751",
                    "281",
                    "AN-751",
                    "750",
                    "100000",
                    "119000",
                    "0",
                    "0002-11-30",
                    "2026-06-05",
                ),
                doc_row(
                    "752",
                    "281",
                    "AN-752",
                    "750",
                    "150000",
                    "178500",
                    "0",
                    "0002-11-30",
                    "2026-06-12",
                ),
            ],
        );
        f.ingest();

        let before = read(&f);
        assert_eq!(before.offer_without_invoice.len(), 1);
        let row = &before.offer_without_invoice[0];
        assert_eq!(row.offers.len(), 2);
        let proj_hex = row.project.anchor.clone();
        let offer_a_hex = row
            .offers
            .iter()
            .find(|o| o.observations[0].number == vec!["AN-751"])
            .unwrap()
            .anchor
            .clone();
        let offer_b_hex = row
            .offers
            .iter()
            .find(|o| o.observations[0].number == vec!["AN-752"])
            .unwrap()
            .anchor
            .clone();
        let proj_anchor = Id::from_hex(&proj_hex).unwrap();
        let offer_a = Id::from_hex(&offer_a_hex).unwrap();
        let offer_b = Id::from_hex(&offer_b_hex).unwrap();

        let ts = |s: &str| parse_timestamp(s).unwrap();
        // Compatible decisions across distinct subjects on one project:
        // AN-751 dropped, sibling AN-752 still-open, plus a project-level note.
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: offer_a,
                kind: LeadKind::Offer,
                verdict: Verdict::Dropped,
                confirmed_outstanding: None,
                author: "Marcel".to_owned(),
                author_id: None,
                informant: None,
                basis: "superseded by revised offer AN-752".to_owned(),
                decided_at: ts("2026-08-14 10:00:00"),
            },
        )
        .unwrap();
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: offer_b,
                kind: LeadKind::Offer,
                verdict: Verdict::StillOpen,
                confirmed_outstanding: None,
                author: "Michaela".to_owned(),
                author_id: None,
                informant: None,
                basis: "client reviewing revised offer AN-752".to_owned(),
                decided_at: ts("2026-08-14 10:05:00"),
            },
        )
        .unwrap();
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: proj_anchor,
                kind: LeadKind::Offer,
                verdict: Verdict::StillOpen,
                confirmed_outstanding: None,
                author: "liora-gpt".to_owned(),
                author_id: None,
                informant: Some("Anna".to_owned()),
                basis: "project awaits revised quote sign-off".to_owned(),
                decided_at: ts("2026-08-14 10:10:00"),
            },
        )
        .unwrap();

        let compatible = read(&f);
        assert_eq!(compatible.offer_without_invoice.len(), 1);
        assert_eq!(compatible.offer_total.total_eur, "297.50 EUR");
        let compat_subjects = &compatible.offer_without_invoice[0].decision_subjects;
        assert_eq!(
            compat_subjects.len(),
            3,
            "project and each sibling offer must remain distinct subjects: {compat_subjects:?}"
        );
        assert!(
            compat_subjects
                .iter()
                .all(|s| s.kind == LeadKind::Offer && s.decision_disagreement.is_none()),
            "compatible verdicts on distinct subjects must have zero disagreement: {compat_subjects:?}"
        );
        let subj_a = compat_subjects.iter().find(|s| s.subject == offer_a_hex).unwrap();
        let subj_b = compat_subjects.iter().find(|s| s.subject == offer_b_hex).unwrap();
        let subj_p = compat_subjects.iter().find(|s| s.subject == proj_hex).unwrap();
        assert_eq!(subj_a.recorded_decisions[0].verdict, Verdict::Dropped);
        assert_eq!(subj_b.recorded_decisions[0].verdict, Verdict::StillOpen);
        assert_eq!(subj_p.recorded_decisions[0].verdict, Verdict::StillOpen);
        let compat_text = format_billing_lists(&compatible, 0);
        assert!(
            !compat_text.contains("decision conflict"),
            "compatible decisions on sibling offers must not report a conflict:\n{compat_text}"
        );
        assert!(
            compat_text.contains(&offer_a_hex)
                && compat_text.contains(&offer_b_hex)
                && compat_text.contains(&proj_hex),
            "text output must preserve each subject id ({proj_hex}, {offer_a_hex}, {offer_b_hex}):\n{compat_text}"
        );

        // Now add a genuine conflict on AN-751 only; AN-752 and project remain conflict-free.
        decide(
            &f.pile,
            Some(&f.key),
            f.collection,
            &DecisionRequest {
                subject: offer_a,
                kind: LeadKind::Offer,
                verdict: Verdict::StillOpen,
                confirmed_outstanding: None,
                author: "Anna".to_owned(),
                author_id: None,
                informant: None,
                basis: "client asked about original option AN-751".to_owned(),
                decided_at: ts("2026-08-14 10:15:00"),
            },
        )
        .unwrap();

        let conflicted = read(&f);
        let conf_subjects = &conflicted.offer_without_invoice[0].decision_subjects;
        assert_eq!(conf_subjects.len(), 3);
        let conf_a = conf_subjects.iter().find(|s| s.subject == offer_a_hex).unwrap();
        let conf_b = conf_subjects.iter().find(|s| s.subject == offer_b_hex).unwrap();
        let conf_p = conf_subjects.iter().find(|s| s.subject == proj_hex).unwrap();
        assert_eq!(conf_a.decision_disagreement.as_deref(), Some("verdicts differ"));
        assert_eq!(conf_b.decision_disagreement, None);
        assert_eq!(conf_p.decision_disagreement, None);
        let conflict_text = format_billing_lists(&conflicted, 0);
        let conflict_lines: Vec<&str> = conflict_text
            .lines()
            .filter(|line| line.contains("decision conflict"))
            .collect();
        assert_eq!(
            conflict_lines.len(),
            1,
            "expected exactly one subject conflict line:\n{conflict_text}"
        );
        assert!(
            conflict_lines[0].contains(&offer_a_hex)
                && !conflict_lines[0].contains(&offer_b_hex)
                && !conflict_lines[0].contains(&proj_hex),
            "conflict must name only AN-751 ({offer_a_hex}), got: {}",
            conflict_lines[0]
        );
        assert!(
            !conflict_text.to_ascii_lowercase().contains("agreed"),
            "private scratch billing list must not emit an Agreed label:\n{conflict_text}"
        );
    }

    /// The ordinary hosted caller reads the Revolver records routed to its
    /// workspace with the same reader as the CLI, bounded, and another
    /// workspace on the same pile sees none of them.
    #[test]
    fn hosted_past_due_reads_the_routed_workspace_bounded_and_isolated() {
        use crate::bookkeeping::{mcp::Erp, DEFAULT_SCOPE_ID};
        use anybytes::Bytes;
        use faculties::mcp::Faculty;
        use faculties::out::{Out, Part};
        use faculties::storage::Storage;
        use serde_json::{json, Value};
        use std::collections::BTreeMap;
        use triblespace::core::collection::policy::private_policy;

        let f = fixture();
        // A second observation of RE-701 at the same stamp with another
        // balance, and a past-due invoice whose balance is not recorded.
        f.table(
            "l_261",
            &[
                sales("701", "285", "RE-701", "500", "1000000", "1190000", "490000", "2026-07-16", "12"),
                sales("706", "285", "RE-706", "500", "100000", "119000", "\\N", "2026-07-20", "12"),
            ],
        );
        f.ingest();
        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        let cli = past_due(&snap.facts, &snap.reader, "2026-08-13", 50).unwrap();
        drop(snap);

        let storage = Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
        let other = storage
            .with_pile(|pile, signer| {
                Ok(pile
                    .collection("synthetic workspace B erp", private_policy(signer.verifying_key()))?
                    .handle())
            })
            .unwrap();
        let workspace = |handle| {
            Erp::with_storage(
                storage
                    .clone()
                    .with_collections(BTreeMap::from([(DEFAULT_SCOPE_ID, handle)])),
            )
        };
        let (a, b) = (workspace(f.collection), workspace(other));
        let ask = |erp: &Erp, args: Value| -> Value {
            let mut text = String::new();
            erp.call(
                "erp_revolver_past_due",
                Bytes::from(serde_json::to_vec(&args).unwrap()),
                &mut Out::new(&mut |part| {
                    if let Part::Text { text: value } = part {
                        text.push_str(&value);
                    }
                    Ok(())
                }),
            )
            .unwrap();
            serde_json::from_str(&text).unwrap()
        };
        let before = fs::read(&f.pile).unwrap();
        let hosted = ask(&a, json!({"as_of": "2026-08-13"}));
        assert_eq!(hosted, serde_json::to_value(&cli).unwrap(), "hosted and CLI read the same records alike");

        let numbers = |rows: &Value| -> Vec<String> {
            rows.as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    let mut n: Vec<String> = r["invoice"]["observations"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .flat_map(|o| o["number"].as_array().unwrap().iter())
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    n.dedup();
                    n.join("|")
                })
                .collect()
        };
        assert_eq!(numbers(&hosted["definite"]), ["RE-704"], "paid, not-yet-due and unset-due stay out");
        assert_eq!(hosted["definite"][0]["allocation_check"], "differs");
        assert_eq!(hosted["definite"][0]["outstanding_eur"], "476.00 EUR");
        let unsure = numbers(&hosted["forked_or_unknown"]);
        assert_eq!(
            unsure.iter().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from(["RE-701".to_owned(), "RE-706".to_owned()]),
            "listed apart, ordered by record"
        );
        let row = |n: &str| &hosted["forked_or_unknown"][unsure.iter().position(|u| u == n).unwrap()];
        let forked = row("RE-701");
        let balances: BTreeSet<String> = forked["invoice"]["observations"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|o| o["outstanding_eur"].as_array().unwrap().iter())
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            balances,
            BTreeSet::from(["490.00 EUR".to_owned(), "590.00 EUR".to_owned()]),
            "both competing balances are shown, neither chosen"
        );
        assert!(forked["outstanding_eur"].is_null());
        assert!(row("RE-706")["uncertain"][0]
            .as_str()
            .unwrap()
            .contains("not recorded"));
        assert_eq!(
            hosted["total"],
            json!({"rows": 1, "total_eur": "476.00 EUR", "rows_outside_total": 0, "forked_or_unknown_rows": 2})
        );
        assert!(hosted["scope"].as_str().unwrap().contains("never establishes"));
        assert!(hosted["as_of_scope"].as_str().unwrap().contains("as recorded when the source was observed"));
        assert!(hosted["source_observed_latest"].is_string());

        let bounded = ask(&a, json!({"as_of": "2026-08-13", "limit": 1}));
        assert_eq!(numbers(&bounded["forked_or_unknown"]), [unsure[0].clone()], "the first row by record");
        assert_eq!(bounded["forked_or_unknown_not_shown"], 1);
        assert_eq!(bounded["definite_not_shown"], 0);
        assert_eq!(bounded["total"], hosted["total"], "the total covers rows left out");

        let earlier = ask(&a, json!({"as_of": "2026-07-17"}));
        assert_eq!(numbers(&earlier["definite"]), Vec::<String>::new(), "RE-704 is due on 2026-08-01");
        assert_eq!(numbers(&earlier["forked_or_unknown"]), ["RE-701"], "RE-706 is due on 2026-07-20");

        let empty = ask(&b, json!({"as_of": "2026-08-13"}));
        assert_eq!(empty["definite"], json!([]));
        assert_eq!(empty["forked_or_unknown"], json!([]));
        assert!(empty["source_observed_latest"].is_null(), "B holds no Revolver observation");
        assert_eq!(empty["total"]["rows"], 0);
        storage.close().unwrap();
        assert_eq!(fs::read(&f.pile).unwrap(), before, "reads write nothing");
    }

    /// A legacy observation recorded without a stamp is still a head: its
    /// invoices are read and listed, while source_observed_* stay absent.
    /// So an absent stamp never means the workspace holds no Revolver records.
    #[test]
    fn unstamped_legacy_heads_are_listed_without_an_observed_stamp() {
        use super::super::IntervalValue;
        use super::super::schema::KIND_SNAPSHOT;
        let f = fixture();
        let snap = read_snapshot(&f.pile, Some(&f.key), f.collection).unwrap();
        let stamped = past_due(&snap.facts, &snap.reader, "2026-08-13", 50).unwrap();
        assert!(stamped.source_observed_latest.is_some());
        let mut stamps = TribleSet::new();
        for (snapshot, at) in find!(
            (snapshot: Id, at: IntervalValue),
            pattern!(&snap.facts, [{ ?snapshot @ metadata::tag: &KIND_SNAPSHOT, metadata::created_at: ?at }])
        ) {
            stamps += entity! { ExclusiveId::force_ref(&snapshot) @ metadata::created_at: at };
        }
        assert!(!stamps.is_empty(), "the fixture's snapshots carry stamps to remove");
        let legacy = snap.facts.difference(&stamps);
        assert!(!exists!(pattern!(&legacy, [{ _?s @ metadata::tag: &KIND_SNAPSHOT, metadata::created_at: _?at }])));
        let unstamped = past_due(&legacy, &snap.reader, "2026-08-13", 50).unwrap();
        assert_eq!(unstamped.source_observed_earliest, None);
        assert_eq!(unstamped.source_observed_latest, None);
        let numbers = |rows: &[PastDueRow]| -> Vec<String> {
            rows.iter().map(|r| r.invoice.observations[0].number.join("|")).collect()
        };
        assert_eq!(numbers(&unstamped.definite), ["RE-701", "RE-704"], "records without stamps are still read");
        assert_eq!(unstamped.definite, stamped.definite);
        assert_eq!(unstamped.total, stamped.total);
        assert!(!unstamped.scope.contains("holds no Revolver observation"));
        assert!(unstamped.scope.contains("absent stamps do not show that the workspace holds no Revolver records"));
    }
}
