//! Attributed billing-lead decisions over Revolver records.
//!
//! Billing lists surface structural leads on Revolver projects and sales
//! documents (work with no invoice, unverified past-due invoices, open offers).
//! Rather than hiding older leads by age, a person records an explicit decision
//! about each `(subject, lead_kind)` lead — always carrying who reached it,
//! optionally which colleague supplied context (`informant`), and what informed
//! it (`basis`).
//!
//! Open-world invariants:
//! - Everything starts `Unreviewed`; age or missing matches never decide a lead.
//! - Decisions are separate per `(subject, lead_kind)` — one project can hold
//!   independent decisions for different lead kinds or beside decisions on its
//!   issued invoices and offers.
//! - Anyone who knows may record a decision (no fixed decider or hardcoded role).
//! - A later decision by the same author supersedes only that author's own
//!   earlier decision(s) for that `(subject, lead_kind)`. A decision NEVER
//!   supersedes another author's decision, even if a merged record asserts a
//!   cross-author `metadata::supersedes` edge.
//! - The reader surfaces the latest decision(s) per author and explicitly flags
//!   disagreement (whether on verdict, confirmed partial EUR balance, or
//!   same-author equal-timestamp forks), never silently picking a winner.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use hifitime::Epoch;
use num_rational::Ratio;
use serde::Serialize;
use triblespace::core::collection::records::CollectionHandle;
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::inline::TryToInline;
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::core::repo::SnapshotSource;
use triblespace::macros::id_hex;
use triblespace::prelude::*;

use crate::access::{commit_as, load_node_key, open_collection_as, open_pile_strict_as};
use crate::revolver::dossier::format_eur;
use crate::revolver::{read_text, IntervalValue, TextHandle};

/// Entity kind tag for an attributed billing-lead decision observation.
/// Minted via `trible genid` on 2026-12-08.
pub const KIND_BILLING_DECISION: Id = id_hex!("8118FCE7BB39DC2A82EA53F5C6F85117");

/// Lead kinds (minted via `trible genid` on 2026-12-08).
pub const LEAD_WORK: Id = id_hex!("102C6175361DD15ED0216CF88A03E0F7");
pub const LEAD_INVOICE: Id = id_hex!("79A099B4D83A5362222A3B1753DE90FB");
pub const LEAD_OFFER: Id = id_hex!("ED57C5F430BB131B6E196DFA64E6331C");

/// Verdicts per lead kind (minted via `trible genid` on 2026-12-08).
pub const VERDICT_STILL_TO_INVOICE: Id = id_hex!("42EBCECECBAC35A2C818F30118F4A920");
pub const VERDICT_INTENTIONALLY_UNBILLED: Id = id_hex!("BE3775661EA1841E2B89C855A483C1C7");
pub const VERDICT_BALANCE_CONFIRMED_OUTSTANDING: Id = id_hex!("D5C7A8767E3032CFFCC1579B8D1A04AF");
pub const VERDICT_PAID_ELSEWHERE: Id = id_hex!("85B1702F8911976450C0454D0C1F8232");
pub const VERDICT_STILL_OPEN: Id = id_hex!("31BA52335511ABB3C2AE8C052040847D");
pub const VERDICT_DROPPED: Id = id_hex!("486501669A683C5118CD0A9C1D5E2AF7");

/// Attributes for billing-lead decision observations (all anchors minted via
/// `trible genid` on 2026-12-08; zero `ShortString`).
pub mod attrs {
    use triblespace::core::inline::encodings::money::Euro;
    use triblespace::prelude::*;

    attributes! {
        /// Revolver record anchor (`KIND_PROJECT` or `KIND_SALES_DOCUMENT`) this decision is about.
        "E4797946D6D363EC0C7273CE0BFDBF62" as pub subject: inlineencodings::GenId;
        /// Lead kind (`LEAD_WORK`, `LEAD_INVOICE`, or `LEAD_OFFER`).
        "44438BFA7538AAD28CF2A6D1BB61805D" as pub lead_kind: inlineencodings::GenId;
        /// Recorded verdict constant matching `lead_kind`.
        "323C6EBDD47705392B16065067B0818D" as pub verdict: inlineencodings::GenId;
        /// Optional confirmed outstanding EUR balance (strictly positive; only for
        /// `VERDICT_BALANCE_CONFIRMED_OUTSTANDING`, including partial balances).
        "3C2CFECF07D360BD29AD3ED93FBB98D5" as pub confirmed_outstanding: inlineencodings::Currency<Euro>;
        /// Person or zooid who reached/recorded this decision (trimmed non-empty label).
        "29003FDA962D0E55D9EDE338B5307AD5" as pub author: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Optional Relations persona entity ID for the author when explicitly known.
        "E405271B05A0C61B224868F30FB794B7" as pub author_id: inlineencodings::GenId;
        /// Optional colleague who supplied context, kept distinct from the recorder.
        "A20A6FFE65ED226164CD8E159B6AF652" as pub informant: inlineencodings::Handle<blobencodings::UTF8String>;
        /// What informed the decision (e.g. "asked Anna on Teams", "checked DATEV").
        "244C9B7BBB6C16EBB5F7CBD14BF6EBC9" as pub basis: inlineencodings::Handle<blobencodings::UTF8String>;
    }
}

/// Which kind of billing lead a decision classifies.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeadKind {
    Work,
    Invoice,
    Offer,
}

impl LeadKind {
    pub fn id(self) -> Id {
        match self {
            Self::Work => LEAD_WORK,
            Self::Invoice => LEAD_INVOICE,
            Self::Offer => LEAD_OFFER,
        }
    }

    pub fn from_id(id: Id) -> Option<Self> {
        if id == LEAD_WORK {
            Some(Self::Work)
        } else if id == LEAD_INVOICE {
            Some(Self::Invoice)
        } else if id == LEAD_OFFER {
            Some(Self::Offer)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Invoice => "invoice",
            Self::Offer => "offer",
        }
    }
}

pub fn parse_lead_kind(text: &str) -> Result<LeadKind> {
    match text.trim().to_ascii_lowercase().as_str() {
        "work" => Ok(LeadKind::Work),
        "invoice" => Ok(LeadKind::Invoice),
        "offer" => Ok(LeadKind::Offer),
        other => bail!("unknown lead kind {other:?}; expected one of: work, invoice, offer"),
    }
}

/// Explicit verdict recorded for a billing lead.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    StillToInvoice,
    IntentionallyUnbilled,
    BalanceConfirmedOutstanding,
    PaidElsewhere,
    StillOpen,
    Dropped,
}

impl Verdict {
    pub fn id(self) -> Id {
        match self {
            Self::StillToInvoice => VERDICT_STILL_TO_INVOICE,
            Self::IntentionallyUnbilled => VERDICT_INTENTIONALLY_UNBILLED,
            Self::BalanceConfirmedOutstanding => VERDICT_BALANCE_CONFIRMED_OUTSTANDING,
            Self::PaidElsewhere => VERDICT_PAID_ELSEWHERE,
            Self::StillOpen => VERDICT_STILL_OPEN,
            Self::Dropped => VERDICT_DROPPED,
        }
    }

    pub fn from_id(id: Id) -> Option<Self> {
        if id == VERDICT_STILL_TO_INVOICE {
            Some(Self::StillToInvoice)
        } else if id == VERDICT_INTENTIONALLY_UNBILLED {
            Some(Self::IntentionallyUnbilled)
        } else if id == VERDICT_BALANCE_CONFIRMED_OUTSTANDING {
            Some(Self::BalanceConfirmedOutstanding)
        } else if id == VERDICT_PAID_ELSEWHERE {
            Some(Self::PaidElsewhere)
        } else if id == VERDICT_STILL_OPEN {
            Some(Self::StillOpen)
        } else if id == VERDICT_DROPPED {
            Some(Self::Dropped)
        } else {
            None
        }
    }

    pub fn lead_kind(self) -> LeadKind {
        match self {
            Self::StillToInvoice | Self::IntentionallyUnbilled => LeadKind::Work,
            Self::BalanceConfirmedOutstanding | Self::PaidElsewhere => LeadKind::Invoice,
            Self::StillOpen | Self::Dropped => LeadKind::Offer,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StillToInvoice => "still-to-invoice",
            Self::IntentionallyUnbilled => "intentionally-unbilled",
            Self::BalanceConfirmedOutstanding => "balance-confirmed-outstanding",
            Self::PaidElsewhere => "paid-elsewhere",
            Self::StillOpen => "still-open",
            Self::Dropped => "dropped",
        }
    }
}

pub fn parse_verdict(text: &str) -> Result<Verdict> {
    match text.trim().to_ascii_lowercase().as_str() {
        "still-to-invoice" => Ok(Verdict::StillToInvoice),
        "intentionally-unbilled" => Ok(Verdict::IntentionallyUnbilled),
        "balance-confirmed-outstanding" => Ok(Verdict::BalanceConfirmedOutstanding),
        "paid-elsewhere" => Ok(Verdict::PaidElsewhere),
        "still-open" => Ok(Verdict::StillOpen),
        "dropped" => Ok(Verdict::Dropped),
        other => bail!(
            "unknown verdict {other:?}; expected one of: \
             still-to-invoice, intentionally-unbilled, balance-confirmed-outstanding, \
             paid-elsewhere, still-open, dropped"
        ),
    }
}

pub fn parse_eur_amount(text: &str) -> Result<Amount<Euro>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("EUR amount must not be empty");
    }
    let normalized = if trimmed.chars().any(char::is_whitespace)
        || !trimmed.ends_with(|c: char| c.is_ascii_digit())
    {
        trimmed.to_owned()
    } else {
        format!("{trimmed} EUR")
    };
    normalized
        .parse::<Amount<Euro>>()
        .map_err(|error| anyhow!("invalid EUR amount {trimmed:?}: {error}"))
}

/// Input for recording one billing-lead decision observation.
#[derive(Clone, Debug)]
pub struct DecisionRequest {
    pub subject: Id,
    pub kind: LeadKind,
    pub verdict: Verdict,
    /// Optional confirmed outstanding EUR balance (strictly positive; valid only
    /// for `Verdict::BalanceConfirmedOutstanding`).
    pub confirmed_outstanding: Option<Amount<Euro>>,
    /// Person or zooid recording/reaching the decision (required, non-empty).
    pub author: String,
    /// Optional Relations persona ID for the author.
    pub author_id: Option<Id>,
    /// Optional colleague who supplied context, distinct from `author`.
    pub informant: Option<String>,
    /// What informed the decision (required, non-empty).
    pub basis: String,
    /// Explicit timestamp; `None` stamps the current system instant.
    pub decided_at: Option<IntervalValue>,
}

