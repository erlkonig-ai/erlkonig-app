//! Native agency project, quote, time-entry, and customer-invoice-draft workflow
//! over the workspace's routed ERP collection.
//!
//! Pilot scope: strictly draft-only customer invoice calculations derived from
//! explicit projects, quotes, and billable booked time entries. Never assigns
//! an official sequential invoice number, sends to a client, or writes an
//! accounting export format.
//!
//! No collection-wide Rust catalog is retained; every operation queries the
//! frozen `TribleSet` snapshot at the point of use and refuses contradictory
//! financial values rather than picking arbitrarily.

pub mod schema;

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{bail, ensure, Context, Result};
use ed25519_dalek::SigningKey;
use faculties::collection_names::{open_workspace_read_in, open_workspace_write_in};
use faculties::schemas::compass::board;
use faculties::storage::{FacultySnapshot, FacultyStore, Storage};
use num_rational::Ratio;
use serde::{Deserialize, Serialize};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::inline::encodings::money::{Amount, Currency, Euro};
use triblespace::core::inline::{TryFromInline, TryToInline};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;

use crate::bookkeeping::DEFAULT_SCOPE_ID;
use crate::finance::civil_day::{CivilDate, CivilDay};
use crate::revolver::schema::{booking, line, project, revolver, sales, KIND_PROJECT};
use schema::*;

type Text = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

/// Workspace-scoped billing operations over the same ERP collection as
/// [`crate::bookkeeping::Bookkeeping`]. Construction performs no I/O.
#[derive(Clone, Debug)]
pub struct Billing {
    storage: Storage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    Fixed,
    TimeAndMaterials,
    Note,
}

impl BillingMode {
    fn id(self) -> Id {
        match self {
            Self::Fixed => BILLING_FIXED,
            Self::TimeAndMaterials => BILLING_TIME_AND_MATERIALS,
            Self::Note => BILLING_NOTE,
        }
    }

    fn from_id(id: Id) -> Result<Self> {
        if id == BILLING_FIXED {
            Ok(Self::Fixed)
        } else if id == BILLING_TIME_AND_MATERIALS {
            Ok(Self::TimeAndMaterials)
        } else if id == BILLING_NOTE {
            Ok(Self::Note)
        } else {
            bail!("unknown billing mode entity {id:X}");
        }
    }
}

#[derive(Clone, Debug)]
pub struct NewProject {
    pub title: String,
    pub customer_label: String,
    pub customer: Option<Id>,
    pub project_ref: Option<String>,
    pub description: Option<String>,
    pub budget_eur: Option<String>,
    pub actor: Id,
}

fn present_string<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewQuoteLine {
    pub description: String,
    pub billing_mode: BillingMode,
    pub quantity: String,
    pub unit: String,
    pub unit_price_eur: String,
    pub tax_rate_percent: String,
    #[serde(default, deserialize_with = "present_string")]
    pub discount_percent: Option<String>,
}

#[derive(Clone, Debug)]
pub struct NewQuote {
    pub project: Id,
    pub quote_date: String,
    pub label: Option<String>,
    pub lines: Vec<NewQuoteLine>,
    pub actor: Id,
    pub supersedes: Vec<Id>,
}

#[derive(Clone, Debug)]
pub struct NewTimeEntry {
    pub project: Id,
    pub quote_line: Option<Id>,
    pub service_date: String,
    pub hours: String,
    pub billable: bool,
    pub hourly_rate_eur: Option<String>,
    pub performer: Id,
    pub note: String,
    pub actor: Id,
    pub supersedes: Vec<Id>,
}

/// Collapse selected same-VAT fixed quote lines into a single summary invoice
/// line while keeping full provenance back to every rolled-up quote line.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedRollup {
    pub description: String,
    pub unit: String,
}

#[derive(Clone, Debug)]
pub struct NewInvoiceDraft {
    pub project: Id,
    pub draft_date: String,
    pub draft_label: Option<String>,
    pub quote: Option<Id>,
    pub include_fixed_quote_lines: bool,
    /// When `Some`, bills exactly these `BILLING_FIXED` quote lines from `quote`
    /// (mutually exclusive with `include_fixed_quote_lines=true`; requires `quote: Some`).
    pub fixed_quote_lines: Option<Vec<Id>>,
    /// When `Some`, rolls all selected fixed quote lines (which must share one
    /// effective VAT rate) into a single lump-sum draft line while retaining all
    /// `quote_line` provenance links for double-billing protection.
    pub fixed_rollup: Option<FixedRollup>,
    /// When `None`, includes all active non-superseded billable time entries on
    /// `project` not already referenced by an active non-superseded draft.
    /// When `Some`, includes exactly the specified time entries.
    pub time_entries: Option<Vec<Id>>,
    /// Explicit VAT percentage for billable time entries not linked to a quote
    /// line. Never defaulted silently.
    pub default_tax_rate_percent: Option<String>,
    /// Optional explicit VAT percentage overriding every line of this draft
    /// (e.g. billing a net-only 0% quote at 19% VAT without mutating the quote).
    /// Mutually exclusive with `default_tax_rate_percent`.
    pub tax_rate_override_percent: Option<String>,
    pub actor: Id,
    pub supersedes: Vec<Id>,
}

/// Input for creating a strictly draft-only credit note / Storno against an
/// active invoice draft. Never assigns an official credit note number.
#[derive(Clone, Debug)]
pub struct NewCreditNoteDraft {
    pub project: Id,
    pub source_draft: Id,
    pub credit_date: String,
    pub credit_label: Option<String>,
    pub reason: String,
    /// When `None`, credits all lines of `source_draft` (full Storno).
    /// When `Some`, credits exactly the named `KIND_DRAFT_LINE`s of `source_draft`.
    pub draft_lines: Option<Vec<Id>>,
    pub actor: Id,
    pub supersedes: Vec<Id>,
}

#[derive(Debug, Serialize)]
pub struct ProjectAdded {
    pub project: String,
    pub title: String,
    pub customer_label: String,
}

#[derive(Debug, Serialize)]
pub struct QuoteLineView {
    pub id: String,
    pub position: i128,
    pub description: String,
    pub billing_mode: BillingMode,
    pub quantity: String,
    pub unit: String,
    pub unit_price_eur: String,
    pub discount_percent: String,
    pub tax_rate_percent: String,
    pub net_exact_eur: String,
    pub net_eur: String,
}

#[derive(Debug, Serialize)]
pub struct TaxBreakdown {
    pub tax_rate_percent: String,
    pub net_exact_eur: String,
    pub net_eur: String,
    pub tax_exact_eur: String,
    pub tax_eur: String,
}

#[derive(Debug, Serialize)]
pub struct QuoteAdded {
    pub quote: String,
    pub project: String,
    pub quote_date: String,
    pub lines: Vec<QuoteLineView>,
    pub net_exact_eur: String,
    pub tax_exact_eur: String,
    pub gross_exact_eur: String,
    pub net_eur: String,
    pub tax_eur: String,
    pub gross_eur: String,
    pub tax_breakdown: Vec<TaxBreakdown>,
}

