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
use triblespace::core::collection::{records::CollectionHandle, CollectionStoreExt};
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::inline::TryToInline;
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::SnapshotSource;
use triblespace::macros::id_hex;
use triblespace::prelude::*;

use crate::access::{load_signer, open_collection, open_pile_strict};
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
    trimmed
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
    pub informant: Option<String>,
    pub basis: String,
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
    /// Agreed verdict when `status == LeadStatus::Agreed`.
    pub agreed_verdict: Option<Verdict>,
    /// Agreed confirmed outstanding EUR balance when `status == LeadStatus::Agreed`
    /// and every current decision recorded the same amount.
    pub agreed_confirmed_outstanding_eur: Option<String>,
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
                latest_by_author: Vec::new(),
            })
    }
}

/// Record one attributed billing-lead decision in the ERP collection.
pub fn decide(
    _pile_path: &Path,
    _key_path: Option<&Path>,
    _handle: CollectionHandle,
    _request: &DecisionRequest,
) -> Result<DecisionReceipt> {
    let _ = (
        anyhow!("stub"),
        load_signer,
        open_collection,
        open_pile_strict,
        format_eur,
        read_text,
        Epoch::now,
    );
    bail!("billing-lead decide not yet implemented")
}

/// Read all billing-lead decisions from a materialized ERP `TribleSet`.
pub fn decisions_for_space(_space: &TribleSet, _reader: &PileSnapshot) -> DecisionsReport {
    let _ = (
        BTreeMap::<(), ()>::new(),
        BTreeSet::<()>::new(),
        HashMap::<(), ()>::new(),
        HashSet::<()>::new(),
        std::marker::PhantomData::<(TextHandle, IntervalValue)>,
    );
    DecisionsReport {
        leads: Vec::new(),
        conflicts: 0,
        diagnostics: Vec::new(),
    }
}

/// Convenience reader for one `(subject, kind)` lead.
pub fn lead_review(
    space: &TribleSet,
    reader: &PileSnapshot,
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
            LeadStatus::Disagreement => "DISAGREEMENT".to_owned(),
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
            let informant = d
                .informant
                .as_deref()
                .map(|i| format!(" (context from {i})"))
                .unwrap_or_default();
            let at = d.decided_at.as_deref().unwrap_or("—");
            let _ = writeln!(
                out,
                "    {}{} at {}: {}{} — basis: {}",
                d.author,
                informant,
                at,
                d.verdict.as_str(),
                amount,
                d.basis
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

    use crate::access::{initialize_collection, initialize_signer};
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
        assert_eq!(work_review.latest_by_author[0].informant, None);

        let offer_review = f.review(project, LeadKind::Offer);
        assert_eq!(offer_review.status, LeadStatus::Agreed);
        assert_eq!(offer_review.agreed_verdict, Some(Verdict::Dropped));
        assert_eq!(offer_review.latest_by_author.len(), 1);
        assert_eq!(offer_review.latest_by_author[0].author, "liora-gpt");
        assert_eq!(
            offer_review.latest_by_author[0].informant.as_deref(),
            Some("Anna")
        );
        assert_eq!(offer_review.latest_by_author[0].basis, "asked Anna on Teams");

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
}
