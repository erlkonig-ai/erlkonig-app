//! Synthetic reference-job pilot tests for native project -> quote -> booked
//! time -> draft-only customer invoice calculations (`a5230667` / `0f8077c1`).

use std::collections::BTreeMap;
use std::fs;

use faculties::collection_names::open_workspace_write_in;
use faculties::storage::Storage;
use faculties_erp::access::{initialize_collection, initialize_signer};
use faculties_erp::billing::{
    Billing, BillingMode, NewInvoiceDraft, NewProject, NewQuote, NewQuoteLine, NewTimeEntry,
};
use faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;
use faculties_erp::revolver::schema::line;
use tempfile::TempDir;
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::inline::encodings::money::{Amount, Euro};
use triblespace::core::inline::TryToInline;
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
            time_entries: None,
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t1.time_entry)]),
            default_tax_rate_percent: None,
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
            time_entries: None,
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t_unlinked.time_entry)]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t_frac.time_entry)]),
            default_tax_rate_percent: None,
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

    let err_conflict = h.billing.project_summary(project_id).unwrap_err();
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
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t_day_mismatch.time_entry)]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t_day_override.time_entry)]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t_orig.time_entry)]),
            default_tax_rate_percent: None,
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
            time_entries: Some(vec![id_from_hex(&t_corr.time_entry)]),
            default_tax_rate_percent: None,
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
            time_entries: None,
            default_tax_rate_percent: None,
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
            time_entries: None,
            default_tax_rate_percent: None,
            actor,
            supersedes: vec![id_from_hex(&d_time_v1.draft)],
        })
        .unwrap();
    assert_eq!(d_time_v2.net_eur, "600.00 EUR");
    assert_eq!(d_time_v2.included_time_entries, vec![t_corr.time_entry]);
}
