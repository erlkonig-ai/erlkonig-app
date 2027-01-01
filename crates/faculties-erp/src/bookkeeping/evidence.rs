//! Read-only evidence questions over the routed ERP collection.
//!
//! Both read the one snapshot the hosted view already holds; neither writes,
//! opens a pile of its own, or keeps a model of the collection between calls.
//! They report what a source recorded: no answer here says that an invoice is
//! paid, unpaid or settled.

use super::*;
use crate::datev::schema as ds;
use crate::finance::civil_day::{CivilDate, CivilDay};
use crate::revolver::billing_list::{self, PastDue};
use crate::revolver::dossier::{format_eur, format_quantity};
use num_rational::Ratio;
use std::collections::{BTreeMap, BTreeSet};

/// Most rows one answer returns.
pub const MAX_LIMIT: usize = 200;

/// What a DATEV reference answer covers and what it does not establish.
pub const DATEV_REFERENCE_SCOPE: &str = "DATEV bookings whose stored Belegfeld 1 equals the \
reference byte for byte. Belegfeld 2 and Buchungstext are not searched, and a reference written \
differently (case, spaces, prefix) is not found. A booking is one row content in one export: the \
same booking in two exports is listed once per export, and source_rows says how many identical \
rows that export held. Amounts are shown as recorded, signed by their Soll/Haben indicator (Haben \
negative), in the currency each row records, with Skonto as stated; they are never added across \
bookings or exports, and no booking is read as payment, settlement or its absence.";

#[derive(Debug, Serialize)]
pub struct DatevAccountEvidence {
    pub account: String,
    pub number: Vec<String>,
    pub consultant: Vec<String>,
    pub client: Vec<String>,
}

/// One DATEV booking naming the reference. Every field lists each value the
/// collection holds for it, so a conflict shows as two values.
#[derive(Debug, Serialize)]
pub struct DatevBookingEvidence {
    pub booking: String,
    pub exports: Vec<String>,
    /// Identical rows in the export, as recorded.
    pub source_rows: Vec<String>,
    /// Belegdatum.
    pub posted_on: Vec<String>,
    /// WKZ Umsatz.
    pub currency: Vec<String>,
    /// Signed Umsatz of an EUR row.
    pub amount_eur: Vec<String>,
    /// Signed Umsatz of a non-EUR row, in `currency`, unconverted.
    pub recorded_amount: Vec<String>,
    /// Skonto of an EUR row.
    pub discount_eur: Vec<String>,
    /// Skonto of a non-EUR row, in `currency`.
    pub recorded_discount: Vec<String>,
    pub rate: Vec<String>,
    pub base_amount: Vec<String>,
    pub base_currency: Vec<String>,
    pub account: Vec<DatevAccountEvidence>,
    pub contra_account: Vec<DatevAccountEvidence>,
    pub tax_key: Vec<String>,
    pub document_number: Vec<String>,
    pub document_field_2: Vec<String>,
    pub text: Vec<String>,
}

/// One export that supplied a shown booking, as its header states.
#[derive(Debug, Serialize)]
pub struct DatevExportEvidence {
    pub export: String,
    /// Files entity of the original bytes, in this workspace's Files.
    pub source_file: Vec<String>,
    pub imported_by: Vec<String>,
    pub marker: Vec<String>,
    pub category: Vec<String>,
    pub format_name: Vec<String>,
    pub format_version: Vec<String>,
    /// "Erzeugt am", verbatim, no zone stated.
    pub created_at: Vec<String>,
    pub consultant: Vec<String>,
    pub client: Vec<String>,
    pub fiscal_year_start: Vec<String>,
    pub period_from: Vec<String>,
    pub period_to: Vec<String>,
    pub currency: Vec<String>,
    /// Bookings in this export that name the reference, shown or not.
    pub bookings_naming_reference: usize,
}