/// Receipt returned after recording a billing-lead decision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DecisionReceipt {
    pub decision_id: String,
    pub subject: String,
    pub kind: LeadKind,
    pub verdict: Verdict,
    pub confirmed_outstanding_eur: Option<String>,
    pub author: String,
    pub informant: Option<String>,
    pub basis: String,
    pub superseded_same_author: Vec<String>,
    pub already_recorded: bool,
}

/// One materialized current decision observation for a lead.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LeadDecision {
    pub decision_id: String,
    pub subject: String,
    pub kind: LeadKind,
    pub verdict: Verdict,
    pub confirmed_outstanding_eur: Option<String>,
    #[serde(skip)]
    pub confirmed_outstanding_ratio: Option<Ratio<i128>>,
    pub author: String,
    pub author_id: Option<String>,
    pub informants: Vec<String>,
    pub bases: Vec<String>,
    pub decided_at: Option<String>,
    #[serde(skip)]
    pub decided_at_raw: Option<[u8; 32]>,
}

/// Aggregate review state for one `(subject, kind)` billing lead.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeadStatus {
    Unreviewed,
    Agreed,
    Disagreement,
}

/// Current review state for one `(subject, kind)` billing lead.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LeadReview {
    pub subject: String,
    pub kind: LeadKind,
    pub status: LeadStatus,
    /// Agreed verdict whenever every live decision agrees on the same verdict
    /// (even when confirmed outstanding EUR amounts differ or one is unspecified).
    pub agreed_verdict: Option<Verdict>,
    /// Agreed confirmed outstanding EUR balance when `status == LeadStatus::Agreed`
    /// and every current decision recorded the same amount.
    pub agreed_confirmed_outstanding_eur: Option<String>,
    /// Explicit explanation of what disagrees when `status == LeadStatus::Disagreement`.
    pub disagreement_reason: Option<String>,
    /// Latest decision(s) per author, deterministic order by `(author, decision_id)`.
    pub latest_by_author: Vec<LeadDecision>,
}

/// Complete read-only projection of billing-lead decisions in an ERP collection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DecisionsReport {
    pub leads: Vec<LeadReview>,
    pub conflicts: usize,
    pub diagnostics: Vec<String>,
}

impl DecisionsReport {
    /// Look up the current review state for `(subject, kind)`.
    /// Leads with no valid decisions always report `LeadStatus::Unreviewed`.
    pub fn review_for(&self, subject: Id, kind: LeadKind) -> LeadReview {
        let hex = format!("{subject:X}");
        self.leads
            .iter()
            .find(|lead| lead.subject == hex && lead.kind == kind)
            .cloned()
            .unwrap_or(LeadReview {
                subject: hex,
                kind,
                status: LeadStatus::Unreviewed,
                agreed_verdict: None,
                agreed_confirmed_outstanding_eur: None,
                disagreement_reason: None,
                latest_by_author: Vec::new(),
            })
    }
}

fn format_utc_stamp(epoch: Epoch) -> String {
    let (y, mo, d, h, mi, s, _) = epoch.to_gregorian_utc();
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}Z")
}

fn now_stamp() -> Result<IntervalValue> {
    let now = Epoch::now().map_err(|error| anyhow!("read the system clock: {error}"))?;
    (now, now)
        .try_to_inline()
        .map_err(|error| anyhow!("current instant is not representable: {error:?}"))
}

fn with_close_error(error: anyhow::Error, close: Result<()>) -> anyhow::Error {
    match close {
        Ok(()) => error,
        Err(close) => error.context(format!("cleanup also failed: {close:#}")),
    }
}

struct ValidatedRequest<'a> {
    subject: Id,
    kind: LeadKind,
    verdict: Verdict,
    confirmed_outstanding: Option<Amount<Euro>>,
    author: &'a str,
    author_id: Option<Id>,
    informant: Option<&'a str>,
    basis: &'a str,
}

fn validate_request(request: &DecisionRequest) -> Result<ValidatedRequest<'_>> {
    let author = request.author.trim();
    if author.is_empty() {
        bail!("decision author must not be empty");
    }
    let basis = request.basis.trim();
    if basis.is_empty() {
        bail!("decision basis must not be empty");
    }
    let informant = match &request.informant {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("decision informant must not be blank");
            }
            Some(trimmed)
        }
    };
    if request.verdict.lead_kind() != request.kind {
        bail!(
            "verdict {} does not match lead kind {}",
            request.verdict.as_str(),
            request.kind.as_str()
        );
    }
    if let Some(amount) = request.confirmed_outstanding {
        if request.verdict != Verdict::BalanceConfirmedOutstanding {
            bail!("confirmed outstanding amount is only valid with balance-confirmed-outstanding");
        }
        if amount.ratio() <= Ratio::from_integer(0) {
            bail!("confirmed outstanding amount must be strictly positive");
        }
    }
    Ok(ValidatedRequest {
        subject: request.subject,
        kind: request.kind,
        verdict: request.verdict,
        confirmed_outstanding: request.confirmed_outstanding,
        author,
        author_id: request.author_id,
        informant,
        basis,
    })
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum AuthorKey {
    Id(Id),
    Label(String),
}

fn author_key(author_id: Option<Id>, author: &str) -> AuthorKey {
    match author_id {
        Some(id) => AuthorKey::Id(id),
        None => AuthorKey::Label(author.to_owned()),
    }
}

/// Record one attributed billing-lead decision in the ERP collection.
pub fn decide(
    pile_path: &Path,
    key_path: Option<&Path>,
    handle: CollectionHandle,
    request: &DecisionRequest,
) -> Result<DecisionReceipt> {
    let valid = validate_request(request)?;
    let decided_at = match request.decided_at {
        Some(stamp) => stamp,
        None => now_stamp()?,
    };
    let node_key = load_node_key(pile_path, key_path)?;
    let mut pile = open_pile_strict_as(pile_path, node_key.id().host())?;
    let outcome = (|| -> Result<DecisionReceipt> {
        let reader = pile.snapshot().context("freeze ERP pile observation")?;
        let collection = open_collection_as(&reader, handle, &node_key.id(), true)?;
        let current: TribleSet = reader
            .collection(collection)?
            .view()
            .context("materialize ERP collection")?;

        let target_author_key = author_key(valid.author_id, valid.author);
        let requested_ratio = valid.confirmed_outstanding.map(|a| a.ratio());
        let expected_informants: Vec<String> =
            valid.informant.map(str::to_owned).into_iter().collect();

        // Check ALL existing decisions by the same author on `(subject, kind)` — not
        // only current heads — so replaying an exact historical decision after a later
        // correction is idempotent and never supersedes the newer decision. Matching
        // bases/informants by containment also preserves open-world annotations added
        // to an already-recorded decision on replay.
        let decision_ids: Vec<Id> = find!(
            (d: Id),
            pattern!(&current, [{ ?d @ metadata::tag: &KIND_BILLING_DECISION }])
        )
        .map(|(d,)| d)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

        let mut same_author_all: Vec<ParsedDecision> = Vec::new();
        let mut same_author_malformed: Vec<MalformedLeadRef> = Vec::new();
        for id in decision_ids {
            match parse_decision(&current, &reader, id) {
                Ok(parsed) => {
                    if parsed.subject == valid.subject
                        && parsed.kind == valid.kind
                        && author_key(parsed.author_id, &parsed.author) == target_author_key
                    {
                        if parsed.verdict == valid.verdict
                            && parsed.confirmed_outstanding_ratio == requested_ratio
                            && parsed.author == valid.author
                            && parsed.author_id == valid.author_id
                            && expected_informants
                                .iter()
                                .all(|inf| parsed.informants.contains(inf))
                            && parsed.bases.iter().any(|b| b == valid.basis)
                            && parsed.decided_at_raw == Some(decided_at.raw)
                        {
                            return Ok(DecisionReceipt {
                                decision_id: format!("{:X}", parsed.id),
                                subject: format!("{:X}", valid.subject),
                                kind: valid.kind,
                                verdict: valid.verdict,
                                confirmed_outstanding_eur: valid
                                    .confirmed_outstanding
                                    .map(|a| format_eur(a.ratio())),
                                author: valid.author.to_owned(),
                                informant: valid.informant.map(str::to_owned),
                                basis: valid.basis.to_owned(),
                                superseded_same_author: Vec::new(),
                                already_recorded: true,
                            });
                        }
                        same_author_all.push(parsed);
                    }
                }
                Err(malformed) => {
                    if malformed.touched_leads.contains(&(valid.subject, valid.kind))
                        && malformed.author_key.as_ref() == Some(&target_author_key)
                    {
                        same_author_malformed.push(MalformedLeadRef {
                            id: malformed.id,
                            author_key: malformed.author_key,
                            max_stamp_raw: malformed.max_stamp_raw,
                        });
                    }
                }
            }
        }

        // Compute this author's current live heads, and only supersede heads whose
        // timestamp is not strictly newer than `decided_at` so an earlier backfill
        // never reverses a newer decision. Also supersede any unsuperseded older
        // malformed same-author record so ordinary `decide` can recover cleanly.
        let same_author_live = live_decisions_for_author(&same_author_all, None);
        let mut previous_ids: Vec<Id> = same_author_live
            .into_iter()
            .filter(|head| {
                head.decided_at_raw
                    .is_none_or(|existing_raw| existing_raw <= decided_at.raw)
            })
            .map(|head| head.id)
            .collect();
        for m in &same_author_malformed {
            let already_superseded = malformed_is_superseded(m, &same_author_all);
            if !already_superseded
                && m.max_stamp_raw
                    .is_none_or(|m_max| m_max < decided_at.raw)
            {
                previous_ids.push(m.id);
            }
        }
        previous_ids.sort_unstable();
        previous_ids.dedup();

        let mut fragment = Fragment::empty();
        let author_blob: TextHandle = fragment.put(valid.author.to_owned());
        let basis_blob: TextHandle = fragment.put(valid.basis.to_owned());
        let informant_blob: Option<TextHandle> =
            valid.informant.map(|text| fragment.put(text.to_owned()));
        let amount_inline = valid
            .confirmed_outstanding
            .map(|amount| amount.try_to_inline())
            .transpose()
            .map_err(|error| anyhow!("encode confirmed EUR amount: {error:?}"))?;

        let decision = entity! {
            metadata::tag: &KIND_BILLING_DECISION,
            attrs::subject: valid.subject,
            attrs::lead_kind: valid.kind.id(),
            attrs::verdict: valid.verdict.id(),
            attrs::confirmed_outstanding?: amount_inline,
            attrs::author: author_blob,
            attrs::author_id?: valid.author_id,
            attrs::informant?: informant_blob,
            attrs::basis: basis_blob,
            metadata::created_at: decided_at,
            metadata::supersedes*: previous_ids.clone(),
        };
        let decision_id = decision
            .root()
            .expect("billing decision entity has one intrinsic root");
        fragment += decision;

        drop(reader);
        commit_as(&mut pile, collection, &node_key, fragment)
            .context("publish billing-lead decision")?;

        Ok(DecisionReceipt {
            decision_id: format!("{decision_id:X}"),
            subject: format!("{:X}", valid.subject),
            kind: valid.kind,
            verdict: valid.verdict,
            confirmed_outstanding_eur: valid.confirmed_outstanding.map(|a| format_eur(a.ratio())),
            author: valid.author.to_owned(),
            informant: valid.informant.map(str::to_owned),
            basis: valid.basis.to_owned(),
            superseded_same_author: previous_ids.into_iter().map(|id| format!("{id:X}")).collect(),
            already_recorded: false,
        })
    })();
    let closed = pile.close().context("close ERP pile");
    match (outcome, closed) {
        (Ok(receipt), Ok(())) => Ok(receipt),
        (Ok(_), Err(close)) => Err(close),
        (Err(error), closed) => Err(with_close_error(error, closed)),
    }
}