#[derive(Debug, Serialize)]
pub struct TimeAdded {
    pub time_entry: String,
    pub project: String,
    pub quote_line: Option<String>,
    pub service_date: String,
    pub hours: String,
    pub billable: bool,
    pub hourly_rate_eur: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DraftLineView {
    pub id: String,
    pub position: i128,
    pub description: String,
    pub billing_mode: BillingMode,
    pub quantity: String,
    pub unit: String,
    pub unit_price_eur: String,
    pub discount_percent: String,
    pub tax_rate_percent: String,
    pub net_exact_eur: String,
    pub net_eur: String,
    pub source_quote_line: Option<String>,
    pub source_quote_lines: Vec<String>,
    pub source_time_entries: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CreditLineView {
    pub id: String,
    pub position: i128,
    pub source_draft_line: String,
    pub description: String,
    pub billing_mode: BillingMode,
    pub quantity: String,
    pub unit: String,
    pub unit_price_eur: String,
    pub discount_percent: String,
    pub tax_rate_percent: String,
    pub net_exact_eur: String,
    pub net_eur: String,
}

#[derive(Debug, Serialize)]
pub struct CreditNoteDraftView {
    pub credit_note: String,
    pub draft_only: bool,
    pub official_credit_note_number: Option<String>,
    pub credit_label: Option<String>,
    pub project: String,
    pub source_draft: String,
    pub credit_date: String,
    pub reason: String,
    pub active: bool,
    pub lines: Vec<CreditLineView>,
    pub tax_breakdown: Vec<TaxBreakdown>,
    pub credited_net_exact_eur: String,
    pub credited_tax_exact_eur: String,
    pub credited_gross_exact_eur: String,
    pub credited_net_eur: String,
    pub credited_tax_eur: String,
    pub credited_gross_eur: String,
    pub rounding_delta_eur: String,
}

#[derive(Debug, Serialize)]
pub struct QuoteVariance {
    pub quote_line: String,
    pub description: String,
    pub planned_hours: String,
    pub draft_hours: String,
    pub variance_hours: String,
    pub quoted_net_eur: String,
    pub draft_net_eur: String,
}

#[derive(Debug, Serialize)]
pub struct InvoiceDraftView {
    pub draft: String,
    pub draft_only: bool,
    pub official_invoice_number: Option<String>,
    pub draft_label: Option<String>,
    pub project: String,
    pub draft_date: String,
    pub source_quote: Option<String>,
    pub active: bool,
    pub lines: Vec<DraftLineView>,
    pub tax_breakdown: Vec<TaxBreakdown>,
    pub net_exact_eur: String,
    pub tax_exact_eur: String,
    pub gross_exact_eur: String,
    pub net_eur: String,
    pub tax_eur: String,
    pub gross_eur: String,
    pub rounding_delta_eur: String,
    pub quote_variances: Vec<QuoteVariance>,
    pub included_time_entries: Vec<String>,
    pub excluded_non_billable_time_entries: Vec<String>,
    pub other_unbilled_billable_time_entries: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct QuoteSummary {
    pub id: String,
    pub quote_date: String,
    pub label: Option<String>,
    pub active: bool,
    pub lines: Vec<QuoteLineView>,
    pub net_eur: String,
    pub tax_eur: String,
    pub gross_eur: String,
}

#[derive(Debug, Serialize)]
pub struct TimeSummary {
    pub id: String,
    pub service_date: String,
    pub hours: String,
    pub billable: bool,
    pub active: bool,
    pub supersedes: Vec<String>,
    pub drafted_in: Vec<String>,
    pub quote_line: Option<String>,
    pub hourly_rate_eur: Option<String>,
    pub performer: Option<String>,
    pub note: String,
}

/// Explicit scope statement surfaced in [`ProjectSummary`] and [`ProjectsOverview`]
/// responses so readers know quoted-but-unbilled fixed lines are offered for review only.
pub const UNBILLED_FIXED_SCOPE: &str = "Quoted fixed-price lines with no active uncredited invoice draft (including lines released by a credit note / Storno). Offered for review only: these facts alone do not establish client approval, delivery, an instruction to rebill, or an amount due; those require separate evidence.";

#[derive(Debug, Serialize)]
pub struct ProjectSummary {
    pub project: String,
    pub titles: Vec<String>,
    pub customer_labels: Vec<String>,
    pub project_refs: Vec<String>,
    pub budgets_eur: Vec<String>,
    pub quotes: Vec<QuoteSummary>,
    pub time_entries: Vec<TimeSummary>,
    pub billable_hours_active: String,
    pub non_billable_hours_active: String,
    pub unbilled_billable_hours_active: String,
    pub unbilled_fixed_quote_lines: Vec<String>,
    pub unbilled_fixed_net_eur: String,
    pub unbilled_fixed_scope: &'static str,
    pub drafts: Vec<InvoiceDraftView>,
    pub credit_notes: Vec<CreditNoteDraftView>,
    pub active_drafts_net_eur: String,
    pub active_credits_net_eur: String,
    pub net_after_credits_eur: String,
    pub diagnostics: Vec<String>,
}

/// Optional read-only filter for [`Billing::list_projects`].
#[derive(Clone, Debug, Default)]
pub struct ProjectsFilter {
    pub only_with_unbilled: bool,
    pub customer_contains: Option<String>,
    pub query: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ProjectListRow {
    pub project: String,
    pub titles: Vec<String>,
    pub customer_labels: Vec<String>,
    pub project_refs: Vec<String>,
    pub budgets_eur: Vec<String>,
    pub active_quotes_count: usize,
    pub active_time_entries_count: usize,
    pub active_drafts_count: usize,
    pub active_credits_count: usize,
    pub billable_hours_active: String,
    pub unbilled_billable_hours_active: String,
    pub unbilled_fixed_lines_count: usize,
    pub unbilled_fixed_net_eur: String,
    pub active_drafts_net_eur: String,
    pub active_credits_net_eur: String,
    pub net_after_credits_eur: String,
    pub diagnostics_count: usize,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ProjectsOverview {
    pub total_projects_in_workspace: usize,
    pub matched_projects_count: usize,
    pub definite_projects_count: usize,
    pub projects_with_diagnostics_count: usize,
    pub excluded_projects_with_diagnostics: Vec<String>,
    pub definite_unbilled_billable_hours: String,
    pub definite_unbilled_fixed_net_eur: String,
    pub unbilled_fixed_scope: &'static str,
    pub definite_active_drafts_net_eur: String,
    pub definite_active_credits_net_eur: String,
    pub definite_net_after_credits_eur: String,
    pub projects: Vec<ProjectListRow>,
}

/// Output format for [`Billing::render_document`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    Markdown,
    Typst,
}

/// Deterministic strictly read-only draft preview of one native quote, invoice
/// draft, or credit note draft rendered directly from committed pile facts.
#[derive(Debug, Serialize)]
pub struct RenderedDocument {
    pub document: String,
    pub kind: String,
    pub project: String,
    pub active: bool,
    pub draft_only: bool,
    pub official_number: Option<String>,
    pub format: DocumentFormat,
    pub content: String,
}

fn hex(id: Id) -> String {
    format!("{id:X}")
}

/// Parse an exact rational from a decimal (`"18.5"`, `"2400.00"`) or fraction (`"1/3"`).
/// Never passes through binary floating point.
pub fn parse_rational(text: &str) -> Result<Ratio<i128>> {
    let s = text.trim();
    ensure!(!s.is_empty(), "rational value must not be empty");
    if let Some((num_s, den_s)) = s.split_once('/') {
        let num: i128 = num_s
            .trim()
            .parse()
            .with_context(|| format!("invalid rational numerator in {text:?}"))?;
        let den: i128 = den_s
            .trim()
            .parse()
            .with_context(|| format!("invalid rational denominator in {text:?}"))?;
        ensure!(den != 0, "rational denominator must not be zero in {text:?}");
        return Ok(Ratio::new(num, den));
    }
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    ensure!(!body.is_empty(), "invalid decimal {text:?}");
    let (whole, frac) = match body.split_once('.') {
        Some((w, f)) => (w, f),
        None => (body, ""),
    };
    ensure!(
        (!whole.is_empty() || !frac.is_empty())
            && whole.bytes().all(|b| b.is_ascii_digit())
            && frac.bytes().all(|b| b.is_ascii_digit()),
        "invalid decimal {text:?}"
    );
    let digits = format!("{whole}{frac}");
    let mut numer: i128 = digits
        .parse()
        .with_context(|| format!("decimal {text:?} overflows i128"))?;
    if neg {
        numer = numer
            .checked_neg()
            .with_context(|| format!("decimal {text:?} negation overflow"))?;
    }
    let scale = u32::try_from(frac.len()).context("decimal scale overflow")?;
    let denom = 10i128
        .checked_pow(scale)
        .with_context(|| format!("decimal scale {scale} overflows i128"))?;
    Ok(Ratio::new(numer, denom))
}

/// Parse an exact EUR amount (`"120.00"`, `"2400"`, `"120.00 EUR"`, `"1/3"`).
pub fn parse_eur(text: &str) -> Result<Amount<Euro>> {
    let trimmed = text.trim();
    let body = trimmed
        .strip_suffix("EUR")
        .map(str::trim)
        .unwrap_or(trimmed);
    let ratio = parse_rational(body).with_context(|| format!("invalid EUR amount {text:?}"))?;
    Ok(Amount::<Euro>::from_ratio(ratio))
}

/// Parse a percentage (`"19"`, `"7.5"`, `"0"`) into an exact proportion in `[0, 1]`.
pub fn parse_percent_proportion(text: &str, label: &str) -> Result<Ratio<i128>> {
    let trimmed = text.trim();
    let body = trimmed.strip_suffix('%').map(str::trim).unwrap_or(trimmed);
    let pct = parse_rational(body).with_context(|| format!("invalid {label} {text:?}"))?;
    ensure!(
        pct >= Ratio::from_integer(0) && pct <= Ratio::from_integer(100),
        "{label} must be within 0..=100, got {text:?}"
    );
    Ok(pct / Ratio::from_integer(100))
}

/// Commercial half-away-from-zero rounding to exact EUR cents.
pub fn round_eur_cents(amount: Amount<Euro>) -> Result<Amount<Euro>> {
    let r = amount.ratio();
    let numer = r
        .numer()
        .checked_mul(100)
        .context("cent rounding numerator overflow")?;
    let denom = *r.denom();
    let mut q = numer / denom;
    let rem = numer % denom;
    let twice_rem = rem
        .abs()
        .checked_mul(2)
        .context("cent rounding remainder overflow")?;
    if twice_rem >= denom {
        q = q
            .checked_add(if numer >= 0 { 1 } else { -1 })
            .context("cent rounding overflow")?;
    }
    Amount::<Euro>::from_minor(q).map_err(|e| anyhow::anyhow!("cent amount overflow: {e:?}"))
}

fn format_ratio(r: Ratio<i128>) -> String {
    if *r.denom() == 1 {
        return r.numer().to_string();
    }
    // Check if denominator divides 10^4 for clean decimal display (e.g. 18.5, 19.25).
    for scale in 1u32..=4 {
        let factor = 10i128.pow(scale);
        if factor % *r.denom() == 0 {
            if let Some(scaled) = r.numer().checked_mul(factor / *r.denom()) {
                let sign = if scaled < 0 { "-" } else { "" };
                let mag = scaled.unsigned_abs();
                let div = 10u128.pow(scale);
                let whole = mag / div;
                let frac_num = mag % div;
                let frac_padded = format!("{frac_num:0>width$}", width = scale as usize);
                let frac_trimmed = frac_padded.trim_end_matches('0');
                return if frac_trimmed.is_empty() {
                    format!("{sign}{whole}")
                } else {
                    format!("{sign}{whole}.{frac_trimmed}")
                };
            }
        }
    }
    format!("{}/{}", r.numer(), r.denom())
}

fn format_percent(prop: Ratio<i128>) -> String {
    format_ratio(prop * Ratio::from_integer(100))
}

fn format_eur_cents(amount: Amount<Euro>) -> Result<String> {
    let minor = amount
        .to_minor()
        .map_err(|e| anyhow::anyhow!("format non-cent EUR amount: {e:?}"))?;
    let sign = if minor < 0 { "-" } else { "" };
    let mag = minor.unsigned_abs();
    Ok(format!("{sign}{}.{:02} EUR", mag / 100, mag % 100))
}

fn format_eur_exact(amount: Amount<Euro>) -> String {
    if let Ok(text) = format_eur_cents(amount) {
        return text;
    }
    format!("{} EUR", format_ratio(amount.ratio()))
}

fn encode_eur(amount: Amount<Euro>) -> Result<Inline<Currency<Euro>>> {
    amount
        .try_to_inline()
        .map_err(|e| anyhow::anyhow!("encode EUR amount: {e:?}"))
}

fn decode_eur(value: Inline<Currency<Euro>>) -> Result<Amount<Euro>> {
    Amount::<Euro>::try_from_inline(&value)
        .map_err(|e| anyhow::anyhow!("decode EUR amount: {e:?}"))
}

fn decode_ratio(value: Inline<inlineencodings::R256BE>) -> Result<Ratio<i128>> {
    Ratio::<i128>::try_from_inline(&value)
        .map_err(|e| anyhow::anyhow!("decode rational value: {e:?}"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TextReadMode {
    /// Fail loudly if any text blob is unavailable (required before persisting derived drafts).
    Strict,
    /// Preserve open-world readability on read-only summaries with an explicit marker and diagnostic.
    Tolerant,
}

fn read_text_values(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    subject: Id,
    attr: &Attribute<inlineencodings::Handle<blobencodings::UTF8String>>,
    mode: TextReadMode,
    what: &str,
    diagnostics: Option<&mut Vec<String>>,
) -> Result<Vec<String>> {
    let mut values = Vec::new();
    let mut missing = Vec::new();
    for handle in find!(value: Text, pattern!(facts, [{ subject @ attr: ?value }])) {
        match BlobStoreGet::get::<View<str>, _>(reader, handle) {
            Ok(value) => values.push(value.to_string()),
            Err(err) => match mode {
                TextReadMode::Strict => {
                    bail!("unavailable text blob {handle:?} for {what}: {err}");
                }
                TextReadMode::Tolerant => {
                    missing.push(format!("{what}: unavailable text blob {handle:?} ({err})"));
                    values.push(format!("[unavailable text attachment {handle:?}]"));
                }
            },
        }
    }
    if let Some(diags) = diagnostics {
        diags.extend(missing);
    }
    values.sort();
    values.dedup();
    Ok(values)
}

fn one_unique<T: Eq + std::fmt::Debug>(
    values: impl IntoIterator<Item = T>,
    what: &str,
) -> Result<T> {
    let mut unique: Vec<T> = Vec::new();
    for v in values {
        if !unique.contains(&v) {
            unique.push(v);
        }
    }
    match unique.len() {
        0 => bail!("missing {what}"),
        1 => Ok(unique.pop().unwrap()),
        n => bail!("contradictory {what}: found {n} distinct values ({unique:?})"),
    }
}

fn optional_unique<T: Eq + std::fmt::Debug>(
    values: impl IntoIterator<Item = T>,
    what: &str,
) -> Result<Option<T>> {
    let mut unique: Vec<T> = Vec::new();
    for v in values {
        if !unique.contains(&v) {
            unique.push(v);
        }
    }
    match unique.len() {
        0 => Ok(None),
        1 => Ok(unique.pop()),
        n => bail!("contradictory {what}: found {n} distinct values ({unique:?})"),
    }
}

fn is_superseded(facts: &TribleSet, target: Id, kind: Id) -> bool {
    exists!(pattern!(facts, [
        { _?newer @ metadata::tag: kind, metadata::supersedes: target }
    ]))
}

struct ComputedTotals {
    net_exact: Amount<Euro>,
    tax_exact: Amount<Euro>,
    gross_exact: Amount<Euro>,
    net_rounded: Amount<Euro>,
    tax_rounded: Amount<Euro>,
    gross_rounded: Amount<Euro>,
    rounding_delta: Amount<Euro>,
    breakdown: Vec<TaxBreakdown>,
}

/// Compute exact rational and commercial-rounded EUR totals, grouping net by
/// exact VAT rate before applying VAT (per standard § 14 UStG invoicing).
///
/// Displayed cent reconciliation: each line's displayed net is rounded to EUR
/// cents half-away-from-zero first, and each VAT group's displayed net is the
/// exact sum of its displayed line nets so displayed line amounts always sum
/// to `tax_breakdown[*].net_eur` and document `net_eur`. VAT per rate group is
/// computed on that displayed net and rounded half-away-from-zero.
/// `rounding_delta` reports `gross_rounded - gross_exact` explicitly.
fn compute_totals(lines: &[(Ratio<i128>, Amount<Euro>)]) -> Result<ComputedTotals> {
    let mut by_rate: BTreeMap<Ratio<i128>, (Amount<Euro>, Amount<Euro>)> = BTreeMap::new();
    let mut net_exact = Amount::<Euro>::from_minor(0).unwrap();
    for &(rate, line_net) in lines {
        let line_net_rounded = round_eur_cents(line_net)?;
        net_exact = net_exact
            .checked_add(line_net)
            .map_err(|e| anyhow::anyhow!("net sum overflow: {e:?}"))?;
        let entry = by_rate.entry(rate).or_insert_with(|| {
            (
                Amount::<Euro>::from_minor(0).unwrap(),
                Amount::<Euro>::from_minor(0).unwrap(),
            )
        });
        entry.0 = entry
            .0
            .checked_add(line_net)
            .map_err(|e| anyhow::anyhow!("rate net sum overflow: {e:?}"))?;
        entry.1 = entry
            .1
            .checked_add(line_net_rounded)
            .map_err(|e| anyhow::anyhow!("rate rounded net sum overflow: {e:?}"))?;
    }

    let mut tax_exact = Amount::<Euro>::from_minor(0).unwrap();
    let mut net_rounded = Amount::<Euro>::from_minor(0).unwrap();
    let mut tax_rounded = Amount::<Euro>::from_minor(0).unwrap();
    let mut breakdown = Vec::new();

    for (rate, (rate_net_exact, rate_net_rounded)) in by_rate {
        let rate_tax_exact = rate_net_exact
            .checked_mul_ratio(rate)
            .map_err(|e| anyhow::anyhow!("tax multiply overflow: {e:?}"))?;
        let rate_tax_rounded = round_eur_cents(
            rate_net_rounded
                .checked_mul_ratio(rate)
                .map_err(|e| anyhow::anyhow!("rounded tax multiply overflow: {e:?}"))?,
        )?;
        tax_exact = tax_exact
            .checked_add(rate_tax_exact)
            .map_err(|e| anyhow::anyhow!("tax sum overflow: {e:?}"))?;
        net_rounded = net_rounded
            .checked_add(rate_net_rounded)
            .map_err(|e| anyhow::anyhow!("rounded net sum overflow: {e:?}"))?;
        tax_rounded = tax_rounded
            .checked_add(rate_tax_rounded)
            .map_err(|e| anyhow::anyhow!("rounded tax sum overflow: {e:?}"))?;
        breakdown.push(TaxBreakdown {
            tax_rate_percent: format_percent(rate),
            net_exact_eur: format_eur_exact(rate_net_exact),
            net_eur: format_eur_cents(rate_net_rounded)?,
            tax_exact_eur: format_eur_exact(rate_tax_exact),
            tax_eur: format_eur_cents(rate_tax_rounded)?,
        });
    }

    let gross_exact = net_exact
        .checked_add(tax_exact)
        .map_err(|e| anyhow::anyhow!("gross sum overflow: {e:?}"))?;
    let gross_rounded = net_rounded
        .checked_add(tax_rounded)
        .map_err(|e| anyhow::anyhow!("rounded gross sum overflow: {e:?}"))?;
    let rounding_delta = gross_rounded
        .checked_sub(gross_exact)
        .map_err(|e| anyhow::anyhow!("rounding delta overflow: {e:?}"))?;

    Ok(ComputedTotals {
        net_exact,
        tax_exact,
        gross_exact,
        net_rounded,
        tax_rounded,
        gross_rounded,
        rounding_delta,
        breakdown,
    })
}

#[derive(Clone, Debug)]
struct StoredQuoteLine {
    id: Id,
    position: i128,
    description: String,
    mode: BillingMode,
    quantity: Ratio<i128>,
    unit: String,
    unit_price: Amount<Euro>,
    discount: Ratio<i128>,
    tax_rate: Ratio<i128>,
    net_exact: Amount<Euro>,
}

fn read_quote_line(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    lid: Id,
    mode: TextReadMode,
    mut diagnostics: Option<&mut Vec<String>>,
) -> Result<StoredQuoteLine> {
    let pos = one_unique(
        find!(p: i128, pattern!(facts, [{ lid @ revolver::position: ?p }])),
        &format!("quote line {lid:X} position"),
    )?;
    let desc = one_unique(
        read_text_values(
            facts,
            reader,
            lid,
            &line::description,
            mode,
            &format!("quote line {lid:X} description"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("quote line {lid:X} description"),
    )?;
    let mode_id = one_unique(
        find!(m: Id, pattern!(facts, [{ lid @ billing_mode: ?m }])),
        &format!("quote line {lid:X} billing_mode"),
    )?;
    let line_mode = BillingMode::from_id(mode_id)?;
    let qty_vals: Result<Vec<_>> =
        find!(q: Inline<inlineencodings::R256BE>, pattern!(facts, [{ lid @ line::quantity: ?q }]))
            .map(decode_ratio)
            .collect();
    let quantity = one_unique(qty_vals?, &format!("quote line {lid:X} quantity"))?;
    let unit = one_unique(
        read_text_values(
            facts,
            reader,
            lid,
            &unit_label,
            mode,
            &format!("quote line {lid:X} unit"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("quote line {lid:X} unit"),
    )?;
    let price_vals: Result<Vec<_>> =
        find!(p: Inline<Currency<Euro>>, pattern!(facts, [{ lid @ line::unit_price: ?p }]))
            .map(decode_eur)
            .collect();
    let unit_price = one_unique(price_vals?, &format!("quote line {lid:X} unit_price"))?;
    let disc_vals: Result<Vec<_>> =
        find!(d: Inline<inlineencodings::R256BE>, pattern!(facts, [{ lid @ line::discount: ?d }]))
            .map(decode_ratio)
            .collect();
    let discount = optional_unique(disc_vals?, &format!("quote line {lid:X} discount"))?
        .unwrap_or_else(|| Ratio::from_integer(0));
    let tax_vals: Result<Vec<_>> =
        find!(t: Inline<inlineencodings::R256BE>, pattern!(facts, [{ lid @ tax_rate: ?t }]))
            .map(decode_ratio)
            .collect();
    let tr = one_unique(tax_vals?, &format!("quote line {lid:X} tax_rate"))?;
    let factor = quantity * (Ratio::from_integer(1) - discount);
    let net_exact = unit_price
        .checked_mul_ratio(factor)
        .map_err(|e| anyhow::anyhow!("quote line {lid:X} net overflow: {e:?}"))?;
    Ok(StoredQuoteLine {
        id: lid,
        position: pos,
        description: desc,
        mode: line_mode,
        quantity,
        unit,
        unit_price,
        discount,
        tax_rate: tr,
        net_exact,
    })
}

fn read_quote_lines(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    quote_id: Id,
    mode: TextReadMode,
    mut diagnostics: Option<&mut Vec<String>>,
) -> Result<Vec<StoredQuoteLine>> {
    let mut line_ids: Vec<Id> = find!(
        lid: Id,
        pattern!(facts, [{ ?lid @ metadata::tag: KIND_QUOTE_LINE, line::document: quote_id }])
    )
    .collect();
    line_ids.sort();
    line_ids.dedup();

    let mut out = Vec::with_capacity(line_ids.len());
    for lid in line_ids {
        out.push(read_quote_line(
            facts,
            reader,
            lid,
            mode,
            diagnostics.as_deref_mut(),
        )?);
    }
    out.sort_by_key(|l| (l.position, l.id));
    Ok(out)
}

#[derive(Clone, Debug)]
struct StoredTimeEntry {
    id: Id,
    service_date: CivilDate,
    hours: Ratio<i128>,
    billable: bool,
    hourly_rate: Option<Amount<Euro>>,
    quote_line: Option<Id>,
    performer: Option<Id>,
    note: String,
    supersedes: Vec<Id>,
    active: bool,
}

fn read_time_entry(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    tid: Id,
    mode: TextReadMode,
    diagnostics: Option<&mut Vec<String>>,
) -> Result<StoredTimeEntry> {
    let _proj = one_unique(
        find!(p: Id, pattern!(facts, [{ tid @ booking::project: ?p }])),
        &format!("time entry {tid:X} project"),
    )?;
    let day_vals: Result<Vec<_>> =
        find!(d: Inline<CivilDay>, pattern!(facts, [{ tid @ civil_date: ?d }]))
            .map(|v| {
                CivilDate::try_from_inline(&v)
                    .map_err(|e| anyhow::anyhow!("decode time entry {tid:X} civil_date: {e:?}"))
            })
            .collect();
    let service_date = one_unique(day_vals?, &format!("time entry {tid:X} service_date"))?;
    let hrs_vals: Result<Vec<_>> =
        find!(h: Inline<inlineencodings::R256BE>, pattern!(facts, [{ tid @ booking::quantity: ?h }]))
            .map(decode_ratio)
            .collect();
    let hours = one_unique(hrs_vals?, &format!("time entry {tid:X} hours"))?;
    let billable = one_unique(
        find!(b: bool, pattern!(facts, [{ tid @ booking::billable: ?b }])),
        &format!("time entry {tid:X} billable"),
    )?;
    let rate_vals: Result<Vec<_>> =
        find!(r: Inline<Currency<Euro>>, pattern!(facts, [{ tid @ booking::unit_price: ?r }]))
            .map(decode_eur)
            .collect();
    let hourly_rate = optional_unique(rate_vals?, &format!("time entry {tid:X} hourly_rate"))?;
    let qline = optional_unique(
        find!(ql: Id, pattern!(facts, [{ tid @ quote_line: ?ql }])),
        &format!("time entry {tid:X} quote_line"),
    )?;
    let perf = optional_unique(
        find!(p: Id, pattern!(facts, [{ tid @ performer: ?p }])),
        &format!("time entry {tid:X} performer"),
    )?;
    let note = one_unique(
        read_text_values(
            facts,
            reader,
            tid,
            &booking::note,
            mode,
            &format!("time entry {tid:X} note"),
            diagnostics,
        )?,
        &format!("time entry {tid:X} note"),
    )?;
    let mut supersedes: Vec<Id> = find!(
        p: Id,
        pattern!(facts, [{ tid @ metadata::supersedes: ?p }])
    )
    .collect();
    supersedes.sort();
    supersedes.dedup();
    let active = !is_superseded(facts, tid, KIND_TIME_RECORD);
    Ok(StoredTimeEntry {
        id: tid,
        service_date,
        hours,
        billable,
        hourly_rate,
        quote_line: qline,
        performer: perf,
        note,
        supersedes,
        active,
    })
}

fn is_hourly_unit(unit: &str) -> bool {
    matches!(
        unit.trim().to_ascii_lowercase().as_str(),
        "std" | "std." | "stunde" | "stunden" | "h" | "hr" | "hrs" | "hour" | "hours"
    )
}

/// Connected component of `start` under `metadata::supersedes` edges.
///
/// Traverses untagged predecessors as well so partial imports whose shared
/// predecessor lacks its `kind` tag still group sibling tips into one lineage.
fn supersedes_lineage(facts: &TribleSet, start: Id, _kind: Id) -> BTreeSet<Id> {
    let mut visited = BTreeSet::new();
    let mut queue = vec![start];
    visited.insert(start);
    while let Some(cur) = queue.pop() {
        for prev in find!(
            p: Id,
            pattern!(facts, [{ cur @ metadata::supersedes: ?p }])
        ) {
            if visited.insert(prev) {
                queue.push(prev);
            }
        }
        for next in find!(
            n: Id,
            pattern!(facts, [{ ?n @ metadata::supersedes: cur }])
        ) {
            if visited.insert(next) {
                queue.push(next);
            }
        }
    }
    visited
}

/// Draft lines credited by active non-superseded credit-note drafts on `project_id`,
/// optionally excluding credit-note drafts being superseded in this write.
fn active_credit_notes_by_draft_line(
    facts: &TribleSet,
    project_id: Id,
    ignored_credit_notes: &BTreeSet<Id>,
) -> BTreeMap<Id, Vec<Id>> {
    let mut map: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    let cns: Vec<Id> = find!(
        cn: Id,
        pattern!(facts, [{ ?cn @ metadata::tag: KIND_CREDIT_NOTE_DRAFT, sales::project: project_id }])
    )
    .collect();
    for cn in cns {
        if ignored_credit_notes.contains(&cn) || is_superseded(facts, cn, KIND_CREDIT_NOTE_DRAFT) {
            continue;
        }
        for dl in find!(
            dl: Id,
            pattern!(facts, [
                { _?cl @ metadata::tag: KIND_CREDIT_LINE, line::document: cn, credit_source_draft_line: ?dl }
            ])
        ) {
            let entry = map.entry(dl).or_default();
            if !entry.contains(&cn) {
                entry.push(cn);
            }
        }
    }
    for v in map.values_mut() {
        v.sort();
    }
    map
}

/// Active non-superseded credit-note drafts referencing each `KIND_INVOICE_DRAFT`.
fn active_credit_notes_by_source_draft(
    facts: &TribleSet,
    project_id: Id,
) -> BTreeMap<Id, Vec<Id>> {
    let mut map: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    let cns: Vec<Id> = find!(
        cn: Id,
        pattern!(facts, [{ ?cn @ metadata::tag: KIND_CREDIT_NOTE_DRAFT, sales::project: project_id }])
    )
    .collect();
    for cn in cns {
        if is_superseded(facts, cn, KIND_CREDIT_NOTE_DRAFT) {
            continue;
        }
        for sd in find!(d: Id, pattern!(facts, [{ cn @ credit_source_draft: ?d }])) {
            let entry = map.entry(sd).or_default();
            if !entry.contains(&cn) {
                entry.push(cn);
            }
        }
    }
    for v in map.values_mut() {
        v.sort();
    }
    map
}

fn active_drafts_referencing_time(
    facts: &TribleSet,
    project_id: Id,
    ignored_drafts: &BTreeSet<Id>,
) -> BTreeMap<Id, Vec<Id>> {
    let credited_lines = active_credit_notes_by_draft_line(facts, project_id, &BTreeSet::new());
    let mut map: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    let drafts: Vec<Id> = find!(
        d: Id,
        pattern!(facts, [{ ?d @ metadata::tag: KIND_INVOICE_DRAFT, sales::project: project_id }])
    )
    .collect();
    for d in drafts {
        if ignored_drafts.contains(&d) || is_superseded(facts, d, KIND_INVOICE_DRAFT) {
            continue;
        }
        let dlines: Vec<Id> = find!(
            dl: Id,
            pattern!(facts, [{ ?dl @ metadata::tag: KIND_DRAFT_LINE, line::document: d }])
        )
        .collect();
        let mut line_referenced_time = BTreeSet::new();
        let mut active_time_ids = BTreeSet::new();
        let mut has_uncredited_line = false;
        let mut has_credited_line = false;
        for dl in &dlines {
            let dl_credited = credited_lines.contains_key(dl);
            if dl_credited {
                has_credited_line = true;
            } else {
                has_uncredited_line = true;
            }
            for tid in find!(t: Id, pattern!(facts, [{ *dl @ draft_source_time: ?t }])) {
                line_referenced_time.insert(tid);
                if !dl_credited {
                    active_time_ids.insert(tid);
                }
            }
        }
        // Preserve draft-level `draft_source_time` entries that were not attached to any
        // draft line unless every line of `d` has been credited (full Storno).
        let fully_credited = has_credited_line && !has_uncredited_line;
        if !fully_credited {
            for tid in find!(t: Id, pattern!(facts, [{ d @ draft_source_time: ?t }])) {
                if !line_referenced_time.contains(&tid) {
                    active_time_ids.insert(tid);
                }
            }
        }
        for tid in active_time_ids {
            for member in supersedes_lineage(facts, tid, KIND_TIME_RECORD) {
                let entry = map.entry(member).or_default();
                if !entry.contains(&d) {
                    entry.push(d);
                }
            }
        }
    }
    for v in map.values_mut() {
        v.sort();
    }
    map
}

fn active_drafts_referencing_fixed_quotes(
    facts: &TribleSet,
    project_id: Id,
    ignored_drafts: &BTreeSet<Id>,
) -> (BTreeMap<Id, Vec<Id>>, BTreeMap<Id, Vec<(Id, Id)>>) {
    let credited_lines = active_credit_notes_by_draft_line(facts, project_id, &BTreeSet::new());
    let mut by_line: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    let mut by_quote: BTreeMap<Id, Vec<(Id, Id)>> = BTreeMap::new();
    let drafts: Vec<Id> = find!(
        d: Id,
        pattern!(facts, [{ ?d @ metadata::tag: KIND_INVOICE_DRAFT, sales::project: project_id }])
    )
    .collect();
    for d in drafts {
        if ignored_drafts.contains(&d) || is_superseded(facts, d, KIND_INVOICE_DRAFT) {
            continue;
        }
        for (dl, ql) in find!(
            (dl: Id, ql: Id),
            pattern!(facts, [
                { ?dl @ metadata::tag: KIND_DRAFT_LINE, line::document: d, billing_mode: BILLING_FIXED, quote_line: ?ql }
            ])
        ) {
            if credited_lines.contains_key(&dl) {
                continue;
            }
            let entry = by_line.entry(ql).or_default();
            if !entry.contains(&d) {
                entry.push(d);
            }
            for qid in find!(q: Id, pattern!(facts, [{ ql @ metadata::tag: KIND_QUOTE_LINE, line::document: ?q }])) {
                for qmember in supersedes_lineage(facts, qid, KIND_QUOTE) {
                    let qentry = by_quote.entry(qmember).or_default();
                    let pair = (qid, d);
                    if !qentry.contains(&pair) {
                        qentry.push(pair);
                    }
                }
            }
        }
    }
    for v in by_line.values_mut() {
        v.sort();
    }
    for v in by_quote.values_mut() {
        v.sort();
    }
    (by_line, by_quote)
}

fn lineage_root(facts: &TribleSet, start: Id, kind: Id) -> Id {
    let lineage = supersedes_lineage(facts, start, kind);
    *lineage
        .iter()
        .next()
        .expect("supersedes_lineage always contains its start id")
}

#[derive(Clone, Debug)]
struct StoredDraftLine {
    id: Id,
    position: i128,
    description: String,
    mode: BillingMode,
    quantity: Ratio<i128>,
    unit: String,
    unit_price: Amount<Euro>,
    discount: Ratio<i128>,
    tax_rate: Ratio<i128>,
    net_exact: Amount<Euro>,
    net_rounded: Amount<Euro>,
    quote_lines: Vec<Id>,
    time_entries: Vec<Id>,
}

fn read_draft_line(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    lid: Id,
    mode: TextReadMode,
    mut diagnostics: Option<&mut Vec<String>>,
) -> Result<StoredDraftLine> {
    let pos = one_unique(
        find!(p: i128, pattern!(facts, [{ lid @ revolver::position: ?p }])),
        &format!("draft line {lid:X} position"),
    )?;
    let desc = one_unique(
        read_text_values(
            facts,
            reader,
            lid,
            &line::description,
            mode,
            &format!("draft line {lid:X} description"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("draft line {lid:X} description"),
    )?;
    let mode_id = one_unique(
        find!(m: Id, pattern!(facts, [{ lid @ billing_mode: ?m }])),
        &format!("draft line {lid:X} billing_mode"),
    )?;
    let line_mode = BillingMode::from_id(mode_id)?;
    let qty_vals: Result<Vec<_>> =
        find!(q: Inline<inlineencodings::R256BE>, pattern!(facts, [{ lid @ line::quantity: ?q }]))
            .map(decode_ratio)
            .collect();
    let quantity = one_unique(qty_vals?, &format!("draft line {lid:X} quantity"))?;
    let unit = one_unique(
        read_text_values(
            facts,
            reader,
            lid,
            &unit_label,
            mode,
            &format!("draft line {lid:X} unit"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("draft line {lid:X} unit"),
    )?;
    let price_vals: Result<Vec<_>> =
        find!(p: Inline<Currency<Euro>>, pattern!(facts, [{ lid @ line::unit_price: ?p }]))
            .map(decode_eur)
            .collect();
    let unit_price = one_unique(price_vals?, &format!("draft line {lid:X} unit_price"))?;
    let disc_vals: Result<Vec<_>> =
        find!(d: Inline<inlineencodings::R256BE>, pattern!(facts, [{ lid @ line::discount: ?d }]))
            .map(decode_ratio)
            .collect();
    let discount = optional_unique(disc_vals?, &format!("draft line {lid:X} discount"))?
        .unwrap_or_else(|| Ratio::from_integer(0));
    let tax_vals: Result<Vec<_>> =
        find!(t: Inline<inlineencodings::R256BE>, pattern!(facts, [{ lid @ tax_rate: ?t }]))
            .map(decode_ratio)
            .collect();
    let tr = one_unique(tax_vals?, &format!("draft line {lid:X} tax_rate"))?;
    let net_vals: Result<Vec<_>> =
        find!(n: Inline<Currency<Euro>>, pattern!(facts, [{ lid @ line::total: ?n }]))
            .map(decode_eur)
            .collect();
    let net_exact = one_unique(net_vals?, &format!("draft line {lid:X} total"))?;
    let net_rounded = round_eur_cents(net_exact)?;
    let mut qlines: Vec<Id> = find!(ql: Id, pattern!(facts, [{ lid @ quote_line: ?ql }])).collect();
    qlines.sort();
    qlines.dedup();
    let mut t_ids: Vec<Id> =
        find!(t: Id, pattern!(facts, [{ lid @ draft_source_time: ?t }])).collect();
    t_ids.sort();
    t_ids.dedup();
    Ok(StoredDraftLine {
        id: lid,
        position: pos,
        description: desc,
        mode: line_mode,
        quantity,
        unit,
        unit_price,
        discount,
        tax_rate: tr,
        net_exact,
        net_rounded,
        quote_lines: qlines,
        time_entries: t_ids,
    })
}

fn read_credit_tax_buckets(
    facts: &TribleSet,
    cn_id: Id,
) -> Result<BTreeMap<Ratio<i128>, Amount<Euro>>> {
    let mut tb_ids: Vec<Id> = find!(
        tb: Id,
        pattern!(facts, [{ ?tb @ metadata::tag: KIND_CREDIT_TAX_BUCKET, line::document: cn_id }])
    )
    .collect();
    tb_ids.sort();
    tb_ids.dedup();
    let mut buckets: BTreeMap<Ratio<i128>, Amount<Euro>> = BTreeMap::new();
    for tb in tb_ids {
        let rate_vals: Result<Vec<_>> =
            find!(t: Inline<inlineencodings::R256BE>, pattern!(facts, [{ tb @ tax_rate: ?t }]))
                .map(decode_ratio)
                .collect();
        let rate = one_unique(rate_vals?, &format!("credit tax bucket {tb:X} tax_rate"))?;
        let tax_vals: Result<Vec<_>> =
            find!(t: Inline<Currency<Euro>>, pattern!(facts, [{ tb @ sales::tax_total: ?t }]))
                .map(decode_eur)
                .collect();
        let tax = one_unique(tax_vals?, &format!("credit tax bucket {tb:X} tax_total"))?;
        if let Some(prev) = buckets.insert(rate, tax) {
            bail!(
                "credit note {cn_id:X} has duplicate tax buckets for rate {}% ({:?} vs {:?})",
                format_percent(rate),
                prev,
                tax
            );
        }
    }
    Ok(buckets)
}

fn compute_totals_with_tax_overrides(
    rate_nets: &[(Ratio<i128>, Amount<Euro>)],
    tax_overrides: &BTreeMap<Ratio<i128>, Amount<Euro>>,
) -> Result<ComputedTotals> {
    let mut by_rate: BTreeMap<Ratio<i128>, (Amount<Euro>, Amount<Euro>)> = BTreeMap::new();
    for &(rate, line_net_exact) in rate_nets {
        let line_net_rounded = round_eur_cents(line_net_exact)?;
        let entry = by_rate.entry(rate).or_insert_with(|| {
            (
                Amount::<Euro>::from_minor(0).unwrap(),
                Amount::<Euro>::from_minor(0).unwrap(),
            )
        });
        entry.0 = entry
            .0
            .checked_add(line_net_exact)
            .map_err(|e| anyhow::anyhow!("net sum overflow: {e:?}"))?;
        entry.1 = entry
            .1
            .checked_add(line_net_rounded)
            .map_err(|e| anyhow::anyhow!("rounded net sum overflow: {e:?}"))?;
    }
    for &rate in tax_overrides.keys() {
        ensure!(
            by_rate.contains_key(&rate),
            "persisted credit tax bucket rate {}% does not match any credit line",
            format_percent(rate)
        );
    }

    let mut net_exact = Amount::<Euro>::from_minor(0).unwrap();
    let mut net_rounded = Amount::<Euro>::from_minor(0).unwrap();
    let mut tax_exact = Amount::<Euro>::from_minor(0).unwrap();
    let mut tax_rounded = Amount::<Euro>::from_minor(0).unwrap();
    let mut breakdown = Vec::with_capacity(by_rate.len());

    for (rate, (r_net_exact, r_net_rounded)) in by_rate {
        let r_tax_exact = r_net_exact
            .checked_mul_ratio(rate)
            .map_err(|e| anyhow::anyhow!("tax overflow: {e:?}"))?;
        let r_tax_rounded = match tax_overrides.get(&rate) {
            Some(&persisted) => persisted,
            None => round_eur_cents(
                r_net_rounded
                    .checked_mul_ratio(rate)
                    .map_err(|e| anyhow::anyhow!("rounded tax overflow: {e:?}"))?,
            )?,
        };
        net_exact = net_exact
            .checked_add(r_net_exact)
            .map_err(|e| anyhow::anyhow!("total net overflow: {e:?}"))?;
        net_rounded = net_rounded
            .checked_add(r_net_rounded)
            .map_err(|e| anyhow::anyhow!("total rounded net overflow: {e:?}"))?;
        tax_exact = tax_exact
            .checked_add(r_tax_exact)
            .map_err(|e| anyhow::anyhow!("total tax overflow: {e:?}"))?;
        tax_rounded = tax_rounded
            .checked_add(r_tax_rounded)
            .map_err(|e| anyhow::anyhow!("total rounded tax overflow: {e:?}"))?;
        breakdown.push(TaxBreakdown {
            tax_rate_percent: format_percent(rate),
            net_exact_eur: format_eur_exact(r_net_exact),
            net_eur: format_eur_cents(r_net_rounded)?,
            tax_exact_eur: format_eur_exact(r_tax_exact),
            tax_eur: format_eur_cents(r_tax_rounded)?,
        });
    }

    let gross_exact = net_exact
        .checked_add(tax_exact)
        .map_err(|e| anyhow::anyhow!("gross overflow: {e:?}"))?;
    let gross_rounded = net_rounded
        .checked_add(tax_rounded)
        .map_err(|e| anyhow::anyhow!("rounded gross overflow: {e:?}"))?;
    let rounding_delta = gross_rounded
        .checked_sub(gross_exact)
        .map_err(|e| anyhow::anyhow!("rounding delta overflow: {e:?}"))?;
    Ok(ComputedTotals {
        net_exact,
        tax_exact,
        gross_exact,
        net_rounded,
        tax_rounded,
        gross_rounded,
        rounding_delta,
        breakdown,
    })
}

struct PriorCreditRate {
    net: Amount<Euro>,
    tax: Amount<Euro>,
    credit_notes: Vec<Id>,
}

/// Sum prior active non-superseded credit-note net and rounded tax per VAT rate
/// for `source_draft`, excluding credit notes in `ignored_cns`, and collect the
/// VAT rates carried by active credit notes being superseded (`ignored_cns`).
fn prior_credit_rate_totals(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    project_id: Id,
    source_draft: Id,
    ignored_cns: &BTreeSet<Id>,
) -> Result<(BTreeMap<Ratio<i128>, PriorCreditRate>, BTreeSet<Ratio<i128>>)> {
    let mut cn_ids: Vec<Id> = find!(
        cn: Id,
        pattern!(facts, [
            { ?cn @ metadata::tag: KIND_CREDIT_NOTE_DRAFT, sales::project: project_id, credit_source_draft: source_draft }
        ])
    )
    .collect();
    cn_ids.sort();
    cn_ids.dedup();
    let mut prior: BTreeMap<Ratio<i128>, PriorCreditRate> = BTreeMap::new();
    let mut superseded_rates: BTreeSet<Ratio<i128>> = BTreeSet::new();
    for cn in cn_ids {
        if is_superseded(facts, cn, KIND_CREDIT_NOTE_DRAFT) {
            continue;
        }
        let mut line_ids: Vec<Id> = find!(
            lid: Id,
            pattern!(facts, [{ ?lid @ metadata::tag: KIND_CREDIT_LINE, line::document: cn }])
        )
        .collect();
        line_ids.sort();
        line_ids.dedup();
        if ignored_cns.contains(&cn) {
            for lid in line_ids {
                let stored = read_draft_line(facts, reader, lid, TextReadMode::Tolerant, None)?;
                superseded_rates.insert(stored.tax_rate);
            }
            continue;
        }
        let mut cn_net_by_rate: BTreeMap<Ratio<i128>, Amount<Euro>> = BTreeMap::new();
        for lid in line_ids {
            let stored = read_draft_line(facts, reader, lid, TextReadMode::Tolerant, None)?;
            let entry = cn_net_by_rate
                .entry(stored.tax_rate)
                .or_insert_with(|| Amount::<Euro>::from_minor(0).unwrap());
            *entry = entry
                .checked_add(stored.net_rounded)
                .map_err(|e| anyhow::anyhow!("prior credit net overflow: {e:?}"))?;
        }
        let stored_buckets = read_credit_tax_buckets(facts, cn)?;
        for (rate, net_r) in cn_net_by_rate {
            let tax_r = match stored_buckets.get(&rate) {
                Some(&persisted) => persisted,
                None => round_eur_cents(
                    net_r
                        .checked_mul_ratio(rate)
                        .map_err(|e| anyhow::anyhow!("prior credit fallback tax overflow: {e:?}"))?,
                )?,
            };
            let entry = prior.entry(rate).or_insert_with(|| PriorCreditRate {
                net: Amount::<Euro>::from_minor(0).unwrap(),
                tax: Amount::<Euro>::from_minor(0).unwrap(),
                credit_notes: Vec::new(),
            });
            entry.net = entry
                .net
                .checked_add(net_r)
                .map_err(|e| anyhow::anyhow!("prior cumulative credit net overflow: {e:?}"))?;
            entry.tax = entry
                .tax
                .checked_add(tax_r)
                .map_err(|e| anyhow::anyhow!("prior cumulative credit tax overflow: {e:?}"))?;
            entry.credit_notes.push(cn);
        }
    }
    Ok((prior, superseded_rates))
}

/// Compute cumulative-rounded per-VAT-rate tax for a new/revised credit note so
/// splitting credits across partial credit notes or revisions preserves exact
/// cumulative VAT (`round_eur_cents(cumulative_net * rate)`) across active credits.
fn compute_cumulative_credit_totals(
    rate_nets: &[(Ratio<i128>, Amount<Euro>)],
    prior_by_rate: &BTreeMap<Ratio<i128>, PriorCreditRate>,
    superseded_rates: &BTreeSet<Ratio<i128>>,
) -> Result<(ComputedTotals, BTreeMap<Ratio<i128>, Amount<Euro>>)> {
    let mut this_net_by_rate: BTreeMap<Ratio<i128>, Amount<Euro>> = BTreeMap::new();
    for &(rate, line_net_exact) in rate_nets {
        let line_net_rounded = round_eur_cents(line_net_exact)?;
        let entry = this_net_by_rate
            .entry(rate)
            .or_insert_with(|| Amount::<Euro>::from_minor(0).unwrap());
        *entry = entry
            .checked_add(line_net_rounded)
            .map_err(|e| anyhow::anyhow!("credit rounded net overflow: {e:?}"))?;
    }

    // Verify rates removed by a credit revision leave remaining active credit notes
    // at exact cumulative VAT (neither overcredited nor undercredited).
    for (&rate, prior_rate) in prior_by_rate {
        if !this_net_by_rate.contains_key(&rate) && superseded_rates.contains(&rate) {
            let expected_tax = round_eur_cents(
                prior_rate
                    .net
                    .checked_mul_ratio(rate)
                    .map_err(|e| anyhow::anyhow!("prior rate cumulative VAT overflow: {e:?}"))?,
            )?;
            if prior_rate.tax != expected_tax {
                let affected_hex: Vec<String> =
                    prior_rate.credit_notes.iter().copied().map(hex).collect();
                bail!(
                    "revising credit note would leave remaining active credit note(s) {} with rounded VAT ({}) instead of cumulative VAT ({}) at {}%; supersede those credit note(s) together",
                    affected_hex.join(", "),
                    format_eur_cents(prior_rate.tax)?,
                    format_eur_cents(expected_tax)?,
                    format_percent(rate)
                );
            }
        }
    }

    let mut tax_overrides: BTreeMap<Ratio<i128>, Amount<Euro>> = BTreeMap::new();
    for (&rate, &this_net) in &this_net_by_rate {
        let (prev_net, prev_tax, affected_cns): (Amount<Euro>, Amount<Euro>, &[Id]) =
            match prior_by_rate.get(&rate) {
                Some(p) => (p.net, p.tax, &p.credit_notes),
                None => (
                    Amount::<Euro>::from_minor(0).unwrap(),
                    Amount::<Euro>::from_minor(0).unwrap(),
                    &[],
                ),
            };
        let cum_net = prev_net
            .checked_add(this_net)
            .map_err(|e| anyhow::anyhow!("cumulative credit net overflow: {e:?}"))?;
        let cum_tax = round_eur_cents(
            cum_net
                .checked_mul_ratio(rate)
                .map_err(|e| anyhow::anyhow!("cumulative credit VAT overflow: {e:?}"))?,
        )?;
        if cum_tax < prev_tax {
            let affected_hex: Vec<String> = affected_cns.iter().copied().map(hex).collect();
            bail!(
                "revising credit note would leave prior active credit note(s) {} with more rounded VAT ({}) than cumulative VAT ({}) at {}%; supersede those credit note(s) together",
                affected_hex.join(", "),
                format_eur_cents(prev_tax)?,
                format_eur_cents(cum_tax)?,
                format_percent(rate)
            );
        }
        let delta_tax = cum_tax
            .checked_sub(prev_tax)
            .map_err(|e| anyhow::anyhow!("credit delta VAT overflow: {e:?}"))?;
        tax_overrides.insert(rate, delta_tax);
    }

    let totals = compute_totals_with_tax_overrides(rate_nets, &tax_overrides)?;
    Ok((totals, tax_overrides))
}

fn read_credit_note_view(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    cn_id: Id,
    project_id: Id,
    mode: TextReadMode,
    mut diagnostics: Option<&mut Vec<String>>,
) -> Result<CreditNoteDraftView> {
    let day_vals: Result<Vec<_>> =
        find!(d: Inline<CivilDay>, pattern!(facts, [{ cn_id @ civil_date: ?d }]))
            .map(|v| {
                CivilDate::try_from_inline(&v)
                    .map_err(|e| anyhow::anyhow!("decode credit note {cn_id:X} civil_date: {e:?}"))
            })
            .collect();
    let credit_date = one_unique(day_vals?, &format!("credit note {cn_id:X} date"))?;
    let source_draft = one_unique(
        find!(d: Id, pattern!(facts, [{ cn_id @ credit_source_draft: ?d }])),
        &format!("credit note {cn_id:X} source_draft"),
    )?;
    let label = optional_unique(
        read_text_values(
            facts,
            reader,
            cn_id,
            &draft_label,
            mode,
            &format!("credit note {cn_id:X} credit_label"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("credit note {cn_id:X} credit_label"),
    )?;
    let reason = one_unique(
        read_text_values(
            facts,
            reader,
            cn_id,
            &metadata::description,
            mode,
            &format!("credit note {cn_id:X} reason"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("credit note {cn_id:X} reason"),
    )?;
    let mut line_ids: Vec<Id> = find!(
        lid: Id,
        pattern!(facts, [{ ?lid @ metadata::tag: KIND_CREDIT_LINE, line::document: cn_id }])
    )
    .collect();
    line_ids.sort();
    line_ids.dedup();
    let mut raw_lines = Vec::new();
    let mut rate_nets = Vec::new();
    for lid in line_ids {
        let src_dl = one_unique(
            find!(dl: Id, pattern!(facts, [{ lid @ credit_source_draft_line: ?dl }])),
            &format!("credit line {lid:X} source_draft_line"),
        )?;
        let stored = read_draft_line(facts, reader, lid, mode, diagnostics.as_deref_mut())?;
        rate_nets.push((stored.tax_rate, stored.net_exact));
        raw_lines.push((
            stored.position,
            lid,
            CreditLineView {
                id: hex(lid),
                position: stored.position,
                source_draft_line: hex(src_dl),
                description: stored.description,
                billing_mode: stored.mode,
                quantity: format_ratio(stored.quantity),
                unit: stored.unit,
                unit_price_eur: format_eur_exact(stored.unit_price),
                discount_percent: format_percent(stored.discount),
                tax_rate_percent: format_percent(stored.tax_rate),
                net_exact_eur: format_eur_exact(stored.net_exact),
                net_eur: format_eur_cents(stored.net_rounded)?,
            },
        ));
    }
    raw_lines.sort_by_key(|(pos, lid, _)| (*pos, *lid));
    let stored_buckets = read_credit_tax_buckets(facts, cn_id)?;
    let totals = if stored_buckets.is_empty() {
        compute_totals(&rate_nets)?
    } else {
        compute_totals_with_tax_overrides(&rate_nets, &stored_buckets)?
    };
    Ok(CreditNoteDraftView {
        credit_note: hex(cn_id),
        draft_only: true,
        official_credit_note_number: None,
        credit_label: label,
        project: hex(project_id),
        source_draft: hex(source_draft),
        credit_date: credit_date.to_string(),
        reason,
        active: !is_superseded(facts, cn_id, KIND_CREDIT_NOTE_DRAFT),
        lines: raw_lines.into_iter().map(|(_, _, v)| v).collect(),
        tax_breakdown: totals.breakdown,
        credited_net_exact_eur: format_eur_exact(totals.net_exact),
        credited_tax_exact_eur: format_eur_exact(totals.tax_exact),
        credited_gross_exact_eur: format_eur_exact(totals.gross_exact),
        credited_net_eur: format_eur_cents(totals.net_rounded)?,
        credited_tax_eur: format_eur_cents(totals.tax_rounded)?,
        credited_gross_eur: format_eur_cents(totals.gross_rounded)?,
        rounding_delta_eur: format_eur_exact(totals.rounding_delta),
    })
}

fn read_draft_view(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    draft_id: Id,
    project_id: Id,
    all_project_time: &[StoredTimeEntry],
    active_draft_map: &BTreeMap<Id, Vec<Id>>,
    mode: TextReadMode,
    mut diagnostics: Option<&mut Vec<String>>,
) -> Result<InvoiceDraftView> {
    let draft_day_vals: Result<Vec<_>> =
        find!(d: Inline<CivilDay>, pattern!(facts, [{ draft_id @ civil_date: ?d }]))
            .map(|v| {
                CivilDate::try_from_inline(&v)
                    .map_err(|e| anyhow::anyhow!("decode draft {draft_id:X} civil_date: {e:?}"))
            })
            .collect();
    let draft_date = one_unique(draft_day_vals?, &format!("draft {draft_id:X} date"))?;
    let label = optional_unique(
        read_text_values(
            facts,
            reader,
            draft_id,
            &draft_label,
            mode,
            &format!("draft {draft_id:X} draft_label"),
            diagnostics.as_deref_mut(),
        )?,
        &format!("draft {draft_id:X} draft_label"),
    )?;
    let src_quote = optional_unique(
        find!(q: Id, pattern!(facts, [{ draft_id @ draft_source_quote: ?q }])),
        &format!("draft {draft_id:X} source_quote"),
    )?;
    let mut line_ids: Vec<Id> = find!(
        lid: Id,
        pattern!(facts, [{ ?lid @ metadata::tag: KIND_DRAFT_LINE, line::document: draft_id }])
    )
    .collect();
    line_ids.sort();
    line_ids.dedup();

    let mut raw_lines = Vec::new();
    let mut rate_nets = Vec::new();
    for lid in line_ids {
        let stored = read_draft_line(facts, reader, lid, mode, diagnostics.as_deref_mut())?;
        let single_qline = (stored.quote_lines.len() == 1).then(|| stored.quote_lines[0]);
        rate_nets.push((stored.tax_rate, stored.net_exact));
        raw_lines.push((
            stored.position,
            lid,
            DraftLineView {
                id: hex(lid),
                position: stored.position,
                description: stored.description,
                billing_mode: stored.mode,
                quantity: format_ratio(stored.quantity),
                unit: stored.unit,
                unit_price_eur: format_eur_exact(stored.unit_price),
                discount_percent: format_percent(stored.discount),
                tax_rate_percent: format_percent(stored.tax_rate),
                net_exact_eur: format_eur_exact(stored.net_exact),
                net_eur: format_eur_cents(stored.net_rounded)?,
                source_quote_line: single_qline.map(hex),
                source_quote_lines: stored.quote_lines.iter().copied().map(hex).collect(),
                source_time_entries: stored.time_entries.into_iter().map(hex).collect(),
            },
            single_qline,
            stored.quantity,
            stored.net_rounded,
        ));
    }
    raw_lines.sort_by_key(|(pos, lid, _, _, _, _)| (*pos, *lid));

    let totals = compute_totals(&rate_nets)?;

    let mut included_time: Vec<Id> =
        find!(t: Id, pattern!(facts, [{ draft_id @ draft_source_time: ?t }])).collect();
    included_time.sort();
    included_time.dedup();
    let included_set: BTreeSet<Id> = included_time.iter().copied().collect();

    let mut quote_variances = Vec::new();
    if let Some(qid) = src_quote {
        // Only inspect TimeAndMaterials quote lines for informational variance so an
        // unavailable blob on an unused Fixed or Note sibling line never breaks reading
        // a draft whose billed lines are all valid.
        let mut tm_lids: Vec<Id> = find!(
            lid: Id,
            pattern!(facts, [
                { ?lid @ metadata::tag: KIND_QUOTE_LINE, line::document: qid, billing_mode: BILLING_TIME_AND_MATERIALS }
            ])
        )
        .collect();
        tm_lids.sort();
        tm_lids.dedup();
        let tm_res: Result<Vec<StoredQuoteLine>> = tm_lids
            .into_iter()
            .map(|lid| {
                read_quote_line(
                    facts,
                    reader,
                    lid,
                    mode,
                    diagnostics.as_deref_mut(),
                )
            })
            .collect();
        match tm_res {
            Ok(mut qlines) => {
                qlines.sort_by_key(|l| (l.position, l.id));
                let mut billed_by_qline: BTreeMap<Id, (Ratio<i128>, Amount<Euro>)> =
                    BTreeMap::new();
                for (_, _, _, qline, qty, net_rounded) in &raw_lines {
                    if let Some(ql) = *qline {
                        let entry = billed_by_qline.entry(ql).or_insert_with(|| {
                            (
                                Ratio::from_integer(0),
                                Amount::<Euro>::from_minor(0).unwrap(),
                            )
                        });
                        entry.0 += *qty;
                        entry.1 = entry
                            .1
                            .checked_add(*net_rounded)
                            .map_err(|e| anyhow::anyhow!("variance net sum overflow: {e:?}"))?;
                    }
                }
                for ql in qlines {
                    if ql.mode == BillingMode::TimeAndMaterials && is_hourly_unit(&ql.unit) {
                        let (draft_hrs, draft_net) = billed_by_qline
                            .get(&ql.id)
                            .copied()
                            .unwrap_or_else(|| {
                                (
                                    Ratio::from_integer(0),
                                    Amount::<Euro>::from_minor(0).unwrap(),
                                )
                            });
                        quote_variances.push(QuoteVariance {
                            quote_line: hex(ql.id),
                            description: ql.description,
                            planned_hours: format_ratio(ql.quantity),
                            draft_hours: format_ratio(draft_hrs),
                            variance_hours: format_ratio(draft_hrs - ql.quantity),
                            quoted_net_eur: format_eur_cents(round_eur_cents(ql.net_exact)?)?,
                            draft_net_eur: format_eur_cents(draft_net)?,
                        });
                    }
                }
            }
            Err(err) if mode == TextReadMode::Tolerant => {
                if let Some(diags) = diagnostics.as_deref_mut() {
                    diags.push(format!(
                        "draft {draft_id:X} quote_variances unavailable (source quote {qid:X}): {err:#}"
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }

    let mut excluded_non_billable = Vec::new();
    let mut other_unbilled_billable = Vec::new();
    for t in all_project_time {
        if !t.active {
            continue;
        }
        if !t.billable {
            excluded_non_billable.push(hex(t.id));
        } else if !included_set.contains(&t.id) && !active_draft_map.contains_key(&t.id) {
            other_unbilled_billable.push(hex(t.id));
        }
    }

    Ok(InvoiceDraftView {
        draft: hex(draft_id),
        draft_only: true,
        official_invoice_number: None,
        draft_label: label,
        project: hex(project_id),
        draft_date: draft_date.to_string(),
        source_quote: src_quote.map(hex),
        active: !is_superseded(facts, draft_id, KIND_INVOICE_DRAFT),
        lines: raw_lines.into_iter().map(|(_, _, view, _, _, _)| view).collect(),
        tax_breakdown: totals.breakdown,
        net_exact_eur: format_eur_exact(totals.net_exact),
        tax_exact_eur: format_eur_exact(totals.tax_exact),
        gross_exact_eur: format_eur_exact(totals.gross_exact),
        net_eur: format_eur_cents(totals.net_rounded)?,
        tax_eur: format_eur_cents(totals.tax_rounded)?,
        gross_eur: format_eur_cents(totals.gross_rounded)?,
        rounding_delta_eur: format_eur_exact(totals.rounding_delta),
        quote_variances,
        included_time_entries: included_time.into_iter().map(hex).collect(),
        excluded_non_billable_time_entries: excluded_non_billable,
        other_unbilled_billable_time_entries: other_unbilled_billable,
    })
}

impl Billing {
    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }

    fn handle(&self) -> Result<CollectionHandle> {
        self.storage
            .collection_routes()
            .and_then(|r| r.get(&DEFAULT_SCOPE_ID))
            .copied()
            .context("ERP collection role is unconfigured; explicit routing is required")
    }

    fn with_view<T>(
        &self,
        write: bool,
        f: impl FnOnce(
            &mut FacultyStore,
            &SigningKey,
            Collection<blobencodings::SimpleArchive>,
            &TribleSet,
            &FacultySnapshot,
        ) -> Result<T>,
    ) -> Result<T> {
        let handle = self.handle()?;
        self.storage.with_store(|store, signer, _| {
            let snapshot = store.snapshot()?;
            let collection = open_workspace_read_in(&snapshot, signer.verifying_key(), handle)?;
            if write {
                open_workspace_write_in(&snapshot, signer.verifying_key(), handle)?;
            }
            let facts = snapshot.collection(collection)?.view()?;
            f(store, signer, collection, &facts, &snapshot)
        })
    }

    /// Create a native project entity inside the routed ERP collection.
    pub fn add_project(&self, input: NewProject) -> Result<ProjectAdded> {
        ensure!(!input.title.trim().is_empty(), "project title must not be empty");
        ensure!(
            !input.customer_label.trim().is_empty(),
            "customer_label must not be empty"
        );
        let budget = input
            .budget_eur
            .as_deref()
            .map(|s| {
                let amt = parse_eur(s)?;
                ensure!(
                    amt.ratio() >= Ratio::from_integer(0),
                    "project budget must not be negative"
                );
                encode_eur(amt)
            })
            .transpose()?;
        let id = genid();
        let change = entity! { &id @
            metadata::tag: KIND_PROJECT,
            metadata::name: input.title.as_str(),
            customer_label: input.customer_label.as_str(),
            project::customer?: input.customer,
            project_ref?: input.project_ref.as_deref(),
            project::description?: input.description.as_deref(),
            project::budget?: budget,
            board::by: input.actor,
        };
        self.with_view(true, |store, signer, collection, _, _| {
            store.commit(collection, signer, change)?;
            Ok(ProjectAdded {
                project: hex(id.id),
                title: input.title,
                customer_label: input.customer_label,
            })
        })
    }

    /// Record an immutable customer quote (Angebot) for an existing project.
    pub fn add_quote(&self, input: NewQuote) -> Result<QuoteAdded> {
        ensure!(!input.lines.is_empty(), "quote must contain at least one line");
        let qdate = CivilDate::parse(&input.quote_date)?;

        let mut parsed_lines = Vec::with_capacity(input.lines.len());
        let mut rate_nets = Vec::with_capacity(input.lines.len());
        for (idx, l) in input.lines.iter().enumerate() {
            let pos = (idx + 1) as i128;
            ensure!(
                !l.description.trim().is_empty(),
                "quote line {pos} description must not be empty"
            );
            let qty = parse_rational(&l.quantity)
                .with_context(|| format!("quote line {pos} quantity"))?;
            let unit_price = parse_eur(&l.unit_price_eur)
                .with_context(|| format!("quote line {pos} unit_price_eur"))?;
            let tr = parse_percent_proportion(&l.tax_rate_percent, "tax_rate_percent")?;
            let disc = match l.discount_percent.as_deref() {
                Some(d) => parse_percent_proportion(d, "discount_percent")?,
                None => Ratio::from_integer(0),
            };
            match l.billing_mode {
                BillingMode::Fixed => {
                    ensure!(
                        !l.unit.trim().is_empty(),
                        "quote line {pos} unit must not be empty"
                    );
                    ensure!(
                        qty > Ratio::from_integer(0),
                        "quote line {pos} quantity must be positive"
                    );
                    ensure!(
                        unit_price.ratio() >= Ratio::from_integer(0),
                        "quote line {pos} unit_price_eur must not be negative"
                    );
                }
                BillingMode::TimeAndMaterials => {
                    ensure!(
                        !l.unit.trim().is_empty(),
                        "quote line {pos} unit must not be empty"
                    );
                    ensure!(
                        qty >= Ratio::from_integer(0),
                        "quote line {pos} quantity must not be negative"
                    );
                    ensure!(
                        unit_price.ratio() >= Ratio::from_integer(0),
                        "quote line {pos} unit_price_eur must not be negative"
                    );
                }
                BillingMode::Note => {
                    ensure!(
                        qty == Ratio::from_integer(0),
                        "quote line {pos} note line must have quantity 0"
                    );
                    ensure!(
                        unit_price.ratio() == Ratio::from_integer(0),
                        "quote line {pos} note line must have unit_price_eur 0"
                    );
                    ensure!(
                        disc == Ratio::from_integer(0),
                        "quote line {pos} note line must have discount_percent 0"
                    );
                    ensure!(
                        tr == Ratio::from_integer(0),
                        "quote line {pos} note line must have tax_rate_percent 0"
                    );
                }
            }
            let net_exact = unit_price
                .checked_mul_ratio(qty * (Ratio::from_integer(1) - disc))
                .map_err(|e| anyhow::anyhow!("quote line {pos} net overflow: {e:?}"))?;
            rate_nets.push((tr, net_exact));
            parsed_lines.push((pos, l, qty, unit_price, disc, tr, net_exact));
        }

        let totals = compute_totals(&rate_nets)?;
        let quote_id = genid();
        let mut change = entity! { &quote_id @
            metadata::tag: KIND_QUOTE,
            sales::project: input.project,
            civil_date: &qdate,
            metadata::name?: input.label.as_deref(),
            sales::net_total: encode_eur(totals.net_exact)?,
            sales::tax_total: encode_eur(totals.tax_exact)?,
            sales::gross_total: encode_eur(totals.gross_exact)?,
            board::by: input.actor,
            metadata::supersedes*: input.supersedes.iter(),
        };

        let mut line_views = Vec::with_capacity(parsed_lines.len());
        for (pos, l, qty, unit_price, disc, tr, net_exact) in parsed_lines {
            let lid = genid();
            change += entity! { &lid @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: quote_id.id,
                revolver::position: pos,
                line::description: l.description.as_str(),
                billing_mode: l.billing_mode.id(),
                line::quantity: qty,
                unit_label: l.unit.as_str(),
                line::unit_price: encode_eur(unit_price)?,
                line::discount: disc,
                tax_rate: tr,
                line::total: encode_eur(net_exact)?,
                board::by: input.actor,
            };
            line_views.push(QuoteLineView {
                id: hex(lid.id),
                position: pos,
                description: l.description.clone(),
                billing_mode: l.billing_mode,
                quantity: format_ratio(qty),
                unit: l.unit.clone(),
                unit_price_eur: format_eur_exact(unit_price),
                discount_percent: format_percent(disc),
                tax_rate_percent: format_percent(tr),
                net_exact_eur: format_eur_exact(net_exact),
                net_eur: format_eur_cents(round_eur_cents(net_exact)?)?,
            });
        }

        self.with_view(true, |store, signer, collection, facts, _| {
            ensure!(
                exists!(pattern!(facts, [{ input.project @ metadata::tag: KIND_PROJECT }])),
                "unknown project {:X}",
                input.project
            );
            for prev in &input.supersedes {
                ensure!(
                    exists!(pattern!(facts, [{ prev @ metadata::tag: KIND_QUOTE, sales::project: input.project }])),
                    "superseded quote {:X} does not belong to project {:X}",
                    prev,
                    input.project
                );
            }
            store.commit(collection, signer, change)?;
            Ok(QuoteAdded {
                quote: hex(quote_id.id),
                project: hex(input.project),
                quote_date: qdate.to_string(),
                lines: line_views,
                net_exact_eur: format_eur_exact(totals.net_exact),
                tax_exact_eur: format_eur_exact(totals.tax_exact),
                gross_exact_eur: format_eur_exact(totals.gross_exact),
                net_eur: format_eur_cents(totals.net_rounded)?,
                tax_eur: format_eur_cents(totals.tax_rounded)?,
                gross_eur: format_eur_cents(totals.gross_rounded)?,
                tax_breakdown: totals.breakdown,
            })
        })
    }

    /// Book one immutable time entry against an existing project (and optional quote line).
    pub fn add_time(&self, input: NewTimeEntry) -> Result<TimeAdded> {
        let day = CivilDate::parse(&input.service_date)?;
        let hours = parse_rational(&input.hours).context("invalid time hours")?;
        ensure!(
            hours > Ratio::from_integer(0),
            "time entry hours must be positive"
        );
        ensure!(!input.note.trim().is_empty(), "time entry note must not be empty");
        let rate_amt = input
            .hourly_rate_eur
            .as_deref()
            .map(|s| {
                let a = parse_eur(s)?;
                ensure!(
                    a.ratio() >= Ratio::from_integer(0),
                    "hourly_rate_eur must not be negative"
                );
                Ok::<_, anyhow::Error>(a)
            })
            .transpose()?;
        let rate_enc = rate_amt.map(encode_eur).transpose()?;

        let tid = genid();
        let change = entity! { &tid @
            metadata::tag: KIND_TIME_RECORD,
            booking::project: input.project,
            civil_date: &day,
            booking::quantity: hours,
            booking::billable: input.billable,
            booking::unit_price?: rate_enc,
            quote_line?: input.quote_line,
            performer: input.performer,
            booking::note: input.note.as_str(),
            board::by: input.actor,
            metadata::supersedes*: input.supersedes.iter(),
        };

        self.with_view(true, |store, signer, collection, facts, _| {
            ensure!(
                exists!(pattern!(facts, [{ input.project @ metadata::tag: KIND_PROJECT }])),
                "unknown project {:X}",
                input.project
            );
            if let Some(ql) = input.quote_line {
                ensure!(
                    exists!(pattern!(facts, [
                        { ql @ metadata::tag: KIND_QUOTE_LINE, line::document: _?q },
                        { _?q @ metadata::tag: KIND_QUOTE, sales::project: input.project },
                    ])),
                    "quote line {:X} does not belong to a quote of project {:X}",
                    ql,
                    input.project
                );
                ensure!(
                    !exists!(pattern!(facts, [{ ql @ billing_mode: BILLING_NOTE }])),
                    "quote line {:X} is a descriptive note line and cannot accept booked time",
                    ql
                );
            }
            for prev in &input.supersedes {
                ensure!(
                    exists!(pattern!(facts, [{ prev @ metadata::tag: KIND_TIME_RECORD, booking::project: input.project }])),
                    "superseded time entry {:X} does not belong to project {:X}",
                    prev,
                    input.project
                );
            }
            store.commit(collection, signer, change)?;
            Ok(TimeAdded {
                time_entry: hex(tid.id),
                project: hex(input.project),
                quote_line: input.quote_line.map(hex),
                service_date: day.to_string(),
                hours: format_ratio(hours),
                billable: input.billable,
                hourly_rate_eur: rate_amt.map(format_eur_exact),
            })
        })
    }

    /// Compute and persist an immutable draft-only customer invoice for a project.
    /// Never assigns an official sequential invoice number.
    pub fn create_invoice_draft(&self, input: NewInvoiceDraft) -> Result<InvoiceDraftView> {
        let draft_day = CivilDate::parse(&input.draft_date)?;
        let default_tax_rate = input
            .default_tax_rate_percent
            .as_deref()
            .map(|s| parse_percent_proportion(s, "default_tax_rate_percent"))
            .transpose()?;
        let tax_rate_override = input
            .tax_rate_override_percent
            .as_deref()
            .map(|s| parse_percent_proportion(s, "tax_rate_override_percent"))
            .transpose()?;
        ensure!(
            !(default_tax_rate.is_some() && tax_rate_override.is_some()),
            "supply either default_tax_rate_percent or tax_rate_override_percent, not both"
        );
        ensure!(
            !(input.include_fixed_quote_lines && input.fixed_quote_lines.is_some()),
            "supply either include_fixed_quote_lines=true or explicit fixed_quote_lines, not both"
        );

        self.with_view(true, |store, signer, collection, facts, reader| {
            ensure!(
                exists!(pattern!(facts, [{ input.project @ metadata::tag: KIND_PROJECT }])),
                "unknown project {:X}",
                input.project
            );
            let active_cns_by_draft = active_credit_notes_by_source_draft(facts, input.project);
            for prev in &input.supersedes {
                ensure!(
                    exists!(pattern!(facts, [{ prev @ metadata::tag: KIND_INVOICE_DRAFT, sales::project: input.project }])),
                    "superseded draft {:X} does not belong to project {:X}",
                    prev,
                    input.project
                );
                if let Some(cns) = active_cns_by_draft.get(prev) {
                    let cn_hex: Vec<String> = cns.iter().map(|c| hex(*c)).collect();
                    bail!(
                        "cannot supersede invoice draft {:X} while active credit note draft(s) {} reference it; supersede those credit note draft(s) first or create a new draft without superseding {:X}",
                        prev,
                        cn_hex.join(", "),
                        prev
                    );
                }
            }

            let mut selected_fixed_lines: Vec<StoredQuoteLine> = Vec::new();
            let mut quote_lines_by_id: BTreeMap<Id, StoredQuoteLine> = BTreeMap::new();
            if let Some(qid) = input.quote {
                ensure!(
                    exists!(pattern!(facts, [{ qid @ metadata::tag: KIND_QUOTE, sales::project: input.project }])),
                    "quote {:X} does not belong to project {:X}",
                    qid,
                    input.project
                );
                if let Some(explicit_fixed) = &input.fixed_quote_lines {
                    let mut seen = BTreeSet::new();
                    for &ql_id in explicit_fixed {
                        ensure!(
                            seen.insert(ql_id),
                            "duplicate fixed quote line {:X} in selection",
                            ql_id
                        );
                        ensure!(
                            exists!(pattern!(facts, [
                                { ql_id @ metadata::tag: KIND_QUOTE_LINE, line::document: qid }
                            ])),
                            "fixed quote line {:X} does not belong to quote {:X}",
                            ql_id,
                            qid
                        );
                        let ql = read_quote_line(facts, reader, ql_id, TextReadMode::Strict, None)?;
                        ensure!(
                            ql.mode == BillingMode::Fixed,
                            "quote line {:X} has billing_mode {:?} (expected fixed for fixed_quote_lines)",
                            ql_id,
                            ql.mode
                        );
                        quote_lines_by_id.insert(ql.id, ql.clone());
                        selected_fixed_lines.push(ql);
                    }
                    selected_fixed_lines.sort_by_key(|l| (l.position, l.id));
                } else if input.include_fixed_quote_lines {
                    let mut line_ids: Vec<Id> = find!(
                        lid: Id,
                        pattern!(facts, [{ ?lid @ metadata::tag: KIND_QUOTE_LINE, line::document: qid }])
                    )
                    .collect();
                    line_ids.sort();
                    line_ids.dedup();
                    for lid in line_ids {
                        let modes: Vec<Id> =
                            find!(m: Id, pattern!(facts, [{ lid @ billing_mode: ?m }])).collect();
                        // Strictly read every fixed line (and any line with missing/contradictory
                        // mode so corruption is not hidden), while leaving unrelated Note or T&M
                        // sibling lines unread here.
                        let is_only_non_fixed = !modes.is_empty()
                            && modes
                                .iter()
                                .all(|&m| m == BILLING_TIME_AND_MATERIALS || m == BILLING_NOTE);
                        if is_only_non_fixed {
                            continue;
                        }
                        let ql = read_quote_line(facts, reader, lid, TextReadMode::Strict, None)?;
                        if ql.mode == BillingMode::Fixed {
                            quote_lines_by_id.insert(ql.id, ql.clone());
                            selected_fixed_lines.push(ql);
                        }
                    }
                    selected_fixed_lines.sort_by_key(|l| (l.position, l.id));
                }
            } else {
                ensure!(
                    !input.include_fixed_quote_lines,
                    "include_fixed_quote_lines=true requires an explicit quote id"
                );
                ensure!(
                    input.fixed_quote_lines.is_none(),
                    "fixed_quote_lines requires an explicit quote id"
                );
            }

            let mut all_tids: Vec<Id> = find!(
                t: Id,
                pattern!(facts, [{ ?t @ metadata::tag: KIND_TIME_RECORD, booking::project: input.project }])
            )
            .collect();
            all_tids.sort();
            all_tids.dedup();
            let mut all_time = Vec::with_capacity(all_tids.len());
            let mut time_by_id = BTreeMap::new();
            for tid in all_tids {
                // Read project-wide time inventory tolerantly so an unrelated superseded or
                // non-billable entry with a missing note blob cannot block explicit billing;
                // every selected entry is verified with TextReadMode::Strict below.
                if let Ok(rec) = read_time_entry(facts, reader, tid, TextReadMode::Tolerant, None) {
                    time_by_id.insert(tid, rec.clone());
                    all_time.push(rec);
                } else if input.time_entries.is_none() {
                    // Auto-selection refuses rather than silently skipping an unreadable entry.
                    read_time_entry(facts, reader, tid, TextReadMode::Strict, None)?;
                }
            }

            let superseded_set: BTreeSet<Id> = input.supersedes.iter().copied().collect();
            let already_drafted =
                active_drafts_referencing_time(facts, input.project, &superseded_set);
            let (already_drafted_fixed_lines, already_drafted_fixed_quotes) =
                active_drafts_referencing_fixed_quotes(facts, input.project, &superseded_set);

            let selected_time_ids: Vec<Id> = match &input.time_entries {
                Some(explicit) => {
                    let mut seen = BTreeSet::new();
                    let mut seen_lineages: BTreeMap<Id, Id> = BTreeMap::new();
                    let mut list = Vec::with_capacity(explicit.len());
                    for &tid in explicit {
                        ensure!(seen.insert(tid), "duplicate time entry {:X} in selection", tid);
                        ensure!(
                            exists!(pattern!(facts, [{ tid @ metadata::tag: KIND_TIME_RECORD, booking::project: input.project }])),
                            "time entry {:X} does not belong to project {:X}",
                            tid,
                            input.project
                        );
                        let rec = read_time_entry(facts, reader, tid, TextReadMode::Strict, None)?;
                        ensure!(rec.active, "time entry {:X} has been superseded", tid);
                        ensure!(
                            rec.billable,
                            "time entry {:X} is marked non-billable and cannot be billed",
                            tid
                        );
                        let root = lineage_root(facts, tid, KIND_TIME_RECORD);
                        if let Some(&first_tid) = seen_lineages.get(&root) {
                            bail!(
                                "time entries {:X} and {:X} belong to the same supersedes lineage {:X}; refusing to bill two revisions of the same booking in one draft (resolve the fork by superseding both or select one)",
                                first_tid,
                                tid,
                                root
                            );
                        }
                        seen_lineages.insert(root, tid);
                        if let Some(existing) = already_drafted.get(&tid) {
                            let existing_hex: Vec<String> = existing.iter().map(|d| hex(*d)).collect();
                            bail!(
                                "time entry {:X} (or another version in its supersedes lineage) is already included in active draft(s) {}; supersede those draft(s) to re-draft",
                                tid,
                                existing_hex.join(", ")
                            );
                        }
                        time_by_id.insert(tid, rec);
                        list.push(tid);
                    }
                    list
                }
                None => {
                    let mut active_by_lineage: BTreeMap<Id, Vec<&StoredTimeEntry>> =
                        BTreeMap::new();
                    for t in &all_time {
                        if t.active {
                            let root = lineage_root(facts, t.id, KIND_TIME_RECORD);
                            active_by_lineage.entry(root).or_default().push(t);
                        }
                    }
                    let mut list = Vec::new();
                    for (root, members) in active_by_lineage {
                        if members.iter().any(|t| already_drafted.contains_key(&t.id)) {
                            continue;
                        }
                        if members.len() > 1 {
                            if members.iter().any(|t| t.billable) {
                                let ids_hex: Vec<String> =
                                    members.iter().map(|t| hex(t.id)).collect();
                                bail!(
                                    "cannot auto-select billable time entries: forked active revisions [{}] share supersedes lineage {:X}; resolve the fork by recording a single time entry superseding all conflicting revisions, or pass explicit time_entries",
                                    ids_hex.join(", "),
                                    root
                                );
                            }
                            continue;
                        }
                        let t = members[0];
                        if t.billable {
                            // Verify text blobs strictly before billing.
                            let strict_rec =
                                read_time_entry(facts, reader, t.id, TextReadMode::Strict, None)?;
                            time_by_id.insert(t.id, strict_rec);
                            list.push(t.id);
                        }
                    }
                    list
                }
            };

            // Build draft lines: first fixed quote positions (if requested), then grouped billable time.
            struct DraftLineSpec {
                description: String,
                mode: BillingMode,
                quantity: Ratio<i128>,
                unit: String,
                unit_price: Amount<Euro>,
                discount: Ratio<i128>,
                tax_rate: Ratio<i128>,
                net_exact: Amount<Euro>,
                source_quote_lines: Vec<Id>,
                source_time_entries: Vec<Id>,
            }
            let mut specs: Vec<DraftLineSpec> = Vec::new();

            if let Some(rollup) = &input.fixed_rollup {
                ensure!(
                    !rollup.description.trim().is_empty(),
                    "fixed_rollup description must not be empty"
                );
                ensure!(
                    !rollup.unit.trim().is_empty(),
                    "fixed_rollup unit must not be empty"
                );
                ensure!(
                    !selected_fixed_lines.is_empty(),
                    "fixed_rollup requires at least one selected fixed quote line"
                );
            }

            if !selected_fixed_lines.is_empty() {
                if let Some(qid) = input.quote {
                    if let Some(lineage_drafts) = already_drafted_fixed_quotes.get(&qid) {
                        let other_revision_drafts: BTreeSet<Id> = lineage_drafts
                            .iter()
                            .filter(|(src_qid, _)| *src_qid != qid)
                            .map(|(_, d)| *d)
                            .collect();
                        if !other_revision_drafts.is_empty() {
                            let existing_hex: Vec<String> =
                                other_revision_drafts.into_iter().map(hex).collect();
                            bail!(
                                "fixed quote line(s) from another revision in quote {:X}'s supersedes lineage are already included in active draft(s) {}; supersede those draft(s) to re-draft",
                                qid,
                                existing_hex.join(", ")
                            );
                        }
                    }
                }
                for ql in &selected_fixed_lines {
                    if let Some(existing) = already_drafted_fixed_lines.get(&ql.id) {
                        let existing_hex: Vec<String> = existing.iter().map(|d| hex(*d)).collect();
                        bail!(
                            "fixed quote line {:X} is already included in active draft(s) {}; supersede those draft(s) to re-draft",
                            ql.id,
                            existing_hex.join(", ")
                        );
                    }
                }
                if let Some(rollup) = &input.fixed_rollup {
                    let mut effective_rates = BTreeSet::new();
                    let mut rolled_net = Amount::<Euro>::from_minor(0).unwrap();
                    let mut rolled_ids = Vec::with_capacity(selected_fixed_lines.len());
                    for ql in &selected_fixed_lines {
                        effective_rates.insert(tax_rate_override.unwrap_or(ql.tax_rate));
                        let line_net = round_eur_cents(ql.net_exact)?;
                        rolled_net = rolled_net
                            .checked_add(line_net)
                            .map_err(|e| anyhow::anyhow!("fixed rollup net overflow: {e:?}"))?;
                        rolled_ids.push(ql.id);
                    }
                    ensure!(
                        effective_rates.len() == 1,
                        "cannot roll up fixed quote lines with distinct VAT rates ({}) into one summary line; bill itemized or supply tax_rate_override_percent",
                        effective_rates
                            .iter()
                            .map(|r| format!("{}%", format_percent(*r)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    let single_rate = *effective_rates.iter().next().unwrap();
                    specs.push(DraftLineSpec {
                        description: rollup.description.clone(),
                        mode: BillingMode::Fixed,
                        quantity: Ratio::from_integer(1),
                        unit: rollup.unit.clone(),
                        unit_price: rolled_net,
                        discount: Ratio::from_integer(0),
                        tax_rate: single_rate,
                        net_exact: rolled_net,
                        source_quote_lines: rolled_ids,
                        source_time_entries: Vec::new(),
                    });
                } else {
                    for ql in &selected_fixed_lines {
                        specs.push(DraftLineSpec {
                            description: ql.description.clone(),
                            mode: BillingMode::Fixed,
                            quantity: ql.quantity,
                            unit: ql.unit.clone(),
                            unit_price: ql.unit_price,
                            discount: ql.discount,
                            tax_rate: tax_rate_override.unwrap_or(ql.tax_rate),
                            net_exact: ql.net_exact,
                            source_quote_lines: vec![ql.id],
                            source_time_entries: Vec::new(),
                        });
                    }
                }
            }

            // Group selected billable time entries by (quote_line, resolved_unit_price, tax_rate, discount, description, unit).
            type TimeGroupKey = (
                Option<i128>, // quote line position for deterministic ordering
                Option<Id>,
                Ratio<i128>, // unit price
                Ratio<i128>, // tax rate
                Ratio<i128>, // discount
                String,      // description
                String,      // unit
            );
            let mut time_groups: BTreeMap<TimeGroupKey, (Ratio<i128>, Vec<Id>)> = BTreeMap::new();

            for tid in &selected_time_ids {
                let rec = &time_by_id[tid];
                let linked_ql: Option<StoredQuoteLine> = match rec.quote_line {
                    Some(ql_id) => {
                        if let Some(ql) = quote_lines_by_id.get(&ql_id) {
                            Some(ql.clone())
                        } else {
                            // Allow time linked to another quote revision of the same project if resolvable unambiguously.
                            // Read only the linked line strictly so an unavailable blob on an unused sibling line
                            // cannot cause a false refusal on a time-only draft.
                            let _parent_quote = one_unique(
                                find!(q: Id, pattern!(facts, [
                                    { ql_id @ metadata::tag: KIND_QUOTE_LINE, line::document: ?q },
                                    { ?q @ metadata::tag: KIND_QUOTE, sales::project: input.project },
                                ])),
                                &format!("quote for quote_line {ql_id:X}"),
                            )?;
                            Some(read_quote_line(
                                facts,
                                reader,
                                ql_id,
                                TextReadMode::Strict,
                                None,
                            )?)
                        }
                    }
                    None => None,
                };

                let (pos_ord, unit_price, tax_r, discount, desc, unit) = if let Some(ql) = linked_ql {
                    ensure!(
                        ql.mode == BillingMode::TimeAndMaterials,
                        "time entry {:X} links to {:?} quote line {:X}; bill fixed lines separately or link to a time_and_materials line",
                        tid,
                        ql.mode,
                        ql.id
                    );
                    let (rate, billed_unit) = match rec.hourly_rate {
                        Some(override_rate) => (override_rate, "Std.".to_owned()),
                        None => {
                            ensure!(
                                is_hourly_unit(&ql.unit),
                                "time entry {:X} books hours against quote line {:X} whose unit is {:?} (not an hourly unit); refusing to multiply hours by a non-hourly unit rate without an explicit hourly_rate_eur",
                                tid,
                                ql.id,
                                ql.unit
                            );
                            (ql.unit_price, ql.unit)
                        }
                    };
                    (
                        Some(ql.position),
                        rate,
                        tax_rate_override.unwrap_or(ql.tax_rate),
                        ql.discount,
                        ql.description,
                        billed_unit,
                    )
                } else {
                    let rate = rec.hourly_rate.with_context(|| {
                        format!(
                            "time entry {:X} has no quote_line and no explicit hourly_rate_eur; refusing to guess rate",
                            tid
                        )
                    })?;
                    let tr = tax_rate_override.or(default_tax_rate).with_context(|| {
                        format!(
                            "time entry {:X} has no quote_line and no default_tax_rate_percent or tax_rate_override_percent was supplied; refusing to guess VAT rate",
                            tid
                        )
                    })?;
                    (
                        None,
                        rate,
                        tr,
                        Ratio::from_integer(0),
                        rec.note.clone(),
                        "Std.".to_owned(),
                    )
                };

                let key = (
                    pos_ord,
                    rec.quote_line,
                    unit_price.ratio(),
                    tax_r,
                    discount,
                    desc,
                    unit,
                );
                let entry = time_groups
                    .entry(key)
                    .or_insert_with(|| (Ratio::from_integer(0), Vec::new()));
                entry.0 += rec.hours;
                entry.1.push(*tid);
            }

            for ((_, qline_id, price_r, tax_r, disc, desc, unit), (hours, mut tids)) in time_groups {
                tids.sort();
                let unit_price = Amount::<Euro>::from_ratio(price_r);
                let net_exact = unit_price
                    .checked_mul_ratio(hours * (Ratio::from_integer(1) - disc))
                    .map_err(|e| anyhow::anyhow!("draft time line net overflow: {e:?}"))?;
                specs.push(DraftLineSpec {
                    description: desc,
                    mode: BillingMode::TimeAndMaterials,
                    quantity: hours,
                    unit,
                    unit_price,
                    discount: disc,
                    tax_rate: tax_r,
                    net_exact,
                    source_quote_lines: qline_id.into_iter().collect(),
                    source_time_entries: tids,
                });
            }

            ensure!(
                !specs.is_empty(),
                "invoice draft has zero billable lines (no fixed quote lines and no unbilled billable time entries)"
            );

            let rate_nets: Vec<(Ratio<i128>, Amount<Euro>)> =
                specs.iter().map(|s| (s.tax_rate, s.net_exact)).collect();
            let totals = compute_totals(&rate_nets)?;

            let draft_id = genid();
            let mut change = entity! { &draft_id @
                metadata::tag: KIND_INVOICE_DRAFT,
                sales::project: input.project,
                civil_date: &draft_day,
                draft_label?: input.draft_label.as_deref(),
                draft_source_quote?: input.quote,
                draft_source_time*: selected_time_ids.iter(),
                sales::net_total: encode_eur(totals.net_exact)?,
                sales::tax_total: encode_eur(totals.tax_exact)?,
                sales::gross_total: encode_eur(totals.gross_exact)?,
                board::by: input.actor,
                metadata::supersedes*: input.supersedes.iter(),
            };

            for (idx, s) in specs.iter().enumerate() {
                let lid = genid();
                let pos = (idx + 1) as i128;
                change += entity! { &lid @
                    metadata::tag: KIND_DRAFT_LINE,
                    line::document: draft_id.id,
                    revolver::position: pos,
                    line::description: s.description.as_str(),
                    billing_mode: s.mode.id(),
                    line::quantity: s.quantity,
                    unit_label: s.unit.as_str(),
                    line::unit_price: encode_eur(s.unit_price)?,
                    line::discount: s.discount,
                    tax_rate: s.tax_rate,
                    line::total: encode_eur(s.net_exact)?,
                    quote_line*: s.source_quote_lines.iter(),
                    draft_source_time*: s.source_time_entries.iter(),
                    board::by: input.actor,
                };
            }

            store.commit(collection, signer, change)?;

            // Re-read from a fresh snapshot so the returned view is strictly projected
            // from committed pile facts (zero drift between write and read).
            let fresh_snapshot = store.snapshot()?;
            let fresh_facts = fresh_snapshot.collection(collection)?.view()?;
            let fresh_draft_map =
                active_drafts_referencing_time(&fresh_facts, input.project, &BTreeSet::new());
            read_draft_view(
                &fresh_facts,
                &fresh_snapshot,
                draft_id.id,
                input.project,
                &all_time,
                &fresh_draft_map,
                TextReadMode::Strict,
                None,
            )
        })
    }

    /// Compute and persist an immutable strictly draft-only credit note / Storno
    /// cancelling all or selected lines of an active invoice draft.
    /// Never assigns an official sequential credit note number.
    pub fn create_credit_note_draft(
        &self,
        input: NewCreditNoteDraft,
    ) -> Result<CreditNoteDraftView> {
        let credit_day = CivilDate::parse(&input.credit_date)?;
        ensure!(
            !input.reason.trim().is_empty(),
            "credit note reason must not be empty"
        );

        self.with_view(true, |store, signer, collection, facts, reader| {
            ensure!(
                exists!(pattern!(facts, [{ input.project @ metadata::tag: KIND_PROJECT }])),
                "unknown project {:X}",
                input.project
            );
            ensure!(
                exists!(pattern!(facts, [
                    { input.source_draft @ metadata::tag: KIND_INVOICE_DRAFT, sales::project: input.project }
                ])),
                "source invoice draft {:X} does not belong to project {:X}",
                input.source_draft,
                input.project
            );
            ensure!(
                !is_superseded(facts, input.source_draft, KIND_INVOICE_DRAFT),
                "source invoice draft {:X} has already been superseded and cannot be credited",
                input.source_draft
            );
            for prev in &input.supersedes {
                ensure!(
                    exists!(pattern!(facts, [
                        { prev @ metadata::tag: KIND_CREDIT_NOTE_DRAFT, sales::project: input.project }
                    ])),
                    "superseded credit note draft {:X} does not belong to project {:X}",
                    prev,
                    input.project
                );
                let prev_source_draft = one_unique(
                    find!(d: Id, pattern!(facts, [{ *prev @ credit_source_draft: ?d }])),
                    &format!("superseded credit note {prev:X} source_draft"),
                )?;
                ensure!(
                    prev_source_draft == input.source_draft,
                    "superseded credit note draft {:X} references source invoice draft {:X}, not {:X}",
                    prev,
                    prev_source_draft,
                    input.source_draft
                );
            }

            let superseded_cns: BTreeSet<Id> = input.supersedes.iter().copied().collect();
            let already_credited =
                active_credit_notes_by_draft_line(facts, input.project, &superseded_cns);

            let selected_dl_ids: Vec<Id> = match &input.draft_lines {
                Some(explicit) => {
                    ensure!(
                        !explicit.is_empty(),
                        "credit note draft_lines must not be empty when explicitly supplied"
                    );
                    let mut seen = BTreeSet::new();
                    let mut out = Vec::with_capacity(explicit.len());
                    for &dl in explicit {
                        ensure!(seen.insert(dl), "duplicate draft line {:X} in credit note selection", dl);
                        ensure!(
                            exists!(pattern!(facts, [
                                { dl @ metadata::tag: KIND_DRAFT_LINE, line::document: input.source_draft }
                            ])),
                            "draft line {:X} does not belong to source invoice draft {:X}",
                            dl,
                            input.source_draft
                        );
                        out.push(dl);
                    }
                    out
                }
                None => {
                    let mut ids: Vec<Id> = find!(
                        dl: Id,
                        pattern!(facts, [{ ?dl @ metadata::tag: KIND_DRAFT_LINE, line::document: input.source_draft }])
                    )
                    .collect();
                    ids.sort();
                    ids.dedup();
                    ensure!(
                        !ids.is_empty(),
                        "source invoice draft {:X} has no draft lines to credit",
                        input.source_draft
                    );
                    ids
                }
            };

            // Verify that superseding prior credit note(s) never withdraws credit coverage from
            // a draft line whose released fixed quote line or time entry is already re-billed in
            // another active invoice draft.
            if !input.supersedes.is_empty() {
                let mut post_covered: BTreeSet<Id> = already_credited.keys().copied().collect();
                post_covered.extend(selected_dl_ids.iter().copied());
                let mut withdrawn_dl_ids = BTreeSet::new();
                for &prev in &input.supersedes {
                    if is_superseded(facts, prev, KIND_CREDIT_NOTE_DRAFT) {
                        continue;
                    }
                    for dl in find!(
                        dl: Id,
                        pattern!(facts, [
                            { _?cl @ metadata::tag: KIND_CREDIT_LINE, line::document: prev, credit_source_draft_line: ?dl }
                        ])
                    ) {
                        if !post_covered.contains(&dl) {
                            withdrawn_dl_ids.insert(dl);
                        }
                    }
                }
                if !withdrawn_dl_ids.is_empty() {
                    let mut ignore_source = BTreeSet::new();
                    ignore_source.insert(input.source_draft);
                    let (other_fixed_lines, other_fixed_quotes) =
                        active_drafts_referencing_fixed_quotes(facts, input.project, &ignore_source);
                    let other_time =
                        active_drafts_referencing_time(facts, input.project, &ignore_source);
                    for wl in &withdrawn_dl_ids {
                        for ql in find!(
                            ql: Id,
                            pattern!(facts, [{ *wl @ billing_mode: BILLING_FIXED, quote_line: ?ql }])
                        ) {
                            if let Some(existing) = other_fixed_lines.get(&ql) {
                                let existing_hex: Vec<String> =
                                    existing.iter().map(|d| hex(*d)).collect();
                                bail!(
                                    "cannot withdraw credit coverage of draft line {:X}: fixed quote line {:X} is already re-billed in active invoice draft(s) {}; supersede or credit those draft(s) first",
                                    wl,
                                    ql,
                                    existing_hex.join(", ")
                                );
                            }
                            for src_q in find!(
                                q: Id,
                                pattern!(facts, [{ ql @ metadata::tag: KIND_QUOTE_LINE, line::document: ?q }])
                            ) {
                                if let Some(lineage_drafts) = other_fixed_quotes.get(&src_q) {
                                    let cross_drafts: BTreeSet<Id> = lineage_drafts
                                        .iter()
                                        .filter(|(other_q, _)| *other_q != src_q)
                                        .map(|(_, d)| *d)
                                        .collect();
                                    if !cross_drafts.is_empty() {
                                        let existing_hex: Vec<String> =
                                            cross_drafts.into_iter().map(hex).collect();
                                        bail!(
                                            "cannot withdraw credit coverage of draft line {:X}: quote {:X}'s supersedes lineage is already re-billed in active invoice draft(s) {}; supersede or credit those draft(s) first",
                                            wl,
                                            src_q,
                                            existing_hex.join(", ")
                                        );
                                    }
                                }
                            }
                        }
                        for tid in find!(t: Id, pattern!(facts, [{ *wl @ draft_source_time: ?t }])) {
                            if let Some(existing) = other_time.get(&tid) {
                                let existing_hex: Vec<String> =
                                    existing.iter().map(|d| hex(*d)).collect();
                                bail!(
                                    "cannot withdraw credit coverage of draft line {:X}: time entry {:X} (or its supersedes lineage) is already re-billed in active invoice draft(s) {}; supersede or credit those draft(s) first",
                                    wl,
                                    tid,
                                    existing_hex.join(", ")
                                );
                            }
                        }
                    }
                    // Also check any draft-level unattached time entries on `source_draft` that
                    // were released when `source_draft` was fully credited and would re-activate.
                    let all_source_dls: Vec<Id> = find!(
                        dl: Id,
                        pattern!(facts, [{ ?dl @ metadata::tag: KIND_DRAFT_LINE, line::document: input.source_draft }])
                    )
                    .collect();
                    let line_time: BTreeSet<Id> = all_source_dls
                        .iter()
                        .flat_map(|dl| find!(t: Id, pattern!(facts, [{ *dl @ draft_source_time: ?t }])))
                        .collect();
                    for tid in find!(
                        t: Id,
                        pattern!(facts, [{ input.source_draft @ draft_source_time: ?t }])
                    ) {
                        if !line_time.contains(&tid) {
                            if let Some(existing) = other_time.get(&tid) {
                                let existing_hex: Vec<String> =
                                    existing.iter().map(|d| hex(*d)).collect();
                                bail!(
                                    "cannot withdraw credit coverage on invoice draft {:X}: time entry {:X} (or its supersedes lineage) is already re-billed in active invoice draft(s) {}; supersede or credit those draft(s) first",
                                    input.source_draft,
                                    tid,
                                    existing_hex.join(", ")
                                );
                            }
                        }
                    }
                }
            }

            let mut target_lines = Vec::with_capacity(selected_dl_ids.len());
            for dl in selected_dl_ids {
                if let Some(existing) = already_credited.get(&dl) {
                    let existing_hex: Vec<String> = existing.iter().map(|c| hex(*c)).collect();
                    bail!(
                        "draft line {:X} is already credited by active credit note draft(s) {}; supersede those credit note draft(s) to re-credit",
                        dl,
                        existing_hex.join(", ")
                    );
                }
                target_lines.push(read_draft_line(facts, reader, dl, TextReadMode::Strict, None)?);
            }
            target_lines.sort_by_key(|l| (l.position, l.id));

            let rate_nets: Vec<(Ratio<i128>, Amount<Euro>)> = target_lines
                .iter()
                .map(|l| (l.tax_rate, l.net_exact))
                .collect();
            let (prior_by_rate, superseded_rates) = prior_credit_rate_totals(
                facts,
                reader,
                input.project,
                input.source_draft,
                &superseded_cns,
            )?;
            let (totals, per_rate_tax_rounded) =
                compute_cumulative_credit_totals(&rate_nets, &prior_by_rate, &superseded_rates)?;

            let cn_id = genid();
            let mut change = entity! { &cn_id @
                metadata::tag: KIND_CREDIT_NOTE_DRAFT,
                sales::project: input.project,
                credit_source_draft: input.source_draft,
                civil_date: &credit_day,
                draft_label?: input.credit_label.as_deref(),
                metadata::description: input.reason.as_str(),
                sales::net_total: encode_eur(totals.net_exact)?,
                sales::tax_total: encode_eur(totals.tax_rounded)?,
                sales::gross_total: encode_eur(totals.gross_rounded)?,
                board::by: input.actor,
                metadata::supersedes*: input.supersedes.iter(),
            };
            for (rate, bucket_tax) in &per_rate_tax_rounded {
                let tb_id = genid();
                change += entity! { &tb_id @
                    metadata::tag: KIND_CREDIT_TAX_BUCKET,
                    line::document: cn_id.id,
                    tax_rate: *rate,
                    sales::tax_total: encode_eur(*bucket_tax)?,
                    board::by: input.actor,
                };
            }
            for (idx, dl) in target_lines.iter().enumerate() {
                let cl_id = genid();
                let pos = (idx + 1) as i128;
                change += entity! { &cl_id @
                    metadata::tag: KIND_CREDIT_LINE,
                    line::document: cn_id.id,
                    credit_source_draft_line: dl.id,
                    revolver::position: pos,
                    line::description: dl.description.as_str(),
                    billing_mode: dl.mode.id(),
                    line::quantity: dl.quantity,
                    unit_label: dl.unit.as_str(),
                    line::unit_price: encode_eur(dl.unit_price)?,
                    line::discount: dl.discount,
                    tax_rate: dl.tax_rate,
                    line::total: encode_eur(dl.net_exact)?,
                    board::by: input.actor,
                };
            }

            store.commit(collection, signer, change)?;

            let fresh_snapshot = store.snapshot()?;
            let fresh_facts = fresh_snapshot.collection(collection)?.view()?;
            read_credit_note_view(
                &fresh_facts,
                &fresh_snapshot,
                cn_id.id,
                input.project,
                TextReadMode::Strict,
                None,
            )
        })
    }

    /// Read-only project summary: quotes, booked time entries, unbilled hours,
    /// unbilled fixed quote lines, and draft-only customer invoices/credit notes
    /// with full provenance. Performs zero writes.
    /// Open-world conflicts or unavailable attachments on individual entities are
    /// reported in `diagnostics` without hiding unrelated readable records.
    pub fn project_summary(&self, project_id: Id) -> Result<ProjectSummary> {
        self.with_view(false, |_, _, _, facts, reader| {
            ensure!(
                exists!(pattern!(facts, [{ project_id @ metadata::tag: KIND_PROJECT }])),
                "unknown project {:X}",
                project_id
            );
            Ok(project_summary_in(facts, reader, project_id)?.summary)
        })
    }

    /// Read-only workspace overview of all `KIND_PROJECT` entities, their unbilled
    /// billable hours, unbilled fixed quote lines, active drafts/credit notes, and
    /// definite workspace totals (strictly excluding projects with diagnostics from
    /// `definite_*` sums and naming any uncertain projects filtered out).
    pub fn list_projects(&self, filter: ProjectsFilter) -> Result<ProjectsOverview> {
        let customer_needle = match filter.customer_contains.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                ensure!(
                    !trimmed.is_empty(),
                    "customer_contains filter must not be empty when supplied"
                );
                Some(trimmed.to_lowercase())
            }
            None => None,
        };
        let query_needle = match filter.query.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                ensure!(
                    !trimmed.is_empty(),
                    "query filter must not be empty when supplied"
                );
                Some(trimmed.to_lowercase())
            }
            None => None,
        };

        self.with_view(false, |_, _, _, facts, reader| {
            let mut pids: Vec<Id> = find!(
                p: Id,
                pattern!(facts, [{ ?p @ metadata::tag: KIND_PROJECT }])
            )
            .collect();
            pids.sort();
            pids.dedup();

            let total_projects_in_workspace = pids.len();
            let mut rows = Vec::new();
            let mut excluded_projects_with_diagnostics = Vec::new();
            let mut definite_projects_count = 0usize;
            let mut projects_with_diagnostics_count = 0usize;
            let mut def_unbilled_hours = Ratio::from_integer(0);
            let mut def_unbilled_fixed = Amount::<Euro>::from_minor(0).unwrap();
            let mut def_active_drafts = Amount::<Euro>::from_minor(0).unwrap();
            let mut def_active_credits = Amount::<Euro>::from_minor(0).unwrap();
            let mut def_net_after_credits = Amount::<Euro>::from_minor(0).unwrap();

            for pid in pids {
                let computed = project_summary_in(facts, reader, pid)?;
                let s = &computed.summary;

                let customer_ok = match customer_needle.as_deref() {
                    Some(needle) => s
                        .customer_labels
                        .iter()
                        .any(|c| c.to_lowercase().contains(needle)),
                    None => true,
                };
                let query_ok = match query_needle.as_deref() {
                    Some(needle) => {
                        s.titles.iter().any(|t| t.to_lowercase().contains(needle))
                            || s.project_refs
                                .iter()
                                .any(|r| r.to_lowercase().contains(needle))
                            || s.customer_labels
                                .iter()
                                .any(|c| c.to_lowercase().contains(needle))
                    }
                    None => true,
                };
                if !customer_ok || !query_ok {
                    if computed.has_metadata_diagnostics {
                        excluded_projects_with_diagnostics.push(s.project.clone());
                    }
                    continue;
                }

                let has_unbilled = computed.unbilled_billable_hours > Ratio::from_integer(0)
                    || !s.unbilled_fixed_quote_lines.is_empty();
                if filter.only_with_unbilled && !has_unbilled {
                    if !s.diagnostics.is_empty() {
                        excluded_projects_with_diagnostics.push(s.project.clone());
                    }
                    continue;
                }

                if s.diagnostics.is_empty() {
                    definite_projects_count += 1;
                    def_unbilled_hours += computed.unbilled_billable_hours;
                    def_unbilled_fixed = def_unbilled_fixed
                        .checked_add(computed.unbilled_fixed_net)
                        .map_err(|e| anyhow::anyhow!("workspace unbilled fixed overflow: {e:?}"))?;
                    def_active_drafts = def_active_drafts
                        .checked_add(computed.active_drafts_net)
                        .map_err(|e| anyhow::anyhow!("workspace active drafts overflow: {e:?}"))?;
                    def_active_credits = def_active_credits
                        .checked_add(computed.active_credits_net)
                        .map_err(|e| anyhow::anyhow!("workspace active credits overflow: {e:?}"))?;
                    def_net_after_credits = def_net_after_credits
                        .checked_add(computed.net_after_credits)
                        .map_err(|e| anyhow::anyhow!("workspace net after credits overflow: {e:?}"))?;
                } else {
                    projects_with_diagnostics_count += 1;
                }

                let active_quotes_count = s.quotes.iter().filter(|q| q.active).count();
                let active_time_entries_count = s.time_entries.iter().filter(|t| t.active).count();
                let active_drafts_count = s.drafts.iter().filter(|d| d.active).count();
                let active_credits_count = s.credit_notes.iter().filter(|c| c.active).count();
                let unbilled_fixed_lines_count = s.unbilled_fixed_quote_lines.len();
                let diagnostics_count = s.diagnostics.len();

                rows.push(ProjectListRow {
                    project: computed.summary.project,
                    titles: computed.summary.titles,
                    customer_labels: computed.summary.customer_labels,
                    project_refs: computed.summary.project_refs,
                    budgets_eur: computed.summary.budgets_eur,
                    active_quotes_count,
                    active_time_entries_count,
                    active_drafts_count,
                    active_credits_count,
                    billable_hours_active: computed.summary.billable_hours_active,
                    unbilled_billable_hours_active: computed.summary.unbilled_billable_hours_active,
                    unbilled_fixed_lines_count,
                    unbilled_fixed_net_eur: computed.summary.unbilled_fixed_net_eur,
                    active_drafts_net_eur: computed.summary.active_drafts_net_eur,
                    active_credits_net_eur: computed.summary.active_credits_net_eur,
                    net_after_credits_eur: computed.summary.net_after_credits_eur,
                    diagnostics_count,
                    diagnostics: computed.summary.diagnostics,
                });
            }

            rows.sort_by(|a, b| {
                let key_a = (
                    a.project_refs.first().map(String::as_str).unwrap_or(""),
                    a.titles.first().map(String::as_str).unwrap_or(""),
                    a.project.as_str(),
                );
                let key_b = (
                    b.project_refs.first().map(String::as_str).unwrap_or(""),
                    b.titles.first().map(String::as_str).unwrap_or(""),
                    b.project.as_str(),
                );
                key_a.cmp(&key_b)
            });
            excluded_projects_with_diagnostics.sort();
            excluded_projects_with_diagnostics.dedup();

            Ok(ProjectsOverview {
                total_projects_in_workspace,
                matched_projects_count: rows.len(),
                definite_projects_count,
                projects_with_diagnostics_count,
                excluded_projects_with_diagnostics,
                definite_unbilled_billable_hours: format_ratio(def_unbilled_hours),
                definite_unbilled_fixed_net_eur: format_eur_cents(def_unbilled_fixed)?,
                unbilled_fixed_scope: UNBILLED_FIXED_SCOPE,
                definite_active_drafts_net_eur: format_eur_cents(def_active_drafts)?,
                definite_active_credits_net_eur: format_eur_cents(def_active_credits)?,
                definite_net_after_credits_eur: format_eur_cents(def_net_after_credits)?,
                projects: rows,
            })
        })
    }

    /// Render a strictly read-only, deterministic Markdown or Typst preview of
    /// one native quote (`KIND_QUOTE`), draft-only invoice (`KIND_INVOICE_DRAFT`),
    /// or draft-only credit note (`KIND_CREDIT_NOTE_DRAFT`). Refuses unknown,
    /// ambiguous multi-kind, or incomplete/contradictory records loudly.
    pub fn render_document(
        &self,
        document_id: Id,
        format: DocumentFormat,
    ) -> Result<RenderedDocument> {
        self.with_view(false, |_, _, _, facts, reader| {
            let is_quote = exists!(pattern!(facts, [{ document_id @ metadata::tag: KIND_QUOTE }]));
            let is_draft = exists!(pattern!(facts, [{ document_id @ metadata::tag: KIND_INVOICE_DRAFT }]));
            let is_credit = exists!(pattern!(facts, [{ document_id @ metadata::tag: KIND_CREDIT_NOTE_DRAFT }]));
            let kind_count = (is_quote as u8) + (is_draft as u8) + (is_credit as u8);
            ensure!(
                kind_count > 0,
                "unknown billing document {:X} (not a quote, invoice draft, or credit note draft)",
                document_id
            );
            ensure!(
                kind_count == 1,
                "entity {:X} carries multiple billing document kinds (quote={}, invoice_draft={}, credit_note_draft={}); refusing ambiguous render",
                document_id,
                is_quote,
                is_draft,
                is_credit
            );

            let project_id = one_unique(
                find!(p: Id, pattern!(facts, [{ document_id @ sales::project: ?p }])),
                &format!("document {document_id:X} project"),
            )?;
            ensure!(
                exists!(pattern!(facts, [{ project_id @ metadata::tag: KIND_PROJECT }])),
                "document {:X} references unknown project {:X}",
                document_id,
                project_id
            );

            let proj_title = one_unique(
                read_text_values(
                    facts,
                    reader,
                    project_id,
                    &metadata::name,
                    TextReadMode::Strict,
                    &format!("project {project_id:X} title"),
                    None,
                )?,
                &format!("project {project_id:X} title"),
            )?;
            let proj_customer = one_unique(
                read_text_values(
                    facts,
                    reader,
                    project_id,
                    &customer_label,
                    TextReadMode::Strict,
                    &format!("project {project_id:X} customer_label"),
                    None,
                )?,
                &format!("project {project_id:X} customer_label"),
            )?;
            let proj_ref = optional_unique(
                read_text_values(
                    facts,
                    reader,
                    project_id,
                    &project_ref,
                    TextReadMode::Strict,
                    &format!("project {project_id:X} project_ref"),
                    None,
                )?,
                &format!("project {project_id:X} project_ref"),
            )?;

            let mut meta_rows: Vec<(String, String)> = Vec::new();
            meta_rows.push(("Kunde / Customer".into(), proj_customer));
            meta_rows.push(("Projekt / Project".into(), proj_title));
            if let Some(pref) = proj_ref {
                meta_rows.push(("Projekt-Nr. / Ref".into(), pref));
            }

            let (kind_str, heading, banner, active, lines, breakdown, net_eur, tax_eur, gross_eur, rounding_delta, variances, provenance) =
                if is_quote {
                    let qdate_vals: Result<Vec<_>> =
                        find!(d: Inline<CivilDay>, pattern!(facts, [{ document_id @ civil_date: ?d }]))
                            .map(|v| {
                                CivilDate::try_from_inline(&v)
                                    .map_err(|e| anyhow::anyhow!("decode quote {document_id:X} date: {e:?}"))
                            })
                            .collect();
                    let qdate = one_unique(qdate_vals?, &format!("quote {document_id:X} date"))?;
                    let label = optional_unique(
                        read_text_values(
                            facts,
                            reader,
                            document_id,
                            &metadata::name,
                            TextReadMode::Strict,
                            &format!("quote {document_id:X} label"),
                            None,
                        )?,
                        &format!("quote {document_id:X} label"),
                    )?;
                    let qlines = read_quote_lines(facts, reader, document_id, TextReadMode::Strict, None)?;
                    let rate_nets: Vec<_> = qlines.iter().map(|l| (l.tax_rate, l.net_exact)).collect();
                    let totals = compute_totals(&rate_nets)?;
                    let active = !is_superseded(facts, document_id, KIND_QUOTE);
                    if let Some(lbl) = label {
                        meta_rows.push(("Bezeichnung / Label".into(), lbl));
                    }
                    meta_rows.push(("Datum / Date".into(), qdate.to_string()));
                    let render_lines: Vec<RenderLine> = qlines
                        .iter()
                        .map(|l| {
                            Ok(RenderLine {
                                position: l.position,
                                description: l.description.clone(),
                                is_note: l.mode == BillingMode::Note,
                                quantity: format_ratio(l.quantity),
                                unit: l.unit.clone(),
                                unit_price_eur: format_eur_exact(l.unit_price),
                                discount_percent: format_percent(l.discount),
                                tax_rate_percent: format_percent(l.tax_rate),
                                net_eur: format_eur_cents(round_eur_cents(l.net_exact)?)?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let prov = vec![
                        ("Document ID".into(), hex(document_id)),
                        ("Project ID".into(), hex(project_id)),
                        ("Status".into(), if active { "active".into() } else { "superseded".into() }),
                    ];
                    (
                        "quote",
                        "ANGEBOT / QUOTE",
                        "ENTWURF / DRAFT PREVIEW — keine offizielle Belegnummer / no official number",
                        active,
                        render_lines,
                        totals.breakdown,
                        format_eur_cents(totals.net_rounded)?,
                        format_eur_cents(totals.tax_rounded)?,
                        format_eur_cents(totals.gross_rounded)?,
                        format_eur_exact(totals.rounding_delta),
                        Vec::new(),
                        prov,
                    )
                } else if is_draft {
                    let view = read_draft_view(
                        facts,
                        reader,
                        document_id,
                        project_id,
                        &[],
                        &BTreeMap::new(),
                        TextReadMode::Strict,
                        None,
                    )?;
                    if let Some(lbl) = view.draft_label.clone() {
                        meta_rows.push(("Entwurfsbezeichnung / Label".into(), lbl));
                    }
                    meta_rows.push(("Datum / Date".into(), view.draft_date.clone()));
                    if let Some(sq) = view.source_quote.clone() {
                        meta_rows.push(("Quellangebot / Source Quote".into(), sq));
                    }
                    let render_lines: Vec<RenderLine> = view
                        .lines
                        .iter()
                        .map(|l| RenderLine {
                            position: l.position,
                            description: l.description.clone(),
                            is_note: l.billing_mode == BillingMode::Note,
                            quantity: l.quantity.clone(),
                            unit: l.unit.clone(),
                            unit_price_eur: l.unit_price_eur.clone(),
                            discount_percent: l.discount_percent.clone(),
                            tax_rate_percent: l.tax_rate_percent.clone(),
                            net_eur: l.net_eur.clone(),
                        })
                        .collect();
                    let mut prov = vec![
                        ("Document ID".into(), view.draft.clone()),
                        ("Project ID".into(), view.project.clone()),
                        ("Status".into(), if view.active { "active".into() } else { "superseded".into() }),
                    ];
                    if let Some(sq) = view.source_quote.clone() {
                        prov.push(("Source Quote ID".into(), sq));
                    }
                    (
                        "invoice_draft",
                        "RECHNUNGSENTWURF / INVOICE DRAFT",
                        "ENTWURF — KEINE OFFIZIELLE RECHNUNGSNUMMER / DRAFT ONLY — NO OFFICIAL NUMBER",
                        view.active,
                        render_lines,
                        view.tax_breakdown,
                        view.net_eur,
                        view.tax_eur,
                        view.gross_eur,
                        view.rounding_delta_eur,
                        view.quote_variances,
                        prov,
                    )
                } else {
                    let view = read_credit_note_view(
                        facts,
                        reader,
                        document_id,
                        project_id,
                        TextReadMode::Strict,
                        None,
                    )?;
                    if let Some(lbl) = view.credit_label.clone() {
                        meta_rows.push(("Entwurfsbezeichnung / Label".into(), lbl));
                    }
                    meta_rows.push(("Datum / Date".into(), view.credit_date.clone()));
                    meta_rows.push(("Quellrechnung / Source Draft".into(), view.source_draft.clone()));
                    meta_rows.push(("Grund / Reason".into(), view.reason.clone()));
                    let render_lines: Vec<RenderLine> = view
                        .lines
                        .iter()
                        .map(|l| RenderLine {
                            position: l.position,
                            description: l.description.clone(),
                            is_note: l.billing_mode == BillingMode::Note,
                            quantity: l.quantity.clone(),
                            unit: l.unit.clone(),
                            unit_price_eur: l.unit_price_eur.clone(),
                            discount_percent: l.discount_percent.clone(),
                            tax_rate_percent: l.tax_rate_percent.clone(),
                            net_eur: l.net_eur.clone(),
                        })
                        .collect();
                    let prov = vec![
                        ("Document ID".into(), view.credit_note.clone()),
                        ("Project ID".into(), view.project.clone()),
                        ("Source Invoice Draft ID".into(), view.source_draft.clone()),
                        ("Status".into(), if view.active { "active".into() } else { "superseded".into() }),
                    ];
                    (
                        "credit_note_draft",
                        "GUTSCHRIFTSENTWURF (STORNO) / CREDIT NOTE DRAFT",
                        "ENTWURF — KEINE OFFIZIELLE GUTSCHRIFTSNUMMER / DRAFT ONLY — NO OFFICIAL NUMBER",
                        view.active,
                        render_lines,
                        view.tax_breakdown,
                        view.credited_net_eur,
                        view.credited_tax_eur,
                        view.credited_gross_eur,
                        view.rounding_delta_eur,
                        Vec::new(),
                        prov,
                    )
                };

            let model = RenderModel {
                heading,
                banner,
                superseded: !active,
                meta_rows,
                lines,
                breakdown,
                net_eur,
                tax_eur,
                gross_eur,
                rounding_delta,
                variances,
                provenance,
            };
            let content = match format {
                DocumentFormat::Markdown => render_markdown(&model),
                DocumentFormat::Typst => render_typst(&model),
            };
            Ok(RenderedDocument {
                document: hex(document_id),
                kind: kind_str.to_owned(),
                project: hex(project_id),
                active,
                draft_only: true,
                official_number: None,
                format,
                content,
            })
        })
    }
}

struct RenderLine {
    position: i128,
    description: String,
    is_note: bool,
    quantity: String,
    unit: String,
    unit_price_eur: String,
    discount_percent: String,
    tax_rate_percent: String,
    net_eur: String,
}

struct RenderModel<'a> {
    heading: &'a str,
    banner: &'a str,
    superseded: bool,
    meta_rows: Vec<(String, String)>,
    lines: Vec<RenderLine>,
    breakdown: Vec<TaxBreakdown>,
    net_eur: String,
    tax_eur: String,
    gross_eur: String,
    rounding_delta: String,
    variances: Vec<QuoteVariance>,
    provenance: Vec<(String, String)>,
}

fn escape_md_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '\\' | '*' | '_' | '`' | '~' | '[' | ']' | '(' | ')' | '<' | '>' | '|' | '!'
            | '#' | '&' | '+' | '=' | '{' | '}' | ':' | '@' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn format_md_note_cell(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect();
    let core = flat.trim_matches(|c| c == ' ' || c == '\t');
    if core.is_empty() {
        return escape_md_text(&flat);
    }
    format!("*{}*", escape_md_text(core))
}

fn escape_md_code_span(s: &str) -> String {
    s.chars()
        .map(|ch| if matches!(ch, '\r' | '\n' | '`') { ' ' } else { ch })
        .collect()
}

fn escape_typst_content(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' | '#' | '[' | ']' | '*' | '_' | '$' | '<' | '>' | '@' | '`' | '~' | '=' | '/' => {
                out.push('\\');
                out.push(ch);
            }
            '\r' | '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn render_markdown(m: &RenderModel<'_>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "# {}", m.heading);
    let _ = writeln!(out);
    let _ = writeln!(out, "> **{}**", m.banner);
    if m.superseded {
        let _ = writeln!(
            out,
            "> **ÜBERHOLT / SUPERSEDED — dieser Beleg wurde durch eine neuere Revision ersetzt**"
        );
    }
    let _ = writeln!(out);
    for (k, v) in &m.meta_rows {
        let _ = writeln!(out, "- **{}:** {}", escape_md_text(k), escape_md_text(v));
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Positionen / Line Items");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Pos | Beschreibung | Menge | Einheit | Einzelpreis | Rabatt % | MwSt % | Netto |"
    );
    let _ = writeln!(out, "|---:|---|---:|---|---:|---:|---:|---:|");
    for l in &m.lines {
        if l.is_note {
            let _ = writeln!(
                out,
                "| {} | {} | — | — | — | — | — | — |",
                l.position,
                format_md_note_cell(&l.description)
            );
        } else {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                l.position,
                escape_md_text(&l.description),
                escape_md_text(&l.quantity),
                escape_md_text(&l.unit),
                escape_md_text(&l.unit_price_eur),
                escape_md_text(&l.discount_percent),
                escape_md_text(&l.tax_rate_percent),
                escape_md_text(&l.net_eur),
            );
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Summen & MwSt / Totals & VAT Breakdown");
    let _ = writeln!(out);
    let _ = writeln!(out, "| MwSt % | Netto | MwSt |");
    let _ = writeln!(out, "|---:|---:|---:|");
    for b in &m.breakdown {
        let _ = writeln!(
            out,
            "| {}% | {} | {} |",
            escape_md_text(&b.tax_rate_percent),
            escape_md_text(&b.net_eur),
            escape_md_text(&b.tax_eur),
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "- **Netto / Net:** {}", m.net_eur);
    let _ = writeln!(out, "- **MwSt / VAT:** {}", m.tax_eur);
    let _ = writeln!(out, "- **Brutto / Gross:** {}", m.gross_eur);
    if m.rounding_delta != "0 EUR" && m.rounding_delta != "0.00 EUR" {
        let _ = writeln!(out, "- **Rundungsdifferenz / Rounding Delta:** {}", m.rounding_delta);
    }
    if !m.variances.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Angebotsabweichung / Quote Variance");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Beschreibung | Geplant (Std.) | Entwurf (Std.) | Differenz (Std.) | Angebot Netto | Entwurf Netto |"
        );
        let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|");
        for v in &m.variances {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                escape_md_text(&v.description),
                escape_md_text(&v.planned_hours),
                escape_md_text(&v.draft_hours),
                escape_md_text(&v.variance_hours),
                escape_md_text(&v.quoted_net_eur),
                escape_md_text(&v.draft_net_eur),
            );
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Provenance");
    let _ = writeln!(out);
    for (k, v) in &m.provenance {
        let _ = writeln!(out, "- **{}:** `{}`", escape_md_text(k), escape_md_code_span(v));
    }
    out
}

fn render_typst(m: &RenderModel<'_>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "= {}", escape_typst_content(m.heading));
    let _ = writeln!(out);
    let _ = writeln!(out, "*{}*", escape_typst_content(m.banner));
    if m.superseded {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "*ÜBERHOLT / SUPERSEDED — dieser Beleg wurde durch eine neuere Revision ersetzt*"
        );
    }
    let _ = writeln!(out);
    for (k, v) in &m.meta_rows {
        let _ = writeln!(
            out,
            "- *{}:* {}",
            escape_typst_content(k),
            escape_typst_content(v)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "== Positionen / Line Items");
    let _ = writeln!(out);
    let _ = writeln!(out, "#table(");
    let _ = writeln!(out, "  columns: 8,");
    let _ = writeln!(
        out,
        "  table.header([Pos], [Beschreibung], [Menge], [Einheit], [Einzelpreis], [Rabatt %], [MwSt %], [Netto]),"
    );
    for l in &m.lines {
        if l.is_note {
            let _ = writeln!(
                out,
                "  [{}], [_{}_], [—], [—], [—], [—], [—], [—],",
                l.position,
                escape_typst_content(&l.description),
            );
        } else {
            let _ = writeln!(
                out,
                "  [{}], [{}], [{}], [{}], [{}], [{}], [{}], [{}],",
                l.position,
                escape_typst_content(&l.description),
                escape_typst_content(&l.quantity),
                escape_typst_content(&l.unit),
                escape_typst_content(&l.unit_price_eur),
                escape_typst_content(&l.discount_percent),
                escape_typst_content(&l.tax_rate_percent),
                escape_typst_content(&l.net_eur),
            );
        }
    }
    let _ = writeln!(out, ")");
    let _ = writeln!(out);
    let _ = writeln!(out, "== Summen & MwSt / Totals & VAT Breakdown");
    let _ = writeln!(out);
    let _ = writeln!(out, "#table(");
    let _ = writeln!(out, "  columns: 3,");
    let _ = writeln!(out, "  table.header([MwSt %], [Netto], [MwSt]),");
    for b in &m.breakdown {
        let _ = writeln!(
            out,
            "  [{}%], [{}], [{}],",
            escape_typst_content(&b.tax_rate_percent),
            escape_typst_content(&b.net_eur),
            escape_typst_content(&b.tax_eur),
        );
    }
    let _ = writeln!(out, ")");
    let _ = writeln!(out);
    let _ = writeln!(out, "- *Netto / Net:* {}", escape_typst_content(&m.net_eur));
    let _ = writeln!(out, "- *MwSt / VAT:* {}", escape_typst_content(&m.tax_eur));
    let _ = writeln!(out, "- *Brutto / Gross:* {}", escape_typst_content(&m.gross_eur));
    if m.rounding_delta != "0 EUR" && m.rounding_delta != "0.00 EUR" {
        let _ = writeln!(
            out,
            "- *Rundungsdifferenz / Rounding Delta:* {}",
            escape_typst_content(&m.rounding_delta)
        );
    }
    if !m.variances.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "== Angebotsabweichung / Quote Variance");
        let _ = writeln!(out);
        let _ = writeln!(out, "#table(");
        let _ = writeln!(out, "  columns: 6,");
        let _ = writeln!(
            out,
            "  table.header([Beschreibung], [Geplant], [Entwurf], [Differenz], [Angebot Netto], [Entwurf Netto]),"
        );
        for v in &m.variances {
            let _ = writeln!(
                out,
                "  [{}], [{}], [{}], [{}], [{}], [{}],",
                escape_typst_content(&v.description),
                escape_typst_content(&v.planned_hours),
                escape_typst_content(&v.draft_hours),
                escape_typst_content(&v.variance_hours),
                escape_typst_content(&v.quoted_net_eur),
                escape_typst_content(&v.draft_net_eur),
            );
        }
        let _ = writeln!(out, ")");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "== Provenance");
    let _ = writeln!(out);
    for (k, v) in &m.provenance {
        let _ = writeln!(
            out,
            "- *{}:* #raw({:?})",
            escape_typst_content(k),
            v
        );
    }
    out
}

struct ProjectComputed {
    summary: ProjectSummary,
    unbilled_billable_hours: Ratio<i128>,
    unbilled_fixed_net: Amount<Euro>,
    active_drafts_net: Amount<Euro>,
    active_credits_net: Amount<Euro>,
    net_after_credits: Amount<Euro>,
    has_metadata_diagnostics: bool,
}

fn project_summary_in(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    project_id: Id,
) -> Result<ProjectComputed> {
    let mut diagnostics = Vec::new();
    let titles = read_text_values(
        facts,
        reader,
        project_id,
        &metadata::name,
        TextReadMode::Tolerant,
        &format!("project {project_id:X} title"),
        Some(&mut diagnostics),
    )?;
    let customer_labels = read_text_values(
        facts,
        reader,
        project_id,
        &customer_label,
        TextReadMode::Tolerant,
        &format!("project {project_id:X} customer_label"),
        Some(&mut diagnostics),
    )?;
    let project_refs = read_text_values(
        facts,
        reader,
        project_id,
        &project_ref,
        TextReadMode::Tolerant,
        &format!("project {project_id:X} project_ref"),
        Some(&mut diagnostics),
    )?;
    let has_metadata_diagnostics = !diagnostics.is_empty();

    let mut budgets = Vec::new();
    for b in find!(v: Inline<Currency<Euro>>, pattern!(facts, [{ project_id @ project::budget: ?v }])) {
        match decode_eur(b) {
            Ok(amt) => budgets.push(format_eur_exact(amt)),
            Err(err) => diagnostics.push(format!(
                "project {project_id:X} budget decode failed: {err:#}"
            )),
        }
    }
    budgets.sort();
    budgets.dedup();

    // Quotes (per-quote error isolation + explicit forked-lineage & cross-revision diagnostics)
    let mut qids: Vec<Id> = find!(
        q: Id,
        pattern!(facts, [{ ?q @ metadata::tag: KIND_QUOTE, sales::project: project_id }])
    )
    .collect();
    qids.sort();
    qids.dedup();

    let mut raw_active_quotes_by_lineage: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for &qid in &qids {
        if !is_superseded(facts, qid, KIND_QUOTE) {
            let root = lineage_root(facts, qid, KIND_QUOTE);
            raw_active_quotes_by_lineage.entry(root).or_default().push(qid);
        }
    }
    let mut forked_active_quote_ids: BTreeSet<Id> = BTreeSet::new();
    for (root, members) in &raw_active_quotes_by_lineage {
        if members.len() > 1 {
            let ids_hex: Vec<String> = members.iter().copied().map(hex).collect();
            diagnostics.push(format!(
                "forked active quote lineage {root:X} has {} active revisions [{}]; excluded from unbilled fixed totals until resolved",
                members.len(),
                ids_hex.join(", ")
            ));
            for &m in members {
                forked_active_quote_ids.insert(m);
            }
        }
    }

    let (billed_fixed_lines, billed_fixed_quotes) =
        active_drafts_referencing_fixed_quotes(facts, project_id, &BTreeSet::new());
    for (&ql, draft_ids) in &billed_fixed_lines {
        if draft_ids.len() > 1 {
            let ids_hex: Vec<String> = draft_ids.iter().copied().map(hex).collect();
            diagnostics.push(format!(
                "fixed quote line {ql:X} is billed in {} active uncredited invoice drafts [{}]; overlapping draft totals require review before counting project totals as definite",
                draft_ids.len(),
                ids_hex.join(", ")
            ));
        }
    }

    let mut quotes = Vec::with_capacity(qids.len());
    let mut unbilled_fixed_quote_lines = Vec::new();
    let mut unbilled_fixed_net = Amount::<Euro>::from_minor(0).unwrap();
    for qid in qids {
        let quote_res: Result<(QuoteSummary, Vec<StoredQuoteLine>)> = (|| {
            let qdate_vals: Result<Vec<_>> =
                find!(d: Inline<CivilDay>, pattern!(facts, [{ qid @ civil_date: ?d }]))
                    .map(|v| {
                        CivilDate::try_from_inline(&v)
                            .map_err(|e| anyhow::anyhow!("decode quote {qid:X} date: {e:?}"))
                    })
                    .collect();
            let qdate = one_unique(qdate_vals?, &format!("quote {qid:X} date"))?;
            let label = optional_unique(
                read_text_values(
                    facts,
                    reader,
                    qid,
                    &metadata::name,
                    TextReadMode::Tolerant,
                    &format!("quote {qid:X} label"),
                    Some(&mut diagnostics),
                )?,
                &format!("quote {qid:X} label"),
            )?;
            let qlines = read_quote_lines(
                facts,
                reader,
                qid,
                TextReadMode::Tolerant,
                Some(&mut diagnostics),
            )?;
            let rate_nets: Vec<_> = qlines.iter().map(|l| (l.tax_rate, l.net_exact)).collect();
            let totals = compute_totals(&rate_nets)?;
            let line_views = qlines
                .iter()
                .map(|l| {
                    Ok(QuoteLineView {
                        id: hex(l.id),
                        position: l.position,
                        description: l.description.clone(),
                        billing_mode: l.mode,
                        quantity: format_ratio(l.quantity),
                        unit: l.unit.clone(),
                        unit_price_eur: format_eur_exact(l.unit_price),
                        discount_percent: format_percent(l.discount),
                        tax_rate_percent: format_percent(l.tax_rate),
                        net_exact_eur: format_eur_exact(l.net_exact),
                        net_eur: format_eur_cents(round_eur_cents(l.net_exact)?)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let summary = QuoteSummary {
                id: hex(qid),
                quote_date: qdate.to_string(),
                label,
                active: !is_superseded(facts, qid, KIND_QUOTE),
                lines: line_views,
                net_eur: format_eur_cents(totals.net_rounded)?,
                tax_eur: format_eur_cents(totals.tax_rounded)?,
                gross_eur: format_eur_cents(totals.gross_rounded)?,
            };
            Ok((summary, qlines))
        })();
        match quote_res {
            Ok((q, qlines)) => {
                if q.active && !forked_active_quote_ids.contains(&qid) {
                    let cross_drafts: BTreeSet<Id> = billed_fixed_quotes
                        .get(&qid)
                        .into_iter()
                        .flatten()
                        .filter(|(other_q, _)| *other_q != qid)
                        .map(|(_, d)| *d)
                        .collect();
                    if !cross_drafts.is_empty() {
                        let existing_hex: Vec<String> = cross_drafts.into_iter().map(hex).collect();
                        diagnostics.push(format!(
                            "active quote {qid:X}'s supersedes lineage is already billed in active invoice draft(s) {}; fixed lines excluded from unbilled_fixed_net_eur until those draft(s) are superseded or credited",
                            existing_hex.join(", ")
                        ));
                    } else {
                        for l in &qlines {
                            if l.mode == BillingMode::Fixed
                                && !billed_fixed_lines.contains_key(&l.id)
                            {
                                let line_net = round_eur_cents(l.net_exact)?;
                                unbilled_fixed_quote_lines.push(hex(l.id));
                                unbilled_fixed_net = unbilled_fixed_net
                                    .checked_add(line_net)
                                    .map_err(|e| {
                                        anyhow::anyhow!("unbilled fixed net overflow: {e:?}")
                                    })?;
                            }
                        }
                    }
                }
                quotes.push(q);
            }
            Err(err) => diagnostics.push(format!(
                "quote {qid:X} skipped due to open-world conflict or incomplete facts: {err:#}"
            )),
        }
    }
    quotes.sort_by(|a, b| (&a.quote_date, &a.id).cmp(&(&b.quote_date, &b.id)));
    unbilled_fixed_quote_lines.sort();
    unbilled_fixed_quote_lines.dedup();

    // Time entries (per-entry error isolation + explicit forked-lineage diagnostics)
    let mut tids: Vec<Id> = find!(
        t: Id,
        pattern!(facts, [{ ?t @ metadata::tag: KIND_TIME_RECORD, booking::project: project_id }])
    )
    .collect();
    tids.sort();
    tids.dedup();
    let mut raw_active_by_lineage: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for &tid in &tids {
        if !is_superseded(facts, tid, KIND_TIME_RECORD) {
            let root = lineage_root(facts, tid, KIND_TIME_RECORD);
            raw_active_by_lineage.entry(root).or_default().push(tid);
        }
    }

    let mut all_time = Vec::with_capacity(tids.len());
    for tid in tids {
        match read_time_entry(
            facts,
            reader,
            tid,
            TextReadMode::Tolerant,
            Some(&mut diagnostics),
        ) {
            Ok(rec) => all_time.push(rec),
            Err(err) => diagnostics.push(format!(
                "time entry {tid:X} skipped due to open-world conflict or incomplete facts: {err:#}"
            )),
        }
    }
    all_time.sort_by(|a, b| (&a.service_date, a.id).cmp(&(&b.service_date, b.id)));

    let active_draft_map = active_drafts_referencing_time(facts, project_id, &BTreeSet::new());

    let mut forked_active_ids: BTreeSet<Id> = BTreeSet::new();
    for (root, members) in &raw_active_by_lineage {
        if members.len() > 1 {
            let ids_hex: Vec<String> = members.iter().copied().map(hex).collect();
            diagnostics.push(format!(
                "forked active time-entry lineage {root:X} has {} active revisions [{}]; excluded from active hour totals and auto-billing until resolved",
                members.len(),
                ids_hex.join(", ")
            ));
            for &m in members {
                forked_active_ids.insert(m);
            }
        }
    }

    let mut billable_hours = Ratio::from_integer(0);
    let mut non_billable_hours = Ratio::from_integer(0);
    let mut unbilled_billable_hours = Ratio::from_integer(0);

    for t in &all_time {
        if t.active && !forked_active_ids.contains(&t.id) {
            if let Some(draft_ids) = active_draft_map.get(&t.id) {
                if draft_ids.len() > 1 {
                    let ids_hex: Vec<String> = draft_ids.iter().copied().map(hex).collect();
                    diagnostics.push(format!(
                        "time entry {:X} is billed in {} active uncredited invoice drafts [{}]; overlapping draft totals require review before counting project totals as definite",
                        t.id,
                        draft_ids.len(),
                        ids_hex.join(", ")
                    ));
                }
            }
        }
    }

    let time_entries: Vec<TimeSummary> = all_time
        .iter()
        .map(|t| {
            let drafted_in = active_draft_map
                .get(&t.id)
                .map(|v| v.iter().map(|d| hex(*d)).collect::<Vec<_>>())
                .unwrap_or_default();
            if t.active && !forked_active_ids.contains(&t.id) {
                if t.billable {
                    billable_hours += t.hours;
                    if drafted_in.is_empty() {
                        unbilled_billable_hours += t.hours;
                    }
                } else {
                    non_billable_hours += t.hours;
                }
            }
            TimeSummary {
                id: hex(t.id),
                service_date: t.service_date.to_string(),
                hours: format_ratio(t.hours),
                billable: t.billable,
                active: t.active,
                supersedes: t.supersedes.iter().copied().map(hex).collect(),
                drafted_in,
                quote_line: t.quote_line.map(hex),
                hourly_rate_eur: t.hourly_rate.map(format_eur_exact),
                performer: t.performer.map(hex),
                note: t.note.clone(),
            }
        })
        .collect();

    // Drafts (per-draft error isolation)
    let mut dids: Vec<Id> = find!(
        d: Id,
        pattern!(facts, [{ ?d @ metadata::tag: KIND_INVOICE_DRAFT, sales::project: project_id }])
    )
    .collect();
    dids.sort();
    dids.dedup();
    let mut drafts = Vec::with_capacity(dids.len());
    for did in dids {
        match read_draft_view(
            facts,
            reader,
            did,
            project_id,
            &all_time,
            &active_draft_map,
            TextReadMode::Tolerant,
            Some(&mut diagnostics),
        ) {
            Ok(view) => drafts.push(view),
            Err(err) => diagnostics.push(format!(
                "invoice draft {did:X} skipped due to open-world conflict or incomplete facts: {err:#}"
            )),
        }
    }
    drafts.sort_by(|a, b| (&a.draft_date, &a.draft).cmp(&(&b.draft_date, &b.draft)));

    let active_draft_ids: BTreeSet<String> = drafts
        .iter()
        .filter(|d| d.active)
        .map(|d| d.draft.clone())
        .collect();
    let mut active_drafts_net = Amount::<Euro>::from_minor(0).unwrap();
    for d in &drafts {
        if d.active {
            let net = parse_eur(&d.net_eur)?;
            active_drafts_net = active_drafts_net
                .checked_add(net)
                .map_err(|e| anyhow::anyhow!("active drafts net overflow: {e:?}"))?;
        }
    }

    // Credit notes (per-credit-note error isolation + merged-peer overlap detection)
    let credited_draft_lines =
        active_credit_notes_by_draft_line(facts, project_id, &BTreeSet::new());
    for (&dl, cn_ids) in &credited_draft_lines {
        if cn_ids.len() > 1 {
            let ids_hex: Vec<String> = cn_ids.iter().copied().map(hex).collect();
            diagnostics.push(format!(
                "invoice draft line {dl:X} is credited by {} active credit note drafts [{}]; overlapping credit totals require review before counting project totals as definite",
                cn_ids.len(),
                ids_hex.join(", ")
            ));
        }
    }
    let mut cnids: Vec<Id> = find!(
        cn: Id,
        pattern!(facts, [{ ?cn @ metadata::tag: KIND_CREDIT_NOTE_DRAFT, sales::project: project_id }])
    )
    .collect();
    cnids.sort();
    cnids.dedup();
    let mut credit_notes = Vec::with_capacity(cnids.len());
    let mut active_credits_net = Amount::<Euro>::from_minor(0).unwrap();
    for cnid in cnids {
        match read_credit_note_view(
            facts,
            reader,
            cnid,
            project_id,
            TextReadMode::Tolerant,
            Some(&mut diagnostics),
        ) {
            Ok(view) => {
                if view.active {
                    if active_draft_ids.contains(&view.source_draft) {
                        let net = parse_eur(&view.credited_net_eur)?;
                        active_credits_net = active_credits_net
                            .checked_add(net)
                            .map_err(|e| anyhow::anyhow!("active credits net overflow: {e:?}"))?;
                    } else {
                        diagnostics.push(format!(
                            "active credit note draft {} references superseded or unreadable invoice draft {}; excluded from net_after_credits_eur to avoid double cancellation",
                            view.credit_note, view.source_draft
                        ));
                    }
                }
                credit_notes.push(view);
            }
            Err(err) => diagnostics.push(format!(
                "credit note draft {cnid:X} skipped due to open-world conflict or incomplete facts: {err:#}"
            )),
        }
    }
    credit_notes.sort_by(|a, b| (&a.credit_date, &a.credit_note).cmp(&(&b.credit_date, &b.credit_note)));
    let net_after_credits = active_drafts_net
        .checked_sub(active_credits_net)
        .map_err(|e| anyhow::anyhow!("net after credits overflow: {e:?}"))?;

    let summary = ProjectSummary {
        project: hex(project_id),
        titles,
        customer_labels,
        project_refs,
        budgets_eur: budgets,
        quotes,
        time_entries,
        billable_hours_active: format_ratio(billable_hours),
        non_billable_hours_active: format_ratio(non_billable_hours),
        unbilled_billable_hours_active: format_ratio(unbilled_billable_hours),
        unbilled_fixed_quote_lines,
        unbilled_fixed_net_eur: format_eur_cents(unbilled_fixed_net)?,
        unbilled_fixed_scope: UNBILLED_FIXED_SCOPE,
        drafts,
        credit_notes,
        active_drafts_net_eur: format_eur_cents(active_drafts_net)?,
        active_credits_net_eur: format_eur_cents(active_credits_net)?,
        net_after_credits_eur: format_eur_cents(net_after_credits)?,
        diagnostics,
    };
    Ok(ProjectComputed {
        summary,
        unbilled_billable_hours,
        unbilled_fixed_net,
        active_drafts_net,
        active_credits_net,
        net_after_credits,
        has_metadata_diagnostics,
    })
}
