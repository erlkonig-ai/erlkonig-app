//! Synthetic reference-job pilot tests for native project -> quote -> booked
//! time -> draft-only customer invoice calculations (`a5230667` / `0f8077c1`).

use std::collections::BTreeMap;
use std::fs;

use faculties::collection_names::open_workspace_write_in;
use faculties::storage::Storage;
use faculties_erp::access::{initialize_collection, initialize_signer};
use faculties_erp::billing::schema::{
    billing_mode, civil_date, draft_label, draft_source_quote, tax_rate, unit_label, BILLING_FIXED,
    BILLING_NOTE, BILLING_TIME_AND_MATERIALS, KIND_DRAFT_LINE, KIND_INVOICE_DRAFT, KIND_QUOTE,
    KIND_QUOTE_LINE, KIND_TIME_RECORD,
};
use faculties_erp::billing::{
    Billing, BillingMode, DocumentFormat, FixedRollup, NewCreditNoteDraft, NewInvoiceDraft,
    NewProject, NewQuote, NewQuoteLine, NewTimeEntry, ProjectsFilter,
};
use faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;
use faculties_erp::finance::civil_day::CivilDate;
use faculties_erp::revolver::schema::{booking, line, revolver, sales};
use num_rational::Ratio;
use tempfile::TempDir;
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::inline::TryToInline;
use triblespace::core::metadata;
use triblespace::prelude::*;

struct Harness {
    _dir: TempDir,
    pile: std::path::PathBuf,
    storage: Storage,
    billing: Billing,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let pile = dir.path().join("erp.pile");
        let key = dir.path().join("erp.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let handle = initialize_collection(&pile, Some(&key)).unwrap();
        let mut routes = BTreeMap::new();
        routes.insert(DEFAULT_SCOPE_ID, handle);
        let storage = Storage::shared_local(pile.clone(), Some(key)).with_collections(routes);
        let billing = Billing::with_storage(storage.clone());
        Self {
            _dir: dir,
            pile,
            storage,
            billing,
        }
    }
}

fn id_from_hex(s: &str) -> Id {
    Id::from_hex(s).unwrap()
}

#[test]
fn synthetic_previously_billed_project_replays_quote_and_time_to_exact_draft() {
    let h = Harness::new();
    let actor = genid().id;
    let designer = genid().id;
    let developer = genid().id;

    // 1. Project
    let proj = h
        .billing
        .add_project(NewProject {
            title: "Website Relaunch — Synthetic Client".into(),
            customer_label: "Nordlicht Beispiel GmbH".into(),
            customer: None,
            project_ref: Some("PRJ-2026-042".into()),
            description: Some("Synthetic reference job matching a previously billed project".into()),
            budget_eur: Some("5000.00 EUR".into()),
            actor,
        })
        .unwrap();
    let project_id = id_from_hex(&proj.project);

    // 2. Quote: 1 fixed position (2,400.00 EUR) + 1 T&M position (20 h @ 120.00 EUR = 2,400.00 EUR), 19% VAT
    let quote = h
        .billing
        .add_quote(NewQuote {
            project: project_id,
            quote_date: "2026-11-02".into(),
            label: Some("Angebot 2026-042 v1".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Concept & Visual Design".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Pauschal".into(),
                    unit_price_eur: "2400.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Implementation & Client Revisions".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "20".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "120.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(quote.net_eur, "4800.00 EUR");
    assert_eq!(quote.tax_eur, "912.00 EUR");
    assert_eq!(quote.gross_eur, "5712.00 EUR");
    let quote_id = id_from_hex(&quote.quote);
    let tm_line_id = id_from_hex(&quote.lines[1].id);

    // 3. Booked time: 3 billable entries (6.5 + 8.25 + 3.75 = 18.5 h -> 2,220.00 EUR) + 1 non-billable (2.0 h)
    let t1 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(tm_line_id),
            service_date: "2026-11-10".into(),
            hours: "6.5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: developer,
            note: "Template architecture and responsive layout".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t2 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(tm_line_id),
            service_date: "2026-11-14".into(),
            hours: "8.25".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: developer,
            note: "Component integration and CMS migration".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t3 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(tm_line_id),
            service_date: "2026-11-18".into(),
            hours: "3.75".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: designer,
            note: "Client revision round and accessibility polish".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t_nonbill = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(tm_line_id),
            service_date: "2026-11-19".into(),
            hours: "2".into(),
            billable: false,
            hourly_rate_eur: None,
            performer: developer,
            note: "Internal QA checklist (non-billable)".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    // 4. Create strictly draft-only customer invoice
    let draft = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-28".into(),
            draft_label: Some("Pilot Draft — Nov 2026".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();

    assert!(draft.draft_only);
    assert_eq!(draft.official_invoice_number, None);
    assert_eq!(draft.lines.len(), 2);
    assert_eq!(draft.lines[0].net_eur, "2400.00 EUR");
    assert_eq!(draft.lines[1].quantity, "18.5");
    assert_eq!(draft.lines[1].net_eur, "2220.00 EUR");
    assert_eq!(draft.lines[1].source_time_entries.len(), 3);
    assert_eq!(draft.net_eur, "4620.00 EUR");
    assert_eq!(draft.tax_eur, "877.80 EUR");
    assert_eq!(draft.gross_eur, "5497.80 EUR");
    assert_eq!(draft.rounding_delta_eur, "0.00 EUR");

    // Variance vs quote: 18.5 - 20 = -1.5 h
    assert_eq!(draft.quote_variances.len(), 1);
    assert_eq!(draft.quote_variances[0].planned_hours, "20");
    assert_eq!(draft.quote_variances[0].draft_hours, "18.5");
    assert_eq!(draft.quote_variances[0].variance_hours, "-1.5");
    assert_eq!(draft.quote_variances[0].quoted_net_eur, "2400.00 EUR");
    assert_eq!(draft.quote_variances[0].draft_net_eur, "2220.00 EUR");

    // Non-billable entry explicitly disclosed and excluded
    assert_eq!(draft.excluded_non_billable_time_entries, vec![t_nonbill.time_entry.clone()]);
    assert!(draft.other_unbilled_billable_time_entries.is_empty());
    assert_eq!(draft.included_time_entries.len(), 3);
    assert!(draft.included_time_entries.contains(&t1.time_entry));
    assert!(draft.included_time_entries.contains(&t2.time_entry));
    assert!(draft.included_time_entries.contains(&t3.time_entry));

    // 5. Read-only project_summary must not modify a single byte of the pile
    let before = fs::read(&h.pile).unwrap();
    let summary = h.billing.project_summary(project_id).unwrap();
    assert_eq!(fs::read(&h.pile).unwrap(), before);
    assert_eq!(summary.billable_hours_active, "18.5");
    assert_eq!(summary.non_billable_hours_active, "2");
    assert_eq!(summary.unbilled_billable_hours_active, "0");
    assert_eq!(summary.quotes.len(), 1);
    assert_eq!(summary.drafts.len(), 1);
    assert_eq!(summary.drafts[0].gross_eur, "5497.80 EUR");

    // 6. Double-billing guard: re-drafting the same time entries refuses unless superseding
    let err = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-29".into(),
            draft_label: Some("Accidental duplicate".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t1.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("already included in active draft"),
        "unexpected error: {err:#}"
    );

    // 7. Superseding the prior draft allows re-drafting cleanly and marks the old draft inactive
    let revised = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-29".into(),
            draft_label: Some("Pilot Draft v2".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&draft.draft)],
        })
        .unwrap();
    assert!(revised.active);
    assert_eq!(revised.gross_eur, "5497.80 EUR");
    let summary_after = h.billing.project_summary(project_id).unwrap();
    assert_eq!(summary_after.drafts.len(), 2);
    let old_view = summary_after
        .drafts
        .iter()
        .find(|d| d.draft == draft.draft)
        .unwrap();
    assert!(!old_view.active);
}

#[test]
fn exact_rationals_discounts_mixed_vat_and_refusals_behave_honestly() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Print & Editorial — Mixed VAT".into(),
            customer_label: "Beispiel Verlag".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let project_id = id_from_hex(&proj.project);

    // Mixed VAT (7% licensing + 19% consulting) + 10% discount + fractional 1/3 hour
    let quote = h
        .billing
        .add_quote(NewQuote {
            project: project_id,
            quote_date: "2026-11-01".into(),
            label: None,
            lines: vec![
                NewQuoteLine {
                    description: "Editorial rights (7% reduced VAT, 10% discount)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Pauschal".into(),
                    unit_price_eur: "1000.00".into(),
                    tax_rate_percent: "7".into(),
                    discount_percent: Some("10".into()),
                },
                NewQuoteLine {
                    description: "Design consulting (19% VAT)".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "2".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "100.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let quote_id = id_from_hex(&quote.quote);
    let tm_line = id_from_hex(&quote.lines[1].id);

    // 1/3 hour @ 100.00 EUR = 100/3 EUR (33.3333... EUR -> rounds to 33.33 EUR)
    let t_frac = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(tm_line),
            service_date: "2026-11-05".into(),
            hours: "1/3".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Short review call (20 minutes)".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    // Unlinked time entry with explicit rate but NO VAT -> must refuse without default_tax_rate_percent
    let t_unlinked = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: None,
            service_date: "2026-11-06".into(),
            hours: "1".into(),
            billable: true,
            hourly_rate_eur: Some("95.00".into()),
            performer: worker,
            note: "Ad-hoc prepress check".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let err_no_vat = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_unlinked.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_no_vat:#}").contains("refusing to guess VAT rate"),
        "unexpected error: {err_no_vat:#}"
    );

    // Draft with fixed (900.00 @ 7% -> 63.00 tax) + 1/3 h (33.333... -> 33.33 @ 19% -> 6.33 tax)
    let draft = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-10".into(),
            draft_label: Some("Mixed VAT fractional draft".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_frac.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(draft.tax_breakdown.len(), 2);
    assert_eq!(draft.net_eur, "933.33 EUR");
    assert_eq!(draft.tax_eur, "69.33 EUR"); // 63.00 + round(33.33 * 0.19 = 6.3327) = 69.33
    assert_eq!(draft.gross_eur, "1002.66 EUR");
    assert_ne!(draft.rounding_delta_eur, "0.00 EUR");
    assert_eq!(draft.other_unbilled_billable_time_entries, vec![t_unlinked.time_entry]);

    // Open-world contradiction guard: inject a conflicting unit_price directly on tm_line
    let conflict_price = Amount::<Euro>::from_minor(15000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            store.commit(
                col,
                signer,
                entity! { ExclusiveId::force_ref(&tm_line) @ line::unit_price: conflict_price },
            )?;
            Ok(())
        })
        .unwrap();

    // Read-only project_summary must stay open-world: keep unrelated time entries and intact
    // drafts readable while surfacing the contradictory quote price in diagnostics.
    let summary_with_conflict = h.billing.project_summary(project_id).unwrap();
    assert_eq!(summary_with_conflict.time_entries.len(), 2);
    assert_eq!(summary_with_conflict.drafts.len(), 1);
    assert_eq!(summary_with_conflict.drafts[0].gross_eur, "1002.66 EUR");
    assert!(
        summary_with_conflict
            .diagnostics
            .iter()
            .any(|d| d.contains("contradictory") && d.contains("unit_price")),
        "expected contradictory unit_price diagnostic, got {:?}",
        summary_with_conflict.diagnostics
    );

    // Billing/writing path MUST still refuse the contradictory quote line loudly.
    let err_conflict = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-11".into(),
            draft_label: Some("Must refuse conflict".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_frac.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&draft.draft)],
        })
        .unwrap_err();
    assert!(
        format!("{err_conflict:#}").contains("contradictory"),
        "expected contradictory unit_price error, got {err_conflict:#}"
    );
}

#[test]
fn fixed_line_double_billing_non_hourly_units_and_superseded_time_lineage_are_guarded() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Review Guards Fixture".into(),
            customer_label: "Guard Beispiel GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let project_id = id_from_hex(&proj.project);

    let quote = h
        .billing
        .add_quote(NewQuote {
            project: project_id,
            quote_date: "2026-11-01".into(),
            label: Some("Quote v1".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Fixed workshop fee".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Pauschal".into(),
                    unit_price_eur: "1500.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Senior consulting (day rate)".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "3".into(),
                    unit: "Tag".into(),
                    unit_price_eur: "800.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Development (hourly)".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "10".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "120.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let quote_id = id_from_hex(&quote.quote);
    let day_line = id_from_hex(&quote.lines[1].id);
    let hour_line = id_from_hex(&quote.lines[2].id);

    // (1) Fixed-only draft succeeds once, second fixed-only call refuses without supersedes
    let d_fixed = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-10".into(),
            draft_label: Some("Fixed Draft 1".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d_fixed.net_eur, "1500.00 EUR");

    let err_fixed_dup = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-11".into(),
            draft_label: Some("Fixed Draft Duplicate".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_fixed_dup:#}").contains("already included in active draft"),
        "expected fixed double-bill refusal, got {err_fixed_dup:#}"
    );

    // Superseding d_fixed permits re-drafting the fixed line cleanly
    let d_fixed_v2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-12".into(),
            draft_label: Some("Fixed Draft 2".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&d_fixed.draft)],
        })
        .unwrap();
    assert_eq!(d_fixed_v2.net_eur, "1500.00 EUR");

    // (2) 8 hours booked against an 800 EUR/Tag quote line MUST refuse (never 8 * 800 = 6400 EUR!)
    let t_day_mismatch = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(day_line),
            service_date: "2026-11-13".into(),
            hours: "8".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Full workshop day booked in hours against day-rate line".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let err_unit = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-14".into(),
            draft_label: None,
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_day_mismatch.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_unit:#}").contains("not an hourly unit"),
        "expected non-hourly unit refusal, got {err_unit:#}"
    );

    // Explicit hourly_rate_eur override succeeds and bills in "Std." (8 h * 100 EUR = 800 EUR)
    let t_day_override = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(day_line),
            service_date: "2026-11-13".into(),
            hours: "8".into(),
            billable: true,
            hourly_rate_eur: Some("100.00".into()),
            performer: worker,
            note: "Corrected with explicit hourly rate".into(),
            actor,
            supersedes: vec![id_from_hex(&t_day_mismatch.time_entry)],
        })
        .unwrap();
    let d_override = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-14".into(),
            draft_label: Some("Explicit hourly override".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_day_override.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d_override.lines[0].unit, "Std.");
    assert_eq!(d_override.net_eur, "800.00 EUR");

    // (3) Correcting an already-billed time entry via supersedes must NOT allow both versions on active drafts
    let t_orig = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-15".into(),
            hours: "4".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Initial implementation".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d_time_v1 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-16".into(),
            draft_label: Some("Time Draft v1".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_orig.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d_time_v1.net_eur, "480.00 EUR");

    // Correct t_orig (4 h -> 5 h) via supersedes
    let t_corr = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-15".into(),
            hours: "5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Corrected hours 4 -> 5".into(),
            actor,
            supersedes: vec![id_from_hex(&t_orig.time_entry)],
        })
        .unwrap();

    // Attempting to draft t_corr WITHOUT superseding d_time_v1 must refuse!
    let err_lineage = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-17".into(),
            draft_label: Some("Unlawful duplicate".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_corr.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_lineage:#}").contains("supersedes lineage"),
        "expected supersedes lineage double-bill refusal, got {err_lineage:#}"
    );

    // Even automatic selection (time_entries: None) must NOT silently draft t_corr while d_time_v1 is active
    let err_auto = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-17".into(),
            draft_label: Some("Auto duplicate check".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_auto:#}").contains("zero billable lines"),
        "expected zero unbilled lines while d_time_v1 is active, got {err_auto:#}"
    );

    // Superseding d_time_v1 cleanly drafts the corrected 5 h (600.00 EUR)
    let d_time_v2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-17".into(),
            draft_label: Some("Time Draft v2".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&d_time_v1.draft)],
        })
        .unwrap();
    assert_eq!(d_time_v2.net_eur, "600.00 EUR");
    assert_eq!(d_time_v2.included_time_entries, vec![t_corr.time_entry]);
}