struct ParsedDecision {
    id: Id,
    subject: Id,
    kind: LeadKind,
    verdict: Verdict,
    confirmed_outstanding_ratio: Option<Ratio<i128>>,
    author: String,
    author_id: Option<Id>,
    informants: Vec<String>,
    bases: Vec<String>,
    decided_at: Option<String>,
    decided_at_raw: Option<[u8; 32]>,
    supersedes: Vec<Id>,
}

struct MalformedDecision {
    id: Id,
    message: String,
    touched_leads: Vec<(Id, LeadKind)>,
    author_key: Option<AuthorKey>,
    max_stamp_raw: Option<[u8; 32]>,
}

#[derive(Clone, Debug)]
struct MalformedLeadRef {
    id: Id,
    author_key: Option<AuthorKey>,
    max_stamp_raw: Option<[u8; 32]>,
}

fn malformed_is_superseded(m: &MalformedLeadRef, valid_same_author: &[ParsedDecision]) -> bool {
    valid_same_author.iter().any(|b| {
        b.supersedes.contains(&m.id)
            && match (b.decided_at_raw, m.max_stamp_raw) {
                (Some(b_ts), Some(m_max)) => b_ts > m_max,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => true,
            }
    })
}

fn can_reach(adj: &HashMap<Id, Vec<Id>>, start: Id, goal: Id) -> bool {
    let mut stack = vec![start];
    let mut visited = HashSet::new();
    while let Some(node) = stack.pop() {
        if node == goal {
            return true;
        }
        if visited.insert(node) {
            if let Some(nexts) = adj.get(&node) {
                stack.extend(nexts.iter().copied());
            }
        }
    }
    false
}

fn live_decisions_for_author<'a>(
    entries: &'a [ParsedDecision],
    mut diagnostics: Option<&mut Vec<String>>,
) -> Vec<&'a ParsedDecision> {
    let by_id: HashMap<Id, &ParsedDecision> = entries.iter().map(|d| (d.id, d)).collect();
    // Strictly same-author, non-backward, acyclic supersession only:
    // - cross-author supersedes edges are ignored so no author can overwrite another;
    // - backward-in-time supersedes edges (an older record pointing at a strictly newer
    //   timestamped record by the same author) are ignored so a merged older record can
    //   never hide a newer correction;
    // - cyclic edges (where `target` can reach `entry`) never suppress cycle members, so
    //   a disconnected equal-time cycle beside an earlier decision never lets the earlier
    //   decision silently win.
    let mut adj: HashMap<Id, Vec<Id>> = HashMap::new();
    for entry in entries {
        for &old in &entry.supersedes {
            if old == entry.id {
                continue;
            }
            let Some(&target) = by_id.get(&old) else {
                continue;
            };
            let is_backward = match (entry.decided_at_raw, target.decided_at_raw) {
                (Some(entry_ts), Some(target_ts)) => entry_ts < target_ts,
                _ => false,
            };
            if is_backward {
                if let Some(diags) = diagnostics.as_deref_mut() {
                    diags.push(format!(
                        "lead {:X} [{}] decision {:X} ignores backward supersedes edge to newer decision {:X}",
                        entry.subject,
                        entry.kind.as_str(),
                        entry.id,
                        target.id
                    ));
                }
            } else {
                adj.entry(entry.id).or_default().push(old);
            }
        }
    }
    let mut superseded: HashSet<Id> = HashSet::new();
    let mut cyclic_nodes: BTreeSet<Id> = BTreeSet::new();
    for (&entry_id, targets) in &adj {
        for &target_id in targets {
            if can_reach(&adj, target_id, entry_id) {
                cyclic_nodes.insert(entry_id);
                cyclic_nodes.insert(target_id);
            } else {
                superseded.insert(target_id);
            }
        }
    }
    if !cyclic_nodes.is_empty() {
        if let Some(diags) = diagnostics.as_deref_mut() {
            if let Some(sample) = entries.first() {
                diags.push(format!(
                    "lead {:X} [{}] author {:?}: cyclic supersedes chain across {} decision(s); retaining cyclic nodes",
                    sample.subject,
                    sample.kind.as_str(),
                    sample.author,
                    cyclic_nodes.len()
                ));
            }
        }
    }
    let mut live: Vec<&ParsedDecision> = entries
        .iter()
        .filter(|d| !superseded.contains(&d.id))
        .collect();
    // Among remaining non-superseded decisions by the same author, keep
    // the newest timestamp(s) (preserving concurrent equal-time forks).
    if let Some(newest) = live.iter().filter_map(|d| d.decided_at_raw).max() {
        live.retain(|d| d.decided_at_raw == Some(newest));
    }
    live.sort_by_key(|d| d.id);
    live
}

fn read_text_values(
    space: &TribleSet,
    reader: &impl BlobStoreGet,
    entity: Id,
    attr: &Attribute<inlineencodings::Handle<blobencodings::UTF8String>>,
    label: &str,
    errors: &mut Vec<String>,
) -> (Vec<String>, usize) {
    let mut values = BTreeSet::new();
    let mut handles = BTreeSet::new();
    for (handle,) in find!((h: TextHandle), pattern!(space, [{ entity @ attr: ?h }])) {
        handles.insert(handle.raw);
        match read_text(reader, handle) {
            Ok(text) => {
                let trimmed = text.trim().to_owned();
                if trimmed.is_empty() {
                    errors.push(format!("{label} is blank"));
                } else {
                    values.insert(trimmed);
                }
            }
            Err(error) => {
                errors.push(format!("{label} text blob unavailable: {error:#}"));
            }
        }
    }
    (values.into_iter().collect(), handles.len())
}

fn parse_decision(
    space: &TribleSet,
    reader: &impl BlobStoreGet,
    id: Id,
) -> std::result::Result<ParsedDecision, MalformedDecision> {
    let mut problems = Vec::new();

    let subjects: Vec<Id> = find!((s: Id), pattern!(space, [{ id @ attrs::subject: ?s }]))
        .map(|(s,)| s)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let kind_ids: Vec<Id> = find!((k: Id), pattern!(space, [{ id @ attrs::lead_kind: ?k }]))
        .map(|(k,)| k)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let verdict_ids: Vec<Id> = find!((v: Id), pattern!(space, [{ id @ attrs::verdict: ?v }]))
        .map(|(v,)| v)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let (authors, author_handle_count) =
        read_text_values(space, reader, id, &attrs::author, "author", &mut problems);
    let (bases, _) = read_text_values(space, reader, id, &attrs::basis, "basis", &mut problems);
    let (informants, _) = read_text_values(
        space,
        reader,
        id,
        &attrs::informant,
        "informant",
        &mut problems,
    );

    let author_ids: Vec<Id> = find!((a: Id), pattern!(space, [{ id @ attrs::author_id: ?a }]))
        .map(|(a,)| a)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let amounts: Vec<Ratio<i128>> = find!(
        (a: Amount<Euro>),
        pattern!(space, [{ id @ attrs::confirmed_outstanding: ?a }])
    )
    .map(|(a,)| a.ratio())
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();

    let stamps: Vec<[u8; 32]> = find!(
        (t: IntervalValue),
        pattern!(space, [{ id @ metadata::created_at: ?t }])
    )
    .map(|(t,)| t.raw)
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();

    let supersedes: Vec<Id> = find!(
        (old: Id),
        pattern!(space, [{ id @ metadata::supersedes: ?old }])
    )
    .map(|(old,)| old)
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();

    if subjects.len() != 1 {
        problems.push(format!("expected 1 subject, found {}", subjects.len()));
    }
    let kind = if kind_ids.len() == 1 {
        match LeadKind::from_id(kind_ids[0]) {
            Some(k) => Some(k),
            None => {
                problems.push(format!("unknown lead_kind {:X}", kind_ids[0]));
                None
            }
        }
    } else {
        problems.push(format!("expected 1 lead_kind, found {}", kind_ids.len()));
        None
    };
    let verdict = if verdict_ids.len() == 1 {
        match Verdict::from_id(verdict_ids[0]) {
            Some(v) => Some(v),
            None => {
                problems.push(format!("unknown verdict {:X}", verdict_ids[0]));
                None
            }
        }
    } else {
        problems.push(format!("expected 1 verdict, found {}", verdict_ids.len()));
        None
    };
    if let (Some(k), Some(v)) = (kind, verdict) {
        if v.lead_kind() != k {
            problems.push(format!(
                "verdict {} does not match lead kind {}",
                v.as_str(),
                k.as_str()
            ));
        }
    }
    if authors.len() != 1 {
        problems.push(format!("expected 1 author, found {}", authors.len()));
    }
    if bases.is_empty() {
        problems.push("expected at least 1 basis, found 0".to_owned());
    }
    if author_ids.len() > 1 {
        problems.push(format!("expected at most 1 author_id, found {}", author_ids.len()));
    }
    if amounts.len() > 1 {
        problems.push(format!(
            "expected at most 1 confirmed_outstanding amount, found {}",
            amounts.len()
        ));
    } else if let Some(&amt) = amounts.first() {
        if verdict != Some(Verdict::BalanceConfirmedOutstanding) {
            problems.push("confirmed_outstanding present on non-outstanding verdict".to_owned());
        }
        if amt <= Ratio::from_integer(0) {
            problems.push("confirmed_outstanding is non-positive".to_owned());
        }
    }
    if stamps.len() > 1 {
        problems.push(format!("expected at most 1 created_at, found {}", stamps.len()));
    }

    if !problems.is_empty() {
        let mut touched_leads = Vec::new();
        for &s in &subjects {
            for &kid in &kind_ids {
                if let Some(k) = LeadKind::from_id(kid) {
                    touched_leads.push((s, k));
                }
            }
        }
        let author_key = if author_ids.len() == 1 {
            Some(AuthorKey::Id(author_ids[0]))
        } else if author_ids.is_empty() && author_handle_count == 1 && authors.len() == 1 {
            Some(AuthorKey::Label(authors[0].clone()))
        } else {
            None
        };
        let max_stamp_raw = stamps.iter().copied().max();
        return Err(MalformedDecision {
            id,
            message: format!("decision {id:X}: {}", problems.join("; ")),
            touched_leads,
            author_key,
            max_stamp_raw,
        });
    }

    let (decided_at, decided_at_raw) = match stamps.first() {
        Some(&raw) => {
            let formatted: Option<String> = find!(
                (pair: (Epoch, Epoch)),
                pattern!(space, [{ id @ metadata::created_at: ?pair }])
            )
            .next()
            .map(|((start, _),)| format_utc_stamp(start));
            (formatted, Some(raw))
        }
        None => (None, None),
    };

    Ok(ParsedDecision {
        id,
        subject: subjects[0],
        kind: kind.unwrap(),
        verdict: verdict.unwrap(),
        confirmed_outstanding_ratio: amounts.first().copied(),
        author: authors[0].clone(),
        author_id: author_ids.first().copied(),
        informants,
        bases,
        decided_at,
        decided_at_raw,
        supersedes,
    })
}

