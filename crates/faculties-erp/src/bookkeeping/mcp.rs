//! Private native MCP adapter. Explicit host paths or exact Files references,
//! no encoded payload arguments. No subprocesses, credential
//! arguments, ambient persona or independent backend owner.

use super::{original_content, schema, AccountMapping, Bookkeeping, InvoiceOriginal, Migration};
use crate::amex::Month;
use crate::billing::{
    Billing, DocumentFormat, FixedRollup, NewCreditNoteDraft, NewInvoiceDraft, NewProject,
    NewQuote, NewQuoteLine, NewTimeEntry, ProjectsFilter,
};
use anybytes::Bytes;
use anyhow::{bail, Result};
use faculties::files::operations::Files;
use faculties::mcp::input::InputBudget;
use faculties::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use faculties::out::Out;
use faculties::storage::Storage;
use serde::Deserialize;
use triblespace::prelude::Id;

pub struct Erp {
    operations: Bookkeeping,
    billing: Billing,
    files: Files,
}
impl Erp {
    /// Same owner and immutable explicit routes as the host's other faculties.
    /// Tool discovery does not open a store, read a key, or inspect environment.
    pub fn with_storage(storage: Storage) -> Self {
        Self {
            files: Files::with_storage(storage.clone()),
            billing: Billing::with_storage(storage.clone()),
            operations: Bookkeeping::with_storage(storage),
        }
    }
}

