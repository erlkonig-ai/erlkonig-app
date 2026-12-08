//! Read-only billing lists over an ingested Revolver collection, as of a day.
//!
//! Three lists, each from structural signals only (the meaning of the
//! customer-added project status codes in `l_259.f_4` is not recoverable, so
//! the raw code is shown and never interpreted):
//!
//! 1. *Overdue*: sales invoices (`l_261` doctype 285) with a positive
//!    `f_17` "Offener Betrag" and a set `f_25` due date before the day,
//!    cross-checked against the payment allocations (`l_264_9.f_2`/`f_1`).
//!    A disagreement is shown, never resolved.
//! 2. *Waiting on approval*: projects with an offer (doctype 281 on `f_28`)
//!    and no invoice on the project. `l_259.f_9`/`f_12` are shown, not used:
//!    they are the project number and date, set on nearly every project.
//! 3. *Ready to invoice*, two sub-lists:
//!    a. *work, no invoice*: booked time (`l_263_3.f_3`, dated by its parent
//!       `l_263.f_2`) or a delivery date (`l_259.f_6`) before the day, and no
//!       invoice on the project;
//!    b. *partly invoiced*: at least one invoice, and a set `f_23` "Summe
//!       Verkauf" greater than the invoices' net (what `f_23` matches).
//!    The remaining amount is `f_23` minus invoiced net, printed only when
//!    `f_23` is set (the importer records a `0` as absent).
//!
//! Every value is read from the current head snapshots at the point of use;
//! where heads or one snapshot carry several values, all are shown. Amounts
//! are exact rationals. Totals add a row only when its amount has exactly one
//! observed value; rows left out are counted beside the total.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{bail, Result};
use hifitime::Epoch;
use num_rational::Ratio;
use serde::Serialize;
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::prelude::*;

use super::dossier::format_eur;
use super::schema::{
    allocation, booking, code, party, project, record, revolver, sales, time, user,
    KIND_PAYMENT_ALLOCATION, KIND_PROJECT, KIND_SALES_DOCUMENT, KIND_TIME_LINE, KIND_USER,
};
use super::{heads, read_text, TextHandle};

const DOCTYPE_INVOICE: &str = "285";
const DOCTYPE_OFFER: &str = "281";
const UNASSIGNED: &str = "unassigned";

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
}