#[test]
fn forked_time_corrections_unavailable_blobs_and_cent_reconciliation() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    // -------------------------------------------------------------------------
    // A. Forked time-entry corrections vs genuinely independent bookings
    // -------------------------------------------------------------------------
    let proj_fork = h
        .billing
        .add_project(NewProject {
            title: "Fork & Lineage Guard Project".into(),
            customer_label: "Lineage Beispiel GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let project_id = id_from_hex(&proj_fork.project);

    let quote = h
        .billing
        .add_quote(NewQuote {
            project: project_id,
            quote_date: "2026-11-01".into(),
            label: Some("Hourly Quote".into()),
            lines: vec![NewQuoteLine {
                description: "Engineering".into(),
                billing_mode: BillingMode::TimeAndMaterials,
                quantity: "40".into(),
                unit: "Std.".into(),
                unit_price_eur: "120.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let quote_id = id_from_hex(&quote.quote);
    let hour_line = id_from_hex(&quote.lines[0].id);

    // Book 8 h, then correct that same original twice -> 7 h and 6 h (both active forks)
    let t0 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-05".into(),
            hours: "8".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "API integration".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t1 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-05".into(),
            hours: "7".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "API integration (correction A: 7 h)".into(),
            actor,
            supersedes: vec![id_from_hex(&t0.time_entry)],
        })
        .unwrap();
    let t2 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-05".into(),
            hours: "6".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "API integration (correction B: 6 h)".into(),
            actor,
            supersedes: vec![id_from_hex(&t0.time_entry)],
        })
        .unwrap();

    // Two genuinely independent bookings (identical date/performer/quote_line, no shared lineage)
    let b1 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-06".into(),
            hours: "2".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Pair review".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let b2 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-06".into(),
            hours: "3".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Pair review".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    // Summary must keep BOTH corrections visible, flag the fork in diagnostics, and NOT sum 7+6=13
    let summary_fork = h.billing.project_summary(project_id).unwrap();
    let t1_sum = summary_fork
        .time_entries
        .iter()
        .find(|e| e.id == t1.time_entry)
        .unwrap();
    let t2_sum = summary_fork
        .time_entries
        .iter()
        .find(|e| e.id == t2.time_entry)
        .unwrap();
    assert!(t1_sum.active);
    assert!(t2_sum.active);
    assert_eq!(t1_sum.supersedes, vec![t0.time_entry.clone()]);
    assert_eq!(t2_sum.supersedes, vec![t0.time_entry.clone()]);
    assert_eq!(summary_fork.billable_hours_active, "5"); // only unambiguous b1+b2
    assert!(
        summary_fork
            .diagnostics
            .iter()
            .any(|d| d.contains("forked active time-entry lineage")),
        "expected fork diagnostic, got {:?}",
        summary_fork.diagnostics
    );

    // Automatic selection MUST refuse while the fork is unresolved (never bills 7 + 6 = 13 h)
    let err_auto_fork = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-10".into(),
            draft_label: Some("Auto fork refusal".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_auto_fork:#}").contains("forked active revisions"),
        "expected auto fork refusal, got {err_auto_fork:#}"
    );

    // Explicit selection of BOTH sibling corrections MUST refuse
    let err_explicit_fork = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-10".into(),
            draft_label: Some("Explicit fork refusal".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![
                id_from_hex(&t1.time_entry),
                id_from_hex(&t2.time_entry),
            ]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_explicit_fork:#}").contains("same supersedes lineage"),
        "expected explicit sibling refusal, got {err_explicit_fork:#}"
    );

    // Explicit selection of two genuinely independent bookings MUST succeed (2 + 3 = 5 h -> 600 EUR)
    let d_indep = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-10".into(),
            draft_label: Some("Independent bookings".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![
                id_from_hex(&b1.time_entry),
                id_from_hex(&b2.time_entry),
            ]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d_indep.lines[0].quantity, "5");
    assert_eq!(d_indep.net_eur, "600.00 EUR");

    // Replacing-original-draft case: draft r0 (8 h), then fork r0 into r1 (7 h) & r2 (6 h)
    let r0 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-07".into(),
            hours: "8".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Initial workshop".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d_r0 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-11".into(),
            draft_label: Some("Original r0 draft".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&r0.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let r1 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-07".into(),
            hours: "7".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Workshop correction 7 h".into(),
            actor,
            supersedes: vec![id_from_hex(&r0.time_entry)],
        })
        .unwrap();
    let r2 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-07".into(),
            hours: "6".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Workshop correction 6 h".into(),
            actor,
            supersedes: vec![id_from_hex(&r0.time_entry)],
        })
        .unwrap();

    // Superseding d_r0 with BOTH r1 and r2 MUST refuse
    let err_replace_both = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-12".into(),
            draft_label: Some("Replace both refusal".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![
                id_from_hex(&r1.time_entry),
                id_from_hex(&r2.time_entry),
            ]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&d_r0.draft)],
        })
        .unwrap_err();
    assert!(
        format!("{err_replace_both:#}").contains("same supersedes lineage"),
        "expected replace-both refusal, got {err_replace_both:#}"
    );

    // Superseding d_r0 with automatic selection (time_entries: None) MUST also refuse while r1/r2 are forked
    let err_replace_auto = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-12".into(),
            draft_label: Some("Replace auto fork refusal".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&d_r0.draft)],
        })
        .unwrap_err();
    assert!(
        format!("{err_replace_auto:#}").contains("forked active revisions"),
        "expected replace-auto fork refusal, got {err_replace_auto:#}"
    );

    // Resolve both forks cleanly by recording one superseding revision over each pair
    let t3 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-05".into(),
            hours: "6.5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "API integration (agreed 6.5 h)".into(),
            actor,
            supersedes: vec![id_from_hex(&t1.time_entry), id_from_hex(&t2.time_entry)],
        })
        .unwrap();
    let r3 = h
        .billing
        .add_time(NewTimeEntry {
            project: project_id,
            quote_line: Some(hour_line),
            service_date: "2026-11-07".into(),
            hours: "7.5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Workshop (agreed 7.5 h)".into(),
            actor,
            supersedes: vec![id_from_hex(&r1.time_entry), id_from_hex(&r2.time_entry)],
        })
        .unwrap();

    // Now automatic selection replacing d_r0 bills exactly t3 (6.5 h) + r3 (7.5 h) = 14 h -> 1680 EUR
    let d_resolved = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: project_id,
            draft_date: "2026-11-12".into(),
            draft_label: Some("Resolved forks draft".into()),
            quote: Some(quote_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![id_from_hex(&d_r0.draft)],
        })
        .unwrap();
    assert_eq!(d_resolved.lines[0].quantity, "14");
    assert_eq!(d_resolved.net_eur, "1680.00 EUR");
    assert_eq!(d_resolved.included_time_entries.len(), 2);
    assert!(d_resolved.included_time_entries.contains(&t3.time_entry));
    assert!(d_resolved.included_time_entries.contains(&r3.time_entry));
    let summary_clean = h.billing.project_summary(project_id).unwrap();
    assert!(
        summary_clean.diagnostics.is_empty(),
        "expected zero diagnostics after resolving forks, got {:?}",
        summary_clean.diagnostics
    );
    assert_eq!(summary_clean.billable_hours_active, "19"); // 5 + 6.5 + 7.5

    // -------------------------------------------------------------------------
    // B. Unavailable text blobs refuse in create_invoice_draft (never persist placeholders)
    //    while remaining visible with diagnostics in read-only project_summary
    // -------------------------------------------------------------------------
    let proj_blob = h
        .billing
        .add_project(NewProject {
            title: "Missing Blob Guard Project".into(),
            customer_label: "Blob Beispiel GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let proj_blob_id = id_from_hex(&proj_blob.project);
    let absent_desc: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0x55; 32]);
    let absent_note: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0x66; 32]);

    let ghost_quote_id = genid();
    let ghost_qline_id = genid();
    let ghost_time_id = genid();
    let qdate = CivilDate::parse("2026-11-01").unwrap();
    let eur_100 = Amount::<Euro>::from_minor(10000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &ghost_quote_id @
                metadata::tag: KIND_QUOTE,
                sales::project: proj_blob_id,
                civil_date: &qdate,
            };
            change += entity! { &ghost_qline_id @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: ghost_quote_id.id,
                revolver::position: 1i128,
                line::description: absent_desc,
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_100,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_100,
            };
            change += entity! { &ghost_time_id @
                metadata::tag: KIND_TIME_RECORD,
                booking::project: proj_blob_id,
                civil_date: &qdate,
                booking::quantity: Ratio::from_integer(2i128),
                booking::billable: true,
                booking::unit_price: eur_100,
                booking::note: absent_note,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();

    let err_missing_qdesc = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_blob_id,
            draft_date: "2026-11-15".into(),
            draft_label: Some("Must refuse missing quote desc".into()),
            quote: Some(ghost_quote_id.id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_missing_qdesc:#}").contains("unavailable text blob"),
        "expected unavailable quote description refusal, got {err_missing_qdesc:#}"
    );

    let err_missing_tnote = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_blob_id,
            draft_date: "2026-11-15".into(),
            draft_label: Some("Must refuse missing time note".into()),
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![ghost_time_id.id]),
            default_tax_rate_percent: Some("19".into()),
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_missing_tnote:#}").contains("unavailable text blob"),
        "expected unavailable time note refusal, got {err_missing_tnote:#}"
    );

    let summary_blob = h.billing.project_summary(proj_blob_id).unwrap();
    assert!(summary_blob.drafts.is_empty());
    assert_eq!(summary_blob.quotes.len(), 1);
    assert_eq!(summary_blob.time_entries.len(), 1);
    assert!(
        summary_blob.quotes[0].lines[0]
            .description
            .contains("[unavailable text attachment"),
        "expected placeholder marker in read-only summary, got {:?}",
        summary_blob.quotes[0].lines[0].description
    );
    assert!(
        summary_blob
            .diagnostics
            .iter()
            .filter(|d| d.contains("unavailable text blob"))
            .count()
            >= 2,
        "expected >=2 unavailable-blob diagnostics, got {:?}",
        summary_blob.diagnostics
    );

    // -------------------------------------------------------------------------
    // C. Cent-reconciled displayed line sums (two €0.005 lines at 0% VAT)
    // -------------------------------------------------------------------------
    let proj_round = h
        .billing
        .add_project(NewProject {
            title: "Half-Cent Reconciliation Project".into(),
            customer_label: "Rounding Beispiel GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let proj_round_id = id_from_hex(&proj_round.project);

    let q_half = h
        .billing
        .add_quote(NewQuote {
            project: proj_round_id,
            quote_date: "2026-11-01".into(),
            label: Some("Two half-cent lines".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Half-cent item A".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stk.".into(),
                    unit_price_eur: "0.005".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Half-cent item B".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stk.".into(),
                    unit_price_eur: "0.005".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(q_half.lines[0].net_eur, "0.01 EUR");
    assert_eq!(q_half.lines[1].net_eur, "0.01 EUR");
    assert_eq!(q_half.net_exact_eur, "0.01 EUR");
    assert_eq!(q_half.net_eur, "0.02 EUR");
    assert_eq!(q_half.tax_eur, "0.00 EUR");
    assert_eq!(q_half.gross_eur, "0.02 EUR");

    let d_half = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_round_id,
            draft_date: "2026-11-20".into(),
            draft_label: Some("Half-cent draft".into()),
            quote: Some(id_from_hex(&q_half.quote)),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d_half.lines[0].net_exact_eur, "0.005 EUR");
    assert_eq!(d_half.lines[0].net_eur, "0.01 EUR");
    assert_eq!(d_half.lines[1].net_exact_eur, "0.005 EUR");
    assert_eq!(d_half.lines[1].net_eur, "0.01 EUR");
    assert_eq!(d_half.net_exact_eur, "0.01 EUR");
    assert_eq!(d_half.gross_exact_eur, "0.01 EUR");
    assert_eq!(d_half.tax_breakdown[0].net_eur, "0.02 EUR");
    assert_eq!(d_half.net_eur, "0.02 EUR");
    assert_eq!(d_half.tax_eur, "0.00 EUR");
    assert_eq!(d_half.gross_eur, "0.02 EUR");
    assert_eq!(d_half.rounding_delta_eur, "0.01 EUR");
}

#[test]
fn astra_r4_followup_raw_fork_scalar_and_single_quote_line_lookup() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    // -------------------------------------------------------------------------
    // Finding (2): Raw-lineage fork check before summary skip.
    // An 8h booking superseded by BOTH a readable 7h tip AND a sibling with
    // conflicting booking::quantity must NOT include 7h in active/unbilled
    // hour scalars in project_summary (matching auto-draft's refusal).
    // -------------------------------------------------------------------------
    let proj_fork = h
        .billing
        .add_project(NewProject {
            title: "Raw Fork Scalar Project".into(),
            customer_label: "Fork Beispiel GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let proj_fork_id = id_from_hex(&proj_fork.project);

    let t_orig = h
        .billing
        .add_time(NewTimeEntry {
            project: proj_fork_id,
            quote_line: None,
            service_date: "2026-11-10".into(),
            hours: "8".into(),
            billable: true,
            hourly_rate_eur: Some("100.00".into()),
            performer: worker,
            note: "Initial 8h booking".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t_orig_id = id_from_hex(&t_orig.time_entry);

    let t_good = h
        .billing
        .add_time(NewTimeEntry {
            project: proj_fork_id,
            quote_line: None,
            service_date: "2026-11-10".into(),
            hours: "7".into(),
            billable: true,
            hourly_rate_eur: Some("100.00".into()),
            performer: worker,
            note: "Readable 7h correction".into(),
            actor,
            supersedes: vec![t_orig_id],
        })
        .unwrap();

    // Inject a second active sibling correction carrying conflicting booking::quantity (6h and 9h).
    let t_conflict = genid();
    let tdate = CivilDate::parse("2026-11-10").unwrap();
    let eur_100 = Amount::<Euro>::from_minor(10000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &t_conflict @
                metadata::tag: KIND_TIME_RECORD,
                booking::project: proj_fork_id,
                civil_date: &tdate,
                booking::quantity: Ratio::from_integer(6i128),
                booking::billable: true,
                booking::unit_price: eur_100,
                booking::note: "Conflicting sibling correction",
                metadata::supersedes: t_orig_id,
            };
            change += entity! { &t_conflict @
                booking::quantity: Ratio::from_integer(9i128),
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();

    let summary_fork = h.billing.project_summary(proj_fork_id).unwrap();
    assert_eq!(summary_fork.billable_hours_active, "0");
    assert_eq!(summary_fork.unbilled_billable_hours_active, "0");
    assert!(
        summary_fork
            .time_entries
            .iter()
            .any(|t| t.id == t_good.time_entry),
        "readable sibling should remain visible in time_entries"
    );
    assert!(
        summary_fork
            .diagnostics
            .iter()
            .any(|d| d.contains("skipped due to open-world conflict")),
        "expected skipped conflicting sibling diagnostic, got {:?}",
        summary_fork.diagnostics
    );
    assert!(
        summary_fork
            .diagnostics
            .iter()
            .any(|d| d.contains("forked active time-entry lineage")),
        "expected forked-lineage diagnostic, got {:?}",
        summary_fork.diagnostics
    );
    let err_auto = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_fork_id,
            draft_date: "2026-11-15".into(),
            draft_label: Some("Must refuse forked conflicting sibling".into()),
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: Some("19".into()),
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        format!("{err_auto:#}").contains("hours"),
        "expected auto-draft refusal on conflicting sibling hours, got {err_auto:#}"
    );

    // -------------------------------------------------------------------------
    // Finding (3): Single-line strict lookup on time-only drafts.
    // A time entry linked to a fully readable T&M quote line must bill cleanly
    // when quote: None even if an unused sibling line on the same quote has an
    // unavailable description blob.
    // -------------------------------------------------------------------------
    let proj_qline = h
        .billing
        .add_project(NewProject {
            title: "Single Quote Line Lookup Project".into(),
            customer_label: "Line Beispiel GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let proj_qline_id = id_from_hex(&proj_qline.project);

    let q_mixed = genid();
    let ql_readable = genid();
    let ql_missing_sibling = genid();
    let absent_desc: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0x77; 32]);
    let eur_120 = Amount::<Euro>::from_minor(12000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    let eur_500 = Amount::<Euro>::from_minor(50000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &q_mixed @
                metadata::tag: KIND_QUOTE,
                sales::project: proj_qline_id,
                civil_date: &tdate,
            };
            change += entity! { &ql_readable @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_mixed.id,
                revolver::position: 1i128,
                line::description: "Engineering support (readable)",
                billing_mode: BILLING_TIME_AND_MATERIALS,
                line::quantity: Ratio::from_integer(10i128),
                unit_label: "Std.",
                line::unit_price: eur_120,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_120,
            };
            change += entity! { &ql_missing_sibling @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_mixed.id,
                revolver::position: 2i128,
                line::description: absent_desc,
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();

    let t_linked = h
        .billing
        .add_time(NewTimeEntry {
            project: proj_qline_id,
            quote_line: Some(ql_readable.id),
            service_date: "2026-11-12".into(),
            hours: "3".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Time booked on readable line while sibling blob is absent".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    let draft_ok = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_qline_id,
            draft_date: "2026-11-15".into(),
            draft_label: Some("Time-only draft unaffected by unused sibling blob".into()),
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_linked.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(draft_ok.lines.len(), 1);
    assert_eq!(draft_ok.lines[0].description, "Engineering support (readable)");
    assert_eq!(draft_ok.lines[0].quantity, "3");
    assert_eq!(draft_ok.lines[0].unit, "Std.");
    assert_eq!(draft_ok.net_eur, "360.00 EUR");
}

#[test]
fn d51d5287_boundaries_unused_quote_line_blob_and_untagged_predecessor_fork() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;
    let tdate = CivilDate::parse("2026-11-12").unwrap();

    // Boundary 1 (Astra 93f693fd): quote=Some with include_fixed_quote_lines=false must NOT
    // fail on an unavailable description blob on an unused fixed sibling line.
    let proj_q = h
        .billing
        .add_project(NewProject {
            title: "Named Quote Time-Only Boundary".into(),
            customer_label: "Boundary Client".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let proj_q_id = id_from_hex(&proj_q.project);

    let q_mixed = genid();
    let ql_tm = genid();
    let ql_unused_fixed = genid();
    let absent_desc: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0x88; 32]);
    let eur_120 = Amount::<Euro>::from_minor(12000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    let eur_500 = Amount::<Euro>::from_minor(50000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &q_mixed @
                metadata::tag: KIND_QUOTE,
                sales::project: proj_q_id,
                civil_date: &tdate,
            };
            change += entity! { &ql_tm @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_mixed.id,
                revolver::position: 1i128,
                line::description: "Engineering support (readable)",
                billing_mode: BILLING_TIME_AND_MATERIALS,
                line::quantity: Ratio::from_integer(10i128),
                unit_label: "Std.",
                line::unit_price: eur_120,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_120,
            };
            change += entity! { &ql_unused_fixed @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_mixed.id,
                revolver::position: 2i128,
                line::description: absent_desc,
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();

    let t_linked = h
        .billing
        .add_time(NewTimeEntry {
            project: proj_q_id,
            quote_line: Some(ql_tm.id),
            service_date: "2026-11-12".into(),
            hours: "3".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Time entry with explicit quote=Some and fixed lines off".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    let draft_named_quote = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_q_id,
            draft_date: "2026-11-15".into(),
            draft_label: Some("Named-quote time-only draft".into()),
            quote: Some(q_mixed.id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_linked.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .expect("quote=Some with include_fixed_quote_lines=false must not fail on unused fixed line blob");
    assert_eq!(draft_named_quote.net_eur, "360.00 EUR");
    assert_eq!(draft_named_quote.lines.len(), 1);

    // Boundary 2 (Astra 93f693fd): partial import where two active time-record tips
    // both supersede the same predecessor whose own KIND_TIME_RECORD tag is absent
    // must still be recognized as one forked lineage (excluded from scalar hours & auto-billing).
    let proj_fork = h
        .billing
        .add_project(NewProject {
            title: "Partial Import Untagged Predecessor".into(),
            customer_label: "Boundary Client".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let proj_fork_id = id_from_hex(&proj_fork.project);

    let untagged_pred = genid();
    let tip_a = genid();
    let tip_b = genid();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &tip_a @
                metadata::tag: KIND_TIME_RECORD,
                booking::project: proj_fork_id,
                civil_date: &tdate,
                booking::quantity: Ratio::from_integer(7i128),
                booking::billable: true,
                booking::unit_price: eur_120,
                booking::note: "Correction A over untagged predecessor",
                metadata::supersedes: untagged_pred.id,
            };
            change += entity! { &tip_b @
                metadata::tag: KIND_TIME_RECORD,
                booking::project: proj_fork_id,
                civil_date: &tdate,
                booking::quantity: Ratio::from_integer(6i128),
                booking::billable: true,
                booking::unit_price: eur_120,
                booking::note: "Correction B over untagged predecessor",
                metadata::supersedes: untagged_pred.id,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();

    let summary = h.billing.project_summary(proj_fork_id).unwrap();
    assert_eq!(
        summary.billable_hours_active, "0",
        "two tips sharing an untagged predecessor must be excluded as forked: {:?}",
        summary.diagnostics
    );
    assert!(
        summary
            .diagnostics
            .iter()
            .any(|d| d.contains("forked active time-entry lineage")),
        "expected forked lineage diagnostic: {:?}",
        summary.diagnostics
    );
    let err = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: proj_fork_id,
            draft_date: "2026-11-16".into(),
            draft_label: None,
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: None,
            default_tax_rate_percent: Some("19".into()),
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("forked active revisions"),
        "expected auto-select fork refusal, got: {err:#}"
    );
}

#[test]
fn billing_slice2_note_selective_fixed_cross_revision_and_vat_override_guards() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Slice 2 Guard Suite".into(),
            customer_label: "Hanseatische Beispiel GmbH".into(),
            customer: None,
            project_ref: Some("P-S2".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&proj.project);

    // 1. Note line guards: non-zero qty, price, tax, or discount must be refused.
    for (qty, price, tax, disc) in [
        ("1", "0.00", "0", None),
        ("0", "10.00", "0", None),
        ("0", "0.00", "19", None),
        ("0", "0.00", "0", Some("5")),
    ] {
        assert!(
            h.billing
                .add_quote(NewQuote {
                    project: pid,
                    quote_date: "2026-11-01".into(),
                    label: None,
                    lines: vec![NewQuoteLine {
                        description: "Invalid note".into(),
                        billing_mode: BillingMode::Note,
                        quantity: qty.into(),
                        unit: String::new(),
                        unit_price_eur: price.into(),
                        tax_rate_percent: tax.into(),
                        discount_percent: disc.map(str::to_owned),
                    }],
                    actor,
                    supersedes: vec![],
                })
                .is_err(),
            "invalid note line ({qty}, {price}, {tax}, {disc:?}) must fail"
        );
    }

    // 2. Valid net-only quote with Note line (blank unit), two Fixed lines, and 0-hour T&M rate-card.
    let q1 = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some("AN-S2 v1".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Abschnitt 1 — Leistungsumfang".into(),
                    billing_mode: BillingMode::Note,
                    quantity: "0".into(),
                    unit: String::new(),
                    unit_price_eur: "0.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Paket A".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "800.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Paket B".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "400.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Optionale Zusatzstunden".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "0".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "120.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(q1.net_eur, "1200.00 EUR");
    assert_eq!(q1.tax_eur, "0.00 EUR");
    let q1_id = id_from_hex(&q1.quote);
    let note_lid = id_from_hex(&q1.lines[0].id);
    let fixed_a = id_from_hex(&q1.lines[1].id);
    let fixed_b = id_from_hex(&q1.lines[2].id);
    let tm_ratecard = id_from_hex(&q1.lines[3].id);

    // Linking time to a Note line must fail.
    assert!(h
        .billing
        .add_time(NewTimeEntry {
            project: pid,
            quote_line: Some(note_lid),
            service_date: "2026-11-05".into(),
            hours: "1".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Should fail on note line".into(),
            actor,
            supersedes: vec![],
        })
        .is_err());

    // Linking time to the 0-hour T&M rate-card line succeeds.
    let t_rc = h
        .billing
        .add_time(NewTimeEntry {
            project: pid,
            quote_line: Some(tm_ratecard),
            service_date: "2026-11-05".into(),
            hours: "2.5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Extra work against 0h rate card".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t_rc_id = id_from_hex(&t_rc.time_entry);

    // Unlinked time entry for tax_rate_override_percent test.
    let t_unlinked = h
        .billing
        .add_time(NewTimeEntry {
            project: pid,
            quote_line: None,
            service_date: "2026-11-06".into(),
            hours: "1".into(),
            billable: true,
            hourly_rate_eur: Some("100.00".into()),
            performer: worker,
            note: "Ad-hoc work".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t_unlinked_id = id_from_hex(&t_unlinked.time_entry);

    // 3. Ambiguous / invalid parameter combinations must be refused.
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(q1_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: Some(vec![fixed_a]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_a]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(q1_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![note_lid]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(q1_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_a, fixed_a]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(q1_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_a]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: Some("19".into()),
            tax_rate_override_percent: Some("19".into()),
            actor,
            supersedes: vec![],
        })
        .is_err());

    // 4. Draft 1: selective fixed_a (800) + rate-card time (2.5h @ 120 = 300) + unlinked (1h @ 100 = 100)
    //    with explicit 19% VAT override -> net 1200.00, tax 228.00, gross 1428.00.
    let d1 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: Some("Abschlag 1".into()),
            quote: Some(q1_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_a]),
            fixed_rollup: None,
            time_entries: Some(vec![t_rc_id, t_unlinked_id]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: Some("19".into()),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d1.net_eur, "1200.00 EUR");
    assert_eq!(d1.tax_eur, "228.00 EUR");
    assert_eq!(d1.gross_eur, "1428.00 EUR");
    assert_eq!(d1.quote_variances.len(), 1);
    assert_eq!(d1.quote_variances[0].planned_hours, "0");
    assert_eq!(d1.quote_variances[0].draft_hours, "2.5");
    assert_eq!(d1.quote_variances[0].variance_hours, "2.5");
    let d1_id = id_from_hex(&d1.draft);

    // 5. Re-billing fixed_a or all fixed lines of q1 without superseding d1 must fail.
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-12".into(),
            draft_label: None,
            quote: Some(q1_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());

    // 6. Disjoint fixed_b on the same quote q1 succeeds!
    let d2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-15".into(),
            draft_label: Some("Abschlag 2".into()),
            quote: Some(q1_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_b]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: Some("19".into()),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d2.net_eur, "400.00 EUR");
    assert_eq!(d2.tax_eur, "76.00 EUR");
    assert_eq!(d2.gross_eur, "476.00 EUR");
    let d2_id = id_from_hex(&d2.draft);

    // 7. Cross-revision fixed double-billing guard: revised quote q2 supersedes q1;
    //    billing q2's fixed line without superseding d1 & d2 must be refused,
    //    and superseding [d1, d2] succeeds.
    let q2 = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-18".into(),
            label: Some("AN-S2 v2".into()),
            lines: vec![NewQuoteLine {
                description: "Revidiertes Gesamtpaket".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "1500.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![q1_id],
        })
        .unwrap();
    let q2_id = id_from_hex(&q2.quote);
    let q2_fixed = id_from_hex(&q2.lines[0].id);

    let cross_err = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-20".into(),
            draft_label: None,
            quote: Some(q2_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![q2_fixed]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![d1_id],
        })
        .unwrap_err();
    assert!(
        cross_err.to_string().contains("another revision"),
        "expected cross-revision lineage refusal while d2 still active, got: {cross_err:#}"
    );

    let d3 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-20".into(),
            draft_label: Some("Revidierte Rechnung".into()),
            quote: Some(q2_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![q2_fixed]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![d1_id, d2_id],
        })
        .unwrap();
    assert_eq!(d3.net_eur, "1500.00 EUR");
    assert_eq!(d3.tax_eur, "285.00 EUR");
    assert_eq!(d3.gross_eur, "1785.00 EUR");
}

#[test]
fn billing_slice3_fixed_rollup_mixed_vat_and_partial_storno_time_release_guards() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Slice 3 Rollup & Partial Credit Guards".into(),
            customer_label: "Bremerhaven Beispiel GmbH".into(),
            customer: None,
            project_ref: Some("P-S3".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&proj.project);

    // Quote with mixed VAT fixed lines (19% + 7%) and one T&M line (19%).
    let q = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some("AN-S3-MIX".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Beratung (19%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "500.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Lizenz/Buchanteil (7%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "200.00".into(),
                    tax_rate_percent: "7".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Entwicklung (19%)".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "4".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "100.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let qid = id_from_hex(&q.quote);
    let fixed_19 = id_from_hex(&q.lines[0].id);
    let tm_line = id_from_hex(&q.lines[2].id);

    let t1 = h
        .billing
        .add_time(NewTimeEntry {
            project: pid,
            quote_line: Some(tm_line),
            service_date: "2026-11-05".into(),
            hours: "3".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Initial implementation".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t1_id = id_from_hex(&t1.time_entry);

    // 1. Mixed-VAT rollup without tax_rate_override_percent must be refused.
    let mixed_err = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(qid),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: Some(FixedRollup {
                description: "Gesamtpaket".into(),
                unit: "Stück".into(),
            }),
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap_err();
    assert!(
        mixed_err.to_string().contains("distinct VAT rates"),
        "expected mixed-VAT rollup refusal, got: {mixed_err:#}"
    );

    // Rollup with zero fixed lines selected must be refused.
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: None,
            quote: Some(qid),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: Some(FixedRollup {
                description: "Gesamtpaket".into(),
                unit: "Stück".into(),
            }),
            time_entries: Some(vec![t1_id]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());

    // 2. Draft 1 bills fixed_19 (500 EUR) + t1 (3h @ 100 = 300 EUR) = 800 net / 952 gross.
    let d1 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: Some("RE-1".into()),
            quote: Some(qid),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_19]),
            fixed_rollup: None,
            time_entries: Some(vec![t1_id]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d1.lines.len(), 2);
    assert_eq!(d1.net_eur, "800.00 EUR");
    let d1_id = id_from_hex(&d1.draft);
    let d1_tm_dl = id_from_hex(
        &d1.lines
            .iter()
            .find(|l| l.billing_mode == BillingMode::TimeAndMaterials)
            .unwrap()
            .id,
    );

    // Empty reason on credit note must be refused.
    assert!(h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d1_id,
            credit_date: "2026-11-12".into(),
            credit_label: None,
            reason: "   ".into(),
            draft_lines: Some(vec![d1_tm_dl]),
            actor,
            supersedes: vec![],
        })
        .is_err());

    // 3. Partial credit note crediting ONLY the T&M draft line (300 EUR net):
    let cn_partial = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d1_id,
            credit_date: "2026-11-12".into(),
            credit_label: Some("GS-PART-1".into()),
            reason: "Teilstorno Stundenposition".into(),
            draft_lines: Some(vec![d1_tm_dl]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(cn_partial.credited_net_eur, "300.00 EUR");
    assert_eq!(cn_partial.credited_tax_eur, "57.00 EUR");
    assert_eq!(cn_partial.credited_gross_eur, "357.00 EUR");

    // Superseding d1 while an active credit note references d1 must be refused (anti-double-cancellation).
    let sup_err = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-13".into(),
            draft_label: None,
            quote: Some(qid),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_19]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![d1_id],
        })
        .unwrap_err();
    assert!(
        sup_err.to_string().contains("active credit note"),
        "expected refusal when superseding a credited draft, got: {sup_err:#}"
    );

    // fixed_19 was NOT credited, so trying to re-bill fixed_19 must STILL be refused!
    assert!(h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-14".into(),
            draft_label: None,
            quote: Some(qid),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_19]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .is_err());

    // t1 WAS credited by cn_partial, so re-billing t1 on Draft 2 succeeds!
    let d2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-14".into(),
            draft_label: Some("RE-2 (re-billed hours)".into()),
            quote: Some(qid),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![t1_id]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(d2.net_eur, "300.00 EUR");

    // Summary: active drafts = 800 + 300 = 1100, active credits = 300, net_after_credits = 800.00 EUR!
    let summary = h.billing.project_summary(pid).unwrap();
    assert_eq!(summary.active_drafts_net_eur, "1100.00 EUR");
    assert_eq!(summary.active_credits_net_eur, "300.00 EUR");
    assert_eq!(summary.net_after_credits_eur, "800.00 EUR");
    assert!(summary.diagnostics.is_empty(), "{:?}", summary.diagnostics);
}

#[test]
fn credit_note_cumulative_per_rate_vat_rounding_prevents_overcredit_and_handles_revisions() {
    let h = Harness::new();
    let actor = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Cumulative VAT Credit Rounding".into(),
            customer_label: "Rounding Client GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&proj.project);

    // Astra 8e7d6aaa counterexample: two 0.03 EUR net lines at 19% VAT ->
    // invoice net 0.06 EUR, VAT round(0.0114) = 0.01 EUR, gross 0.07 EUR.
    let q = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some("AN-ROUND".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Tiny line 1".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Tiny line 2".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let qid = id_from_hex(&q.quote);

    let inv = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-ROUND".into()),
            quote: Some(qid),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(inv.net_eur, "0.06 EUR");
    assert_eq!(inv.tax_eur, "0.01 EUR");
    assert_eq!(inv.gross_eur, "0.07 EUR");
    let inv_id = id_from_hex(&inv.draft);
    let dl1 = id_from_hex(&inv.lines[0].id);
    let dl2 = id_from_hex(&inv.lines[1].id);

    // Partial credit 1 on line 1 (0.03 EUR @ 19% -> cumulative VAT 0.01 EUR).
    let cn1 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-1".into()),
            reason: "Credit line 1".into(),
            draft_lines: Some(vec![dl1]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(cn1.credited_net_eur, "0.03 EUR");
    assert_eq!(cn1.credited_tax_eur, "0.01 EUR");
    assert_eq!(cn1.credited_gross_eur, "0.04 EUR");
    let cn1_id = id_from_hex(&cn1.credit_note);

    // Partial credit 2 on line 2 (cumulative net 0.06 EUR -> cumulative VAT 0.01 EUR -> delta VAT 0.00 EUR!).
    let cn2 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-07".into(),
            credit_label: Some("GS-2".into()),
            reason: "Credit line 2".into(),
            draft_lines: Some(vec![dl2]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(cn2.credited_net_eur, "0.03 EUR");
    assert_eq!(
        cn2.credited_tax_eur, "0.00 EUR",
        "second partial credit must not overcredit cumulative VAT beyond original 0.01 EUR"
    );
    assert_eq!(cn2.credited_gross_eur, "0.03 EUR");

    // Read-back via project_summary must preserve exact per-credit-note cumulative VAT.
    let summary = h.billing.project_summary(pid).unwrap();
    let s_cn1 = summary
        .credit_notes
        .iter()
        .find(|c| c.credit_note == cn1.credit_note)
        .unwrap();
    let s_cn2 = summary
        .credit_notes
        .iter()
        .find(|c| c.credit_note == cn2.credit_note)
        .unwrap();
    assert_eq!(s_cn1.credited_gross_eur, "0.04 EUR");
    assert_eq!(s_cn2.credited_gross_eur, "0.03 EUR");
    assert_eq!(summary.net_after_credits_eur, "0.00 EUR");

    // Credit revision: CN3 supersedes CN1 (re-crediting line 1 while CN2 remains active with 0.00 VAT).
    // Cumulative VAT for 0.06 EUR is 0.01 EUR; remaining CN2 holds 0.00 -> CN3 receives 0.01 EUR.
    let cn3 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-08".into(),
            credit_label: Some("GS-1-rev".into()),
            reason: "Revised wording for line 1 credit".into(),
            draft_lines: Some(vec![dl1]),
            actor,
            supersedes: vec![cn1_id],
        })
        .unwrap();
    assert_eq!(cn3.credited_tax_eur, "0.01 EUR");
    assert_eq!(cn3.credited_gross_eur, "0.04 EUR");

    // 4-line case (3 x 0.03 EUR + 1 x 0.01 EUR at 19%):
    // CN_a (0.03 -> VAT 0.01), CN_b (0.03 -> VAT 0.00), CN_c (0.03 -> VAT 0.01).
    // Attempting to supersede CN_b (0.00 VAT) with the 0.01 EUR line leaves CN_a + CN_c
    // holding 0.02 VAT while cumulative 0.07 EUR warrants only 0.01 VAT -> must REFUSE!
    let q4 = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-10".into(),
            label: Some("AN-ROUND-4".into()),
            lines: vec![
                NewQuoteLine {
                    description: "L1".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "L2".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "L3".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "L4".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.01".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv4 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-11".into(),
            draft_label: Some("RE-ROUND-4".into()),
            quote: Some(id_from_hex(&q4.quote)),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv4_id = id_from_hex(&inv4.draft);
    let d4_1 = id_from_hex(&inv4.lines[0].id);
    let d4_2 = id_from_hex(&inv4.lines[1].id);
    let d4_3 = id_from_hex(&inv4.lines[2].id);
    let d4_4 = id_from_hex(&inv4.lines[3].id);

    let c4_a = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv4_id,
            credit_date: "2026-11-12".into(),
            credit_label: None,
            reason: "L1".into(),
            draft_lines: Some(vec![d4_1]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let c4_b = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv4_id,
            credit_date: "2026-11-13".into(),
            credit_label: None,
            reason: "L2".into(),
            draft_lines: Some(vec![d4_2]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let c4_c = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv4_id,
            credit_date: "2026-11-14".into(),
            credit_label: None,
            reason: "L3".into(),
            draft_lines: Some(vec![d4_3]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(c4_a.credited_tax_eur, "0.01 EUR");
    assert_eq!(c4_b.credited_tax_eur, "0.00 EUR");
    assert_eq!(c4_c.credited_tax_eur, "0.01 EUR");

    let over_err = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv4_id,
            credit_date: "2026-11-15".into(),
            credit_label: None,
            reason: "Shrink L2 to L4 while L1+L3 hold 0.02 VAT".into(),
            draft_lines: Some(vec![d4_4]),
            actor,
            supersedes: vec![id_from_hex(&c4_b.credit_note)],
        })
        .unwrap_err();
    assert!(
        over_err.to_string().contains("more rounded VAT"),
        "expected overcredit revision refusal, got: {over_err:#}"
    );
}

#[test]
fn credit_note_revision_cannot_withdraw_coverage_under_active_rebill_or_switch_source_draft() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Credit Coverage Withdrawal Guard".into(),
            customer_label: "Coverage Client GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&proj.project);

    let q = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some("AN-COV".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Fixed A".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "400.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Fixed B".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "200.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Hours T&M".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "5".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "100.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let qid = id_from_hex(&q.quote);
    let fixed_a = id_from_hex(&q.lines[0].id);
    let tm_line = id_from_hex(&q.lines[2].id);

    let t1 = h
        .billing
        .add_time(NewTimeEntry {
            project: pid,
            quote_line: Some(tm_line),
            service_date: "2026-11-02".into(),
            hours: "2".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Time A".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let t1_id = id_from_hex(&t1.time_entry);

    // Draft 1 bills Fixed A + Fixed B + Time A.
    let d1 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-1".into()),
            quote: Some(qid),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![t1_id]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d1_id = id_from_hex(&d1.draft);
    let dl_a = id_from_hex(&d1.lines[0].id);
    let dl_b = id_from_hex(&d1.lines[1].id);
    let dl_t = id_from_hex(&d1.lines[2].id);

    // CN1 credits all three lines of Draft 1, releasing Fixed A, Fixed B, and Time A.
    let cn1 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d1_id,
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-1".into()),
            reason: "Full Storno before selective rebill".into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let cn1_id = id_from_hex(&cn1.credit_note);

    // Draft 2 re-bills Fixed A and Time A (leaving Fixed B un-rebilled).
    let d2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-07".into(),
            draft_label: Some("RE-2".into()),
            quote: Some(qid),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![fixed_a]),
            fixed_rollup: None,
            time_entries: Some(vec![t1_id]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d2_id = id_from_hex(&d2.draft);

    // 1. Withdrawing dl_a (dropping Fixed A from CN1 while Draft 2 actively re-bills Fixed A) must FAIL.
    let err_fixed = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d1_id,
            credit_date: "2026-11-08".into(),
            credit_label: None,
            reason: "Attempt to drop Fixed A credit under active rebill".into(),
            draft_lines: Some(vec![dl_b, dl_t]),
            actor,
            supersedes: vec![cn1_id],
        })
        .unwrap_err();
    assert!(
        err_fixed.to_string().contains("cannot withdraw credit coverage"),
        "expected fixed rebill withdrawal refusal, got: {err_fixed:#}"
    );

    // 2. Withdrawing dl_t (dropping Time A from CN1 while Draft 2 actively re-bills Time A) must FAIL.
    let err_time = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d1_id,
            credit_date: "2026-11-08".into(),
            credit_label: None,
            reason: "Attempt to drop Time A credit under active rebill".into(),
            draft_lines: Some(vec![dl_a, dl_b]),
            actor,
            supersedes: vec![cn1_id],
        })
        .unwrap_err();
    assert!(
        err_time.to_string().contains("cannot withdraw credit coverage"),
        "expected time rebill withdrawal refusal, got: {err_time:#}"
    );

    // 3. Switching source_draft to d2 while superseding cn1 (which credited d1) must FAIL.
    let err_switch = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d2_id,
            credit_date: "2026-11-08".into(),
            credit_label: None,
            reason: "Attempt to switch source_draft on supersede".into(),
            draft_lines: None,
            actor,
            supersedes: vec![cn1_id],
        })
        .unwrap_err();
    assert!(
        err_switch.to_string().contains("source invoice draft"),
        "expected source_draft mismatch refusal, got: {err_switch:#}"
    );

    // 4. Legitimate revision: dropping un-rebilled dl_b while keeping dl_a and dl_t covered SUCCEEDS!
    let cn_narrow = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: d1_id,
            credit_date: "2026-11-09".into(),
            credit_label: Some("GS-1-narrow".into()),
            reason: "Keep Fixed A and Time A credited; keep Fixed B on RE-1".into(),
            draft_lines: Some(vec![dl_a, dl_t]),
            actor,
            supersedes: vec![cn1_id],
        })
        .unwrap();
    assert_eq!(cn_narrow.credited_net_eur, "600.00 EUR");
}

#[test]
fn credit_note_revision_removing_rate_refuses_undercredit_and_bucketless_credit_stays_readable() {
    use faculties_erp::billing::schema::{
        credit_source_draft, credit_source_draft_line, KIND_CREDIT_LINE, KIND_CREDIT_NOTE_DRAFT,
    };

    let h = Harness::new();
    let actor = genid().id;

    let proj = h
        .billing
        .add_project(NewProject {
            title: "Rate Removal Equality & Bucketless Compat".into(),
            customer_label: "Equality Client GmbH".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&proj.project);

    // Astra 4f37afcb counterexample: A and B at 0.03 EUR / 19%, C at 0.10 EUR / 0%.
    let q = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some("AN-ABC".into()),
            lines: vec![
                NewQuoteLine {
                    description: "A (19%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "B (19%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "C (0%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.10".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();

    let inv = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-ABC".into()),
            quote: Some(id_from_hex(&q.quote)),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv_id = id_from_hex(&inv.draft);
    let dl_a = id_from_hex(&inv.lines[0].id);
    let dl_b = id_from_hex(&inv.lines[1].id);
    let dl_c = id_from_hex(&inv.lines[2].id);

    // Credit A (0.03 @ 19% -> VAT 0.01), then B (0.03 @ 19% -> VAT 0.00).
    let cn_a = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-A".into()),
            reason: "Credit A".into(),
            draft_lines: Some(vec![dl_a]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let cn_b = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-07".into(),
            credit_label: Some("GS-B".into()),
            reason: "Credit B".into(),
            draft_lines: Some(vec![dl_b]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(cn_a.credited_tax_eur, "0.01 EUR");
    assert_eq!(cn_b.credited_tax_eur, "0.00 EUR");
    let cn_a_id = id_from_hex(&cn_a.credit_note);
    let cn_b_id = id_from_hex(&cn_b.credit_note);

    // Revising cn_a alone to cover only C (0%) would leave cn_b alone on 19% at 0.00 VAT
    // instead of round(0.03 * 19%) = 0.01 EUR -> must REFUSE and name cn_b!
    let err = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-08".into(),
            credit_label: None,
            reason: "Switch GS-A to C only".into(),
            draft_lines: Some(vec![dl_c]),
            actor,
            supersedes: vec![cn_a_id],
        })
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&cn_b.credit_note),
        "refusal must name affected remaining credit note {} (got: {msg})",
        cn_b.credit_note
    );

    // Superseding both cn_a and cn_b together to cover B + C restores exact cumulative VAT (0.01 EUR)!
    let cn_bc = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-09".into(),
            credit_label: Some("GS-BC".into()),
            reason: "Supersede GS-A and GS-B together for B + C".into(),
            draft_lines: Some(vec![dl_b, dl_c]),
            actor,
            supersedes: vec![cn_a_id, cn_b_id],
        })
        .unwrap();
    assert_eq!(cn_bc.credited_net_eur, "0.13 EUR");
    assert_eq!(cn_bc.credited_tax_eur, "0.01 EUR");
    assert_eq!(cn_bc.credited_gross_eur, "0.14 EUR");

    // Ordinary read-back via project_summary matches the written credit note (history preserved, 1 active).
    let summary = h.billing.project_summary(pid).unwrap();
    assert_eq!(summary.credit_notes.len(), 3);
    let active_cns: Vec<_> = summary.credit_notes.iter().filter(|c| c.active).collect();
    assert_eq!(active_cns.len(), 1);
    assert_eq!(active_cns[0].credit_note, cn_bc.credit_note);
    assert_eq!(active_cns[0].credited_net_eur, "0.13 EUR");
    assert_eq!(active_cns[0].credited_tax_eur, "0.01 EUR");
    assert_eq!(active_cns[0].credited_gross_eur, "0.14 EUR");
    assert_eq!(summary.active_credits_net_eur, "0.13 EUR");
    assert_eq!(summary.net_after_credits_eur, "0.03 EUR");
    assert!(summary.diagnostics.is_empty(), "{:?}", summary.diagnostics);

    // Positive control: revising cn_b2 (VAT 0.00) alone to cover C2 (0%) leaves cn_a2 alone
    // at 0.03 EUR / 19% with VAT 0.01 EUR == round(0.03 * 19%), so it succeeds and reads back cleanly.
    let q2 = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-10".into(),
            label: Some("AN-ABC-2".into()),
            lines: vec![
                NewQuoteLine {
                    description: "A2 (19%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "B2 (19%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.03".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "C2 (0%)".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Stück".into(),
                    unit_price_eur: "0.10".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-11".into(),
            draft_label: Some("RE-ABC-2".into()),
            quote: Some(id_from_hex(&q2.quote)),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv2_id = id_from_hex(&inv2.draft);
    let dl_a2 = id_from_hex(&inv2.lines[0].id);
    let dl_b2 = id_from_hex(&inv2.lines[1].id);
    let dl_c2 = id_from_hex(&inv2.lines[2].id);
    let cn_a2 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv2_id,
            credit_date: "2026-11-12".into(),
            credit_label: Some("GS-A2".into()),
            reason: "Credit A2".into(),
            draft_lines: Some(vec![dl_a2]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let cn_b2 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv2_id,
            credit_date: "2026-11-13".into(),
            credit_label: Some("GS-B2".into()),
            reason: "Credit B2".into(),
            draft_lines: Some(vec![dl_b2]),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    assert_eq!(cn_a2.credited_tax_eur, "0.01 EUR");
    assert_eq!(cn_b2.credited_tax_eur, "0.00 EUR");
    let cn_c2 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv2_id,
            credit_date: "2026-11-14".into(),
            credit_label: Some("GS-C2".into()),
            reason: "Revise GS-B2 to C2 while GS-A2 keeps exact 0.01 VAT".into(),
            draft_lines: Some(vec![dl_c2]),
            actor,
            supersedes: vec![id_from_hex(&cn_b2.credit_note)],
        })
        .unwrap();
    assert_eq!(cn_c2.credited_net_eur, "0.10 EUR");
    assert_eq!(cn_c2.credited_tax_eur, "0.00 EUR");
    assert_eq!(cn_c2.credited_gross_eur, "0.10 EUR");
    let summary2 = h.billing.project_summary(pid).unwrap();
    let active_inv2: Vec<_> = summary2
        .credit_notes
        .iter()
        .filter(|c| c.active && c.source_draft == inv2.draft)
        .collect();
    assert_eq!(active_inv2.len(), 2);
    assert!(active_inv2.iter().any(|c| c.credit_note == cn_a2.credit_note && c.credited_tax_eur == "0.01 EUR"));
    assert!(active_inv2.iter().any(|c| c.credit_note == cn_c2.credit_note && c.credited_tax_eur == "0.00 EUR"));
    assert!(summary2.diagnostics.is_empty(), "{:?}", summary2.diagnostics);

    // Historical bucketless credit note (pre-KIND_CREDIT_TAX_BUCKET) remains readable with its exact amounts.
    let proj_legacy = h
        .billing
        .add_project(NewProject {
            title: "Bucketless Credit Compat".into(),
            customer_label: "Legacy Client".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid_leg = id_from_hex(&proj_legacy.project);
    let q_leg = h
        .billing
        .add_quote(NewQuote {
            project: pid_leg,
            quote_date: "2026-11-01".into(),
            label: None,
            lines: vec![NewQuoteLine {
                description: "Legacy line".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "Stück".into(),
                unit_price_eur: "100.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv_leg = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid_leg,
            draft_date: "2026-11-02".into(),
            draft_label: None,
            quote: Some(id_from_hex(&q_leg.quote)),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv_leg_id = id_from_hex(&inv_leg.draft);
    let dl_leg = id_from_hex(&inv_leg.lines[0].id);

    let cn_leg = genid();
    let cl_leg = genid();
    let cday = CivilDate::parse("2026-11-03").unwrap();
    let eur_100 = Amount::<Euro>::from_minor(10000).unwrap().try_to_inline().unwrap();
    let eur_19 = Amount::<Euro>::from_minor(1900).unwrap().try_to_inline().unwrap();
    let eur_119 = Amount::<Euro>::from_minor(11900).unwrap().try_to_inline().unwrap();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &cn_leg @
                metadata::tag: KIND_CREDIT_NOTE_DRAFT,
                sales::project: pid_leg,
                credit_source_draft: inv_leg_id,
                civil_date: &cday,
                metadata::description: "Historical bucketless credit note",
                sales::net_total: eur_100,
                sales::tax_total: eur_19,
                sales::gross_total: eur_119,
            };
            change += entity! { &cl_leg @
                metadata::tag: KIND_CREDIT_LINE,
                line::document: cn_leg.id,
                credit_source_draft_line: dl_leg,
                revolver::position: 1i128,
                line::description: "Legacy line",
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Stück",
                line::unit_price: eur_100,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_100,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();

    let leg_summary = h.billing.project_summary(pid_leg).unwrap();
    assert_eq!(leg_summary.credit_notes.len(), 1);
    assert_eq!(leg_summary.credit_notes[0].credited_net_eur, "100.00 EUR");
    assert_eq!(leg_summary.credit_notes[0].credited_tax_eur, "19.00 EUR");
    assert_eq!(leg_summary.credit_notes[0].credited_gross_eur, "119.00 EUR");
    assert_eq!(leg_summary.net_after_credits_eur, "0.00 EUR");
    assert!(leg_summary.diagnostics.is_empty(), "{:?}", leg_summary.diagnostics);
}

#[test]
fn billing_slice4_workspace_projects_list_unbilled_fixed_storno_and_open_world_isolation() {
    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    // Project 1: Alpha Brand (selective bill -> Storno -> full rebill)
    let p1 = h
        .billing
        .add_project(NewProject {
            title: "Alpha Brand".into(),
            customer_label: "Kunde Alpha GmbH".into(),
            customer: None,
            project_ref: Some("P-2026-01".into()),
            description: None,
            budget_eur: Some("3000.00".into()),
            actor,
        })
        .unwrap();
    let p1_id = id_from_hex(&p1.project);
    let q1 = h
        .billing
        .add_quote(NewQuote {
            project: p1_id,
            quote_date: "2026-11-01".into(),
            label: Some("AN-ALPHA".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Abschnitt Konzept".into(),
                    billing_mode: BillingMode::Note,
                    quantity: "0".into(),
                    unit: "".into(),
                    unit_price_eur: "0.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Fixed A".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "500.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Fixed B".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "300.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Beratung".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "10".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "100.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let q1_id = id_from_hex(&q1.quote);
    let f1_id = id_from_hex(&q1.lines[1].id);
    let tm1_id = id_from_hex(&q1.lines[3].id);

    let t1_bill = h
        .billing
        .add_time(NewTimeEntry {
            project: p1_id,
            quote_line: Some(tm1_id),
            service_date: "2026-11-03".into(),
            hours: "2.5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Workshop".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let _t1_nonbill = h
        .billing
        .add_time(NewTimeEntry {
            project: p1_id,
            quote_line: Some(tm1_id),
            service_date: "2026-11-03".into(),
            hours: "4".into(),
            billable: false,
            hourly_rate_eur: None,
            performer: worker,
            note: "Internal prep".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    // Before drafting: both Fixed lines (500 + 300 = 800 EUR) are unbilled; Note & T&M excluded.
    let s1_before = h.billing.project_summary(p1_id).unwrap();
    assert_eq!(s1_before.unbilled_fixed_quote_lines.len(), 2);
    assert!(s1_before.unbilled_fixed_quote_lines.contains(&q1.lines[1].id));
    assert!(s1_before.unbilled_fixed_quote_lines.contains(&q1.lines[2].id));
    assert_eq!(s1_before.unbilled_fixed_net_eur, "800.00 EUR");
    assert_eq!(s1_before.unbilled_billable_hours_active, "2.5");

    // Selectively bill Fixed A (500 EUR) -> only Fixed B (300 EUR) remains unbilled.
    let d1 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: p1_id,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-A-1".into()),
            quote: Some(q1_id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: Some(vec![f1_id]),
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let s1_mid = h.billing.project_summary(p1_id).unwrap();
    assert_eq!(s1_mid.unbilled_fixed_quote_lines, vec![q1.lines[2].id.clone()]);
    assert_eq!(s1_mid.unbilled_fixed_net_eur, "300.00 EUR");

    // Full Storno on d1 -> Fixed A automatically reappears in unbilled_fixed_quote_lines!
    let _cn1 = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: p1_id,
            source_draft: id_from_hex(&d1.draft),
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-A-1".into()),
            reason: "Full Storno".into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let s1_after_storno = h.billing.project_summary(p1_id).unwrap();
    assert_eq!(s1_after_storno.unbilled_fixed_quote_lines.len(), 2);
    assert_eq!(s1_after_storno.unbilled_fixed_net_eur, "800.00 EUR");

    // Rebill Fixed A + Fixed B + 2.5h billable time -> 0 unbilled fixed, 0 unbilled hours.
    let _d2 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: p1_id,
            draft_date: "2026-11-07".into(),
            draft_label: Some("RE-A-2".into()),
            quote: Some(q1_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t1_bill.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let s1_done = h.billing.project_summary(p1_id).unwrap();
    assert!(s1_done.unbilled_fixed_quote_lines.is_empty());
    assert_eq!(s1_done.unbilled_fixed_net_eur, "0.00 EUR");
    assert_eq!(s1_done.unbilled_billable_hours_active, "0");
    // Draft 1 (500) + Draft 2 (1050) = 1550 active drafts; CN1 = 500 -> net_after_credits = 1050.
    assert_eq!(s1_done.active_drafts_net_eur, "1550.00 EUR");
    assert_eq!(s1_done.active_credits_net_eur, "500.00 EUR");
    assert_eq!(s1_done.net_after_credits_eur, "1050.00 EUR");

    // Project 2: Beta Campaign (1200 EUR unbilled fixed + 3h unbilled time)
    let p2 = h
        .billing
        .add_project(NewProject {
            title: "Beta Campaign".into(),
            customer_label: "Kunde Beta AG".into(),
            customer: None,
            project_ref: Some("P-2026-02".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let p2_id = id_from_hex(&p2.project);
    let _q2 = h
        .billing
        .add_quote(NewQuote {
            project: p2_id,
            quote_date: "2026-11-02".into(),
            label: Some("AN-BETA".into()),
            lines: vec![NewQuoteLine {
                description: "Key Visual".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "1200.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let _t2 = h
        .billing
        .add_time(NewTimeEntry {
            project: p2_id,
            quote_line: None,
            service_date: "2026-11-04".into(),
            hours: "3".into(),
            billable: true,
            hourly_rate_eur: Some("110.00".into()),
            performer: worker,
            note: "Art Direction".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();

    // Project 3: Gamma Forked (forked active quote lineage -> diagnostic, excluded from unbilled & definite totals)
    let p3 = h
        .billing
        .add_project(NewProject {
            title: "Gamma Forked".into(),
            customer_label: "Kunde Gamma GmbH".into(),
            customer: None,
            project_ref: Some("P-2026-03".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let p3_id = id_from_hex(&p3.project);
    let q3_root = h
        .billing
        .add_quote(NewQuote {
            project: p3_id,
            quote_date: "2026-11-01".into(),
            label: Some("AN-G-0".into()),
            lines: vec![NewQuoteLine {
                description: "Base".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "600.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let q3_root_id = id_from_hex(&q3_root.quote);
    let _q3_left = h
        .billing
        .add_quote(NewQuote {
            project: p3_id,
            quote_date: "2026-11-02".into(),
            label: Some("AN-G-L".into()),
            lines: vec![NewQuoteLine {
                description: "Left rev".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "650.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![q3_root_id],
        })
        .unwrap();
    let _q3_right = h
        .billing
        .add_quote(NewQuote {
            project: p3_id,
            quote_date: "2026-11-02".into(),
            label: Some("AN-G-R".into()),
            lines: vec![NewQuoteLine {
                description: "Right rev".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "700.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![q3_root_id],
        })
        .unwrap();
    let s3 = h.billing.project_summary(p3_id).unwrap();
    assert!(s3.unbilled_fixed_quote_lines.is_empty());
    assert_eq!(s3.unbilled_fixed_net_eur, "0.00 EUR");
    assert!(
        s3.diagnostics.iter().any(|d| d.contains("forked active quote lineage")),
        "expected forked quote lineage diagnostic, got: {:?}",
        s3.diagnostics
    );

    // Project 4: Delta Cross-Rev (Q1 billed in Draft 1, then Q2 supersedes Q1 -> diagnostic, no double-counting)
    let p4 = h
        .billing
        .add_project(NewProject {
            title: "Delta Cross-Rev".into(),
            customer_label: "Kunde Delta GmbH".into(),
            customer: None,
            project_ref: Some("P-2026-04".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let p4_id = id_from_hex(&p4.project);
    let q4_1 = h
        .billing
        .add_quote(NewQuote {
            project: p4_id,
            quote_date: "2026-11-01".into(),
            label: Some("AN-D-1".into()),
            lines: vec![NewQuoteLine {
                description: "Phase 1".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "400.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let q4_1_id = id_from_hex(&q4_1.quote);
    let _d4_1 = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: p4_id,
            draft_date: "2026-11-03".into(),
            draft_label: Some("RE-D-1".into()),
            quote: Some(q4_1_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let _q4_2 = h
        .billing
        .add_quote(NewQuote {
            project: p4_id,
            quote_date: "2026-11-05".into(),
            label: Some("AN-D-2".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Phase 1".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "400.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Phase 2".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "pauschal".into(),
                    unit_price_eur: "200.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![q4_1_id],
        })
        .unwrap();
    let s4 = h.billing.project_summary(p4_id).unwrap();
    assert!(s4.unbilled_fixed_quote_lines.is_empty());
    assert_eq!(s4.unbilled_fixed_net_eur, "0.00 EUR");
    assert!(
        s4.diagnostics.iter().any(|d| d.contains("supersedes lineage")),
        "expected cross-revision billed quote lineage diagnostic, got: {:?}",
        s4.diagnostics
    );

    // 1. Unfiltered workspace overview: strictly read-only, deterministic order, honest definite totals
    let pile_before = fs::read(&h.pile).unwrap();
    let all = h.billing.list_projects(ProjectsFilter::default()).unwrap();
    assert_eq!(fs::read(&h.pile).unwrap(), pile_before);
    assert_eq!(all.total_projects_in_workspace, 4);
    assert_eq!(all.matched_projects_count, 4);
    assert_eq!(all.definite_projects_count, 2);
    assert_eq!(all.projects_with_diagnostics_count, 2);
    assert!(all.excluded_projects_with_diagnostics.is_empty());
    // Definite totals sum P1 + P2 only (P3 & P4 have diagnostics -> excluded from definite_*!)
    assert_eq!(all.definite_unbilled_billable_hours, "3");
    assert_eq!(all.definite_unbilled_fixed_net_eur, "1200.00 EUR");
    assert_eq!(all.definite_active_drafts_net_eur, "1550.00 EUR");
    assert_eq!(all.definite_active_credits_net_eur, "500.00 EUR");
    assert_eq!(all.definite_net_after_credits_eur, "1050.00 EUR");
    let ordered_ids: Vec<&str> = all.projects.iter().map(|r| r.project.as_str()).collect();
    assert_eq!(
        ordered_ids,
        vec![
            p1.project.as_str(),
            p2.project.as_str(),
            p3.project.as_str(),
            p4.project.as_str()
        ]
    );

    // 2. only_with_unbilled: true -> returns P2 only, and explicitly names P3 & P4 in excluded_projects_with_diagnostics!
    let unbilled = h
        .billing
        .list_projects(ProjectsFilter {
            only_with_unbilled: true,
            customer_contains: None,
            query: None,
        })
        .unwrap();
    assert_eq!(unbilled.total_projects_in_workspace, 4);
    assert_eq!(unbilled.matched_projects_count, 1);
    assert_eq!(unbilled.projects[0].project, p2.project);
    assert_eq!(unbilled.projects[0].unbilled_fixed_lines_count, 1);
    assert_eq!(unbilled.projects[0].unbilled_fixed_net_eur, "1200.00 EUR");
    assert_eq!(unbilled.projects[0].unbilled_billable_hours_active, "3");
    assert!(unbilled.excluded_projects_with_diagnostics.contains(&p3.project));
    assert!(unbilled.excluded_projects_with_diagnostics.contains(&p4.project));
    assert_eq!(unbilled.excluded_projects_with_diagnostics.len(), 2);

    // 3. Case-insensitive customer_contains & query filters
    let by_cust = h
        .billing
        .list_projects(ProjectsFilter {
            only_with_unbilled: false,
            customer_contains: Some("beta".into()),
            query: None,
        })
        .unwrap();
    assert_eq!(by_cust.matched_projects_count, 1);
    assert_eq!(by_cust.projects[0].project, p2.project);

    let by_ref = h
        .billing
        .list_projects(ProjectsFilter {
            only_with_unbilled: false,
            customer_contains: None,
            query: Some("p-2026-01".into()),
        })
        .unwrap();
    assert_eq!(by_ref.matched_projects_count, 1);
    assert_eq!(by_ref.projects[0].project, p1.project);

    // 4. Empty/whitespace filter strings are refused loudly
    assert!(h
        .billing
        .list_projects(ProjectsFilter {
            only_with_unbilled: false,
            customer_contains: Some("   ".into()),
            query: None,
        })
        .is_err());
    assert!(h
        .billing
        .list_projects(ProjectsFilter {
            only_with_unbilled: false,
            customer_contains: None,
            query: Some("".into()),
        })
        .is_err());
}

#[test]
fn billing_slice5_render_document_markdown_typst_draft_banners_escaping_and_guards() {
    use faculties_erp::billing::schema::{KIND_INVOICE_DRAFT, KIND_QUOTE};

    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    let p = h
        .billing
        .add_project(NewProject {
            title: "Kampagne #1 | [A*B]_$100".into(),
            customer_label: "Müller & Söhne <GmbH> @2026".into(),
            customer: None,
            project_ref: Some("P-2026-R5".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&p.project);

    let q1 = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some("AN-R5-1".into()),
            lines: vec![
                NewQuoteLine {
                    description: "Abschnitt A: #Konzept | [Layout]".into(),
                    billing_mode: BillingMode::Note,
                    quantity: "0".into(),
                    unit: "".into(),
                    unit_price_eur: "0.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: "Webdesign *Startseite*".into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Pauschal".into(),
                    unit_price_eur: "1000.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: Some("10".into()),
                },
                NewQuoteLine {
                    description: "Beratung".into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "5".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "100.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let q1_id = id_from_hex(&q1.quote);
    let tm_id = id_from_hex(&q1.lines[2].id);

    // 1. Render Quote in Markdown and Typst (strictly read-only, exact totals, escaping, Note row clean)
    let pile_before = fs::read(&h.pile).unwrap();
    let q_md = h
        .billing
        .render_document(q1_id, DocumentFormat::Markdown)
        .unwrap();
    let q_typ = h
        .billing
        .render_document(q1_id, DocumentFormat::Typst)
        .unwrap();
    assert_eq!(fs::read(&h.pile).unwrap(), pile_before);

    assert_eq!(q_md.document, q1.quote);
    assert_eq!(q_md.kind, "quote");
    assert_eq!(q_md.project, p.project);
    assert!(q_md.active);
    assert!(q_md.draft_only);
    assert!(q_md.official_number.is_none());
    assert_eq!(q_md.format, DocumentFormat::Markdown);
    assert!(q_md.content.contains("ANGEBOT"));
    assert!(q_md.content.contains("P-2026-R5"));
    assert!(q_md.content.contains("1400.00 EUR"));
    assert!(q_md.content.contains("266.00 EUR"));
    assert!(q_md.content.contains("1666.00 EUR"));
    // Pipe and Markdown punctuation escaped in table cell; Note line has no fake 0.00 EUR price cell.
    assert!(
        q_md.content.contains(r"Abschnitt A\: \#Konzept \| \[Layout\]"),
        "Markdown must escape pipe and markup punctuation in table cells: {}",
        q_md.content
    );
    let note_row = q_md
        .content
        .lines()
        .find(|l| l.contains(r"Abschnitt A\:"))
        .expect("note row present");
    assert!(
        !note_row.contains("0.00 EUR"),
        "Note row must not print fake 0.00 EUR price columns: {note_row}"
    );

    assert_eq!(q_typ.format, DocumentFormat::Typst);
    assert!(q_typ.content.contains("ANGEBOT"));
    assert!(q_typ.content.contains("1666.00 EUR"));
    // Typst must escape markup characters so untrusted customer/project text cannot inject markup.
    assert!(
        q_typ.content.contains(r"\#1")
            && q_typ.content.contains(r"\[A\*B\]\_\$100")
            && q_typ.content.contains(r"\<GmbH\>")
            && q_typ.content.contains(r"\@2026"),
        "Typst must escape special markup chars cleanly:\n{}",
        q_typ.content
    );

    // 2. Book time + create Invoice Draft -> render Markdown & Typst with ENTWURF banner and variance
    let t1 = h
        .billing
        .add_time(NewTimeEntry {
            project: pid,
            quote_line: Some(tm_id),
            service_date: "2026-11-04".into(),
            hours: "2.5".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Review".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: Some("RE-R5-1".into()),
            quote: Some(q1_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t1.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv_id = id_from_hex(&inv.draft);
    let inv_md = h
        .billing
        .render_document(inv_id, DocumentFormat::Markdown)
        .unwrap();
    let inv_typ = h
        .billing
        .render_document(inv_id, DocumentFormat::Typst)
        .unwrap();
    assert_eq!(inv_md.kind, "invoice_draft");
    assert!(inv_md.draft_only);
    assert!(inv_md.official_number.is_none());
    assert!(inv_md.content.contains("ENTWURF"));
    assert!(inv_md.content.contains("DRAFT ONLY"));
    assert!(inv_md.content.contains(&q1.quote));
    assert!(inv_md.content.contains("1150.00 EUR"));
    assert!(inv_md.content.contains("218.50 EUR"));
    assert!(inv_md.content.contains("1368.50 EUR"));
    assert!(inv_md.content.contains("-2.5"));
    assert!(inv_typ.content.contains("ENTWURF"));
    assert!(inv_typ.content.contains("1368.50 EUR"));

    // 3. Create Credit Note Draft -> render Markdown & Typst with reason, source draft, and ENTWURF banner
    let cn = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-12".into(),
            credit_label: Some("GS-R5-1".into()),
            reason: "Rechnungsanschrift korrigieren #1".into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let cn_id = id_from_hex(&cn.credit_note);
    let cn_md = h
        .billing
        .render_document(cn_id, DocumentFormat::Markdown)
        .unwrap();
    let cn_typ = h
        .billing
        .render_document(cn_id, DocumentFormat::Typst)
        .unwrap();
    assert_eq!(cn_md.kind, "credit_note_draft");
    assert!(cn_md.draft_only);
    assert!(cn_md.official_number.is_none());
    assert!(cn_md.content.contains("GUTSCHRIFT"));
    assert!(cn_md.content.contains("ENTWURF"));
    assert!(cn_md.content.contains(&inv.draft));
    assert!(cn_md.content.contains(r"Rechnungsanschrift korrigieren \#1"));
    assert!(cn_md.content.contains("1368.50 EUR"));
    assert!(cn_typ.content.contains(r"Rechnungsanschrift korrigieren \#1"));
    assert!(cn_typ.content.contains("1368.50 EUR"));

    // 4. Superseded document clearly carries active=false and ÜBERHOLT / SUPERSEDED watermark
    let _q2 = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-15".into(),
            label: Some("AN-R5-2".into()),
            lines: vec![NewQuoteLine {
                description: "Revised".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "Pauschal".into(),
                unit_price_eur: "100.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![q1_id],
        })
        .unwrap();
    let q1_sup = h
        .billing
        .render_document(q1_id, DocumentFormat::Markdown)
        .unwrap();
    assert!(!q1_sup.active);
    assert!(
        q1_sup.content.contains("SUPERSEDED") && q1_sup.content.contains("ÜBERHOLT"),
        "superseded document must carry clear watermark:\n{}",
        q1_sup.content
    );

    // 5. Unknown document ID refused
    assert!(h
        .billing
        .render_document(genid().id, DocumentFormat::Markdown)
        .is_err());

    // 6. Ambiguous multi-kind entity (tagged as both KIND_QUOTE and KIND_INVOICE_DRAFT) refused loudly
    let bad_doc = genid();
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &bad_doc @
                metadata::tag: KIND_QUOTE,
                sales::project: pid,
            };
            change += entity! { &bad_doc @
                metadata::tag: KIND_INVOICE_DRAFT,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();
    let err = h
        .billing
        .render_document(bad_doc.id, DocumentFormat::Markdown)
        .unwrap_err();
    assert!(
        err.to_string().contains("multiple billing document kinds"),
        "expected ambiguous multi-kind refusal, got: {err:#}"
    );
}

#[test]
fn slice5_markdown_literal_roundtrip_and_strict_variance_reads() {
    // Helper: verify an escaped CommonMark/GFM inline text span has NO unescaped
    // Markdown/HTML formatting punctuation and unescapes back to exact literal text.
    fn decode_literal_md_span(raw: &str) -> Result<String, String> {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(esc) if esc.is_ascii_punctuation() => out.push(esc),
                    Some(other) => return Err(format!("non-punctuation escape \\{other} in {raw:?}")),
                    None => return Err(format!("dangling trailing backslash in {raw:?}")),
                }
            } else if matches!(
                ch,
                '*' | '_' | '`' | '~' | '[' | ']' | '<' | '>' | '&' | '|' | '!' | '#'
            ) {
                return Err(format!("unescaped Markdown/HTML char {ch:?} in {raw:?}"));
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    }

    fn split_md_table_row(row: &str) -> Vec<String> {
        let trimmed = row.trim();
        let inner = trimmed
            .strip_prefix('|')
            .and_then(|s| s.strip_suffix('|'))
            .expect("table row starts and ends with |");
        let mut cells = Vec::new();
        let mut cur = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    cur.push(ch);
                    cur.push(next);
                    chars.next();
                    continue;
                }
            }
            if ch == '|' {
                cells.push(cur.trim().to_string());
                cur.clear();
            } else {
                cur.push(ch);
            }
        }
        cells.push(cur.trim().to_string());
        cells
    }

    let h = Harness::new();
    let actor = genid().id;
    let worker = genid().id;

    // -------------------------------------------------------------------------
    // Finding (1): Literal Markdown round-trip at rendered-text level for
    // metadata, ordinary rows, italic Note rows, and credit note reasons.
    // -------------------------------------------------------------------------
    let customer_lit = "Atelier *Nord* & _Co_ [GmbH]";
    let title_lit = "Relaunch *2026* _v2_ <b>Live</b>";
    let ref_lit = "PRJ_2026 *A*";
    let q_label_lit = "Angebot *final* _rev1_";
    let note_lit = "Layout *final*";
    let fixed_lit = "Layout *final* _rev_ ~~old~~ `raw` | [spec](x) &amp; \\";
    let tm_lit = "Beratung *ad-hoc* _live_";
    let cn_reason_lit = "Storno *Teil 1* _korr_ #1";

    let p = h
        .billing
        .add_project(NewProject {
            title: title_lit.into(),
            customer_label: customer_lit.into(),
            customer: None,
            project_ref: Some(ref_lit.into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pid = id_from_hex(&p.project);

    let q = h
        .billing
        .add_quote(NewQuote {
            project: pid,
            quote_date: "2026-11-01".into(),
            label: Some(q_label_lit.into()),
            lines: vec![
                NewQuoteLine {
                    description: note_lit.into(),
                    billing_mode: BillingMode::Note,
                    quantity: "0".into(),
                    unit: "".into(),
                    unit_price_eur: "0.00".into(),
                    tax_rate_percent: "0".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: fixed_lit.into(),
                    billing_mode: BillingMode::Fixed,
                    quantity: "1".into(),
                    unit: "Pauschal".into(),
                    unit_price_eur: "500.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
                NewQuoteLine {
                    description: tm_lit.into(),
                    billing_mode: BillingMode::TimeAndMaterials,
                    quantity: "4".into(),
                    unit: "Std.".into(),
                    unit_price_eur: "100.00".into(),
                    tax_rate_percent: "19".into(),
                    discount_percent: None,
                },
            ],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let qid = id_from_hex(&q.quote);
    let q_md = h
        .billing
        .render_document(qid, DocumentFormat::Markdown)
        .unwrap();

    // Check metadata lines decode back literally with zero unescaped Markdown syntax
    let find_meta = |doc: &str, key_prefix: &str| -> String {
        let prefix = format!("- **{key_prefix}:** ");
        let line = doc
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing metadata line {prefix:?} in:\n{doc}"));
        let raw_val = &line[prefix.len()..];
        decode_literal_md_span(raw_val)
            .unwrap_or_else(|e| panic!("metadata {key_prefix:?} not literal Markdown: {e}"))
    };
    assert_eq!(find_meta(&q_md.content, "Kunde / Customer"), customer_lit);
    assert_eq!(find_meta(&q_md.content, "Projekt / Project"), title_lit);
    assert_eq!(find_meta(&q_md.content, "Projekt-Nr. / Ref"), ref_lit);
    assert_eq!(find_meta(&q_md.content, "Bezeichnung / Label"), q_label_lit);

    // Check line item table rows (pos 1 = italic Note, pos 2 = ordinary Fixed, pos 3 = ordinary T&M)
    let table_rows: Vec<Vec<String>> = q_md
        .content
        .lines()
        .skip_while(|l| !l.starts_with("| Pos |"))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .map(split_md_table_row)
        .collect();
    assert_eq!(table_rows.len(), 3, "expected 3 quote rows, got: {table_rows:?}");
    for r in &table_rows {
        assert_eq!(r.len(), 8, "each line row must keep 8 table columns: {r:?}");
    }
    // Pos 1: italic Note row wrapped in one outer *...* with literal inner text
    let note_cell = &table_rows[0][1];
    let note_inner = note_cell
        .strip_prefix('*')
        .and_then(|s| s.strip_suffix('*'))
        .unwrap_or_else(|| panic!("Note row must be wrapped in outer *...*: {note_cell:?}"));
    assert!(
        !note_inner.starts_with(char::is_whitespace) && !note_inner.ends_with(char::is_whitespace),
        "italic delimiters must not touch inner whitespace: {note_cell:?}"
    );
    assert_eq!(
        decode_literal_md_span(note_inner)
            .unwrap_or_else(|e| panic!("Note row not literal Markdown: {e}")),
        note_lit
    );
    // Pos 2 & 3: ordinary rows decode literally
    assert_eq!(
        decode_literal_md_span(&table_rows[1][1])
            .unwrap_or_else(|e| panic!("Fixed row not literal Markdown: {e}")),
        fixed_lit
    );
    assert_eq!(
        decode_literal_md_span(&table_rows[2][1])
            .unwrap_or_else(|e| panic!("T&M row not literal Markdown: {e}")),
        tm_lit
    );

    // Also check invoice draft variance row + credit note reason literal round-trip
    let inv = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pid,
            draft_date: "2026-11-10".into(),
            draft_label: Some("RE *draft* _1_".into()),
            quote: Some(qid),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let inv_id = id_from_hex(&inv.draft);
    let inv_md = h
        .billing
        .render_document(inv_id, DocumentFormat::Markdown)
        .unwrap();
    assert_eq!(
        find_meta(&inv_md.content, "Entwurfsbezeichnung / Label"),
        "RE *draft* _1_"
    );
    let var_rows: Vec<Vec<String>> = inv_md
        .content
        .lines()
        .skip_while(|l| !l.starts_with("| Beschreibung | Geplant"))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .map(split_md_table_row)
        .collect();
    assert_eq!(var_rows.len(), 1);
    assert_eq!(
        decode_literal_md_span(&var_rows[0][0])
            .unwrap_or_else(|e| panic!("variance description not literal Markdown: {e}")),
        tm_lit
    );

    let cn = h
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pid,
            source_draft: inv_id,
            credit_date: "2026-11-12".into(),
            credit_label: Some("GS *1*".into()),
            reason: cn_reason_lit.into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let cn_md = h
        .billing
        .render_document(id_from_hex(&cn.credit_note), DocumentFormat::Markdown)
        .unwrap();
    assert_eq!(find_meta(&cn_md.content, "Grund / Reason"), cn_reason_lit);

    // -------------------------------------------------------------------------
    // Finding (2): Strict source quote-variance path in render_document while
    // preserving tolerant project_summary and skipping unused Fixed/Note siblings.
    // -------------------------------------------------------------------------
    let tdate = CivilDate::parse("2026-11-10").unwrap();
    let eur_100 = Amount::<Euro>::from_minor(10000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    let eur_500 = Amount::<Euro>::from_minor(50000)
        .unwrap()
        .try_to_inline()
        .unwrap();
    let eur_0 = Amount::<Euro>::from_minor(0)
        .unwrap()
        .try_to_inline()
        .unwrap();

    // 2a: Source quote hourly T&M line with missing description blob -> render_document MUST fail
    // (never print placeholder), while project_summary MUST stay tolerant with a diagnostic.
    let p_2a = h
        .billing
        .add_project(NewProject {
            title: "Strict Variance Missing Desc".into(),
            customer_label: "Strict Client".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let p_2a_id = id_from_hex(&p_2a.project);
    let q_2a = genid();
    let ql_2a_fixed = genid();
    let ql_2a_tm = genid();
    let d_2a = genid();
    let dl_2a = genid();
    let missing_blob_a: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0xA1; 32]);
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &q_2a @
                metadata::tag: KIND_QUOTE,
                sales::project: p_2a_id,
                civil_date: &tdate,
            };
            change += entity! { &ql_2a_fixed @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2a.id,
                revolver::position: 1i128,
                line::description: "Fixed readable",
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            change += entity! { &ql_2a_tm @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2a.id,
                revolver::position: 2i128,
                line::description: missing_blob_a,
                billing_mode: BILLING_TIME_AND_MATERIALS,
                line::quantity: Ratio::from_integer(10i128),
                unit_label: "Std.",
                line::unit_price: eur_100,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            change += entity! { &d_2a @
                metadata::tag: KIND_INVOICE_DRAFT,
                sales::project: p_2a_id,
                civil_date: &tdate,
                draft_label: "RE-2A",
                draft_source_quote: q_2a.id,
            };
            change += entity! { &dl_2a @
                metadata::tag: KIND_DRAFT_LINE,
                line::document: d_2a.id,
                revolver::position: 1i128,
                line::description: "Fixed readable",
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();
    assert!(
        h.billing
            .render_document(d_2a.id, DocumentFormat::Markdown)
            .is_err(),
        "render_document must refuse missing T&M description blob rather than printing a placeholder"
    );
    let sum_2a = h.billing.project_summary(p_2a_id).unwrap();
    assert_eq!(sum_2a.drafts.len(), 1, "project_summary must remain tolerant");
    assert!(
        !sum_2a.diagnostics.is_empty(),
        "project_summary must record diagnostic for missing T&M description blob"
    );

    // 2b: Source quote T&M line with missing unit blob -> render_document MUST fail
    // (never silently suppress the variance row), while project_summary stays tolerant.
    let p_2b = h
        .billing
        .add_project(NewProject {
            title: "Strict Variance Missing Unit".into(),
            customer_label: "Strict Client".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let p_2b_id = id_from_hex(&p_2b.project);
    let q_2b = genid();
    let ql_2b_fixed = genid();
    let ql_2b_tm = genid();
    let d_2b = genid();
    let dl_2b = genid();
    let missing_blob_b: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0xA2; 32]);
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &q_2b @
                metadata::tag: KIND_QUOTE,
                sales::project: p_2b_id,
                civil_date: &tdate,
            };
            change += entity! { &ql_2b_fixed @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2b.id,
                revolver::position: 1i128,
                line::description: "Fixed readable",
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            change += entity! { &ql_2b_tm @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2b.id,
                revolver::position: 2i128,
                line::description: "Hourly work",
                billing_mode: BILLING_TIME_AND_MATERIALS,
                line::quantity: Ratio::from_integer(10i128),
                unit_label: missing_blob_b,
                line::unit_price: eur_100,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            change += entity! { &d_2b @
                metadata::tag: KIND_INVOICE_DRAFT,
                sales::project: p_2b_id,
                civil_date: &tdate,
                draft_label: "RE-2B",
                draft_source_quote: q_2b.id,
            };
            change += entity! { &dl_2b @
                metadata::tag: KIND_DRAFT_LINE,
                line::document: d_2b.id,
                revolver::position: 1i128,
                line::description: "Fixed readable",
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: "Pauschal",
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();
    assert!(
        h.billing
            .render_document(d_2b.id, DocumentFormat::Markdown)
            .is_err(),
        "render_document must refuse missing T&M unit blob rather than silently suppressing variance"
    );
    let sum_2b = h.billing.project_summary(p_2b_id).unwrap();
    assert_eq!(sum_2b.drafts.len(), 1, "project_summary must remain tolerant");
    assert!(
        !sum_2b.diagnostics.is_empty(),
        "project_summary must record diagnostic for missing T&M unit blob"
    );

    // 2c: Unused Fixed and Note sibling lines with missing blobs on the source quote MUST NOT
    // break rendering a draft that bills a readable T&M line.
    let p_2c = h
        .billing
        .add_project(NewProject {
            title: "Unused Sibling Blobs Ignored".into(),
            customer_label: "Strict Client".into(),
            customer: None,
            project_ref: None,
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let p_2c_id = id_from_hex(&p_2c.project);
    let q_2c = genid();
    let ql_2c_tm = genid();
    let ql_2c_fixed_bad = genid();
    let ql_2c_note_bad = genid();
    let missing_blob_c: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        Inline::new([0xA3; 32]);
    h.storage
        .with_store(|store, signer, _| {
            let snap = store.snapshot()?;
            let handle = h.storage.collection_routes().unwrap()[&DEFAULT_SCOPE_ID];
            let col = open_workspace_write_in(&snap, signer.verifying_key(), handle)?;
            let mut change = entity! { &q_2c @
                metadata::tag: KIND_QUOTE,
                sales::project: p_2c_id,
                civil_date: &tdate,
            };
            change += entity! { &ql_2c_tm @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2c.id,
                revolver::position: 1i128,
                line::description: "Entwicklung",
                billing_mode: BILLING_TIME_AND_MATERIALS,
                line::quantity: Ratio::from_integer(5i128),
                unit_label: "Std.",
                line::unit_price: eur_100,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            change += entity! { &ql_2c_fixed_bad @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2c.id,
                revolver::position: 2i128,
                line::description: missing_blob_c,
                billing_mode: BILLING_FIXED,
                line::quantity: Ratio::from_integer(1i128),
                unit_label: missing_blob_c,
                line::unit_price: eur_500,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_500,
            };
            change += entity! { &ql_2c_note_bad @
                metadata::tag: KIND_QUOTE_LINE,
                line::document: q_2c.id,
                revolver::position: 3i128,
                line::description: missing_blob_c,
                billing_mode: BILLING_NOTE,
                line::quantity: Ratio::from_integer(0i128),
                unit_label: missing_blob_c,
                line::unit_price: eur_0,
                tax_rate: Ratio::new(19i128, 100i128),
                line::total: eur_0,
            };
            store.commit(col, signer, change)?;
            Ok(())
        })
        .unwrap();
    let t_2c = h
        .billing
        .add_time(NewTimeEntry {
            project: p_2c_id,
            quote_line: Some(ql_2c_tm.id),
            service_date: "2026-11-10".into(),
            hours: "2".into(),
            billable: true,
            hourly_rate_eur: None,
            performer: worker,
            note: "Work".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d_2c = h
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: p_2c_id,
            draft_date: "2026-11-11".into(),
            draft_label: Some("RE-2C".into()),
            quote: Some(q_2c.id),
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![id_from_hex(&t_2c.time_entry)]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d_2c_md = h
        .billing
        .render_document(id_from_hex(&d_2c.draft), DocumentFormat::Markdown)
        .expect("unused Fixed/Note siblings with missing blobs must not break rendering a valid T&M draft");
    assert!(d_2c_md.content.contains("Entwicklung"));
    assert!(d_2c_md.content.contains("-3"));
}

#[test]
fn slice4_merged_peer_overlaps_and_unbilled_fixed_scope() {
    use std::io::Write;

    let merge_piles = |dst: &std::path::Path, src: &std::path::Path| {
        let bytes = fs::read(src).unwrap();
        let mut f = fs::OpenOptions::new().append(true).open(dst).unwrap();
        f.write_all(&bytes).unwrap();
    };
    let clone_peer = |h: &Harness, name: &str| -> (std::path::PathBuf, Billing) {
        let p2 = h._dir.path().join(name);
        fs::copy(&h.pile, &p2).unwrap();
        let key = h._dir.path().join("erp.key");
        let routes = h.storage.collection_routes().unwrap().clone();
        let storage = Storage::shared_local(p2.clone(), Some(key)).with_collections(routes);
        (p2, Billing::with_storage(storage))
    };

    let actor = genid().id;
    let worker = genid().id;

    // Case A: Two independent peers each draft the same €100 fixed quote line before syncing.
    let h_fixed = Harness::new();
    let pa = h_fixed
        .billing
        .add_project(NewProject {
            title: "Merged Fixed Overlap".into(),
            customer_label: "Peer A/B GmbH".into(),
            customer: None,
            project_ref: Some("P-OVERLAP-FIX".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pa_id = id_from_hex(&pa.project);
    let qa = h_fixed
        .billing
        .add_quote(NewQuote {
            project: pa_id,
            quote_date: "2026-11-01".into(),
            label: Some("AN-FIX-1".into()),
            lines: vec![NewQuoteLine {
                description: "Fixed Deliverable".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "100.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let qa_id = id_from_hex(&qa.quote);
    let ql_a = qa.lines[0].id.clone();

    let (peer2_fixed_pile, peer2_fixed) = clone_peer(&h_fixed, "peer2-fixed.pile");
    let d1 = h_fixed
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pa_id,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-Peer1".into()),
            quote: Some(qa_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let d2 = peer2_fixed
        .create_invoice_draft(NewInvoiceDraft {
            project: pa_id,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-Peer2".into()),
            quote: Some(qa_id),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    merge_piles(&h_fixed.pile, &peer2_fixed_pile);

    let sum_a = h_fixed.billing.project_summary(pa_id).unwrap();
    assert!(
        sum_a.unbilled_fixed_scope.contains("approval")
            && sum_a.unbilled_fixed_scope.contains("delivery")
            && sum_a.unbilled_fixed_scope.contains("Storno"),
        "ProjectSummary must expose unbilled_fixed_scope: {:?}",
        sum_a.unbilled_fixed_scope
    );
    assert!(
        sum_a.diagnostics.iter().any(|d| d.contains(&ql_a) && d.contains(&d1.draft) && d.contains(&d2.draft)),
        "merged duplicate fixed-line drafts must emit a diagnostic naming quote line and both drafts, got: {:?}",
        sum_a.diagnostics
    );
    let ov_a = h_fixed.billing.list_projects(ProjectsFilter::default()).unwrap();
    assert!(
        ov_a.unbilled_fixed_scope.contains("approval")
            && ov_a.unbilled_fixed_scope.contains("delivery")
            && ov_a.unbilled_fixed_scope.contains("Storno"),
        "ProjectsOverview must expose unbilled_fixed_scope: {:?}",
        ov_a.unbilled_fixed_scope
    );
    assert_eq!(ov_a.definite_projects_count, 0);
    assert_eq!(ov_a.projects_with_diagnostics_count, 1);
    assert_eq!(ov_a.definite_active_drafts_net_eur, "0.00 EUR");
    let ov_a_unbilled = h_fixed
        .billing
        .list_projects(ProjectsFilter {
            only_with_unbilled: true,
            customer_contains: None,
            query: None,
        })
        .unwrap();
    assert_eq!(ov_a_unbilled.excluded_projects_with_diagnostics, vec![pa.project.clone()]);

    // Crediting d2 resolves the fixed-line overlap and restores definite totals (€100 net after credits).
    h_fixed
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pa_id,
            source_draft: id_from_hex(&d2.draft),
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-Resolve-Dup".into()),
            reason: "Duplicate peer draft cancelled".into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let ov_a_resolved = h_fixed.billing.list_projects(ProjectsFilter::default()).unwrap();
    assert_eq!(ov_a_resolved.definite_projects_count, 1);
    assert_eq!(ov_a_resolved.projects_with_diagnostics_count, 0);
    assert_eq!(ov_a_resolved.definite_net_after_credits_eur, "100.00 EUR");

    // Case B: Two independent peers each credit the same €100 source invoice draft line before syncing.
    let h_cred = Harness::new();
    let pb = h_cred
        .billing
        .add_project(NewProject {
            title: "Merged Credit Overlap".into(),
            customer_label: "Peer Credit GmbH".into(),
            customer: None,
            project_ref: Some("P-OVERLAP-CN".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pb_id = id_from_hex(&pb.project);
    let qb = h_cred
        .billing
        .add_quote(NewQuote {
            project: pb_id,
            quote_date: "2026-11-01".into(),
            label: Some("AN-CN-1".into()),
            lines: vec![NewQuoteLine {
                description: "Fixed Item".into(),
                billing_mode: BillingMode::Fixed,
                quantity: "1".into(),
                unit: "pauschal".into(),
                unit_price_eur: "100.00".into(),
                tax_rate_percent: "19".into(),
                discount_percent: None,
            }],
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let db = h_cred
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pb_id,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-CN-1".into()),
            quote: Some(id_from_hex(&qb.quote)),
            include_fixed_quote_lines: true,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let db_id = id_from_hex(&db.draft);
    let dl_b = db.lines[0].id.clone();

    let (peer2_cred_pile, peer2_cred) = clone_peer(&h_cred, "peer2-cred.pile");
    let cn1 = h_cred
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pb_id,
            source_draft: db_id,
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-Peer1".into()),
            reason: "Peer 1 Storno".into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let cn2 = peer2_cred
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pb_id,
            source_draft: db_id,
            credit_date: "2026-11-06".into(),
            credit_label: Some("GS-Peer2".into()),
            reason: "Peer 2 Storno".into(),
            draft_lines: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    merge_piles(&h_cred.pile, &peer2_cred_pile);

    let sum_b = h_cred.billing.project_summary(pb_id).unwrap();
    assert!(
        sum_b.diagnostics.iter().any(|d| d.contains(&dl_b) && d.contains(&cn1.credit_note) && d.contains(&cn2.credit_note)),
        "merged duplicate credit notes must emit a diagnostic naming source draft line and both credit notes, got: {:?}",
        sum_b.diagnostics
    );
    let ov_b = h_cred.billing.list_projects(ProjectsFilter::default()).unwrap();
    assert_eq!(ov_b.definite_projects_count, 0);
    assert_eq!(ov_b.projects_with_diagnostics_count, 1);
    assert_eq!(ov_b.definite_active_credits_net_eur, "0.00 EUR");
    assert_eq!(ov_b.definite_net_after_credits_eur, "0.00 EUR");
    assert_eq!(ov_b.definite_unbilled_fixed_net_eur, "0.00 EUR");

    // Jointly superseding both duplicate credit notes into one resolves the overlap cleanly.
    h_cred
        .billing
        .create_credit_note_draft(NewCreditNoteDraft {
            project: pb_id,
            source_draft: db_id,
            credit_date: "2026-11-07".into(),
            credit_label: Some("GS-Reconciled".into()),
            reason: "Reconciled single Storno".into(),
            draft_lines: None,
            actor,
            supersedes: vec![id_from_hex(&cn1.credit_note), id_from_hex(&cn2.credit_note)],
        })
        .unwrap();
    let ov_b_resolved = h_cred.billing.list_projects(ProjectsFilter::default()).unwrap();
    assert_eq!(ov_b_resolved.definite_projects_count, 1);
    assert_eq!(ov_b_resolved.projects_with_diagnostics_count, 0);
    assert_eq!(ov_b_resolved.definite_active_credits_net_eur, "100.00 EUR");
    assert_eq!(ov_b_resolved.definite_net_after_credits_eur, "0.00 EUR");
    assert_eq!(ov_b_resolved.definite_unbilled_fixed_net_eur, "100.00 EUR");

    // Case C: Two independent peers each draft the same active billable time entry before syncing.
    let h_time = Harness::new();
    let pc = h_time
        .billing
        .add_project(NewProject {
            title: "Merged Time Overlap".into(),
            customer_label: "Peer Time GmbH".into(),
            customer: None,
            project_ref: Some("P-OVERLAP-TM".into()),
            description: None,
            budget_eur: None,
            actor,
        })
        .unwrap();
    let pc_id = id_from_hex(&pc.project);
    let tc = h_time
        .billing
        .add_time(NewTimeEntry {
            project: pc_id,
            quote_line: None,
            service_date: "2026-11-02".into(),
            hours: "2".into(),
            billable: true,
            hourly_rate_eur: Some("100.00".into()),
            performer: worker,
            note: "Workshop".into(),
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let tc_id = id_from_hex(&tc.time_entry);

    let (peer2_time_pile, peer2_time) = clone_peer(&h_time, "peer2-time.pile");
    let dt1 = h_time
        .billing
        .create_invoice_draft(NewInvoiceDraft {
            project: pc_id,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-TM-1".into()),
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![tc_id]),
            default_tax_rate_percent: Some("19".into()),
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    let dt2 = peer2_time
        .create_invoice_draft(NewInvoiceDraft {
            project: pc_id,
            draft_date: "2026-11-05".into(),
            draft_label: Some("RE-TM-2".into()),
            quote: None,
            include_fixed_quote_lines: false,
            fixed_quote_lines: None,
            fixed_rollup: None,
            time_entries: Some(vec![tc_id]),
            default_tax_rate_percent: Some("19".into()),
            tax_rate_override_percent: None,
            actor,
            supersedes: vec![],
        })
        .unwrap();
    merge_piles(&h_time.pile, &peer2_time_pile);

    let sum_c = h_time.billing.project_summary(pc_id).unwrap();
    assert!(
        sum_c.diagnostics.iter().any(|d| d.contains(&tc.time_entry) && d.contains(&dt1.draft) && d.contains(&dt2.draft)),
        "merged duplicate time-entry drafts must emit a diagnostic naming time entry and both drafts, got: {:?}",
        sum_c.diagnostics
    );
    let ov_c = h_time.billing.list_projects(ProjectsFilter::default()).unwrap();
    assert_eq!(ov_c.definite_projects_count, 0);
    assert_eq!(ov_c.projects_with_diagnostics_count, 1);
    assert_eq!(ov_c.definite_active_drafts_net_eur, "0.00 EUR");
}