/// Read all billing-lead decisions from a materialized ERP `TribleSet`.
pub fn decisions_for_space(space: &TribleSet, reader: &impl BlobStoreGet) -> DecisionsReport {
    let mut diagnostics = Vec::new();
    let decision_ids: Vec<Id> = find!(
        (d: Id),
        pattern!(space, [{ ?d @ metadata::tag: &KIND_BILLING_DECISION }])
    )
    .map(|(d,)| d)
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();

    // Group valid decisions by `(subject, kind)` -> `AuthorKey` -> `Vec<ParsedDecision>`.
    let mut by_lead: BTreeMap<(Id, LeadKind), BTreeMap<AuthorKey, Vec<ParsedDecision>>> =
        BTreeMap::new();
    let mut malformed_by_lead: BTreeMap<(Id, LeadKind), Vec<MalformedLeadRef>> = BTreeMap::new();
    for id in decision_ids {
        match parse_decision(space, reader, id) {
            Ok(parsed) => {
                let key = author_key(parsed.author_id, &parsed.author);
                by_lead
                    .entry((parsed.subject, parsed.kind))
                    .or_default()
                    .entry(key)
                    .or_default()
                    .push(parsed);
            }
            Err(malformed) => {
                diagnostics.push(malformed.message);
                let mref = MalformedLeadRef {
                    id: malformed.id,
                    author_key: malformed.author_key,
                    max_stamp_raw: malformed.max_stamp_raw,
                };
                for lead_key in malformed.touched_leads {
                    let list = malformed_by_lead.entry(lead_key).or_default();
                    if !list.iter().any(|existing| existing.id == mref.id) {
                        list.push(mref.clone());
                    }
                }
            }
        }
    }

    let mut all_leads: BTreeSet<(Id, LeadKind)> = by_lead.keys().copied().collect();
    all_leads.extend(malformed_by_lead.keys().copied());

    let mut leads = Vec::new();
    let mut conflicts = 0usize;

    for (subject, kind) in all_leads {
        let mut latest_by_author: Vec<LeadDecision> = Vec::new();
        let author_map = by_lead.get(&(subject, kind));
        if let Some(by_author) = author_map {
            for entries in by_author.values() {
                let live = live_decisions_for_author(entries, Some(&mut diagnostics));
                for d in live {
                    latest_by_author.push(LeadDecision {
                        decision_id: format!("{:X}", d.id),
                        subject: format!("{:X}", d.subject),
                        kind: d.kind,
                        verdict: d.verdict,
                        confirmed_outstanding_eur: d.confirmed_outstanding_ratio.map(format_eur),
                        confirmed_outstanding_ratio: d.confirmed_outstanding_ratio,
                        author: d.author.clone(),
                        author_id: d.author_id.map(|id| format!("{id:X}")),
                        informants: d.informants.clone(),
                        bases: d.bases.clone(),
                        decided_at: d.decided_at.clone(),
                        decided_at_raw: d.decided_at_raw,
                    });
                }
            }
        }
        latest_by_author.sort_by(|a, b| {
            a.author
                .cmp(&b.author)
                .then(a.author_id.cmp(&b.author_id))
                .then(a.decision_id.cmp(&b.decision_id))
        });

        // A malformed record blocks Agreed unless a valid, non-backward same-author
        // successor explicitly supersedes it (historical superseded corruption remains
        // visible in diagnostics without clearing a valid newer decision).
        let active_malformed_count = malformed_by_lead
            .get(&(subject, kind))
            .map_or(0, |records| {
                records
                    .iter()
                    .filter(|m| {
                        let superseded_by_valid_same_author = m.author_key.as_ref().is_some_and(
                            |m_key| {
                                author_map
                                    .and_then(|map| map.get(m_key))
                                    .is_some_and(|entries| malformed_is_superseded(m, entries))
                            },
                        );
                        !superseded_by_valid_same_author
                    })
                    .count()
            });
        let (status, agreed_verdict, agreed_confirmed_outstanding_eur, disagreement_reason) =
            if active_malformed_count > 0 {
                conflicts += 1;
                (
                    LeadStatus::Disagreement,
                    None,
                    None,
                    Some(format!(
                        "malformed decision observation(s) present on this lead ({active_malformed_count} record(s); see diagnostics)"
                    )),
                )
            } else {
                let verdicts: BTreeSet<Verdict> =
                    latest_by_author.iter().map(|d| d.verdict).collect();
                let amounts: BTreeSet<Option<Ratio<i128>>> = latest_by_author
                    .iter()
                    .map(|d| d.confirmed_outstanding_ratio)
                    .collect();
                if verdicts.len() == 1 && amounts.len() == 1 {
                    let v = *verdicts.iter().next().unwrap();
                    let amt = *amounts.iter().next().unwrap();
                    (LeadStatus::Agreed, Some(v), amt.map(format_eur), None)
                } else if verdicts.len() == 1 {
                    let v = *verdicts.iter().next().unwrap();
                    conflicts += 1;
                    let reason = if amounts.contains(&None) {
                        format!(
                            "verdict agrees ({}), but confirmed outstanding amount is specified in some decisions and unspecified in others",
                            v.as_str()
                        )
                    } else {
                        format!(
                            "verdict agrees ({}), but confirmed outstanding amounts differ",
                            v.as_str()
                        )
                    };
                    (LeadStatus::Disagreement, Some(v), None, Some(reason))
                } else {
                    conflicts += 1;
                    (
                        LeadStatus::Disagreement,
                        None,
                        None,
                        Some("verdicts differ".to_owned()),
                    )
                }
            };

        leads.push(LeadReview {
            subject: format!("{subject:X}"),
            kind,
            status,
            agreed_verdict,
            agreed_confirmed_outstanding_eur,
            disagreement_reason,
            latest_by_author,
        });
    }

    leads.sort_by(|a, b| a.subject.cmp(&b.subject).then(a.kind.cmp(&b.kind)));

    DecisionsReport {
        leads,
        conflicts,
        diagnostics,
    }
}

/// Convenience reader for one `(subject, kind)` lead.
pub fn lead_review(
    space: &TribleSet,
    reader: &impl BlobStoreGet,
    subject: Id,
    kind: LeadKind,
) -> LeadReview {
    decisions_for_space(space, reader).review_for(subject, kind)
}