/// One sales document summarised as a signal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DocumentSignal {
    pub anchor: String,
    pub docid: Option<i128>,
    pub number: Vec<String>,
    pub date: Vec<String>,
    pub gross_eur: Vec<String>,
    pub net_eur: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OverdueRow {
    pub invoice: DocumentSignal,
    pub due_date: Vec<String>,
    /// `l_261.f_17` Offener Betrag, as recorded.
    pub outstanding_eur: Vec<String>,
    /// Sum of live `l_264_9.f_1` allocations settling this invoice.
    pub allocated_eur: String,
    pub allocations: usize,
    /// Gross minus allocations, one per observed gross value.
    pub gross_minus_allocated_eur: Vec<String>,
    /// True only when the single recorded `f_17` equals the single gross minus allocations.
    pub outstanding_agrees_with_allocations: bool,
    pub customer: Vec<String>,
    pub project: Option<ProjectRef>,
    pub document_owner: Vec<String>,
    pub chaser: String,
    pub forked_heads: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WaitingRow {
    pub project: ProjectRef,
    pub offers: Vec<DocumentSignal>,
    /// `l_259.f_9` values (project number; shown, not a criterion).
    pub project_f9: Vec<String>,
    /// `l_259.f_12` values (project date; shown, not a criterion).
    pub project_f12: Vec<String>,
    pub invoices: usize,
    pub offered_gross_eur: Option<String>,
    pub document_owner: Vec<String>,
    pub chaser: String,
    pub forked_heads: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReadyRow {
    pub project: ProjectRef,
    pub bookings_before_as_of: usize,
    pub last_booking_date: Option<String>,
    pub delivery_date: Vec<String>,
    /// `l_259.f_23` Summe Verkauf.
    pub sales_total_eur: Vec<String>,
    pub invoices: usize,
    pub invoiced_gross_eur: String,
    pub invoiced_net_eur: String,
    /// Summe Verkauf minus invoiced net, when Summe Verkauf has one set value.
    pub uninvoiced_eur: Option<String>,
    pub document_owner: Vec<String>,
    pub chaser: String,
    pub forked_heads: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ListTotal {
    pub rows: usize,
    pub total_eur: String,
    /// Rows whose amount had zero or several observed values, left out of the total.
    pub rows_outside_total: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BillingLists {
    pub as_of: String,
    pub overdue_total: ListTotal,
    pub waiting_total: ListTotal,
    pub ready_no_invoice_total: ListTotal,
    pub ready_partly_invoiced_total: ListTotal,
    pub overdue: Vec<OverdueRow>,
    pub waiting_on_approval: Vec<WaitingRow>,
    pub ready_no_invoice: Vec<ReadyRow>,
    pub ready_partly_invoiced: Vec<ReadyRow>,
}

/// Validate an `--as-of` day as `YYYY-MM-DD`.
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
    let month: u32 = day[5..7].parse()?;
    let dom: u32 = day[8..10].parse()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&dom) {
        bail!("--as-of {day:?} is not a calendar day");
    }
    Ok(day.to_owned())
}

fn hex(id: Id) -> String {
    format!("{id:X}")
}

fn zero() -> Ratio<i128> {
    Ratio::from_integer(0)
}

// ---- multi-valued readers over a set of snapshots ----

fn texts(
    space: &TribleSet,
    reader: &PileSnapshot,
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

fn flag(space: &TribleSet, snap: Id, attr: &Attribute<inlineencodings::Boolean>) -> bool {
    find!((v: bool), pattern!(space, [{ snap @ attr: ?v }])).any(|(v,)| v)
}

fn euros(
    space: &TribleSet,
    snaps: &[Id],
    attr: &Attribute<inlineencodings::Currency<Euro>>,
) -> Vec<Ratio<i128>> {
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

fn fmt_all(values: &[Ratio<i128>]) -> Vec<String> {
    values.iter().copied().map(format_eur).collect()
}

fn single(values: &[Ratio<i128>]) -> Option<Ratio<i128>> {
    match values {
        [v] => Some(*v),
        _ => None,
    }
}

/// Context shared by the three lists for one call: the head map and the live
/// (not trashed, not deactivated) head snapshots per anchor.
struct Ctx<'a> {
    space: &'a TribleSet,
    reader: &'a PileSnapshot,
    heads: HashMap<Id, Vec<Id>>,
}

impl<'a> Ctx<'a> {
    fn all_heads(&self, anchor: Id) -> &[Id] {
        self.heads.get(&anchor).map_or(&[], Vec::as_slice)
    }

    fn live_heads(&self, anchor: Id) -> Vec<Id> {
        self.all_heads(anchor)
            .iter()
            .copied()
            .filter(|&s| {
                !flag(self.space, s, &record::trashed) && !flag(self.space, s, &record::deactivated)
            })
            .collect()
    }

    fn docid(&self, anchor: Id) -> Option<i128> {
        find!((v: i128), pattern!(self.space, [{ anchor @ revolver::record: ?v }]))
            .map(|(v,)| v)
            .min()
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
        }
    }

    fn document_signal(&self, anchor: Id, snaps: &[Id]) -> DocumentSignal {
        DocumentSignal {
            anchor: hex(anchor),
            docid: self.docid(anchor),
            number: shorts(self.space, snaps, &sales::number),
            date: dates(self.space, snaps, &sales::date),
            gross_eur: fmt_all(&euros(self.space, snaps, &sales::gross_total)),
            net_eur: fmt_all(&euros(self.space, snaps, &sales::net_total)),
        }
    }
}

/// A live sales document head set with its doctype codes.
struct SalesDoc {
    anchor: Id,
    live: Vec<Id>,
    doctypes: Vec<String>,
    projects: Vec<Id>,
}

impl SalesDoc {
    fn is(&self, doctype: &str) -> bool {
        self.doctypes.iter().any(|d| d == doctype)
    }
}

fn sales_documents(ctx: &Ctx) -> Vec<SalesDoc> {
    let mut out = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(ctx.space, [{ ?anchor @ metadata::tag: &KIND_SALES_DOCUMENT }])
    ) {
        let live = ctx.live_heads(anchor);
        if live.is_empty() {
            continue;
        }
        let doctypes = code_raws(ctx.space, &live, &record::doctype);
        let projects = ids(ctx.space, &live, &sales::project);
        out.push(SalesDoc {
            anchor,
            live,
            doctypes,
            projects,
        });
    }
    out
}

/// Live payment allocations settling each sales document: (sum, count).
fn allocations_by_document(ctx: &Ctx) -> HashMap<Id, (Ratio<i128>, usize)> {
    let mut out: HashMap<Id, (Ratio<i128>, usize)> = HashMap::new();
    let mut seen = HashSet::new();
    for (alloc, pay) in find!(
        (alloc: Id, pay: Id),
        pattern!(ctx.space, [{ ?alloc @ metadata::tag: &KIND_PAYMENT_ALLOCATION, allocation::payment: ?pay }])
    ) {
        if !seen.insert(alloc) {
            continue;
        }
        if ctx.live_heads(pay).is_empty() && !ctx.all_heads(pay).is_empty() {
            continue;
        }
        let live = ctx.live_heads(alloc);
        for doc in ids(ctx.space, &live, &allocation::sales_document) {
            let amounts = euros(ctx.space, &live, &allocation::amount);
            let entry = out.entry(doc).or_insert((zero(), 0));
            // Several observed amounts on one allocation: the smallest is
            // summed and the row's disagreement surfaces against f_17.
            entry.0 += amounts.first().copied().unwrap_or_else(zero);
            entry.1 += 1;
        }
    }
    out
}

/// Bookings per project dated before the day: (count, last date).
fn bookings_before(ctx: &Ctx, as_of: &str) -> HashMap<Id, (usize, String)> {
    let mut entry_dates: HashMap<Id, Vec<String>> = HashMap::new();
    let mut out: HashMap<Id, (usize, String)> = HashMap::new();
    for (line,) in find!(
        (line: Id),
        pattern!(ctx.space, [{ ?line @ metadata::tag: &KIND_TIME_LINE }])
    ) {
        let live = ctx.live_heads(line);
        if live.is_empty() {
            continue;
        }
        let projects = ids(ctx.space, &live, &booking::project);
        if projects.is_empty() {
            continue;
        }
        let entries: Vec<Id> = find!((e: Id), pattern!(ctx.space, [{ line @ booking::entry: ?e }]))
            .map(|(e,)| e)
            .collect();
        let mut days = Vec::new();
        for e in entries {
            let d = entry_dates
                .entry(e)
                .or_insert_with(|| dates(ctx.space, &ctx.live_heads(e), &time::date));
            days.extend(d.iter().cloned());
        }
        let Some(day) = days.into_iter().filter(|d| d.as_str() < as_of).max() else {
            continue;
        };
        for p in projects {
            let slot = out.entry(p).or_insert((0, String::new()));
            slot.0 += 1;
            if day > slot.1 {
                slot.1 = day.clone();
            }
        }
    }
    out
}

/// Compute the three billing lists as of `as_of` (`YYYY-MM-DD`, exclusive).
pub fn billing_lists(
    space: &TribleSet,
    reader: &PileSnapshot,
    as_of: &str,
) -> Result<BillingLists> {
    let as_of = parse_as_of(as_of)?;
    let ctx = Ctx {
        space,
        reader,
        heads: heads(space),
    };
    let docs = sales_documents(&ctx);
    let allocations = allocations_by_document(&ctx);

    // ---- 1. overdue ----
    let mut overdue = Vec::new();
    for doc in docs.iter().filter(|d| d.is(DOCTYPE_INVOICE)) {
        let outstanding = euros(space, &doc.live, &sales::outstanding);
        let due = dates(space, &doc.live, &sales::due_date);
        let open = outstanding.iter().any(|v| *v > zero());
        let past_due = due.iter().any(|d| d.as_str() < as_of.as_str());
        if !(open && past_due) {
            continue;
        }
        let gross = euros(space, &doc.live, &sales::gross_total);
        let (allocated, n_alloc) = allocations.get(&doc.anchor).copied().unwrap_or((zero(), 0));
        let expected: Vec<Ratio<i128>> = gross.iter().map(|g| *g - allocated).collect();
        let agrees =
            matches!((single(&outstanding), single(&expected)), (Some(a), Some(b)) if a == b);
        let open_amount = single(&outstanding);
        overdue.push((
            OverdueRow {
                invoice: ctx.document_signal(doc.anchor, &doc.live),
                due_date: due,
                outstanding_eur: fmt_all(&outstanding),
                allocated_eur: format_eur(allocated),
                allocations: n_alloc,
                gross_minus_allocated_eur: fmt_all(&expected),
                outstanding_agrees_with_allocations: agrees,
                customer: ids(space, &doc.live, &sales::customer)
                    .into_iter()
                    .map(|p| ctx.party_label(p))
                    .collect(),
                project: doc.projects.first().map(|&p| ctx.project_ref(p)),
                document_owner: ctx.owners(&doc.live),
                chaser: UNASSIGNED.to_owned(),
                forked_heads: ctx.all_heads(doc.anchor).len().saturating_sub(1),
            },
            open_amount,
        ));
    }
    overdue.sort_by(|a, b| {
        a.0.due_date
            .cmp(&b.0.due_date)
            .then(a.0.invoice.anchor.cmp(&b.0.invoice.anchor))
    });
    let overdue_total = total(overdue.iter().map(|p| p.1));
    let overdue: Vec<OverdueRow> = overdue.into_iter().map(|p| p.0).collect();

    // Documents per project.
    let mut offers_of: HashMap<Id, Vec<&SalesDoc>> = HashMap::new();
    let mut invoices_of: HashMap<Id, Vec<&SalesDoc>> = HashMap::new();
    for doc in &docs {
        for &p in &doc.projects {
            if doc.is(DOCTYPE_OFFER) {
                offers_of.entry(p).or_default().push(doc);
            }
            if doc.is(DOCTYPE_INVOICE) {
                invoices_of.entry(p).or_default().push(doc);
            }
        }
    }
    let bookings = bookings_before(&ctx, &as_of);

    let mut waiting = Vec::new();
    let mut waiting_amounts = Vec::new();
    let mut ready_none: Vec<(ReadyRow, Option<Ratio<i128>>)> = Vec::new();
    let mut ready_part: Vec<(ReadyRow, Option<Ratio<i128>>)> = Vec::new();
    for (anchor,) in find!(
        (anchor: Id),
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_PROJECT }])
    ) {
        let live = ctx.live_heads(anchor);
        if live.is_empty() {
            continue;
        }
        let offers = offers_of.get(&anchor).map_or(&[][..], Vec::as_slice);
        let invoices = invoices_of.get(&anchor).map_or(&[][..], Vec::as_slice);
        let owners = || {
            let mut set = BTreeSet::new();
            for d in offers.iter().chain(invoices.iter()) {
                set.extend(ctx.owners(&d.live));
            }
            set.into_iter().collect::<Vec<_>>()
        };
        let forked = ctx.all_heads(anchor).len().saturating_sub(1);

        // ---- 2. waiting on approval ----
        let f9 = shorts(space, &live, &project::number);
        let f12 = dates(space, &live, &project::date);
        if !offers.is_empty() && invoices.is_empty() {
            let mut sum = Some(zero());
            for d in offers {
                match (sum, single(&euros(space, &d.live, &sales::gross_total))) {
                    (Some(s), Some(g)) => sum = Some(s + g),
                    _ => sum = None,
                }
            }
            waiting_amounts.push(sum);
            waiting.push(WaitingRow {
                project: ctx.project_ref(anchor),
                offers: offers
                    .iter()
                    .map(|d| ctx.document_signal(d.anchor, &d.live))
                    .collect(),
                project_f9: f9,
                project_f12: f12,
                invoices: 0,
                offered_gross_eur: sum.map(format_eur),
                document_owner: owners(),
                chaser: UNASSIGNED.to_owned(),
                forked_heads: forked,
            });
        }

        // ---- 3. ready to invoice ----
        let delivery = dates(space, &live, &project::delivery_date);
        let delivered = delivery.iter().any(|d| d.as_str() < as_of.as_str());
        let booked = bookings.get(&anchor);
        let worked = delivered || booked.is_some();
        let sales_total = euros(space, &live, &project::sales_total);
        let mut gross = zero();
        let mut net = zero();
        for d in invoices {
            gross += euros(space, &d.live, &sales::gross_total)
                .first()
                .copied()
                .unwrap_or_else(zero);
            net += euros(space, &d.live, &sales::net_total)
                .first()
                .copied()
                .unwrap_or_else(zero);
        }
        let no_invoice = worked && invoices.is_empty();
        let partly = !invoices.is_empty() && sales_total.iter().any(|t| *t > net);
        if !(no_invoice || partly) {
            continue;
        }
        let uninvoiced = single(&sales_total).map(|t| t - net);
        let row = ReadyRow {
            project: ctx.project_ref(anchor),
            bookings_before_as_of: booked.map_or(0, |b| b.0),
            last_booking_date: booked.map(|b| b.1.clone()),
            delivery_date: delivery,
            sales_total_eur: fmt_all(&sales_total),
            invoices: invoices.len(),
            invoiced_gross_eur: format_eur(gross),
            invoiced_net_eur: format_eur(net),
            uninvoiced_eur: uninvoiced.map(format_eur),
            document_owner: owners(),
            chaser: UNASSIGNED.to_owned(),
            forked_heads: forked,
        };
        if no_invoice {
            ready_none.push((row, uninvoiced));
        } else {
            ready_part.push((row, uninvoiced));
        }
    }
    let mut waiting_pairs: Vec<_> = waiting.into_iter().zip(waiting_amounts).collect();
    waiting_pairs.sort_by(|a, b| {
        b.0.offers
            .iter()
            .flat_map(|o| o.date.iter())
            .max()
            .cmp(&a.0.offers.iter().flat_map(|o| o.date.iter()).max())
            .then(a.0.project.anchor.cmp(&b.0.project.anchor))
    });
    let waiting_total = total(waiting_pairs.iter().map(|p| p.1));
    let waiting = waiting_pairs.into_iter().map(|p| p.0).collect();

    let (ready_no_invoice_total, ready_no_invoice) = finish_ready(ready_none);
    let (ready_partly_invoiced_total, ready_partly_invoiced) = finish_ready(ready_part);

    Ok(BillingLists {
        as_of,
        overdue_total,
        waiting_total,
        ready_no_invoice_total,
        ready_partly_invoiced_total,
        overdue,
        waiting_on_approval: waiting,
        ready_no_invoice,
        ready_partly_invoiced,
    })
}