#[derive(Debug, Serialize)]
pub struct DatevReferenceEvidence {
    pub reference: String,
    pub scope: String,
    pub matched_bookings: usize,
    pub matched_exports: usize,
    pub limit: usize,
    /// Earliest Belegdatum first.
    pub bookings: Vec<DatevBookingEvidence>,
    pub bookings_not_shown: usize,
    /// The exports of the shown bookings.
    pub exports: Vec<DatevExportEvidence>,
    pub diagnostics: Vec<String>,
}

fn texts(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    entity: Id,
    attr: &Attribute<inlineencodings::Handle<blobencodings::UTF8String>>,
    diagnostics: &mut Vec<String>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for handle in find!(h: Text, pattern!(facts, [{ entity @ attr: ?h }])) {
        match BlobStoreGet::get::<View<str>, _>(reader, handle) {
            Ok(text) => {
                out.insert(text.to_string());
            }
            Err(error) => diagnostics.push(format!(
                "{entity:X}: text blob {handle:?} unavailable: {error}"
            )),
        }
    }
    out.into_iter().collect()
}

fn days(facts: &TribleSet, entity: Id, attr: &Attribute<CivilDay>) -> Vec<String> {
    let days: BTreeSet<String> = find!(d: CivilDate, pattern!(facts, [{ entity @ attr: ?d }]))
        .map(|d| d.to_string())
        .collect();
    days.into_iter().collect()
}

fn eur(
    facts: &TribleSet,
    entity: Id,
    attr: &Attribute<inlineencodings::Currency<Euro>>,
) -> Vec<String> {
    let values: BTreeSet<Ratio<i128>> =
        find!(v: Amount<Euro>, pattern!(facts, [{ entity @ attr: ?v }]))
            .map(|v| v.ratio())
            .collect();
    values.into_iter().map(format_eur).collect()
}

fn exact(facts: &TribleSet, entity: Id, attr: &Attribute<inlineencodings::R256BE>) -> Vec<String> {
    let values: BTreeSet<Ratio<i128>> =
        find!(v: Ratio<i128>, pattern!(facts, [{ entity @ attr: ?v }])).collect();
    values.into_iter().map(format_quantity).collect()
}

fn ints(facts: &TribleSet, entity: Id, attr: &Attribute<inlineencodings::I256BE>) -> Vec<String> {
    let values: BTreeSet<i128> = find!(v: i128, pattern!(facts, [{ entity @ attr: ?v }])).collect();
    values.into_iter().map(|v| v.to_string()).collect()
}

fn uints(facts: &TribleSet, entity: Id, attr: &Attribute<inlineencodings::U256BE>) -> Vec<String> {
    let values: BTreeSet<u128> = find!(v: u128, pattern!(facts, [{ entity @ attr: ?v }])).collect();
    values.into_iter().map(|v| v.to_string()).collect()
}

fn ids(facts: &TribleSet, entity: Id, attr: &Attribute<inlineencodings::GenId>) -> Vec<Id> {
    let values: BTreeSet<Id> = find!(v: Id, pattern!(facts, [{ entity @ attr: ?v }])).collect();
    values.into_iter().collect()
}

fn accounts(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    booking: Id,
    attr: &Attribute<inlineencodings::GenId>,
    diagnostics: &mut Vec<String>,
) -> Vec<DatevAccountEvidence> {
    ids(facts, booking, attr)
        .into_iter()
        .map(|chart_account| DatevAccountEvidence {
            account: hex(chart_account),
            number: texts(
                facts,
                reader,
                chart_account,
                &ds::account::number,
                diagnostics,
            ),
            consultant: ints(facts, chart_account, &ds::account::consultant),
            client: ints(facts, chart_account, &ds::account::client),
        })
        .collect()
}