/// Human-readable rendering of a `DecisionsReport`.
pub fn format_decisions_report(report: &DecisionsReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Billing-lead decisions: {} leads ({} conflicts, {} diagnostics)",
        report.leads.len(),
        report.conflicts,
        report.diagnostics.len()
    );
    for lead in &report.leads {
        let state = match lead.status {
            LeadStatus::Unreviewed => "unreviewed".to_owned(),
            LeadStatus::Agreed => match (&lead.agreed_verdict, &lead.agreed_confirmed_outstanding_eur)
            {
                (Some(v), Some(amt)) => format!("agreed: {} ({amt})", v.as_str()),
                (Some(v), None) => format!("agreed: {}", v.as_str()),
                (None, _) => "agreed".to_owned(),
            },
            LeadStatus::Disagreement => match &lead.disagreement_reason {
                Some(reason) => format!("DISAGREEMENT ({reason})"),
                None => "DISAGREEMENT".to_owned(),
            },
        };
        let _ = writeln!(
            out,
            "\n  {} [{}] — {}",
            lead.subject,
            lead.kind.as_str(),
            state
        );
        for d in &lead.latest_by_author {
            let amount = d
                .confirmed_outstanding_eur
                .as_deref()
                .map(|a| format!(" ({a})"))
                .unwrap_or_default();
            let informant = if d.informants.is_empty() {
                String::new()
            } else {
                format!(" (context from {})", d.informants.join(", "))
            };
            let author_label = match d.author_id.as_deref() {
                Some(id) => format!("{} [{id}]", d.author),
                None => d.author.clone(),
            };
            let at = d.decided_at.as_deref().unwrap_or("—");
            let _ = writeln!(
                out,
                "    {}{} at {}: {}{} — basis: {}",
                author_label,
                informant,
                at,
                d.verdict.as_str(),
                amount,
                d.bases.join(" | ")
            );
        }
    }
    if !report.diagnostics.is_empty() {
        let _ = writeln!(out, "\nDiagnostics:");
        for note in &report.diagnostics {
            let _ = writeln!(out, "  - {note}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::access::{
        initialize_collection, initialize_signer, load_signer, open_collection, open_pile_strict,
    };
    use crate::revolver::read_snapshot;
    use triblespace::core::id::genid;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        collection: CollectionHandle,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let pile = dir.path().join("erp.pile");
            let key = dir.path().join("erp.key");
            fs::File::create(&pile).unwrap();
            initialize_signer(&pile, Some(&key)).unwrap();
            let collection = initialize_collection(&pile, Some(&key)).unwrap();
            Self {
                _dir: dir,
                pile,
                key,
                collection,
            }
        }

        fn decide(&self, request: &DecisionRequest) -> Result<DecisionReceipt> {
            decide(&self.pile, Some(&self.key), self.collection, request)
        }

        fn report(&self) -> DecisionsReport {
            let snap = read_snapshot(&self.pile, Some(&self.key), self.collection).unwrap();
            decisions_for_space(&snap.facts, &snap.reader)
        }

        fn review(&self, subject: Id, kind: LeadKind) -> LeadReview {
            let snap = read_snapshot(&self.pile, Some(&self.key), self.collection).unwrap();
            lead_review(&snap.facts, &snap.reader, subject, kind)
        }
    }

    fn at(secs: i64) -> IntervalValue {
        let e = Epoch::from_tai_seconds(1_700_000_000.0 + secs as f64);
        (e, e).try_to_inline().unwrap()
    }

    fn req(
        subject: Id,
        kind: LeadKind,
        verdict: Verdict,
        author: &str,
        basis: &str,
        secs: i64,
    ) -> DecisionRequest {
        DecisionRequest {
            subject,
            kind,
            verdict,
            confirmed_outstanding: None,
            author: author.to_owned(),
            author_id: None,
            informant: None,
            basis: basis.to_owned(),
            decided_at: Some(at(secs)),
        }
    }

    #[test]
    fn leads_start_unreviewed_and_separate_per_kind_on_same_subject() {
        let f = Fixture::new();
        let project = genid().id;
        let invoice = genid().id;
        let offer = genid().id;

        // Every lead starts unreviewed.
        assert_eq!(f.review(project, LeadKind::Work).status, LeadStatus::Unreviewed);
        assert_eq!(
            f.review(invoice, LeadKind::Invoice).status,
            LeadStatus::Unreviewed
        );
        assert_eq!(f.review(offer, LeadKind::Offer).status, LeadStatus::Unreviewed);

        // One project can hold independent Work and Offer decisions without colliding.
        let r_work = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::StillToInvoice,
                "Marcel",
                "checked booked hours with team",
                10,
            ))
            .unwrap();
        assert!(!r_work.already_recorded);

        let mut offer_req = req(
            project,
            LeadKind::Offer,
            Verdict::Dropped,
            "liora-gpt",
            "asked Anna on Teams",
            20,
        );
        offer_req.informant = Some("Anna".to_owned());
        f.decide(&offer_req).unwrap();

        let work_review = f.review(project, LeadKind::Work);
        assert_eq!(work_review.status, LeadStatus::Agreed);
        assert_eq!(work_review.agreed_verdict, Some(Verdict::StillToInvoice));
        assert_eq!(work_review.latest_by_author.len(), 1);
        assert_eq!(work_review.latest_by_author[0].author, "Marcel");
        assert!(work_review.latest_by_author[0].informants.is_empty());

        let offer_review = f.review(project, LeadKind::Offer);
        assert_eq!(offer_review.status, LeadStatus::Agreed);
        assert_eq!(offer_review.agreed_verdict, Some(Verdict::Dropped));
        assert_eq!(offer_review.latest_by_author.len(), 1);
        assert_eq!(offer_review.latest_by_author[0].author, "liora-gpt");
        assert_eq!(
            offer_review.latest_by_author[0].informants,
            vec!["Anna".to_owned()]
        );
        assert_eq!(
            offer_review.latest_by_author[0].bases,
            vec!["asked Anna on Teams".to_owned()]
        );

        // An unrelated invoice stays unreviewed.
        assert_eq!(
            f.review(invoice, LeadKind::Invoice).status,
            LeadStatus::Unreviewed
        );
    }

    #[test]
    fn same_author_revises_only_own_decision_while_cross_author_conflict_stays_visible() {
        let f = Fixture::new();
        let project = genid().id;

        // Marcel initially decides still-to-invoice, then revises to intentionally-unbilled.
        let m1 = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::StillToInvoice,
                "Marcel",
                "initial review",
                10,
            ))
            .unwrap();
        let m2 = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "goodwill waiver agreed with client",
                20,
            ))
            .unwrap();
        assert_eq!(m2.superseded_same_author, vec![m1.decision_id.clone()]);

        let after_marcel = f.review(project, LeadKind::Work);
        assert_eq!(after_marcel.status, LeadStatus::Agreed);
        assert_eq!(
            after_marcel.agreed_verdict,
            Some(Verdict::IntentionallyUnbilled)
        );
        assert_eq!(after_marcel.latest_by_author.len(), 1);

        // Michaela independently records still-to-invoice: must NOT supersede Marcel!
        let mi = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::StillToInvoice,
                "Michaela",
                "checked contract scope",
                30,
            ))
            .unwrap();
        assert!(
            mi.superseded_same_author.is_empty(),
            "another author's decision must never be superseded"
        );

        let conflict = f.review(project, LeadKind::Work);
        assert_eq!(conflict.status, LeadStatus::Disagreement);
        assert_eq!(conflict.agreed_verdict, None);
        assert_eq!(conflict.latest_by_author.len(), 2);
        assert_eq!(conflict.latest_by_author[0].author, "Marcel");
        assert_eq!(
            conflict.latest_by_author[0].verdict,
            Verdict::IntentionallyUnbilled
        );
        assert_eq!(conflict.latest_by_author[1].author, "Michaela");
        assert_eq!(
            conflict.latest_by_author[1].verdict,
            Verdict::StillToInvoice
        );

        let report = f.report();
        assert_eq!(report.conflicts, 1);
        let text = format_decisions_report(&report);
        assert!(text.contains("DISAGREEMENT"));
        assert!(text.contains("Marcel"));
        assert!(text.contains("Michaela"));

        // If Marcel later agrees with Michaela, both latest heads agree.
        f.decide(&req(
            project,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "re-checked contract with Michaela",
            40,
        ))
        .unwrap();
        let resolved = f.review(project, LeadKind::Work);
        assert_eq!(resolved.status, LeadStatus::Agreed);
        assert_eq!(resolved.agreed_verdict, Some(Verdict::StillToInvoice));
        assert_eq!(resolved.latest_by_author.len(), 2);
    }

    #[test]
    fn reader_ignores_forced_cross_author_supersedes_edges() {
        let f = Fixture::new();
        let invoice = genid().id;
        let m = f
            .decide(&req(
                invoice,
                LeadKind::Invoice,
                Verdict::PaidElsewhere,
                "Marcel",
                "checked DATEV",
                10,
            ))
            .unwrap();
        let m_id = Id::from_hex(&m.decision_id).unwrap();

        // Inject a merged decision by Michaela that explicitly points metadata::supersedes
        // at Marcel's decision. Open-world reader MUST ignore cross-author supersession.
        let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
        let mut pile = open_pile_strict(&f.pile).unwrap();
        let reader = pile.snapshot().unwrap();
        let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
        let mut frag = Fragment::empty();
        let author = frag.put("Michaela".to_owned());
        let basis = frag.put("bank statement still shows unpaid".to_owned());
        frag += entity! {
            metadata::tag: &KIND_BILLING_DECISION,
            attrs::subject: invoice,
            attrs::lead_kind: LEAD_INVOICE,
            attrs::verdict: VERDICT_BALANCE_CONFIRMED_OUTSTANDING,
            attrs::author: author,
            attrs::basis: basis,
            metadata::created_at: at(20),
            metadata::supersedes: m_id,
        };
        pile.commit(collection, &signer, frag).unwrap();
        pile.close().unwrap();

        let review = f.review(invoice, LeadKind::Invoice);
        assert_eq!(
            review.status,
            LeadStatus::Disagreement,
            "cross-author metadata::supersedes must not hide Marcel's decision"
        );
        assert_eq!(review.latest_by_author.len(), 2);
    }

    #[test]
    fn invoice_partial_confirmed_balance_and_amount_disagreement() {
        let f = Fixture::new();
        let invoice = genid().id;

        let mut r1 = req(
            invoice,
            LeadKind::Invoice,
            Verdict::BalanceConfirmedOutstanding,
            "Marcel",
            "checked DATEV: partial wire received",
            10,
        );
        r1.confirmed_outstanding = Some(parse_eur_amount("425.50").unwrap());
        let rc1 = f.decide(&r1).unwrap();
        assert_eq!(rc1.confirmed_outstanding_eur.as_deref(), Some("425.50 EUR"));

        // Exact same call at same timestamp is idempotent.
        let rc1_again = f.decide(&r1).unwrap();
        assert!(rc1_again.already_recorded);
        assert_eq!(rc1_again.decision_id, rc1.decision_id);

        let agreed = f.review(invoice, LeadKind::Invoice);
        assert_eq!(agreed.status, LeadStatus::Agreed);
        assert_eq!(
            agreed.agreed_verdict,
            Some(Verdict::BalanceConfirmedOutstanding)
        );
        assert_eq!(
            agreed.agreed_confirmed_outstanding_eur.as_deref(),
            Some("425.50 EUR")
        );

        // Michaela confirms a different partial amount -> Disagreement!
        let mut r2 = req(
            invoice,
            LeadKind::Invoice,
            Verdict::BalanceConfirmedOutstanding,
            "Michaela",
            "checked Lexware: second instalment arrived",
            20,
        );
        r2.confirmed_outstanding = Some(parse_eur_amount("200.00").unwrap());
        f.decide(&r2).unwrap();

        let conflict = f.review(invoice, LeadKind::Invoice);
        assert_eq!(
            conflict.status,
            LeadStatus::Disagreement,
            "different confirmed partial EUR amounts must flag disagreement"
        );
        assert_eq!(conflict.agreed_confirmed_outstanding_eur, None);
        assert_eq!(conflict.latest_by_author.len(), 2);
    }

    #[test]
    fn validates_verdict_kind_match_amount_bounds_and_attribution() {
        let f = Fixture::new();
        let subject = genid().id;

        // Positive control so a stub returning Err cannot pass this test.
        f.decide(&req(
            subject,
            LeadKind::Offer,
            Verdict::StillOpen,
            "Marcel",
            "positive validation control",
            5,
        ))
        .unwrap();

        // Mismatched kind/verdict combinations must fail with a kind-mismatch error.
        for (kind, verdict) in [
            (LeadKind::Work, Verdict::PaidElsewhere),
            (LeadKind::Offer, Verdict::StillToInvoice),
            (LeadKind::Invoice, Verdict::Dropped),
        ] {
            let err = f
                .decide(&req(subject, kind, verdict, "Marcel", "basis", 10))
                .unwrap_err()
                .to_string();
            assert!(err.contains("does not match lead kind"), "unexpected: {err}");
        }

        // Amount is only allowed on BalanceConfirmedOutstanding and must be strictly positive.
        let mut paid_with_amt = req(
            subject,
            LeadKind::Invoice,
            Verdict::PaidElsewhere,
            "Marcel",
            "checked DATEV",
            10,
        );
        paid_with_amt.confirmed_outstanding = Some(parse_eur_amount("10.00").unwrap());
        let err = f.decide(&paid_with_amt).unwrap_err().to_string();
        assert!(
            err.contains("only valid with balance-confirmed-outstanding"),
            "unexpected: {err}"
        );

        let mut zero_amt = req(
            subject,
            LeadKind::Invoice,
            Verdict::BalanceConfirmedOutstanding,
            "Marcel",
            "checked DATEV",
            10,
        );
        zero_amt.confirmed_outstanding = Some(parse_eur_amount("0.00").unwrap());
        let err = f.decide(&zero_amt).unwrap_err().to_string();
        assert!(err.contains("must be strictly positive"), "unexpected: {err}");

        let mut neg_amt = req(
            subject,
            LeadKind::Invoice,
            Verdict::BalanceConfirmedOutstanding,
            "Marcel",
            "checked DATEV",
            10,
        );
        neg_amt.confirmed_outstanding = Some(parse_eur_amount("-5.00").unwrap());
        let err = f.decide(&neg_amt).unwrap_err().to_string();
        assert!(err.contains("must be strictly positive"), "unexpected: {err}");

        // EUR parser accepts explicit "EUR" or bare numeric figure, and refuses other currencies.
        assert_eq!(
            parse_eur_amount("425.50 EUR").unwrap(),
            parse_eur_amount("425.50").unwrap()
        );
        assert!(parse_eur_amount("425.50 USD").is_err());

        // Blank author, blank basis, or whitespace-only informant must fail.
        let err = f
            .decide(&req(
                subject,
                LeadKind::Offer,
                Verdict::StillOpen,
                "   ",
                "basis",
                10,
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("author must not be empty"), "unexpected: {err}");

        let err = f
            .decide(&req(
                subject,
                LeadKind::Offer,
                Verdict::StillOpen,
                "Marcel",
                "   ",
                10,
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("basis must not be empty"), "unexpected: {err}");

        let mut blank_inf = req(
            subject,
            LeadKind::Offer,
            Verdict::StillOpen,
            "Marcel",
            "asked colleague",
            10,
        );
        blank_inf.informant = Some("   ".to_owned());
        let err = f.decide(&blank_inf).unwrap_err().to_string();
        assert!(err.contains("informant must not be blank"), "unexpected: {err}");
    }

    #[test]
    fn open_world_malformed_record_surfaces_in_diagnostics_without_hiding_healthy_leads() {
        let f = Fixture::new();
        let good_offer = genid().id;
        let bad_subject = genid().id;

        f.decide(&req(
            good_offer,
            LeadKind::Offer,
            Verdict::StillOpen,
            "Michaela",
            "client confirmed review next week",
            10,
        ))
        .unwrap();

        // Inject a malformed decision record (Work kind paired with PaidElsewhere verdict).
        let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
        let mut pile = open_pile_strict(&f.pile).unwrap();
        let reader = pile.snapshot().unwrap();
        let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
        let mut frag = Fragment::empty();
        let author = frag.put("ExternalPeer".to_owned());
        let basis = frag.put("corrupt external write".to_owned());
        frag += entity! {
            metadata::tag: &KIND_BILLING_DECISION,
            attrs::subject: bad_subject,
            attrs::lead_kind: LEAD_WORK,
            attrs::verdict: VERDICT_PAID_ELSEWHERE,
            attrs::author: author,
            attrs::basis: basis,
            metadata::created_at: at(15),
        };
        pile.commit(collection, &signer, frag).unwrap();
        pile.close().unwrap();

        let report = f.report();
        assert!(
            !report.diagnostics.is_empty(),
            "malformed decision must surface in diagnostics"
        );
        let offer_review = report.review_for(good_offer, LeadKind::Offer);
        assert_eq!(offer_review.status, LeadStatus::Agreed);
        assert_eq!(offer_review.agreed_verdict, Some(Verdict::StillOpen));
    }

    #[test]
    fn same_author_equal_timestamp_conflicting_fork_flags_disagreement() {
        let f = Fixture::new();
        let offer = genid().id;

        // Two concurrent equal-timestamp decisions by the same author with conflicting verdicts
        // (e.g. merged from two machines without supersedes).
        let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
        let mut pile = open_pile_strict(&f.pile).unwrap();
        let reader = pile.snapshot().unwrap();
        let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
        let mut frag = Fragment::empty();
        let a1 = frag.put("Marcel".to_owned());
        let b1 = frag.put("client asked for revision".to_owned());
        let b2 = frag.put("client cancelled by phone".to_owned());
        frag += entity! {
            metadata::tag: &KIND_BILLING_DECISION,
            attrs::subject: offer,
            attrs::lead_kind: LEAD_OFFER,
            attrs::verdict: VERDICT_STILL_OPEN,
            attrs::author: a1,
            attrs::basis: b1,
            metadata::created_at: at(50),
        };
        frag += entity! {
            metadata::tag: &KIND_BILLING_DECISION,
            attrs::subject: offer,
            attrs::lead_kind: LEAD_OFFER,
            attrs::verdict: VERDICT_DROPPED,
            attrs::author: a1,
            attrs::basis: b2,
            metadata::created_at: at(50),
        };
        pile.commit(collection, &signer, frag).unwrap();
        pile.close().unwrap();

        let review = f.review(offer, LeadKind::Offer);
        assert_eq!(review.status, LeadStatus::Disagreement);
        assert_eq!(review.latest_by_author.len(), 2);
    }

    #[test]
    fn historical_replay_is_idempotent_and_earlier_backfill_never_supersedes_newer() {
        let f = Fixture::new();
        let project = genid().id;

        // Monday (t=10): Marcel decides still-to-invoice.
        let monday_req = req(
            project,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "Monday check",
            10,
        );
        let mon = f.decide(&monday_req).unwrap();
        assert!(!mon.already_recorded);

        // Tuesday (t=20): Marcel corrects to intentionally-unbilled.
        let tue = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "Tuesday waiver agreed",
                20,
            ))
            .unwrap();
        assert_eq!(tue.superseded_same_author, vec![mon.decision_id.clone()]);

        // Replaying Monday's exact decision MUST be idempotent and MUST NOT reverse Tuesday!
        let mon_replay = f.decide(&monday_req).unwrap();
        assert!(
            mon_replay.already_recorded,
            "replaying Monday's exact decision after Tuesday's correction must be idempotent"
        );
        assert_eq!(mon_replay.decision_id, mon.decision_id);
        assert!(mon_replay.superseded_same_author.is_empty());

        let after_replay = f.review(project, LeadKind::Work);
        assert_eq!(after_replay.status, LeadStatus::Agreed);
        assert_eq!(
            after_replay.agreed_verdict,
            Some(Verdict::IntentionallyUnbilled),
            "replaying Monday must never supersede Tuesday's newer decision"
        );
        assert_eq!(after_replay.latest_by_author.len(), 1);
        assert_eq!(after_replay.latest_by_author[0].decision_id, tue.decision_id);

        // Recording a genuinely new earlier historical backfill (t=15 < t=20) must NOT supersede Tuesday!
        let backfill = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::StillToInvoice,
                "Marcel",
                "Monday afternoon email",
                15,
            ))
            .unwrap();
        assert!(!backfill.already_recorded);
        assert!(
            !backfill.superseded_same_author.contains(&tue.decision_id),
            "earlier backfill must never supersede a newer decision"
        );
        let after_backfill = f.review(project, LeadKind::Work);
        assert_eq!(after_backfill.status, LeadStatus::Agreed);
        assert_eq!(
            after_backfill.agreed_verdict,
            Some(Verdict::IntentionallyUnbilled),
            "Tuesday's newer decision must remain active after an earlier historical backfill"
        );
        assert_eq!(after_backfill.latest_by_author.len(), 1);
        assert_eq!(
            after_backfill.latest_by_author[0].decision_id,
            tue.decision_id
        );
    }

    #[test]
    fn author_id_separates_namesakes_and_unifies_renamed_author() {
        let f = Fixture::new();
        let project_namesake = genid().id;
        let project_renamed = genid().id;
        let alex_a = genid().id;
        let alex_b = genid().id;
        let marcel_id = genid().id;

        // 1. Two distinct people both named "Alex" with distinct author_ids must NOT overwrite each other.
        let mut req_a = req(
            project_namesake,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Alex",
            "Alex A checked hours",
            10,
        );
        req_a.author_id = Some(alex_a);
        let ra = f.decide(&req_a).unwrap();

        let mut req_b = req(
            project_namesake,
            LeadKind::Work,
            Verdict::IntentionallyUnbilled,
            "Alex",
            "Alex B checked waiver",
            20,
        );
        req_b.author_id = Some(alex_b);
        let rb = f.decide(&req_b).unwrap();
        assert!(
            rb.superseded_same_author.is_empty(),
            "distinct author_ids with the same display name must not supersede each other"
        );
        assert_ne!(ra.decision_id, rb.decision_id);

        let namesake_review = f.review(project_namesake, LeadKind::Work);
        assert_eq!(namesake_review.status, LeadStatus::Disagreement);
        assert_eq!(namesake_review.latest_by_author.len(), 2);

        // 2. One person with one author_id whose printable name changes must supersede cleanly, not split.
        let mut m1_req = req(
            project_renamed,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "initial review",
            10,
        );
        m1_req.author_id = Some(marcel_id);
        let m1 = f.decide(&m1_req).unwrap();

        let mut m2_req = req(
            project_renamed,
            LeadKind::Work,
            Verdict::IntentionallyUnbilled,
            "Marcel B.",
            "waiver confirmed",
            20,
        );
        m2_req.author_id = Some(marcel_id);
        let m2 = f.decide(&m2_req).unwrap();
        assert_eq!(
            m2.superseded_same_author,
            vec![m1.decision_id.clone()],
            "same author_id under a new display name must supersede the earlier decision"
        );

        let renamed_review = f.review(project_renamed, LeadKind::Work);
        assert_eq!(renamed_review.status, LeadStatus::Agreed);
        assert_eq!(
            renamed_review.agreed_verdict,
            Some(Verdict::IntentionallyUnbilled)
        );
        assert_eq!(renamed_review.latest_by_author.len(), 1);
        assert_eq!(renamed_review.latest_by_author[0].author, "Marcel B.");
    }

    #[test]
    fn open_world_extra_basis_and_informant_preserve_correction_and_malformed_correction_blocks_agreed() {
        let f = Fixture::new();
        let project_extra = genid().id;
        let project_corrupt = genid().id;

        // 1. Monday -> Tuesday correction, then open-world write adds a second basis & second informant to Tuesday.
        f.decide(&req(
            project_extra,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "Monday check",
            10,
        ))
        .unwrap();
        let mut tue_req = req(
            project_extra,
            LeadKind::Work,
            Verdict::IntentionallyUnbilled,
            "Marcel",
            "Tuesday waiver",
            20,
        );
        tue_req.informant = Some("Anna".to_owned());
        let tue = f.decide(&tue_req).unwrap();
        let tue_id = Id::from_hex(&tue.decision_id).unwrap();

        {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let b2 = frag.put("follow-up email archive".to_owned());
            let i2 = frag.put("Michaela".to_owned());
            frag += entity! {
                ExclusiveId::force_ref(&tue_id) @
                attrs::basis: b2,
                attrs::informant: i2,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
        }

        let report_extra = f.report();
        assert!(
            report_extra.diagnostics.is_empty(),
            "extra basis/informant annotations must be accepted cleanly: {:?}",
            report_extra.diagnostics
        );
        let review_extra = report_extra.review_for(project_extra, LeadKind::Work);
        assert_eq!(review_extra.status, LeadStatus::Agreed);
        assert_eq!(
            review_extra.agreed_verdict,
            Some(Verdict::IntentionallyUnbilled),
            "adding a second basis/informant must keep Tuesday's correction active, never revive Monday"
        );
        assert_eq!(review_extra.latest_by_author.len(), 1);
        assert_eq!(
            review_extra.latest_by_author[0].bases,
            vec![
                "Tuesday waiver".to_owned(),
                "follow-up email archive".to_owned()
            ]
        );
        assert_eq!(
            review_extra.latest_by_author[0].informants,
            vec!["Anna".to_owned(), "Michaela".to_owned()]
        );

        // 1b. Replaying the original Tuesday request after open-world annotations added a second
        //     basis and informant MUST be idempotent and MUST NOT supersede or drop the added evidence!
        let tue_replay = f.decide(&tue_req).unwrap();
        assert!(
            tue_replay.already_recorded,
            "replaying original current request against open-world annotated decision must be idempotent"
        );
        assert_eq!(tue_replay.decision_id, tue.decision_id);
        assert!(tue_replay.superseded_same_author.is_empty());
        let review_after_replay = f.review(project_extra, LeadKind::Work);
        assert_eq!(
            review_after_replay.latest_by_author[0].bases,
            vec![
                "Tuesday waiver".to_owned(),
                "follow-up email archive".to_owned()
            ],
            "replaying original request must preserve open-world added basis"
        );
        assert_eq!(
            review_after_replay.latest_by_author[0].informants,
            vec!["Anna".to_owned(), "Michaela".to_owned()],
            "replaying original request must preserve open-world added informant"
        );

        // 2. If a genuinely malformed core conflict (second conflicting verdict) lands on Tuesday,
        //    Monday MUST NOT silently revive as Agreed!
        f.decide(&req(
            project_corrupt,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "Monday check",
            10,
        ))
        .unwrap();
        let tue2 = f
            .decide(&req(
                project_corrupt,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "Tuesday waiver",
                20,
            ))
            .unwrap();
        let tue2_id = Id::from_hex(&tue2.decision_id).unwrap();
        {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            frag += entity! {
                ExclusiveId::force_ref(&tue2_id) @
                attrs::verdict: VERDICT_STILL_TO_INVOICE,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
        }

        let report_corrupt = f.report();
        assert!(!report_corrupt.diagnostics.is_empty());
        let review_corrupt = report_corrupt.review_for(project_corrupt, LeadKind::Work);
        assert_eq!(
            review_corrupt.status,
            LeadStatus::Disagreement,
            "a malformed superseding decision must block Agreed rather than silently reviving Monday"
        );
        assert_eq!(review_corrupt.agreed_verdict, None);
        assert!(review_corrupt.disagreement_reason.is_some());
    }

    #[test]
    fn unspecified_vs_explicit_confirmed_balance_shows_verdict_agreement_and_amount_disagreement() {
        let f = Fixture::new();
        let invoice = genid().id;

        // Marcel confirms the invoice outstanding without specifying a partial amount.
        f.decide(&req(
            invoice,
            LeadKind::Invoice,
            Verdict::BalanceConfirmedOutstanding,
            "Marcel",
            "checked DATEV: still open",
            10,
        ))
        .unwrap();

        // Michaela confirms the same verdict with an explicit 500.00 EUR partial balance.
        let mut r2 = req(
            invoice,
            LeadKind::Invoice,
            Verdict::BalanceConfirmedOutstanding,
            "Michaela",
            "checked bank: partial payment leaves 500.00 EUR",
            20,
        );
        r2.confirmed_outstanding = Some(parse_eur_amount("500.00").unwrap());
        f.decide(&r2).unwrap();

        let report = f.report();
        assert_eq!(report.conflicts, 1);
        let review = report.review_for(invoice, LeadKind::Invoice);
        assert_eq!(review.status, LeadStatus::Disagreement);
        assert_eq!(
            review.agreed_verdict,
            Some(Verdict::BalanceConfirmedOutstanding),
            "verdict agreement must remain visible even when confirmed amounts differ/unspecified"
        );
        assert_eq!(review.agreed_confirmed_outstanding_eur, None);
        let reason = review
            .disagreement_reason
            .as_deref()
            .expect("disagreement_reason must explain what disagrees");
        assert!(
            reason.contains("unspecified") && reason.contains("balance-confirmed-outstanding"),
            "unexpected disagreement_reason: {reason}"
        );
        assert!(
            !reason.contains("some authors"),
            "reason phrasing should stay accurate for single-author forks too: {reason}"
        );
        let rendered = format_decisions_report(&report);
        assert!(rendered.contains("balance-confirmed-outstanding"));
        assert!(rendered.contains("unspecified"));
    }

    #[test]
    fn historical_superseded_malformed_decision_does_not_clear_valid_successor_and_namesakes_show_ids() {
        let f = Fixture::new();
        let project = genid().id;
        let namesake_project = genid().id;

        // 1. Monday A (t=10) is validly superseded by same-author Tuesday B (t=20).
        let mon = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::StillToInvoice,
                "Marcel",
                "Monday check",
                10,
            ))
            .unwrap();
        let mon_id = Id::from_hex(&mon.decision_id).unwrap();
        let tue = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "Tuesday waiver",
                20,
            ))
            .unwrap();
        assert_eq!(tue.superseded_same_author, vec![mon.decision_id.clone()]);

        // Later historical A acquires a conflicting verdict (preserving subject, kind, author).
        {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            frag += entity! {
                ExclusiveId::force_ref(&mon_id) @
                attrs::verdict: VERDICT_INTENTIONALLY_UNBILLED,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
        }

        let report = f.report();
        assert!(
            !report.diagnostics.is_empty(),
            "malformed historical A still surfaces in diagnostics"
        );
        let review = report.review_for(project, LeadKind::Work);
        assert_eq!(
            review.status,
            LeadStatus::Agreed,
            "malformed superseded historical A must not clear valid successor B's Agreed verdict"
        );
        assert_eq!(review.agreed_verdict, Some(Verdict::IntentionallyUnbilled));
        assert_eq!(review.latest_by_author.len(), 1);
        assert_eq!(review.latest_by_author[0].decision_id, tue.decision_id);

        // 2. Namesakes with distinct author_ids show their author IDs in formatted text output.
        let alex_a = genid().id;
        let alex_b = genid().id;
        let mut ra = req(
            namesake_project,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Alex",
            "A",
            10,
        );
        ra.author_id = Some(alex_a);
        let mut rb = req(
            namesake_project,
            LeadKind::Work,
            Verdict::IntentionallyUnbilled,
            "Alex",
            "B",
            20,
        );
        rb.author_id = Some(alex_b);
        f.decide(&ra).unwrap();
        f.decide(&rb).unwrap();
        let text = format_decisions_report(&f.report());
        assert!(
            text.contains(&format!("{alex_a:X}")) && text.contains(&format!("{alex_b:X}")),
            "text report must include author IDs when present so namesakes are distinguishable:\n{text}"
        );
    }

    #[test]
    fn decide_as_of_positive_utc_offset_normalizes_to_utc() {
        let f = Fixture::new();
        let invoice = genid().id;
        let stamped = crate::revolver::parse_timestamp("2026-12-08 10:00:00+01")
            .unwrap()
            .unwrap();
        let mut r = req(
            invoice,
            LeadKind::Invoice,
            Verdict::PaidElsewhere,
            "Marcel",
            "checked DATEV",
            0,
        );
        r.decided_at = Some(stamped);
        f.decide(&r).unwrap();
        let review = f.review(invoice, LeadKind::Invoice);
        assert_eq!(
            review.latest_by_author[0].decided_at.as_deref(),
            Some("2026-12-08 09:00:00Z")
        );
    }

    #[test]
    fn reader_ignores_merged_backward_in_time_same_author_supersedes_edge() {
        let f = Fixture::new();
        let project = genid().id;

        // Tuesday (t=20) is stored first: Marcel decides intentionally-unbilled.
        let tue = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "Tuesday waiver agreed",
                20,
            ))
            .unwrap();
        let tue_id = Id::from_hex(&tue.decision_id).unwrap();

        // Later an older Monday record (t=10) arrives via merge carrying a same-author
        // metadata::supersedes edge pointing at the strictly newer Tuesday decision.
        {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let author = frag.put("Marcel".to_owned());
            let basis = frag.put("Monday initial check".to_owned());
            frag += entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_STILL_TO_INVOICE,
                attrs::author: author,
                attrs::basis: basis,
                metadata::created_at: at(10),
                metadata::supersedes: tue_id,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
        }

        let report = f.report();
        let review = report.review_for(project, LeadKind::Work);
        assert_eq!(review.status, LeadStatus::Agreed);
        assert_eq!(
            review.agreed_verdict,
            Some(Verdict::IntentionallyUnbilled),
            "older merged record with backward supersedes edge must never hide newer Tuesday decision"
        );
        assert_eq!(review.latest_by_author.len(), 1);
        assert_eq!(review.latest_by_author[0].decision_id, tue.decision_id);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.contains("backward supersedes")),
            "ignored backward supersedes edge should surface in diagnostics: {:?}",
            report.diagnostics
        );
    }

    #[test]
    fn multi_stamp_malformed_record_is_not_cleared_by_earlier_decision() {
        let f = Fixture::new();
        let project = genid().id;

        // A has two timestamps (t=20 and t=30) so it is malformed on created_at.
        let a_id = {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let author = frag.put("Marcel".to_owned());
            let basis = frag.put("multi-stamp record".to_owned());
            let e = entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_INTENTIONALLY_UNBILLED,
                attrs::author: author,
                attrs::basis: basis,
                metadata::created_at: at(20),
            };
            let id = e.root().unwrap();
            frag += e;
            frag += entity! {
                ExclusiveId::force_ref(&id) @
                metadata::created_at: at(30),
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
            id
        };

        // Same-author B at t=10 (< both t=20 and t=30) claims to supersede A.
        {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let author = frag.put("Marcel".to_owned());
            let basis = frag.put("earlier decision claiming to supersede A".to_owned());
            frag += entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_STILL_TO_INVOICE,
                attrs::author: author,
                attrs::basis: basis,
                metadata::created_at: at(10),
                metadata::supersedes: a_id,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
        }

        let review = f.review(project, LeadKind::Work);
        assert_eq!(
            review.status,
            LeadStatus::Disagreement,
            "earlier B (t=10) must not clear malformed A whose timestamps are t=20 and t=30"
        );
        assert_eq!(review.agreed_verdict, None);
    }

    #[test]
    fn two_node_equal_time_cycle_beside_earlier_decision_does_not_silently_agree_on_earlier() {
        let f = Fixture::new();
        let project = genid().id;

        // Independent Monday decision at t=10.
        f.decide(&req(
            project,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "Monday check",
            10,
        ))
        .unwrap();

        // Two equal-time Tuesday decisions (t=20) by the same author referencing each other in a cycle.
        let (tue1_id, tue2_id) = {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let author = frag.put("Marcel".to_owned());
            let b1 = frag.put("Tuesday branch 1".to_owned());
            let b2 = frag.put("Tuesday branch 2".to_owned());
            let e1 = entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_INTENTIONALLY_UNBILLED,
                attrs::author: author,
                attrs::basis: b1,
                metadata::created_at: at(20),
            };
            let id1 = e1.root().unwrap();
            let e2 = entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_STILL_TO_INVOICE,
                attrs::author: author,
                attrs::basis: b2,
                metadata::created_at: at(20),
            };
            let id2 = e2.root().unwrap();
            frag += e1;
            frag += e2;
            frag += entity! { ExclusiveId::force_ref(&id1) @ metadata::supersedes: id2 };
            frag += entity! { ExclusiveId::force_ref(&id2) @ metadata::supersedes: id1 };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
            (id1, id2)
        };

        let report = f.report();
        let review = report.review_for(project, LeadKind::Work);
        assert_eq!(
            review.status,
            LeadStatus::Disagreement,
            "a Tuesday cycle beside an independent Monday must not silently agree on Monday"
        );
        assert_eq!(review.latest_by_author.len(), 2);
        let live_ids: BTreeSet<String> = review
            .latest_by_author
            .iter()
            .map(|d| d.decision_id.clone())
            .collect();
        assert_eq!(
            live_ids,
            BTreeSet::from([format!("{tue1_id:X}"), format!("{tue2_id:X}")]),
            "both cyclic Tuesday records must remain live, not Monday"
        );
        assert!(
            report.diagnostics.iter().any(|d| d.contains("cyclic")),
            "cycle must emit a diagnostic even when Monday is also present: {:?}",
            report.diagnostics
        );

        // Ordinary decide at Wednesday (t=30) supersedes both cyclic Tuesday heads cleanly.
        let wed = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "Wednesday resolution",
                30,
            ))
            .unwrap();
        assert_eq!(wed.superseded_same_author.len(), 2);
        let resolved = f.review(project, LeadKind::Work);
        assert_eq!(resolved.status, LeadStatus::Agreed);
        assert_eq!(resolved.agreed_verdict, Some(Verdict::IntentionallyUnbilled));
    }

    #[test]
    fn ordinary_decide_recovers_from_existing_malformed_same_author_record() {
        let f = Fixture::new();
        let project = genid().id;

        // Pre-existing malformed record A at t=10 by Marcel (two conflicting verdicts).
        let a_id = {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let author = frag.put("Marcel".to_owned());
            let basis = frag.put("corrupted Monday record".to_owned());
            let e = entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_STILL_TO_INVOICE,
                attrs::author: author,
                attrs::basis: basis,
                metadata::created_at: at(10),
            };
            let id = e.root().unwrap();
            frag += e;
            frag += entity! {
                ExclusiveId::force_ref(&id) @
                attrs::verdict: VERDICT_INTENTIONALLY_UNBILLED,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
            id
        };

        assert_eq!(f.review(project, LeadKind::Work).status, LeadStatus::Disagreement);

        // Marcel runs ordinary decide() at t=20: must supersede A and recover Agreed!
        let rec = f
            .decide(&req(
                project,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "clean Tuesday correction",
                20,
            ))
            .unwrap();
        assert!(
            rec.superseded_same_author.contains(&format!("{a_id:X}")),
            "ordinary decide must supersede the author's own older malformed record: {:?}",
            rec.superseded_same_author
        );
        let report = f.report();
        assert!(
            !report.diagnostics.is_empty(),
            "historical malformed record still remains visible in diagnostics"
        );
        let review = report.review_for(project, LeadKind::Work);
        assert_eq!(
            review.status,
            LeadStatus::Agreed,
            "ordinary decide by the same author must recover Agreed over their older malformed record"
        );
        assert_eq!(review.agreed_verdict, Some(Verdict::IntentionallyUnbilled));
    }

    #[test]
    fn equal_timestamp_retry_does_not_clear_malformed_record_and_unavailable_second_author_blocks_recovery() {
        let f = Fixture::new();
        let project_retry = genid().id;
        let project_partial_author = genid().id;

        // 1. Record A at t=10, then a conflicting verdict arrives on A.
        //    Retrying the unchanged original request at t=10 MUST NOT clear the dispute!
        let orig_req = req(
            project_retry,
            LeadKind::Work,
            Verdict::StillToInvoice,
            "Marcel",
            "Monday check",
            10,
        );
        let a = f.decide(&orig_req).unwrap();
        let a_id = Id::from_hex(&a.decision_id).unwrap();
        {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            frag += entity! {
                ExclusiveId::force_ref(&a_id) @
                attrs::verdict: VERDICT_INTENTIONALLY_UNBILLED,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
        }
        assert_eq!(
            f.review(project_retry, LeadKind::Work).status,
            LeadStatus::Disagreement
        );

        let retry = f.decide(&orig_req).unwrap();
        assert!(
            !retry.superseded_same_author.contains(&a.decision_id),
            "equal-timestamp retry at t=10 must not supersede malformed A at t=10"
        );
        let after_retry = f.review(project_retry, LeadKind::Work);
        assert_eq!(
            after_retry.status,
            LeadStatus::Disagreement,
            "transport retry at the same timestamp must not clear a genuine dispute to Agreed"
        );
        assert_eq!(after_retry.agreed_verdict, None);

        // A strictly later explicit decision at t=20 DOES recover Agreed cleanly.
        let repair = f
            .decide(&req(
                project_retry,
                LeadKind::Work,
                Verdict::StillToInvoice,
                "Marcel",
                "explicit Tuesday repair",
                20,
            ))
            .unwrap();
        assert!(repair.superseded_same_author.contains(&a.decision_id));
        assert_eq!(
            f.review(project_retry, LeadKind::Work).status,
            LeadStatus::Agreed
        );

        // 2. No author_id, one readable author blob ("Marcel") + one unavailable second author blob:
        //    must NOT be treated as a unique author, so Marcel at t=20 cannot silently clear it!
        let missing_blob_handle: TextHandle = Inline::new([0xAB; 32]);
        let b_id = {
            let signer = load_signer(&f.pile, Some(&f.key)).unwrap();
            let mut pile = open_pile_strict(&f.pile).unwrap();
            let reader = pile.snapshot().unwrap();
            let collection = open_collection(&reader, f.collection, &signer, true).unwrap();
            let mut frag = Fragment::empty();
            let author = frag.put("Marcel".to_owned());
            let basis = frag.put("record with missing second author blob".to_owned());
            let e = entity! {
                metadata::tag: &KIND_BILLING_DECISION,
                attrs::subject: project_partial_author,
                attrs::lead_kind: LEAD_WORK,
                attrs::verdict: VERDICT_STILL_TO_INVOICE,
                attrs::author: author,
                attrs::basis: basis,
                metadata::created_at: at(10),
            };
            let id = e.root().unwrap();
            frag += e;
            frag += entity! {
                ExclusiveId::force_ref(&id) @
                attrs::author: missing_blob_handle,
            };
            pile.commit(collection, &signer, frag).unwrap();
            pile.close().unwrap();
            id
        };

        let later = f
            .decide(&req(
                project_partial_author,
                LeadKind::Work,
                Verdict::IntentionallyUnbilled,
                "Marcel",
                "later attempt",
                20,
            ))
            .unwrap();
        assert!(
            !later.superseded_same_author.contains(&format!("{b_id:X}")),
            "record with an unavailable second author blob must not be attributed uniquely to Marcel"
        );
        let partial_review = f.review(project_partial_author, LeadKind::Work);
        assert_eq!(
            partial_review.status,
            LeadStatus::Disagreement,
            "missing second author blob must keep lead in Disagreement rather than Agreed"
        );
        assert_eq!(partial_review.agreed_verdict, None);
    }
}