const TOOLS: &[Tool] = &[
    Tool { name: "erp_account_add", description: "Create an opaque card/source account. Supply a display label and the actor ID. Account identity is independent of the label. Explicit actor is a persona entity id.", input_schema: r#"{"type":"object","properties":{"label":{"type":"string"},"actor":{"type":"string"}},"required":["label","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_amex_import", description: "Read original CSV bytes from exactly one file_id or absolute host path; folders are refused. Import German Amex activity originals and provider records identified by opaque card account plus nonblank Betreff. This is a provider identity convention, not guaranteed economic equivalence. Conflicting payloads remain correlated observation alternatives, never summed or chosen. 11 columns require account; 13 columns require exact Karteninhaber/Konto # mappings (never last4 inference). EUR only. Blank references refuse the import before publication. No purpose inference or implicit legacy migration.", input_schema: r#"{"type":"object","properties":{"name":{"type":"string"},"account":{"type":"string"},"mappings":{"type":"array","minItems":1,"items":{"type":"object","properties":{"cardholder":{"type":"string"},"card_number":{"type":"string"},"account":{"type":"string"}},"required":["cardholder","card_number","account"],"additionalProperties":false}},"currency":{"type":"string","enum":["EUR"]},"month":{"type":"string","description":"YYYY-MM"},"actor":{"type":"string"},"path":{"type":"string","description":"Absolute path of the original regular file on the host the MCP server runs on, read with the server process's permissions. Pass only a source authorized by the user's task."},"file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$","description":"Exact Files entity or single-file import ID in this workspace; not a content hash or directory."}},"required":["name","currency","month","actor"],"additionalProperties":false,"allOf":[{"oneOf":[{"required":["account"],"not":{"required":["mappings"]}},{"required":["mappings"],"not":{"required":["account"]}}]},{"oneOf":[{"required":["file_id"],"not":{"required":["path"]}},{"required":["path"],"not":{"required":["file_id"]}}]}]}"# },
    Tool { name: "erp_datev_import", description: "Read one DATEV-Format export (CSV whose header starts with EXTF or DTVF) from exactly one file_id or absolute host path, and import it: data category 21 Buchungsstapel (format versions 12 and 13) or 16 Debitoren/Kreditoren (version 5, fields 1-10 only: account, names, Adressatentyp, short name, EU VAT id). The header decides the format, never the file name. The original goes to Files; the export, its header (consultant, client, fiscal year start, period, WKZ) and its records become intrinsic facts, so importing the same bytes again writes nothing. Amounts keep the currency each row records (EUR as euros, any other WKZ as the exact recorded amount with its code, Kurs and Basis-Umsatz kept as stated); nothing is converted. Any unreadable row refuses the whole file and names its lines. DATEV DVShuttle containers (.dvsd*, e.g. .dvsdSDD, .dvsdRW) are refused unread; ask for a 'DATEV-Format' export instead.", input_schema: r#"{"type":"object","properties":{"name":{"type":"string","description":"File name recorded in Files."},"actor":{"type":"string"},"path":{"type":"string","description":"Absolute path of the original regular file on the host the MCP server runs on, read with the server process's permissions. Pass only a source authorized by the user's task."},"file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$","description":"Exact Files entity or single-file import ID in this workspace; not a content hash or directory."}},"required":["name","actor"],"additionalProperties":false,"oneOf":[{"required":["file_id"],"not":{"required":["path"]}},{"required":["path"],"not":{"required":["file_id"]}}]}"# },
    Tool { name: "erp_amex_migrate", description: "Explicitly project legacy Amex activity decisions onto provider records. Each selection asserts a specific legacy ID/account/original content/logical row correlation; no cross-product inference. Default dry run returns exact target/evidence/projection IDs without writes. apply=true atomically publishes the selected batch in ERP, preserving all original claims and Files. Projection actor is the migration actor, original decision authors and conflicting/superseded claims remain distinguishable. Account membership never classifies purpose.", input_schema: r#"{"type":"object","properties":{"selections":{"type":"array","items":{"type":"object","properties":{"legacy":{"type":"string"},"content":{"type":"string"},"row":{"type":"integer","minimum":1},"account":{"type":"string"}},"required":["legacy","content","row","account"],"additionalProperties":false}},"month":{"type":"string"},"actor":{"type":"string"},"apply":{"type":"boolean","default":false}},"required":["selections","month","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_invoice_add", description: "Register supplier original evidence and an immutable attributed metadata assertion. Supply either path+name (original PDF bytes from an absolute path on the server host, read with its permissions and only as authorized by the task) OR file+content+media_type (exact existing Files original PDF or UTF-8 HTML, read without rewriting). Inspect the original before supplying metadata; PDF/HTML format does not establish a tax invoice, supplier authenticity or purpose. No printing or conversion. Date DD/MM/YYYY, total exact signed decimal comma with two fractional digits, explicit original EUR or USD. Supersedes names known metadata_claim ids of this same original; concurrent assertions remain visible. Does not extract or infer tax, purpose, FX or payment. Foreign totals are not EUR totals.", input_schema: r#"{"type":"object","properties":{"name":{"type":"string"},"file":{"type":"string","description":"Exact full 32-hex Files entity id in the routed Files collection"},"content":{"type":"string","description":"Exact full 64-hex RawBytes content handle from Files; optional blake3: prefix"},"media_type":{"type":"string","enum":["application/pdf","text/html"]},"date":{"type":"string"},"number":{"type":"string"},"supplier":{"type":"string"},"total":{"type":"string"},"currency":{"type":"string","enum":["EUR","USD"]},"actor":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]},"path":{"type":"string","description":"Absolute path of the original regular file on the host the MCP server runs on, read with the server process's permissions. Pass only a source authorized by the user's task."}},"required":["date","number","supplier","total","currency","actor"],"oneOf":[{"required":["path","name"],"not":{"anyOf":[{"required":["file"]},{"required":["content"]},{"required":["media_type"]}]}},{"required":["file","content","media_type"],"not":{"anyOf":[{"required":["path"]},{"required":["name"]}]}}],"additionalProperties":false}"# },
    Tool { name: "erp_review", description: "Read selected-month transactions once each, with correlated semantic observation alternatives and original source evidence; unmigrated legacy rows are marked legacy. When any observation falls in the month all its alternatives are shown, never selected or summed. Claim values/authors are sets; migration provenance and original decisions are separate. Late mapped legacy decisions remain visible without writes. Invoice candidates match an observed signed EUR amount, not a judgment of identity or purpose; equal USD is not a candidate. Empty purposes means unresolved. Review performs no writes.", input_schema: r#"{"type":"object","properties":{"month":{"type":"string","description":"YYYY-MM"}},"required":["month"],"additionalProperties":false}"# },
    Tool { name: "erp_classify", description: "Assert whole-company or whole-private purpose of an activity OR invoice, with explicit actor and reason. No split expense and no inference from payment. Opposing claims remain visible unless explicitly superseded; supersedes names only this subject's known purpose claims.", input_schema: r#"{"type":"object","properties":{"subject":{"type":"string"},"purpose":{"type":"string","enum":["company","private"]},"actor":{"type":"string"},"note":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]}},"required":["subject","purpose","actor","note"],"additionalProperties":false}"# },
    Tool { name: "erp_match", description: "Explicitly associate one card activity with an invoice, with actor and reason. This is documentary matching, not allocation, tax, expense purpose, or settlement. Conflicting matches stay visible unless their known claim ids are explicitly superseded.", input_schema: r#"{"type":"object","properties":{"activity":{"type":"string"},"invoice":{"type":"string"},"actor":{"type":"string"},"note":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]}},"required":["activity","invoice","actor","note"],"additionalProperties":false}"# },
    Tool { name: "erp_project_add", description: "Create an agency project in the routed ERP collection. Opaque identity independent of labels. Supply title, customer_label, actor (32-hex persona id), and optional customer id, project_ref, description, and exact budget_eur.", input_schema: r#"{"type":"object","properties":{"title":{"type":"string"},"customer_label":{"type":"string"},"customer":{"type":"string"},"project_ref":{"type":"string"},"description":{"type":"string"},"budget_eur":{"type":"string"},"actor":{"type":"string"}},"required":["title","customer_label","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_quote_add", description: "Record an immutable customer quote (Angebot) for an existing project with exact rational quantities, EUR unit prices, VAT percentages, optional discounts, and billing_mode (fixed, time_and_materials, or note for zero-qty/zero-price descriptive headings). Use supersedes for a revised quote without rewriting prior revisions.", input_schema: r#"{"type":"object","properties":{"project":{"type":"string"},"quote_date":{"type":"string","description":"YYYY-MM-DD"},"label":{"type":"string"},"lines":{"type":"array","minItems":1,"items":{"type":"object","properties":{"description":{"type":"string"},"billing_mode":{"type":"string","enum":["fixed","time_and_materials","note"]},"quantity":{"type":"string"},"unit":{"type":"string"},"unit_price_eur":{"type":"string"},"tax_rate_percent":{"type":"string"},"discount_percent":{"type":"string"}},"required":["description","billing_mode","quantity","unit","unit_price_eur","tax_rate_percent"],"additionalProperties":false}},"actor":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]}},"required":["project","quote_date","lines","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_time_add", description: "Record one immutable booked time entry for a project (and optional quote_line). Hours are exact rationals (e.g. '2.5' or '1/3'); civil service_date is YYYY-MM-DD; billable is explicit boolean. Performer (who did the work) is distinct from actor (who recorded it).", input_schema: r#"{"type":"object","properties":{"project":{"type":"string"},"quote_line":{"type":"string"},"service_date":{"type":"string","description":"YYYY-MM-DD"},"hours":{"type":"string"},"billable":{"type":"boolean"},"hourly_rate_eur":{"type":"string"},"performer":{"type":"string"},"note":{"type":"string"},"actor":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]}},"required":["project","service_date","hours","billable","performer","note","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_invoice_draft_create", description: "Compute and persist a strictly draft-only customer invoice for a project from explicit quote (all fixed lines via include_fixed_quote_lines or a chosen subset via fixed_quote_lines, optionally collapsed via fixed_rollup) and billable time entries, with optional explicit tax_rate_override_percent. Never assigns an official sequential invoice number, sends to a client, or writes an accounting export. Refuses non-billable, already-drafted (unless superseded or credited), missing-rate, missing-VAT, or contradictory values rather than guessing.", input_schema: r#"{"type":"object","properties":{"project":{"type":"string"},"draft_date":{"type":"string","description":"YYYY-MM-DD"},"draft_label":{"type":"string"},"quote":{"type":"string"},"include_fixed_quote_lines":{"type":"boolean","default":false},"fixed_quote_lines":{"type":"array","items":{"type":"string"}},"fixed_rollup":{"type":"object","properties":{"description":{"type":"string"},"unit":{"type":"string"}},"required":["description","unit"],"additionalProperties":false},"time_entries":{"type":"array","items":{"type":"string"}},"default_tax_rate_percent":{"type":"string"},"tax_rate_override_percent":{"type":"string"},"actor":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]}},"required":["project","draft_date","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_credit_note_draft_create", description: "Compute and persist a strictly draft-only credit note / Storno cancelling all or selected draft_lines of an active invoice draft, releasing credited fixed quote lines and time entries for re-billing. Never assigns an official credit note number or sends to a client.", input_schema: r#"{"type":"object","properties":{"project":{"type":"string"},"source_draft":{"type":"string"},"credit_date":{"type":"string","description":"YYYY-MM-DD"},"credit_label":{"type":"string"},"reason":{"type":"string"},"draft_lines":{"type":"array","items":{"type":"string"}},"actor":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]}},"required":["project","source_draft","credit_date","reason","actor"],"additionalProperties":false}"# },
    Tool { name: "erp_project_summary", description: "Read-only summary of a project's quotes, booked time entries (billable vs non-billable, drafted vs unbilled), unbilled fixed quote lines (quoted fixed lines with no active uncredited draft, including Storno-released lines, offered for review only — these facts alone do not establish client approval, delivery, an instruction to rebill, or an amount due; those require separate evidence), and draft-only customer invoices/credit notes with full provenance, overlap diagnostics, and exact EUR totals. Performs no writes.", input_schema: r#"{"type":"object","properties":{"project":{"type":"string"}},"required":["project"],"additionalProperties":false}"# },
    Tool { name: "erp_projects_list", description: "Read-only workspace overview of projects, unbilled billable hours, unbilled fixed quote lines (quoted fixed lines with no active uncredited draft, including Storno-released lines, offered for review only — client approval, delivery, rebilling instructions, and payment due require separate evidence), active drafts, credit notes, and workspace definite totals (excluding projects with open-world diagnostics, including merged overlapping drafts or credits, from definite sums). Performs no writes.", input_schema: r#"{"type":"object","properties":{"only_with_unbilled":{"type":"boolean","default":false},"customer_contains":{"type":"string"},"query":{"type":"string"}},"additionalProperties":false}"# },
    Tool { name: "erp_document_render", description: "Render a strictly read-only Markdown or Typst preview of one native quote, draft-only invoice, or draft-only credit note directly from committed pile facts, with explicit draft/superseded banners and full provenance. Performs no writes and never assigns an official document number.", input_schema: r#"{"type":"object","properties":{"document":{"type":"string"},"format":{"type":"string","enum":["markdown","typst"],"default":"markdown"}},"required":["document"],"additionalProperties":false}"# },
    Tool { name: "erp_revolver_past_due", description: "Read-only: Revolver sales invoices (doctype 285) in this workspace's ERP records that show a positive recorded Offener Betrag (f_17) with a due date strictly before as_of, plus past-due invoices whose balance is not recorded. Each row shows the recorded balance, due date, payment allocations and whether they agree; both sides are Revolver's own records as observed when the source was read, so no row establishes that an invoice is unpaid, paid or settled. Forked or unknown rows are listed apart and never totalled. Each list returns at most limit rows (default 50, at most 200) and states how many were left out. Performs no writes.", input_schema: r#"{"type":"object","properties":{"as_of":{"type":"string","description":"YYYY-MM-DD, exclusive; compared only with due dates"},"limit":{"type":"integer","minimum":1,"maximum":200,"default":50}},"required":["as_of"],"additionalProperties":false}"# },
    Tool { name: "erp_datev_reference", description: "Read-only: DATEV bookings imported into this workspace whose stored Belegfeld 1 equals reference exactly (no trimming, case folding or partial match; Belegfeld 2 and Buchungstext are not searched). Each booking is listed once per export that supplied it, with its source row count, Belegdatum, signed amount and currency as recorded (Haben negative, nothing converted), Skonto, accounts, BU-Schlüssel, texts, and the header of each export. Amounts are never added across bookings or exports, and no booking is read as payment, settlement or its absence. At most limit bookings (default 50, at most 200), earliest Belegdatum first, with the number left out stated. Performs no writes.", input_schema: r#"{"type":"object","properties":{"reference":{"type":"string","minLength":1},"limit":{"type":"integer","minimum":1,"maximum":200,"default":50}},"required":["reference"],"additionalProperties":false}"# },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    label: String,
    actor: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DatevImport {
    #[serde(default, deserialize_with = "present_string")]
    file_id: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    path: Option<String>,
    name: String,
    actor: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    #[serde(default, deserialize_with = "present_string")]
    file_id: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    path: Option<String>,
    name: String,
    #[serde(default, deserialize_with = "present_string")]
    account: Option<String>,
    #[serde(default, deserialize_with = "present_mappings")]
    mappings: Option<Vec<AccountMapping>>,
    currency: String,
    month: String,
    actor: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Migrate {
    selections: Vec<Migration>,
    month: String,
    actor: String,
    #[serde(default)]
    apply: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invoice {
    #[serde(default, deserialize_with = "present_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    file: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    content: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    media_type: Option<String>,
    date: String,
    number: String,
    supplier: String,
    total: String,
    currency: String,
    actor: String,
    #[serde(default)]
    supersedes: Vec<String>,
}

// Missing source fields are allowed; an explicitly supplied null is not a
// string and must not turn a mixed/ambiguous input into a different variant.
fn present_string<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}
fn present_mappings<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Vec<AccountMapping>>, D::Error> {
    Vec::<AccountMapping>::deserialize(d).map(Some)
}
fn present_strings<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(d).map(Some)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    month: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Classify {
    subject: String,
    purpose: String,
    actor: String,
    note: String,
    #[serde(default)]
    supersedes: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Match {
    activity: String,
    invoice: String,
    actor: String,
    note: String,
    #[serde(default)]
    supersedes: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectAdd {
    title: String,
    customer_label: String,
    #[serde(default, deserialize_with = "present_string")]
    customer: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    project_ref: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    description: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    budget_eur: Option<String>,
    actor: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteAdd {
    project: String,
    quote_date: String,
    #[serde(default, deserialize_with = "present_string")]
    label: Option<String>,
    lines: Vec<NewQuoteLine>,
    actor: String,
    #[serde(default)]
    supersedes: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TimeAdd {
    project: String,
    #[serde(default, deserialize_with = "present_string")]
    quote_line: Option<String>,
    service_date: String,
    hours: String,
    billable: bool,
    #[serde(default, deserialize_with = "present_string")]
    hourly_rate_eur: Option<String>,
    performer: String,
    note: String,
    actor: String,
    #[serde(default)]
    supersedes: Vec<String>,
}
fn present_fixed_rollup<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<FixedRollup>, D::Error> {
    FixedRollup::deserialize(deserializer).map(Some)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvoiceDraftCreate {
    project: String,
    draft_date: String,
    #[serde(default, deserialize_with = "present_string")]
    draft_label: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    quote: Option<String>,
    #[serde(default)]
    include_fixed_quote_lines: bool,
    #[serde(default, deserialize_with = "present_strings")]
    fixed_quote_lines: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present_fixed_rollup")]
    fixed_rollup: Option<FixedRollup>,
    #[serde(default, deserialize_with = "present_strings")]
    time_entries: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present_string")]
    default_tax_rate_percent: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    tax_rate_override_percent: Option<String>,
    actor: String,
    #[serde(default)]
    supersedes: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreditNoteDraftCreate {
    project: String,
    source_draft: String,
    credit_date: String,
    #[serde(default, deserialize_with = "present_string")]
    credit_label: Option<String>,
    reason: String,
    #[serde(default, deserialize_with = "present_strings")]
    draft_lines: Option<Vec<String>>,
    actor: String,
    #[serde(default)]
    supersedes: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectSummaryReq {
    project: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectsListReq {
    #[serde(default)]
    only_with_unbilled: bool,
    #[serde(default, deserialize_with = "present_string")]
    customer_contains: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    query: Option<String>,
}
fn default_markdown() -> DocumentFormat {
    DocumentFormat::Markdown
}
fn default_limit() -> usize {
    50
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevolverPastDueReq {
    as_of: String,
    #[serde(default = "default_limit")]
    limit: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DatevReferenceReq {
    reference: String,
    #[serde(default = "default_limit")]
    limit: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentRenderReq {
    document: String,
    #[serde(default = "default_markdown")]
    format: DocumentFormat,
}

fn id(value: &str) -> Result<Id> {
    Id::from_hex(value)
        .ok_or_else(|| invalid_arguments("id must be a full nonzero 32-hex entity id"))
}
fn ids(values: &[String]) -> Result<Vec<Id>> {
    values.iter().map(|v| id(v)).collect()
}
fn month(value: &str) -> Result<Month> {
    Month::parse(value).map_err(invalid_arguments)
}
fn limit(value: usize) -> Result<()> {
    if (1..=super::evidence::MAX_LIMIT).contains(&value) {
        Ok(())
    } else {
        Err(invalid_arguments("limit must be between 1 and 200"))
    }
}
fn emit(out: &mut Out<'_>, value: impl serde::Serialize) -> Result<()> {
    out.text(serde_json::to_string(&value)?)
}

impl Faculty for Erp {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "erp_account_add" => {
                let a: Account = decode_arguments(arguments)?;
                let account = self.operations.add_account(&a.label, id(&a.actor)?)?;
                emit(out, serde_json::json!({"account":format!("{account:X}")}))
            }
            "erp_amex_import" => {
                let a: Import = decode_arguments(arguments)?;
                if a.account.is_some() == a.mappings.is_some() {
                    return Err(invalid_arguments("supply account or mappings, not both"));
                }
                let account = a.account.as_deref().map(id).transpose()?;
                let actor = id(&a.actor)?;
                let selected = month(&a.month)?;
                let data = InputBudget::per_call().reference(&self.files, a.file_id.as_deref(), a.path.as_deref())?;
                emit(
                    out,
                    self.operations.import_amex_mapped(
                        data,
                        &a.name,
                        account,
                        a.mappings.as_deref().unwrap_or(&[]),
                        &a.currency,
                        selected,
                        actor,
                    )?,
                )
            }
            "erp_datev_import" => {
                let a: DatevImport = decode_arguments(arguments)?;
                let actor = id(&a.actor)?;
                let data = InputBudget::per_call().reference(
                    &self.files,
                    a.file_id.as_deref(),
                    a.path.as_deref(),
                )?;
                emit(out, self.operations.import_datev(data, &a.name, actor)?)
            }
            "erp_amex_migrate" => {
                let a: Migrate = decode_arguments(arguments)?;
                emit(
                    out,
                    self.operations.migrate_amex(
                        &a.selections,
                        month(&a.month)?,
                        id(&a.actor)?,
                        a.apply,
                    )?,
                )
            }
            "erp_invoice_add" => {
                let a: Invoice = decode_arguments(arguments)?;
                let original = match (&a.path, &a.name, &a.file, &a.content, &a.media_type) {
                    (Some(path), Some(name), None, None, None) => InvoiceOriginal::Pdf {
                        bytes: InputBudget::per_call().host_file(path)?,
                        name,
                    },
                    (None, None, Some(file), Some(content), Some(media_type)) => {
                        InvoiceOriginal::File {
                            file: id(file)?,
                            content: original_content(content).map_err(invalid_arguments)?,
                            media_type,
                        }
                    }
                    _ => {
                        return Err(invalid_arguments(
                            "supply exactly path+name or file+content+media_type",
                        ))
                    }
                };
                let actor = id(&a.actor)?;
                emit(
                    out,
                    self.operations.add_invoice_original(
                        original,
                        &a.date,
                        &a.number,
                        &a.supplier,
                        &a.total,
                        &a.currency,
                        actor,
                        &ids(&a.supersedes)?,
                    )?,
                )
            }
            "erp_review" => {
                let a: Review = decode_arguments(arguments)?;
                emit(out, self.operations.review(month(&a.month)?)?)
            }
            "erp_classify" => {
                let a: Classify = decode_arguments(arguments)?;
                let value = match a.purpose.as_str() {
                    "company" => schema::COMPANY,
                    "private" => schema::PRIVATE,
                    _ => return Err(invalid_arguments("purpose must be company or private")),
                };
                let claim = self.operations.classify(
                    id(&a.subject)?,
                    value,
                    id(&a.actor)?,
                    &a.note,
                    &ids(&a.supersedes)?,
                )?;
                emit(out, serde_json::json!({"claim":format!("{claim:X}")}))
            }
            "erp_match" => {
                let a: Match = decode_arguments(arguments)?;
                let claim = self.operations.match_invoice(
                    id(&a.activity)?,
                    id(&a.invoice)?,
                    id(&a.actor)?,
                    &a.note,
                    &ids(&a.supersedes)?,
                )?;
                emit(out, serde_json::json!({"claim":format!("{claim:X}")}))
            }
            "erp_project_add" => {
                let a: ProjectAdd = decode_arguments(arguments)?;
                emit(
                    out,
                    self.billing.add_project(NewProject {
                        title: a.title,
                        customer_label: a.customer_label,
                        customer: a.customer.as_deref().map(id).transpose()?,
                        project_ref: a.project_ref,
                        description: a.description,
                        budget_eur: a.budget_eur,
                        actor: id(&a.actor)?,
                    })?,
                )
            }
            "erp_quote_add" => {
                let a: QuoteAdd = decode_arguments(arguments)?;
                emit(
                    out,
                    self.billing.add_quote(NewQuote {
                        project: id(&a.project)?,
                        quote_date: a.quote_date,
                        label: a.label,
                        lines: a.lines,
                        actor: id(&a.actor)?,
                        supersedes: ids(&a.supersedes)?,
                    })?,
                )
            }
            "erp_time_add" => {
                let a: TimeAdd = decode_arguments(arguments)?;
                emit(
                    out,
                    self.billing.add_time(NewTimeEntry {
                        project: id(&a.project)?,
                        quote_line: a.quote_line.as_deref().map(id).transpose()?,
                        service_date: a.service_date,
                        hours: a.hours,
                        billable: a.billable,
                        hourly_rate_eur: a.hourly_rate_eur,
                        performer: id(&a.performer)?,
                        note: a.note,
                        actor: id(&a.actor)?,
                        supersedes: ids(&a.supersedes)?,
                    })?,
                )
            }
            "erp_invoice_draft_create" => {
                let a: InvoiceDraftCreate = decode_arguments(arguments)?;
                let fixed_quote_lines = a.fixed_quote_lines.as_deref().map(ids).transpose()?;
                let time_entries = a.time_entries.as_deref().map(ids).transpose()?;
                emit(
                    out,
                    self.billing.create_invoice_draft(NewInvoiceDraft {
                        project: id(&a.project)?,
                        draft_date: a.draft_date,
                        draft_label: a.draft_label,
                        quote: a.quote.as_deref().map(id).transpose()?,
                        include_fixed_quote_lines: a.include_fixed_quote_lines,
                        fixed_quote_lines,
                        fixed_rollup: a.fixed_rollup,
                        time_entries,
                        default_tax_rate_percent: a.default_tax_rate_percent,
                        tax_rate_override_percent: a.tax_rate_override_percent,
                        actor: id(&a.actor)?,
                        supersedes: ids(&a.supersedes)?,
                    })?,
                )
            }
            "erp_credit_note_draft_create" => {
                let a: CreditNoteDraftCreate = decode_arguments(arguments)?;
                let draft_lines = a.draft_lines.as_deref().map(ids).transpose()?;
                emit(
                    out,
                    self.billing.create_credit_note_draft(NewCreditNoteDraft {
                        project: id(&a.project)?,
                        source_draft: id(&a.source_draft)?,
                        credit_date: a.credit_date,
                        credit_label: a.credit_label,
                        reason: a.reason,
                        draft_lines,
                        actor: id(&a.actor)?,
                        supersedes: ids(&a.supersedes)?,
                    })?,
                )
            }
            "erp_project_summary" => {
                let a: ProjectSummaryReq = decode_arguments(arguments)?;
                emit(out, self.billing.project_summary(id(&a.project)?)?)
            }
            "erp_projects_list" => {
                let a: ProjectsListReq = decode_arguments(arguments)?;
                emit(
                    out,
                    self.billing.list_projects(ProjectsFilter {
                        only_with_unbilled: a.only_with_unbilled,
                        customer_contains: a.customer_contains,
                        query: a.query,
                    })?,
                )
            }
            "erp_document_render" => {
                let a: DocumentRenderReq = decode_arguments(arguments)?;
                emit(out, self.billing.render_document(id(&a.document)?, a.format)?)
            }
            "erp_revolver_past_due" => {
                let a: RevolverPastDueReq = decode_arguments(arguments)?;
                limit(a.limit)?;
                crate::revolver::billing_list::parse_as_of(&a.as_of).map_err(invalid_arguments)?;
                emit(out, self.operations.revolver_past_due(&a.as_of, a.limit)?)
            }
            "erp_datev_reference" => {
                let a: DatevReferenceReq = decode_arguments(arguments)?;
                limit(a.limit)?;
                if a.reference.is_empty() {
                    return Err(invalid_arguments("reference must not be empty"));
                }
                emit(out, self.operations.datev_reference(&a.reference, a.limit)?)
            }
            _ => bail!("unknown ERP tool {name:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::macros::{find, pattern};
    #[test]
    fn amex_routing_and_migration_arguments_are_explicit() {
        let base = serde_json::json!({"path":"/synthetic.csv", "name":"synthetic.csv", "currency":"EUR", "month":"2026-09", "actor":"unused"});
        let mut retired = base.clone();
        retired["data"] = serde_json::json!("opaque payload");
        assert!(serde_json::from_value::<Import>(retired).is_err());
        let mut single = base.clone();
        single["account"] = serde_json::json!("opaque");
        assert!(serde_json::from_value::<Import>(single.clone())
            .unwrap()
            .account
            .is_some());
        single["mappings"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Import>(single).is_err());
        let mut mapped = base;
        mapped["mappings"] = serde_json::json!([{"cardholder":"Synthetic", "card_number":"-0000", "account":"opaque"}]);
        assert_eq!(
            serde_json::from_value::<Import>(mapped.clone())
                .unwrap()
                .mappings
                .unwrap()
                .len(),
            1
        );
        mapped["mappings"][0]["last4"] = serde_json::json!("0000");
        assert!(serde_json::from_value::<Import>(mapped).is_err());
        let migration: Migrate = serde_json::from_value(
            serde_json::json!({"selections":[], "month":"2026-09", "actor":"unused"}),
        )
        .unwrap();
        assert!(!migration.apply);
        for tool in TOOLS {
            let schema: serde_json::Value = serde_json::from_str(tool.input_schema).unwrap();
            assert_eq!(schema["additionalProperties"], false);
            assert!(schema["properties"].get("data").is_none(), "no raw binary input: {}", tool.name);
        }
    }
    #[test]
    fn discovery_and_rejected_arguments_have_no_io() {
        let adapter = Erp::with_storage(
            Storage::shared_local("/not/a/pile".into(), Some("/not/a/key".into()))
                .with_collections(Default::default()),
        );
        assert_eq!(adapter.tools().len(), 18);
        let mut discard = |_| Ok(());
        let mut out = Out::new(&mut discard);
        for (tool, body) in [
            ("erp_review", br#"{"month":"2026-09"}"#.as_slice()),
            (
                "erp_project_summary",
                br#"{"project":"00000000000000000000000000000001"}"#.as_slice(),
            ),
            ("erp_projects_list", br#"{}"#.as_slice()),
            (
                "erp_document_render",
                br#"{"document":"00000000000000000000000000000001"}"#.as_slice(),
            ),
            ("erp_revolver_past_due", br#"{"as_of":"2026-08-13"}"#.as_slice()),
            ("erp_datev_reference", br#"{"reference":"RE-1"}"#.as_slice()),
        ] {
            let error = adapter
                .call(tool, Bytes::from(body.to_vec()), &mut out)
                .unwrap_err();
            assert!(error
                .to_string()
                .contains("ERP collection role is unconfigured"));
        }
        assert!(adapter
            .call(
                "erp_invoice_draft_create",
                Bytes::from(
                    br#"{"project":"00000000000000000000000000000001","draft_date":"2026-11-28","time_entries":null,"actor":"00000000000000000000000000000002"}"#
                        .to_vec(),
                ),
                &mut out,
            )
            .unwrap_err()
            .downcast_ref::<faculties::mcp::InvalidArguments>()
            .is_some());
        for (tool, args) in [
            ("erp_revolver_past_due", br#"{"as_of":"2026-02-30"}"#.as_slice()),
            ("erp_revolver_past_due", br#"{"as_of":"2026-08-13","limit":0}"#.as_slice()),
            ("erp_revolver_past_due", br#"{"as_of":"2026-08-13","limit":201}"#.as_slice()),
            ("erp_datev_reference", br#"{"reference":""}"#.as_slice()),
            ("erp_datev_reference", br#"{"reference":"RE-1","limit":0}"#.as_slice()),
            ("erp_datev_reference", br#"{"reference":"RE-1","amount":"1"}"#.as_slice()),
        ] {
            assert!(adapter
                .call(tool, Bytes::from(args.to_vec()), &mut out)
                .unwrap_err()
                .downcast_ref::<faculties::mcp::InvalidArguments>()
                .is_some(), "{tool} {}", String::from_utf8_lossy(args));
        }
        for args in [
            br#"{"month":"2026-09","unexpected":true}"#.as_slice(),
            br#"{"month":"2026-09","month":"2026-08"}"#.as_slice(),
            b"[]",
        ] {
            assert!(adapter
                .call("erp_review", Bytes::from(args.to_vec()), &mut out)
                .unwrap_err()
                .downcast_ref::<faculties::mcp::InvalidArguments>()
                .is_some());
        }
    }

    #[test]
    fn invoice_dispatch_validates_currency_and_amount_before_storage() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("synthetic.pdf");
        std::fs::write(&original, b"%PDF-1.7\nsynthetic adapter fixture").unwrap();
        let adapter = Erp::with_storage(
            Storage::shared_local("/not/a/pile".into(), Some("/not/a/key".into()))
                .with_collections(Default::default()),
        );
        let mut discard = |_| Ok(());
        let mut out = Out::new(&mut discard);
        for (currency, total, expected) in [
            ("EUR", "10,00", "ERP collection role is unconfigured"),
            ("USD", "10,00", "ERP collection role is unconfigured"),
            (
                "GBP",
                "10,00",
                "explicit invoice currency must be EUR or USD",
            ),
            ("USD", "10.00", "amount requires decimal comma"),
            ("USD", "10,0", "invalid exact amount"),
        ] {
            let arguments = serde_json::json!({
                "path": original,
                "name": "synthetic.pdf", "date": "01/09/2026", "number": "SYN-1",
                "supplier": "Synthetic supplier", "total": total, "currency": currency,
                "actor": format!("{:X}", triblespace::prelude::genid().id),
            });
            let error = adapter
                .call(
                    "erp_invoice_add",
                    Bytes::from(serde_json::to_vec(&arguments).unwrap()),
                    &mut out,
                )
                .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{currency} {total}: {error:#}"
            );
        }
        let amex: serde_json::Value = serde_json::from_str(
            adapter
                .tools()
                .iter()
                .find(|t| t.name == "erp_amex_import")
                .unwrap()
                .input_schema,
        )
        .unwrap();
        assert_eq!(
            amex["properties"]["currency"]["enum"],
            serde_json::json!(["EUR"])
        );
    }

    #[test]
    fn invoice_source_selection_is_explicit_and_rejected_before_storage() {
        let adapter = Erp::with_storage(
            Storage::shared_local("/not/a/pile".into(), Some("/not/a/key".into()))
                .with_collections(Default::default()),
        );
        let mut discard = |_| Ok(());
        let mut out = Out::new(&mut discard);
        let file = format!("{:X}", triblespace::prelude::genid().id);
        let fragment = faculties::files::stage(
            b"<html>Synthetic adapter original</html>".as_slice(),
            "original.html",
            "text/html",
        )
        .unwrap();
        let original_file = fragment.root().unwrap();
        let content = faculties::files::content_hash_hex(
            find!(
                content: faculties::files::ContentHandle,
                pattern!(fragment.facts(), [{ original_file @ faculties::schemas::files::file::content: ?content }])
            )
            .next()
            .expect("staged test original has content"),
        );
        let base = serde_json::json!({
            "date": "01/09/2026", "number": "SYN-HTML", "supplier": "Synthetic supplier",
            "total": "10,00", "currency": "USD", "actor": file,
        });
        for (source, valid) in [
            (
                serde_json::json!({"file":file,"content":content,"media_type":"text/html"}),
                true,
            ),
            (
                serde_json::json!({"file":file,"content":format!("blake3:{content}"),"media_type":"application/pdf"}),
                true,
            ),
            (serde_json::json!({"file":file}), false),
            (
                serde_json::json!({"content":content,"media_type":"text/html"}),
                false,
            ),
            (
                serde_json::json!({"file":file,"content":content,"media_type":"text/html","name":"original.html"}),
                false,
            ),
            (
                serde_json::json!({"file":file,"content":content,"media_type":"text/html","path":null}),
                false,
            ),
            (
                serde_json::json!({"file":file,"content":"abc","media_type":"text/html"}),
                false,
            ),
            (
                serde_json::json!({"file":"abc","content":content,"media_type":"text/html"}),
                false,
            ),
            (
                serde_json::json!({"path":"/original.pdf","name":"original.pdf","file":file}),
                false,
            ),
            (serde_json::json!({}), false),
        ] {
            let mut arguments = base.clone();
            arguments
                .as_object_mut()
                .unwrap()
                .extend(source.as_object().unwrap().clone());
            let error = adapter
                .call(
                    "erp_invoice_add",
                    Bytes::from(serde_json::to_vec(&arguments).unwrap()),
                    &mut out,
                )
                .unwrap_err();
            if valid {
                assert!(
                    error
                        .to_string()
                        .contains("ERP collection role is unconfigured"),
                    "{error:#}"
                );
            } else {
                assert!(
                    error
                        .downcast_ref::<faculties::mcp::InvalidArguments>()
                        .is_some(),
                    "{error:#}"
                );
            }
        }
    }

    #[test]
    fn billing_slice2_mcp_note_lines_selective_fixed_and_vat_override() {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("erp.pile");
        let key = dir.path().join("erp.key");
        std::fs::File::create(&pile).unwrap();
        crate::access::initialize_signer(&pile, Some(&key)).unwrap();
        let handle = crate::access::initialize_collection(&pile, Some(&key)).unwrap();
        let mut routes = std::collections::BTreeMap::new();
        routes.insert(crate::bookkeeping::DEFAULT_SCOPE_ID, handle);
        let storage = Storage::shared_local(pile, Some(key)).with_collections(routes);
        let adapter = Erp::with_storage(storage);
        let actor = format!("{:X}", triblespace::prelude::genid().id);

        let call_json = |tool: &str, args: serde_json::Value| -> Result<serde_json::Value> {
            let mut captured = String::new();
            let mut sink = |part: faculties::out::Part| -> Result<()> {
                if let faculties::out::Part::Text { text } = part {
                    captured.push_str(&text);
                }
                Ok(())
            };
            let mut out = Out::new(&mut sink);
            adapter.call(tool, Bytes::from(serde_json::to_vec(&args)?), &mut out)?;
            Ok(serde_json::from_str(&captured)?)
        };

        let proj = call_json(
            "erp_project_add",
            serde_json::json!({
                "title": "Slice 2 Real-Shape Project",
                "customer_label": "Nordlicht GmbH",
                "actor": actor,
            }),
        )
        .unwrap();
        let pid = proj["project"].as_str().unwrap().to_owned();

        // Net-only quote with a descriptive Note line (qty 0, blank unit), two Fixed lines,
        // and a 0-planned-hour T&M rate-card line.
        let quote = call_json(
            "erp_quote_add",
            serde_json::json!({
                "project": pid,
                "quote_date": "2026-11-01",
                "label": "AN-SLICE2-1",
                "lines": [
                    {
                        "description": "Phase 1 — Konzeption (heading)",
                        "billing_mode": "note",
                        "quantity": "0",
                        "unit": "",
                        "unit_price_eur": "0.00",
                        "tax_rate_percent": "0"
                    },
                    {
                        "description": "Konzept & Gestaltung",
                        "billing_mode": "fixed",
                        "quantity": "1",
                        "unit": "pauschal",
                        "unit_price_eur": "1000.00",
                        "tax_rate_percent": "0"
                    },
                    {
                        "description": "Umsetzung & Rollout",
                        "billing_mode": "fixed",
                        "quantity": "2",
                        "unit": "pauschal",
                        "unit_price_eur": "500.00",
                        "tax_rate_percent": "0"
                    },
                    {
                        "description": "Optionale Zusatzstunden",
                        "billing_mode": "time_and_materials",
                        "quantity": "0",
                        "unit": "Std.",
                        "unit_price_eur": "120.00",
                        "tax_rate_percent": "0"
                    }
                ],
                "actor": actor,
            }),
        )
        .expect("quote with note line and 0-qty T&M rate-card must succeed");
        let qid = quote["quote"].as_str().unwrap().to_owned();
        assert_eq!(quote["net_eur"], "2000.00 EUR");
        assert_eq!(quote["tax_eur"], "0.00 EUR");
        let l1 = quote["lines"][1]["id"].as_str().unwrap().to_owned();
        let l2 = quote["lines"][2]["id"].as_str().unwrap().to_owned();

        // Staged Draft 1: bill ONLY fixed line 1 with explicit 19% VAT override.
        let draft1 = call_json(
            "erp_invoice_draft_create",
            serde_json::json!({
                "project": pid,
                "draft_date": "2026-11-15",
                "draft_label": "Abschlag 1",
                "quote": qid,
                "fixed_quote_lines": [l1],
                "time_entries": [],
                "tax_rate_override_percent": "19",
                "actor": actor,
            }),
        )
        .expect("selective fixed_quote_lines + tax_rate_override_percent must succeed");
        assert_eq!(draft1["lines"].as_array().unwrap().len(), 1);
        assert_eq!(draft1["net_eur"], "1000.00 EUR");
        assert_eq!(draft1["tax_eur"], "190.00 EUR");
        assert_eq!(draft1["gross_eur"], "1190.00 EUR");

        // Re-billing line 1 without superseding draft1 must be refused.
        assert!(call_json(
            "erp_invoice_draft_create",
            serde_json::json!({
                "project": pid,
                "draft_date": "2026-11-20",
                "quote": qid,
                "fixed_quote_lines": [l1],
                "time_entries": [],
                "actor": actor,
            }),
        )
        .is_err());

        // Staged Draft 2: bill ONLY fixed line 2 on the same quote (disjoint line -> allowed!).
        let draft2 = call_json(
            "erp_invoice_draft_create",
            serde_json::json!({
                "project": pid,
                "draft_date": "2026-11-25",
                "draft_label": "Schlussrechnung",
                "quote": qid,
                "fixed_quote_lines": [l2],
                "time_entries": [],
                "tax_rate_override_percent": "19",
                "actor": actor,
            }),
        )
        .expect("disjoint second fixed quote line on same quote must succeed");
        assert_eq!(draft2["lines"].as_array().unwrap().len(), 1);
        assert_eq!(draft2["net_eur"], "1000.00 EUR");
        assert_eq!(draft2["tax_eur"], "190.00 EUR");
        assert_eq!(draft2["gross_eur"], "1190.00 EUR");
    }

    #[test]
    fn billing_slice3_mcp_rollup_and_credit_note_storno_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("erp.pile");
        let key = dir.path().join("erp.key");
        std::fs::File::create(&pile).unwrap();
        crate::access::initialize_signer(&pile, Some(&key)).unwrap();
        let handle = crate::access::initialize_collection(&pile, Some(&key)).unwrap();
        let mut routes = std::collections::BTreeMap::new();
        routes.insert(crate::bookkeeping::DEFAULT_SCOPE_ID, handle);
        let storage = Storage::shared_local(pile, Some(key)).with_collections(routes);
        let adapter = Erp::with_storage(storage);
        let actor = format!("{:X}", triblespace::prelude::genid().id);

        let call_json = |tool: &str, args: serde_json::Value| -> Result<serde_json::Value> {
            let mut captured = String::new();
            let mut sink = |part: faculties::out::Part| -> Result<()> {
                if let faculties::out::Part::Text { text } = part {
                    captured.push_str(&text);
                }
                Ok(())
            };
            let mut out = Out::new(&mut sink);
            adapter.call(tool, Bytes::from(serde_json::to_vec(&args)?), &mut out)?;
            Ok(serde_json::from_str(&captured)?)
        };

        let proj = call_json(
            "erp_project_add",
            serde_json::json!({
                "title": "Slice 3 Rollup & Storno Project",
                "customer_label": "Weser Beispiel GmbH",
                "actor": actor,
            }),
        )
        .unwrap();
        let pid = proj["project"].as_str().unwrap().to_owned();

        // 3-line itemized net-only quote (mirrors Revolver proj_4E0819BE / proj_87087365)
        let quote = call_json(
            "erp_quote_add",
            serde_json::json!({
                "project": pid,
                "quote_date": "2026-11-01",
                "label": "AN-S3-1",
                "lines": [
                    {
                        "description": "Konzeption",
                        "billing_mode": "fixed",
                        "quantity": "1",
                        "unit": "pauschal",
                        "unit_price_eur": "400.00",
                        "tax_rate_percent": "0"
                    },
                    {
                        "description": "Reinzeichnung",
                        "billing_mode": "fixed",
                        "quantity": "2",
                        "unit": "Std.",
                        "unit_price_eur": "150.00",
                        "tax_rate_percent": "0"
                    },
                    {
                        "description": "Zwischensumme (Note)",
                        "billing_mode": "note",
                        "quantity": "0",
                        "unit": "",
                        "unit_price_eur": "0.00",
                        "tax_rate_percent": "0"
                    }
                ],
                "actor": actor,
            }),
        )
        .unwrap();
        let qid = quote["quote"].as_str().unwrap().to_owned();

        // 1. Roll up both fixed lines into 1 lump-sum invoice line at 19% VAT -> 700 net, 133 tax, 833 gross.
        let draft1 = call_json(
            "erp_invoice_draft_create",
            serde_json::json!({
                "project": pid,
                "draft_date": "2026-11-10",
                "draft_label": "RE-S3-1 (Draft)",
                "quote": qid,
                "include_fixed_quote_lines": true,
                "fixed_rollup": {
                    "description": "Leistungen gemäß Angebot AN-S3-1",
                    "unit": "Stück"
                },
                "time_entries": [],
                "tax_rate_override_percent": "19",
                "actor": actor,
            }),
        )
        .expect("lump-sum fixed_rollup draft must succeed");
        let d1_id = draft1["draft"].as_str().unwrap().to_owned();
        assert_eq!(draft1["lines"].as_array().unwrap().len(), 1);
        assert_eq!(draft1["lines"][0]["quantity"], "1");
        assert_eq!(draft1["lines"][0]["unit"], "Stück");
        assert_eq!(draft1["lines"][0]["source_quote_lines"].as_array().unwrap().len(), 2);
        assert_eq!(draft1["net_eur"], "700.00 EUR");
        assert_eq!(draft1["tax_eur"], "133.00 EUR");
        assert_eq!(draft1["gross_eur"], "833.00 EUR");

        // Re-billing either rolled-up quote line before Storno must still be refused!
        assert!(call_json(
            "erp_invoice_draft_create",
            serde_json::json!({
                "project": pid,
                "draft_date": "2026-11-12",
                "quote": qid,
                "include_fixed_quote_lines": true,
                "time_entries": [],
                "actor": actor,
            }),
        )
        .is_err());

        // 2. Full Storno / Credit Note draft cancelling draft1 (mirrors Revolver proj_4736FD85).
        let cn = call_json(
            "erp_credit_note_draft_create",
            serde_json::json!({
                "project": pid,
                "source_draft": d1_id,
                "credit_date": "2026-11-14",
                "credit_label": "GS-S3-1 (Draft)",
                "reason": "Rechnungsanschrift korrigieren — Vollstorno",
                "actor": actor,
            }),
        )
        .expect("full credit note draft must succeed");
        assert_eq!(cn["draft_only"], true);
        assert!(cn["official_credit_note_number"].is_null());
        assert_eq!(cn["credited_net_eur"], "700.00 EUR");
        assert_eq!(cn["credited_tax_eur"], "133.00 EUR");
        assert_eq!(cn["credited_gross_eur"], "833.00 EUR");

        // Double-crediting the same draft without superseding the credit note must be refused.
        assert!(call_json(
            "erp_credit_note_draft_create",
            serde_json::json!({
                "project": pid,
                "source_draft": d1_id,
                "credit_date": "2026-11-15",
                "reason": "Duplicate Storno attempt",
                "actor": actor,
            }),
        )
        .is_err());

        // 3. After full Storno, re-billing the same quote on Invoice Draft 2 succeeds!
        let draft2 = call_json(
            "erp_invoice_draft_create",
            serde_json::json!({
                "project": pid,
                "draft_date": "2026-11-16",
                "draft_label": "RE-S3-2 (Draft)",
                "quote": qid,
                "include_fixed_quote_lines": true,
                "fixed_rollup": {
                    "description": "Leistungen gemäß Angebot AN-S3-1 (neu)",
                    "unit": "Stück"
                },
                "time_entries": [],
                "tax_rate_override_percent": "19",
                "actor": actor,
            }),
        )
        .expect("re-billing after full Storno must succeed");
        assert_eq!(draft2["gross_eur"], "833.00 EUR");

        // 4. Summary shows both drafts, the credit note, net_after_credits_eur = 700.00 EUR, and unbilled_fixed_scope.
        let summary = call_json("erp_project_summary", serde_json::json!({ "project": pid })).unwrap();
        assert_eq!(summary["credit_notes"].as_array().unwrap().len(), 1);
        assert_eq!(summary["net_after_credits_eur"], "700.00 EUR");
        assert_eq!(summary["unbilled_fixed_net_eur"], "0.00 EUR");
        let summary_scope = summary["unbilled_fixed_scope"].as_str().unwrap_or("");
        assert!(
            summary_scope.contains("approval") && summary_scope.contains("delivery") && summary_scope.contains("Storno"),
            "erp_project_summary response must surface unbilled_fixed_scope: {summary_scope:?}"
        );

        // 5. Workspace project overview via erp_projects_list sees this project, respects only_with_unbilled, and surfaces scope.
        let overview = call_json("erp_projects_list", serde_json::json!({})).unwrap();
        assert_eq!(overview["total_projects_in_workspace"], 1);
        assert_eq!(overview["matched_projects_count"], 1);
        assert_eq!(overview["definite_projects_count"], 1);
        assert_eq!(overview["definite_net_after_credits_eur"], "700.00 EUR");
        assert_eq!(overview["definite_unbilled_fixed_net_eur"], "0.00 EUR");
        let overview_scope = overview["unbilled_fixed_scope"].as_str().unwrap_or("");
        assert!(
            overview_scope.contains("approval") && overview_scope.contains("delivery") && overview_scope.contains("Storno"),
            "erp_projects_list response must surface unbilled_fixed_scope: {overview_scope:?}"
        );
        for tool_name in ["erp_project_summary", "erp_projects_list"] {
            let desc = TOOLS
                .iter()
                .find(|t| t.name == tool_name)
                .unwrap()
                .description;
            assert!(
                desc.contains("approval") && desc.contains("delivery") && desc.contains("separate evidence"),
                "{tool_name} description must carry a7985b83 scope: {desc}"
            );
        }
        let unbilled_only = call_json(
            "erp_projects_list",
            serde_json::json!({ "only_with_unbilled": true }),
        )
        .unwrap();
        assert_eq!(unbilled_only["matched_projects_count"], 0);

        // 6. Render draft invoice and credit note through erp_document_render (Markdown default + Typst)
        let rendered_md = call_json(
            "erp_document_render",
            serde_json::json!({ "document": draft2["draft"] }),
        )
        .unwrap();
        assert_eq!(rendered_md["kind"], "invoice_draft");
        assert_eq!(rendered_md["format"], "markdown");
        assert_eq!(rendered_md["draft_only"], true);
        assert!(rendered_md["content"].as_str().unwrap().contains("833.00 EUR"));
        let rendered_typ = call_json(
            "erp_document_render",
            serde_json::json!({ "document": cn["credit_note"], "format": "typst" }),
        )
        .unwrap();
        assert_eq!(rendered_typ["kind"], "credit_note_draft");
        assert_eq!(rendered_typ["format"], "typst");
        assert!(rendered_typ["content"].as_str().unwrap().contains("833.00 EUR"));
    }
}