/// DATEV bookings whose Belegfeld 1 is exactly `reference`, cut to `limit`.
pub fn datev_reference_in(
    facts: &TribleSet,
    reader: &FacultySnapshot,
    reference: &str,
    limit: usize,
) -> Result<DatevReferenceEvidence> {
    ensure!(!reference.is_empty(), "reference must not be empty");
    ensure!(
        (1..=MAX_LIMIT).contains(&limit),
        "limit must be between 1 and {MAX_LIMIT}"
    );
    let mut diagnostics = Vec::new();
    let matched: BTreeSet<Id> = find!(
        b: Id,
        pattern!(facts, [{ ?b @ metadata::tag: ds::KIND_BOOKING,
            ds::booking::document_number: reference }])
    )
    .collect();
    let mut per_export: BTreeMap<Id, usize> = BTreeMap::new();
    let mut ordered: Vec<(Vec<String>, Vec<Id>, Id)> = matched
        .iter()
        .map(|&booking| {
            let exports = ids(facts, booking, &ds::booking::batch);
            for &export in &exports {
                *per_export.entry(export).or_default() += 1;
            }
            (
                days(facts, booking, &ds::booking::posted_on),
                exports,
                booking,
            )
        })
        .collect();
    ordered.sort();
    let bookings_not_shown = ordered.len().saturating_sub(limit);
    ordered.truncate(limit);

    let mut shown_exports = BTreeSet::new();
    let bookings = ordered
        .into_iter()
        .map(|(posted_on, exports, booking)| {
            shown_exports.extend(exports.iter().copied());
            DatevBookingEvidence {
                booking: hex(booking),
                exports: exports.into_iter().map(hex).collect(),
                source_rows: ints(facts, booking, &ds::booking::source_rows),
                posted_on,
                currency: texts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::currency,
                    &mut diagnostics,
                ),
                amount_eur: eur(facts, booking, &ds::booking::amount),
                recorded_amount: exact(facts, booking, &ds::booking::recorded_amount),
                discount_eur: eur(facts, booking, &ds::booking::discount),
                recorded_discount: exact(facts, booking, &ds::booking::recorded_discount),
                rate: exact(facts, booking, &ds::booking::rate),
                base_amount: exact(facts, booking, &ds::booking::base_amount),
                base_currency: texts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::base_currency,
                    &mut diagnostics,
                ),
                account: accounts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::account,
                    &mut diagnostics,
                ),
                contra_account: accounts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::contra_account,
                    &mut diagnostics,
                ),
                tax_key: texts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::tax_key,
                    &mut diagnostics,
                ),
                document_number: texts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::document_number,
                    &mut diagnostics,
                ),
                document_field_2: texts(
                    facts,
                    reader,
                    booking,
                    &ds::booking::document_field_2,
                    &mut diagnostics,
                ),
                text: texts(facts, reader, booking, &ds::booking::text, &mut diagnostics),
            }
        })
        .collect();
    let exports = shown_exports
        .into_iter()
        .map(|export| DatevExportEvidence {
            export: hex(export),
            source_file: ids(facts, export, &source_file)
                .into_iter()
                .map(hex)
                .collect(),
            imported_by: ids(facts, export, &board::by)
                .into_iter()
                .map(hex)
                .collect(),
            marker: texts(facts, reader, export, &ds::batch::marker, &mut diagnostics),
            category: uints(facts, export, &ds::batch::category),
            format_name: texts(
                facts,
                reader,
                export,
                &ds::batch::format_name,
                &mut diagnostics,
            ),
            format_version: uints(facts, export, &ds::batch::format_version),
            created_at: texts(
                facts,
                reader,
                export,
                &ds::batch::created_at,
                &mut diagnostics,
            ),
            consultant: ints(facts, export, &ds::batch::consultant),
            client: ints(facts, export, &ds::batch::client),
            fiscal_year_start: days(facts, export, &ds::batch::fiscal_year_start),
            period_from: days(facts, export, &ds::batch::period_from),
            period_to: days(facts, export, &ds::batch::period_to),
            currency: texts(
                facts,
                reader,
                export,
                &ds::batch::currency,
                &mut diagnostics,
            ),
            bookings_naming_reference: per_export[&export],
        })
        .collect();
    Ok(DatevReferenceEvidence {
        reference: reference.to_owned(),
        scope: DATEV_REFERENCE_SCOPE.to_owned(),
        matched_bookings: matched.len(),
        matched_exports: per_export.len(),
        limit,
        bookings,
        bookings_not_shown,
        exports,
        diagnostics,
    })
}