fn finish_ready(mut pairs: Vec<(ReadyRow, Option<Ratio<i128>>)>) -> (ListTotal, Vec<ReadyRow>) {
    pairs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then(b.0.last_booking_date.cmp(&a.0.last_booking_date))
            .then(a.0.project.anchor.cmp(&b.0.project.anchor))
    });
    let t = total(pairs.iter().map(|p| p.1));
    (t, pairs.into_iter().map(|p| p.0).collect())
}

fn total(amounts: impl Iterator<Item = Option<Ratio<i128>>>) -> ListTotal {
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
        "{} {} — {} — status {}",
        or_dash(&p.number),
        or_dash(&p.name),
        or_dash(&p.customer),
        if p.status_raw.is_empty() {
            "—".to_owned()
        } else {
            format!("{} (raw, meaning unknown)", p.status_raw.join(" | "))
        },
    )
}

/// Human-readable rendering; `limit` rows per list (0 = all).
pub fn format_billing_lists(lists: &BillingLists, limit: usize) -> String {
    let take = |n: usize| if limit == 0 { n } else { n.min(limit) };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Billing lists as of {} (signals before that day; chaser unassigned throughout)",
        lists.as_of
    );

    let t = &lists.overdue_total;
    let _ = writeln!(
        out,
        "\n1. Overdue invoices: {} rows, f_17 total {} ({} rows outside total)",
        t.rows, t.total_eur, t.rows_outside_total
    );
    for r in lists.overdue.iter().take(take(lists.overdue.len())) {
        let _ = writeln!(out, "  {} dated {} due {}  open (f_17) {}  gross {}  allocated {} in {}  gross−allocated {}{}",
            or_dash(&r.invoice.number), or_dash(&r.invoice.date), or_dash(&r.due_date),
            or_dash(&r.outstanding_eur), or_dash(&r.invoice.gross_eur), r.allocated_eur, r.allocations,
            or_dash(&r.gross_minus_allocated_eur),
            if r.outstanding_agrees_with_allocations { "" } else { "  DISAGREES" });
        let _ = writeln!(
            out,
            "    customer {}; owner {}; chaser {}",
            or_dash(&r.customer),
            or_dash(&r.document_owner),
            r.chaser
        );
        if let Some(p) = &r.project {
            let _ = writeln!(out, "    project {}", project_line(p));
        }
        if r.forked_heads > 0 {
            let _ = writeln!(out, "    forked heads: {}", r.forked_heads);
        }
    }

    let t = &lists.waiting_total;
    let _ = writeln!(
        out,
        "\n2. Waiting on approval: {} rows, offered gross {} ({} rows outside total)",
        t.rows, t.total_eur, t.rows_outside_total
    );
    for r in lists
        .waiting_on_approval
        .iter()
        .take(take(lists.waiting_on_approval.len()))
    {
        let _ = writeln!(out, "  {}", project_line(&r.project));
        for o in &r.offers {
            let _ = writeln!(
                out,
                "    offer {} dated {} gross {}",
                or_dash(&o.number),
                or_dash(&o.date),
                or_dash(&o.gross_eur)
            );
        }
        let _ = writeln!(
            out,
            "    signals: f_9 {}, f_12 {}, invoices {}; owner {}; chaser {}",
            or_dash(&r.project_f9),
            or_dash(&r.project_f12),
            r.invoices,
            or_dash(&r.document_owner),
            r.chaser
        );
        if r.forked_heads > 0 {
            let _ = writeln!(out, "    forked heads: {}", r.forked_heads);
        }
    }

    for (title, t, rows) in [
        (
            "3a. Ready to invoice, work and no invoice",
            &lists.ready_no_invoice_total,
            &lists.ready_no_invoice,
        ),
        (
            "3b. Ready to invoice, partly invoiced",
            &lists.ready_partly_invoiced_total,
            &lists.ready_partly_invoiced,
        ),
    ] {
        let _ = writeln!(
            out,
            "\n{title}: {} rows, remaining (f_23 − invoiced net) {} ({} rows outside total)",
            t.rows, t.total_eur, t.rows_outside_total
        );
        for r in rows.iter().take(take(rows.len())) {
            let _ = writeln!(out, "  {}", project_line(&r.project));
            let _ = writeln!(
                out,
                "    f_23 {}  invoiced net {} (gross {}) in {}  remaining {}",
                or_dash(&r.sales_total_eur),
                r.invoiced_net_eur,
                r.invoiced_gross_eur,
                r.invoices,
                r.uninvoiced_eur.as_deref().unwrap_or("—")
            );
            let _ = writeln!(out, "    signals: bookings before as-of {} (last {}), delivery date {}; owner {}; chaser {}",
                r.bookings_before_as_of, r.last_booking_date.as_deref().unwrap_or("—"),
                or_dash(&r.delivery_date), or_dash(&r.document_owner), r.chaser);
            if r.forked_heads > 0 {
                let _ = writeln!(out, "    forked heads: {}", r.forked_heads);
            }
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
            .overdue
            .iter()
            .map(|r| r.invoice.number.join("|"))
            .collect();
        assert_eq!(
            got,
            vec!["RE-701", "RE-704"],
            "paid, unset-due and not-yet-due invoices stay out"
        );
        let r701 = &l.overdue[0];
        assert_eq!(r701.outstanding_eur, vec!["590.00 EUR"]);
        assert_eq!(r701.allocated_eur, "600.00 EUR");
        assert_eq!(r701.gross_minus_allocated_eur, vec!["590.00 EUR"]);
        assert!(r701.outstanding_agrees_with_allocations);
        assert_eq!(r701.document_owner, vec!["Jan Schmidt (#12)"]);
        assert_eq!(r701.chaser, "unassigned");
        let p = r701.project.as_ref().unwrap();
        assert_eq!(numbers(p), "P-500");
        assert_eq!(p.status_raw, vec!["9STCTJQFSQXULCMM"]);
        let r704 = &l.overdue[1];
        assert_eq!(r704.outstanding_eur, vec!["476.00 EUR"]);
        assert_eq!(r704.gross_minus_allocated_eur, vec!["376.00 EUR"]);
        assert!(
            !r704.outstanding_agrees_with_allocations,
            "a disagreement is shown, not resolved"
        );
        assert_eq!(l.overdue_total.total_eur, "1066.00 EUR");
        assert_eq!(l.overdue_total.rows_outside_total, 0);
        let text = format_billing_lists(&l, 0);
        assert!(text.contains("DISAGREES"));
        assert!(text.contains("raw, meaning unknown"));
    }

    #[test]
    fn waiting_lists_offers_on_projects_without_invoice() {
        let l = lists();
        let got: Vec<String> = l
            .waiting_on_approval
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            got,
            vec!["P-510"],
            "a project with an offer and an invoice is not waiting"
        );
        let r = &l.waiting_on_approval[0];
        assert_eq!(r.offered_gross_eur.as_deref(), Some("595.00 EUR"));
        assert_eq!(r.project_f9, vec!["P-510"], "f_9 is shown, not a criterion");
        assert_eq!(r.document_owner, vec!["Maja Müller (#7)"]);
        assert_eq!(l.waiting_total.total_eur, "595.00 EUR");
    }

    #[test]
    fn ready_splits_work_without_invoice_from_partly_invoiced_against_net() {
        let l = lists();
        let none: Vec<String> = l
            .ready_no_invoice
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            none,
            vec!["P-540", "P-530"],
            "booking after the day does not count"
        );
        assert_eq!(l.ready_no_invoice[0].bookings_before_as_of, 1);
        assert_eq!(
            l.ready_no_invoice[0].last_booking_date.as_deref(),
            Some("2026-08-01")
        );
        assert_eq!(
            l.ready_no_invoice[0].uninvoiced_eur.as_deref(),
            Some("300.00 EUR")
        );
        assert_eq!(l.ready_no_invoice[1].delivery_date, vec!["2026-07-31"]);
        assert_eq!(
            l.ready_no_invoice[1].uninvoiced_eur, None,
            "f_23 unset: no remaining amount"
        );
        assert_eq!(l.ready_no_invoice_total.total_eur, "300.00 EUR");
        assert_eq!(l.ready_no_invoice_total.rows_outside_total, 1);

        let part: Vec<String> = l
            .ready_partly_invoiced
            .iter()
            .map(|r| numbers(&r.project))
            .collect();
        assert_eq!(
            part,
            vec!["P-550", "P-565"],
            "compared with invoiced net; fully invoiced stays out"
        );
        assert_eq!(
            l.ready_partly_invoiced[0].uninvoiced_eur.as_deref(),
            Some("600.00 EUR")
        );
        assert_eq!(
            l.ready_partly_invoiced[1].uninvoiced_eur.as_deref(),
            Some("50.00 EUR")
        );
        assert_eq!(l.ready_partly_invoiced[1].invoiced_gross_eur, "476.00 EUR");
        assert_eq!(l.ready_partly_invoiced_total.total_eur, "650.00 EUR");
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
        let unknown_net = doc_row("901", "285", "RE-901", "900", "0", "0", "0", "2026-07-01", "2026-06-01");
        f.table(
            "l_261",
            &[unknown_net.clone(), doc_row("911", "285", "RE-911", "910", "400000", "476000", "0", "2026-07-01", "2026-06-01")],
        );
        f.ingest();
        f.table(
            "l_261",
            &[unknown_net, doc_row("911", "285", "RE-911", "910", "1000000", "1190000", "0", "2026-07-01", "2026-06-01")],
        );
        f.ingest();
        let l = read(&f);
        assert_eq!(l.ready_partly_invoiced_total.total_eur, "0.00 EUR", "no definite remaining amount");
        for r in &l.ready_partly_invoiced {
            assert_eq!(r.uninvoiced_eur, None, "{:?}: unknown or forked net gives no remaining amount", r.project.number);
        }
    }

    /// Review 2: competing or unknown allocation amounts never count as agreement.
    #[test]
    fn competing_or_unknown_allocations_never_agree() {
        let f = Fixture::new();
        base(&f);
        f.table("l_259", &[project("500", "P-500", "2026-05-01", "", "", "1")]);
        f.table(
            "l_261",
            &[
                doc_row("920", "285", "RE-920", "500", "84030", "100000", "80000", "2026-07-01", "2026-06-01"),
                doc_row("921", "285", "RE-921", "500", "84030", "100000", "100000", "2026-07-01", "2026-06-01"),
                doc_row("922", "285", "RE-922", "500", "84030", "100000", "80000", "2026-07-01", "2026-06-01"),
                doc_row("923", "285", "RE-923", "500", "84030", "100000", "60000", "2026-07-01", "2026-06-01"),
            ],
        );
        f.table("l_264", &[payment("1000")]);
        f.table(
            "l_264_9",
            &[alloc("1000", "1", "20000", "920"), alloc("1000", "2", "0", "921"), alloc("1000", "3", "20000", "922")],
        );
        f.ingest();
        f.table(
            "l_264_9",
            &[alloc("1000", "1", "40000", "920"), alloc("1000", "2", "0", "921"), alloc("1000", "3", "40000", "923")],
        );
        f.ingest();
        let l = read(&f);
        let got: Vec<(String, bool)> = l
            .overdue
            .iter()
            .map(|r| (r.invoice.number.join("|"), r.outstanding_agrees_with_allocations))
            .collect();
        for (number, agrees) in &got {
            assert!(!agrees, "{number}: agreement needs complete, unambiguous allocation evidence");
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
                doc_row("931", "285", "RE-931", "930", "84030", "100000", "0", "2026-07-01", "2026-06-01"),
                doc_row("933", "285", "RE-933", "932", "84030", "100000", "100000", "2026-07-01", "2026-06-01"),
            ],
        );
        f.ingest();
        f.table(
            "l_261",
            &[
                doc_row("931", "285", "RE-931", "930", "84030", "100000", "100000", "2026-09-15", "2026-06-01"),
                doc_row("933", "281", "RE-933", "932", "84030", "100000", "0", "0002-11-30", "2026-06-01"),
            ],
        );
        f.ingest();
        let l = read(&f);
        assert!(
            !l.overdue.iter().any(|r| r.invoice.number.contains(&"RE-931".to_owned())),
            "neither observation of RE-931 is past due with a balance"
        );
        assert_eq!(l.overdue_total.total_eur, "0.00 EUR", "a forked invoice is not in the definite total");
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
        f.table("l_259", &[project("940", "P-940", "2026-05-01", "", "", "1")]);
        f.table(
            "l_261",
            &[
                doc_row("941", "281", "AN-941", "940", "100000", "119000", "0", "0002-11-30", "2026-06-01"),
                doc_row("942", "285", "RE-942", "940", "100000", "119000", "119000", "2026-10-01", "2026-09-01"),
            ],
        );
        f.ingest();
        let l = read(&f);
        let text = format_billing_lists(&l, 0);
        assert!(text.contains("observed 2026-08-13 09:00:01"), "{text}");
        assert!(text.contains("as recorded when the source was observed"), "{text}");
        let json = serde_json::to_value(&l).unwrap();
        assert_eq!(json["source_observed_latest"], "2026-08-13 09:00:01");
        assert!(json["as_of_scope"].as_str().unwrap().contains("due dates, booking dates and delivery dates"));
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
                doc_row("953", "281", "AN-953", "952", "100000", "119000", "0", "0002-11-30", "2026-06-01"),
                doc_row("954", "283", "AB-954", "952", "100000", "119000", "0", "0002-11-30", "2026-06-10"),
                doc_row("961", "285", "RE-961", "960", "1000000", "1190000", "0", "2026-07-01", "2026-06-01"),
                doc_row("962", "286", "GS-962", "960", "300000", "357000", "0", "0002-11-30", "2026-06-15"),
                doc_row("971", "281", "AN-971", "970", "100000", "119000", "0", "0002-11-30", "2026-06-01"),
                doc_row("972", "337QKSHEYMXEQUSSPAP", "RE-ENTWURF", "970", "100000", "119000", "0", "0002-11-30", "2026-06-20"),
            ],
        );
        f.table("l_263", &[time_entry("800", "2026-08-01"), time_entry("801", "2026-08-01")]);
        f.table("l_263_3", &[booking_row("800", "950", "2", "f"), booking_row("801", "951", "0", "t")]);
        f.ingest();
        let l = read(&f);
        let text = format_billing_lists(&l, 0);
        for implied in ["Waiting on approval", "Ready to invoice", "Overdue invoices"] {
            assert!(!text.contains(implied), "label implies more than the evidence: {implied}");
        }
        assert!(text.contains("payment unverified"));
        assert!(text.contains("Offer with no invoice recorded"));
        assert!(text.contains("Work recorded"));
        assert!(text.contains("order confirmation recorded"));
        assert!(text.contains("draft invoice recorded"));
        let ready: Vec<String> = l.ready_no_invoice.iter().map(|r| numbers(&r.project)).collect();
        assert!(!ready.contains(&"P-950".to_owned()), "a non-billable booking is not work recorded");
        assert!(!ready.contains(&"P-951".to_owned()), "a zero-hour booking is not work recorded");
        let part: Vec<(String, Option<String>)> = l
            .ready_partly_invoiced
            .iter()
            .map(|r| (numbers(&r.project), r.uninvoiced_eur.clone()))
            .collect();
        assert_eq!(part, vec![("P-960".to_owned(), Some("300.00 EUR".to_owned()))], "credit notes reduce invoiced net");
    }
}