impl Bookkeeping {
    /// Revolver invoices showing a past-due balance as of `as_of`, read from
    /// the Revolver records held in this workspace. Performs no writes.
    pub fn revolver_past_due(&self, as_of: &str, limit: usize) -> Result<PastDue> {
        ensure!(
            (1..=MAX_LIMIT).contains(&limit),
            "limit must be between 1 and {MAX_LIMIT}"
        );
        let as_of = billing_list::parse_as_of(as_of)?;
        self.with_view(false, |_, _, facts, reader| {
            billing_list::past_due(facts, reader, &as_of, limit)
        })
    }

    /// DATEV booking evidence naming one exact Belegfeld 1. Performs no writes.
    pub fn datev_reference(&self, reference: &str, limit: usize) -> Result<DatevReferenceEvidence> {
        ensure!(!reference.is_empty(), "reference must not be empty");
        self.with_view(false, |_, _, facts, reader| {
            datev_reference_in(facts, reader, reference, limit)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookkeeping::mcp::Erp;
    use faculties::mcp::Faculty;
    use faculties::out::{Out, Part};
    use serde_json::{json, Value};
    use std::fs;
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};

    /// Two workspaces on one pile, each with its own ERP and Files roles.
    struct Fixture {
        storage: Storage,
        path: std::path::PathBuf,
        dir: tempfile::TempDir,
        a: Erp,
        b: Erp,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("synthetic.pile");
            let key = dir.path().join("synthetic.key");
            fs::File::create(&path).unwrap();
            faculties::storage::initialize_signer(&path, Some(&key)).unwrap();
            let storage = Storage::shared_local(path.clone(), Some(key));
            let [a, b] = ["A", "B"].map(|w| {
                let routes = storage
                    .with_pile(|store, signer| {
                        let policy = AdmissionPolicy::direct(signer.verifying_key());
                        let policy = CollectionPolicy::new(policy.clone(), policy);
                        let erp = store
                            .collection(&format!("synthetic {w} bookkeeping"), policy.clone())?;
                        let files = store.collection(&format!("synthetic {w} files"), policy)?;
                        Ok(BTreeMap::from([
                            (DEFAULT_SCOPE_ID, erp.handle()),
                            (faculties::schemas::files::DEFAULT_SCOPE_ID, files.handle()),
                        ]))
                    })
                    .unwrap();
                Erp::with_storage(storage.clone().with_collections(routes))
            });
            Self {
                storage,
                path,
                dir,
                a,
                b,
            }
        }
        fn call(&self, erp: &Erp, tool: &str, args: Value) -> Result<Value> {
            let mut text = String::new();
            erp.call(
                tool,
                Bytes::from(serde_json::to_vec(&args).unwrap()),
                &mut Out::new(&mut |part| {
                    if let Part::Text { text: value } = part {
                        text.push_str(&value);
                    }
                    Ok(())
                }),
            )?;
            Ok(serde_json::from_str(&text).unwrap())
        }
        fn import(&self, erp: &Erp, name: &str, bytes: String) -> Value {
            let path = self.dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            self.call(
                erp,
                "erp_datev_import",
                json!({
                    "path": path, "name": name, "actor": format!("{:X}", genid().id),
                }),
            )
            .unwrap()
        }
        fn reference(&self, erp: &Erp, reference: &str, limit: Option<usize>) -> Value {
            let mut args = json!({"reference": reference});
            if let Some(limit) = limit {
                args["limit"] = json!(limit);
            }
            self.call(erp, "erp_datev_reference", args).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.storage.close().unwrap();
        }
    }

    fn export(created: &str, rows: &str) -> String {
        format!(
            "\"EXTF\";700;21;\"Buchungsstapel\";13;{created};;\"\";\"\";\"\";\
             10001;20002;20310101;4;20310101;20311231;\"Synthetic\";\"\";1;;0;\"EUR\"\n\
             Umsatz;S/H;WKZ;Kurs;Basis;WKZ-Basis;Konto;Gegenkonto;BU;Belegdatum;Belegfeld1;Belegfeld2;Skonto;Buchungstext\n\
             {rows}"
        )
    }

    // The invoice, its payment with Skonto (twice in the export), a dollar
    // row, and near misses that must not match RE-1.
    const FIRST: &str = "119,00;S;EUR;;;;10000;8400;3;0512;\"RE-1\";\"\";;\"Synthetic invoice\"\n\
        116,62;H;EUR;;;;1200;10000;;2012;\"RE-1\";\"K-9\";\"2,38\";\"Synthetic payment\"\n\
        116,62;H;EUR;;;;1200;10000;;2012;\"RE-1\";\"K-9\";\"2,38\";\"Synthetic payment\"\n\
        108,50;H;USD;1,085;100,00;EUR;1100;4100;;0204;\"RE-1\";\"\";\"1,00\";\"Software\"\n\
        119,00;S;EUR;;;;10000;8400;3;0612;\"RE-10\";\"\";;\"Other invoice\"\n\
        119,00;S;EUR;;;;10000;8400;3;0612;\"re-1\";\"\";;\"Other case\"\n\
        119,00;S;EUR;;;;10000;8400;3;0612;\"\";\"RE-1\";;\"RE-1 in Belegfeld 2\"\n";

    // A later export repeats the invoice row exactly and states it at another amount.
    const SECOND: &str = "119,00;S;EUR;;;;10000;8400;3;0512;\"RE-1\";\"\";;\"Synthetic invoice\"\n\
        120,00;S;EUR;;;;10000;8400;3;0512;\"RE-1\";\"\";;\"Synthetic invoice\"\n";

    #[test]
    fn datev_reference_lists_every_export_as_recorded_and_stays_in_its_workspace() {
        let f = Fixture::new();
        let first = f.import(&f.a, "first.csv", export("20310502103000000", FIRST));
        let second = f.import(&f.a, "second.csv", export("20310601103000000", SECOND));
        assert_ne!(first["batch"], second["batch"]);
        let before = fs::read(&f.path).unwrap();

        let all = f.reference(&f.a, "RE-1", None);
        assert_eq!(all["matched_bookings"], 5, "{all:#}");
        assert_eq!(all["matched_exports"], 2);
        assert_eq!(all["bookings_not_shown"], 0);
        assert!(
            all.get("total").is_none() && all.get("total_eur").is_none(),
            "nothing is summed"
        );
        let bookings = all["bookings"].as_array().unwrap();
        for b in bookings {
            assert_eq!(
                b["document_number"],
                json!(["RE-1"]),
                "only the exact Belegfeld 1"
            );
            assert_eq!(b["exports"].as_array().unwrap().len(), 1);
        }
        assert_eq!(
            bookings
                .iter()
                .map(|b| b["posted_on"][0].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "2031-04-02",
                "2031-12-05",
                "2031-12-05",
                "2031-12-05",
                "2031-12-20"
            ],
            "earliest Belegdatum first"
        );
        let usd = &bookings[0];
        assert_eq!(usd["currency"], json!(["USD"]));
        assert_eq!(
            usd["amount_eur"],
            json!([]),
            "a dollar amount is never shown as euros"
        );
        assert_eq!(usd["recorded_amount"], json!(["-108.5"]));
        assert_eq!(usd["recorded_discount"], json!(["1"]));
        assert_eq!(
            (usd["rate"].clone(), usd["base_amount"].clone()),
            (json!(["1.085"]), json!(["-100"]))
        );
        assert_eq!(usd["base_currency"], json!(["EUR"]));

        let invoice_rows: Vec<&Value> = bookings[1..4].iter().collect();
        let amounts: Vec<(&str, &str)> = invoice_rows
            .iter()
            .map(|b| {
                (
                    b["amount_eur"][0].as_str().unwrap(),
                    b["exports"][0].as_str().unwrap(),
                )
            })
            .collect();
        let first_batch = first["batch"].as_str().unwrap();
        let second_batch = second["batch"].as_str().unwrap();
        let mut sorted = amounts.clone();
        sorted.sort();
        let mut expected = vec![
            ("119.00 EUR", first_batch),
            ("119.00 EUR", second_batch),
            ("120.00 EUR", second_batch),
        ];
        expected.sort();
        assert_eq!(
            sorted, expected,
            "the same row in two exports is two bookings; a differing amount stays beside it"
        );
        for b in &invoice_rows {
            assert_eq!(b["source_rows"], json!(["1"]));
            assert_eq!(b["account"][0]["number"], json!(["10000"]));
            assert_eq!(b["contra_account"][0]["number"], json!(["8400"]));
            assert_eq!(b["tax_key"], json!(["3"]));
            assert_eq!(
                b["document_field_2"],
                json!([]),
                "an empty field stays absent"
            );
        }
        let payment = &bookings[4];
        assert_eq!(
            payment["amount_eur"],
            json!(["-116.62 EUR"]),
            "Haben is negative, as recorded"
        );
        assert_eq!(payment["discount_eur"], json!(["2.38 EUR"]));
        assert_eq!(
            payment["source_rows"],
            json!(["2"]),
            "two identical rows, one booking"
        );
        assert_eq!(payment["document_field_2"], json!(["K-9"]));
        assert_eq!(payment["account"][0]["consultant"], json!(["10001"]));
        assert_eq!(payment["account"][0]["client"], json!(["20002"]));

        let exports = all["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 2);
        for e in exports {
            let counted = if e["export"] == first["batch"] { 3 } else { 2 };
            assert_eq!(e["bookings_naming_reference"], counted);
            assert_eq!(e["marker"], json!(["EXTF"]));
            assert_eq!(e["category"], json!(["21"]));
            assert_eq!(e["period_from"], json!(["2031-01-01"]));
            assert_eq!(e["currency"], json!(["EUR"]));
            assert_eq!(e["source_file"].as_array().unwrap().len(), 1);
        }
        assert!(all["scope"]
            .as_str()
            .unwrap()
            .contains("never added across bookings or exports"));

        let bounded = f.reference(&f.a, "RE-1", Some(2));
        assert_eq!(bounded["bookings"].as_array().unwrap().len(), 2);
        assert_eq!(
            (
                bounded["matched_bookings"].clone(),
                bounded["bookings_not_shown"].clone()
            ),
            (json!(5), json!(3))
        );
        assert_eq!(
            bounded["exports"].as_array().unwrap().len(),
            2,
            "the exports of the shown bookings"
        );

        for (reference, count) in [
            ("RE-10", 1),
            ("re-1", 1),
            ("RE-404", 0),
            (" RE-1", 0),
            ("RE-1 ", 0),
        ] {
            assert_eq!(
                f.reference(&f.a, reference, None)["matched_bookings"],
                count,
                "{reference:?}"
            );
        }
        let missing = f.reference(&f.a, "RE-404", None);
        assert_eq!(
            (missing["bookings"].clone(), missing["exports"].clone()),
            (json!([]), json!([]))
        );

        let other = f.reference(&f.b, "RE-1", None);
        assert_eq!(other["matched_bookings"], 0, "B does not see A's exports");
        assert_eq!(fs::read(&f.path).unwrap(), before, "reads write nothing");

        f.import(&f.b, "first.csv", export("20310502103000000", FIRST));
        let b_view = f.reference(&f.b, "RE-1", None);
        assert_eq!(
            (
                b_view["matched_bookings"].clone(),
                b_view["matched_exports"].clone()
            ),
            (json!(3), json!(1))
        );
        assert_eq!(
            f.reference(&f.a, "RE-1", None)["matched_bookings"],
            5,
            "B's import leaves A alone"
        );
    }
}
