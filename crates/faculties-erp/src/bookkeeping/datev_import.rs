//! DATEV-Format exports through the ordinary bookkeeping import path.
//!
//! The original bytes go to Files first, as every other import's do. The
//! records become intrinsic entities, so the same export imported again states
//! nothing new and the commit is skipped. A booking's identity is its batch
//! (the exact export bytes) plus everything the row records: DATEV-Format has
//! no booking GUID, so the same booking exported twice in two different
//! exports is two bookings here. Nothing is converted between currencies.

use super::*;
use crate::datev::{
    self, schema as ds, BookingRow, DatevExport, ExportHeader, ExportRows, PartyRow,
};
use crate::finance::civil_day::CivilDate;
use num_rational::Ratio;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct DatevImported {
    /// Files entity for these exact bytes under this name.
    pub file: String,
    /// The export: one entity per distinct original bytes.
    pub batch: String,
    /// `EXTF` or `DTVF`, as the header states.
    pub marker: String,
    /// DATEV data category: 21 Buchungsstapel, 16 Debitoren/Kreditoren.
    pub category: u32,
    /// Data rows read from the export.
    pub rows: usize,
    /// Distinct records (bookings or business-partner records) they state.
    pub records: usize,
    /// Distinct accounts referenced.
    pub accounts: usize,
    /// False when every fact was already present: nothing was written.
    pub written: bool,
}

fn civil_day(date: &datev::NaiveDate) -> Result<CivilDate> {
    CivilDate::parse(&format!(
        "{:04}-{:02}-{:02}",
        date.year, date.month, date.day
    ))
}

fn ratio(units: i128, scale: u32) -> Result<Ratio<i128>> {
    let denominator = 10i128
        .checked_pow(scale)
        .context("decimal has more places than an exact ratio holds")?;
    Ok(Ratio::new(units, denominator))
}

fn euros(units: i128, scale: u32) -> Result<Inline<Currency<Euro>>> {
    let amount = Amount::<Euro>::from_units(units, scale)
        .map_err(|e| anyhow::anyhow!("euro amount: {e:?}"))?;
    amount
        .try_to_inline()
        .map_err(|e| anyhow::anyhow!("encode euro amount: {e:?}"))
}

fn stated(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

fn account_entity(header: &ExportHeader, number: &str) -> Fragment {
    entity! {
        metadata::tag: ds::KIND_ACCOUNT,
        ds::account::consultant: header.consultant,
        ds::account::client: header.client,
        ds::account::number: number,
    }
}

fn batch_entity(header: &ExportHeader, content: Content, file: Id, actor: Id) -> Result<Fragment> {
    let mut batch = entity! { metadata::tag: ds::KIND_BATCH, source_bytes: content };
    let id = batch.root().expect("batch root");
    let (period_from, period_to) = match &header.period {
        Some((from, to)) => (Some(civil_day(from)?), Some(civil_day(to)?)),
        None => (None, None),
    };
    batch += entity! { ExclusiveId::force_ref(&id) @
        source_file: file,
        board::by: actor,
        ds::batch::marker: header.marker.as_str(),
        ds::batch::category: header.category,
        ds::batch::format_name: header.format_name.as_str(),
        ds::batch::format_version: header.format_version,
        ds::batch::created_at?: stated(&header.created_at),
        ds::batch::consultant: header.consultant,
        ds::batch::client: header.client,
        ds::batch::fiscal_year_start: civil_day(&header.fiscal_year_start)?,
        ds::batch::account_length?: header.account_length,
        ds::batch::period_from?: period_from,
        ds::batch::period_to?: period_to,
        ds::batch::currency: header.currency.as_str(),
    };
    Ok(batch)
}

fn booking_entity(row: &BookingRow, batch_id: Id, debit_id: Id, credit_id: Id) -> Result<Fragment> {
    let euro = row.currency == "EUR";
    let amount = euro
        .then(|| euros(row.amount_units, row.amount_scale))
        .transpose()?;
    let recorded_amount = (!euro)
        .then(|| ratio(row.amount_units, row.amount_scale))
        .transpose()?;
    let (discount, recorded_discount) = match row.skonto {
        Some((units, scale)) if euro => (Some(euros(units, scale)?), None),
        Some((units, scale)) => (None, Some(ratio(units, scale)?)),
        None => (None, None),
    };
    let rate = row
        .rate
        .map(|(units, scale)| ratio(units, scale))
        .transpose()?;
    let (base_amount, base_currency) = match &row.base_amount {
        Some((units, scale, code)) => (Some(ratio(*units, *scale)?), Some(code.as_str())),
        None => (None, None),
    };
    Ok(entity! {
        metadata::tag: ds::KIND_BOOKING,
        ds::booking::batch: batch_id,
        ds::booking::account: debit_id,
        ds::booking::contra_account: credit_id,
        ds::booking::posted_on: civil_day(&row.posted_on)?,
        ds::booking::currency: row.currency.as_str(),
        ds::booking::amount?: amount,
        ds::booking::recorded_amount?: recorded_amount,
        ds::booking::discount?: discount,
        ds::booking::recorded_discount?: recorded_discount,
        ds::booking::rate?: rate,
        ds::booking::base_amount?: base_amount,
        ds::booking::base_currency?: base_currency,
        ds::booking::tax_key?: stated(&row.tax_key),
        ds::booking::document_number?: stated(&row.document_number),
        ds::booking::document_field_2?: stated(&row.document_field_2),
        ds::booking::text?: stated(&row.text),
    })
}

fn party_entity(row: &PartyRow, batch_id: Id, account_id: Id) -> Fragment {
    entity! {
        metadata::tag: ds::KIND_PARTY_RECORD,
        ds::party::batch: batch_id,
        ds::party::account: account_id,
        ds::party::company_name?: stated(&row.company_name),
        ds::party::business_purpose?: stated(&row.business_purpose),
        ds::party::person_name?: stated(&row.person_name),
        ds::party::person_first_name?: stated(&row.person_first_name),
        ds::party::unspecified_name?: stated(&row.unspecified_name),
        ds::party::addressee_type?: stated(&row.addressee_type),
        ds::party::short_name?: stated(&row.short_name),
        ds::party::eu_vat_id?: stated(&row.eu_vat_id),
    }
}

/// Stage every record of a decoded export. Rows that encode to one entity
/// (identical rows, or `1,0` beside `1,00`) are one record whose
/// `source_rows` states how many rows said it.
fn stage_records(export: &DatevExport, batch: Id, actor: Id) -> Result<(Fragment, usize, usize)> {
    let mut change = Fragment::empty();
    let mut accounts: BTreeMap<String, Id> = BTreeMap::new();
    let mut account_of = |change: &mut Fragment, number: &str| -> Id {
        *accounts.entry(number.to_owned()).or_insert_with(|| {
            let fragment = account_entity(&export.header, number);
            let id = fragment.root().expect("account root");
            *change += fragment;
            id
        })
    };
    let mut cores: BTreeMap<Id, (Fragment, usize)> = BTreeMap::new();
    let mut stage = |core: Fragment, count: usize| {
        let id = core.root().expect("record root");
        cores.entry(id).or_insert((core, 0)).1 += count;
    };
    match &export.rows {
        ExportRows::Bookings(rows) => {
            for (row, count) in datev::collapse(rows) {
                let debit = account_of(&mut change, &row.account);
                let credit = account_of(&mut change, &row.contra_account);
                stage(booking_entity(&row, batch, debit, credit)?, count);
            }
        }
        ExportRows::Parties(rows) => {
            for (row, count) in datev::collapse(rows) {
                let id = account_of(&mut change, &row.account);
                stage(party_entity(&row, batch, id), count);
            }
        }
    }
    let records = cores.len();
    for (id, (core, count)) in cores {
        change += core;
        let count = count as i128;
        change += match export.rows {
            ExportRows::Bookings(_) => entity! { ExclusiveId::force_ref(&id) @
            ds::booking::source_rows: count, board::by: actor },
            ExportRows::Parties(_) => entity! { ExclusiveId::force_ref(&id) @
            ds::party::source_rows: count, board::by: actor },
        };
    }
    Ok((change, records, accounts.len()))
}

impl Bookkeeping {
    /// Import one DATEV-Format export (header EXTF or DTVF; Buchungsstapel or
    /// Debitoren/Kreditoren) from its exact bytes. All or nothing: a refused
    /// file or any malformed row writes nothing. DVShuttle containers
    /// (`.dvsd*`) are refused before anything is read from them.
    pub fn import_datev(&self, bytes: Bytes, name: &str, actor: Id) -> Result<DatevImported> {
        let export = datev::read_export(&bytes, name)?;
        if !export.rejected.is_empty() {
            let lines: Vec<String> = export
                .rejected
                .iter()
                .map(|(line, reason)| format!("line {line}: {reason}"))
                .collect();
            anyhow::bail!(
                "{} row(s) of {name:?} could not be read, so nothing was imported \
                 (a partial import would mislead a reconciliation): {}",
                lines.len(),
                lines.join("; ")
            );
        }
        let rows = match &export.rows {
            ExportRows::Bookings(rows) => rows.len(),
            ExportRows::Parties(rows) => rows.len(),
        };
        let mut original = faculties::files::stage(bytes, name, "text/csv")?;
        let file = original.root().expect("Files fragment root");
        let content = find!(
            content: Content,
            pattern!(original.facts(), [{ file @ faculties::schemas::files::file::content: ?content }])
        )
        .next()
        .context("Files content")?;
        original += entity! { ExclusiveId::force_ref(&file) @ board::by: actor };
        let mut change = batch_entity(&export.header, content, file, actor)?;
        let batch = change.root().expect("batch root");
        let (records, records_count, accounts) = stage_records(&export, batch, actor)?;
        change += records;

        let written = self.with_view(true, |store, signer, collection, facts, snapshot| {
            let files_handle = self
                .storage
                .collection_routes()
                .and_then(|r| r.get(&faculties::schemas::files::DEFAULT_SCOPE_ID))
                .copied()
                .context("Files collection role is unconfigured")?;
            let files_read =
                open_workspace_read_in(snapshot, signer.verifying_key(), files_handle)?;
            let files_facts = snapshot.collection(files_read)?.view()?;
            let new_files = !original.facts().difference(&files_facts).is_empty();
            let new_records = !change.facts().difference(facts).is_empty();
            if new_files {
                let files =
                    open_workspace_write_in(snapshot, signer.verifying_key(), files_handle)?;
                store.commit(files, signer, original)?;
            }
            if new_records {
                store.commit(collection, signer, change)?;
            }
            Ok((new_files, new_records))
        })?;
        if written.0 {
            self.ensure_files_after_commit()?;
        }
        Ok(DatevImported {
            file: hex(file),
            batch: hex(batch),
            marker: export.header.marker.clone(),
            category: export.header.category,
            rows,
            records: records_count,
            accounts,
            written: written.0 || written.1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
    use triblespace::core::inline::Encodes;

    type Ratio256 = Inline<inlineencodings::R256BE>;
    type Number = Inline<inlineencodings::I256BE>;

    struct Fixture {
        storage: Storage,
        path: std::path::PathBuf,
        _dir: TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("synthetic.pile");
            let key = dir.path().join("synthetic.key");
            fs::File::create(&path).unwrap();
            faculties::storage::initialize_signer(&path, Some(&key)).unwrap();
            let storage = Storage::shared_local(path.clone(), Some(key));
            let routes = storage
                .with_pile(|store, signer| {
                    let policy = AdmissionPolicy::direct(signer.verifying_key());
                    let policy = CollectionPolicy::new(policy.clone(), policy);
                    let erp = store.collection("synthetic bookkeeping", policy.clone())?;
                    let files = store.collection("synthetic files", policy)?;
                    Ok(BTreeMap::from([
                        (DEFAULT_SCOPE_ID, erp.handle()),
                        (faculties::schemas::files::DEFAULT_SCOPE_ID, files.handle()),
                    ]))
                })
                .unwrap();
            Self {
                storage: storage.with_collections(routes),
                path,
                _dir: dir,
            }
        }
        fn ops(&self) -> Bookkeeping {
            Bookkeeping::with_storage(self.storage.clone())
        }
        fn length(&self) -> u64 {
            fs::metadata(&self.path).unwrap().len()
        }
        /// ERP facts, Files facts, and the text of every handle asked for.
        fn read<T>(&self, f: impl FnOnce(&TribleSet, &TribleSet, &FacultySnapshot) -> T) -> T {
            self.ops()
                .with_view(false, |_, signer, _, facts, snapshot| {
                    let handle = self.storage.collection_routes().unwrap()
                        [&faculties::schemas::files::DEFAULT_SCOPE_ID];
                    let files = open_workspace_read_in(snapshot, signer.verifying_key(), handle)?;
                    let files = snapshot.collection(files)?.view()?;
                    Ok(f(facts, &files, snapshot))
                })
                .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.storage.close().unwrap();
        }
    }

    fn text(reader: &FacultySnapshot, handle: Text) -> String {
        BlobStoreGet::get::<View<str>, _>(reader, handle)
            .unwrap()
            .to_string()
    }

    const LONG_TEXT: &str = "Synthetic booking text that is longer than thirty-two bytes";

    fn bookings(rows: &str) -> Bytes {
        Bytes::from(format!(
            "\"EXTF\";700;21;\"Buchungsstapel\";13;20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310101;4;20310101;20311231;\"Synthetic\";\"\";1;;0;\"EUR\"\n\
             Umsatz;S/H;WKZ;Kurs;Basis;WKZ-Basis;Konto;Gegenkonto;BU;Belegdatum;Belegfeld1;Belegfeld2;Skonto;Buchungstext\n\
             {rows}"
        ).into_bytes())
    }

    fn parties() -> Bytes {
        Bytes::from(
            "\"DTVF\";700;16;\"Debitoren/Kreditoren\";5;20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310101;4;;;\"\";\"\";;;;\"\"\n\
             Konto;Name (Unternehmen);Unternehmensgegenstand;Name;Vorname;Name;Adressatentyp;Kurz;EU-Land;EU-UStID\n\
             10000;\"Synthetic Trading GmbH\";\"\";\"\";\"\";\"\";2;\"SynTrade\";\"DE\";\"123456789\"\n"
                .as_bytes()
                .to_vec(),
        )
    }

    fn standard() -> Bytes {
        bookings(&format!(
            "119,00;S;EUR;;;;10000;8400;3;0512;\"RE-1\";\"\";;\"{LONG_TEXT}\"\n\
             4,25;S;;;;;1200;10000;;1306;\"\";\"\";\"0,10\";\"\"\n\
             4,25;S;;;;;1200;10000;;1306;\"\";\"\";\"0,10\";\"\"\n"
        ))
    }

    #[test]
    fn an_import_keeps_the_original_and_states_where_each_booking_came_from() {
        let f = Fixture::new();
        let actor = genid().id;
        let imported = f
            .ops()
            .import_datev(standard(), "synthetic-bookings.csv", actor)
            .unwrap();
        assert_eq!((imported.marker.as_str(), imported.category), ("EXTF", 21));
        assert_eq!(
            (imported.rows, imported.records, imported.accounts),
            (3, 2, 3)
        );
        assert!(imported.written);
        f.read(|facts, files, reader| {
            let file = Id::from_hex(&imported.file).unwrap();
            let batch = Id::from_hex(&imported.batch).unwrap();
            let names: Vec<Text> = find!(n: Text,
                pattern!(files, [{ file @ faculties::schemas::files::file::name: ?n }])).collect();
            assert_eq!(names.iter().map(|n| text(reader, *n)).collect::<Vec<_>>(), ["synthetic-bookings.csv"]);
            let content: Content = find!(c: Content,
                pattern!(files, [{ file @ faculties::schemas::files::file::content: ?c }])).next().unwrap();
            let original: Bytes = BlobStoreGet::get(reader, content).unwrap();
            assert_eq!(&original[..], &standard()[..], "the original bytes are kept exactly");
            assert!(exists!(pattern!(facts, [{ batch @ metadata::tag: ds::KIND_BATCH,
                source_bytes: content, source_file: file }])));
            let header: Vec<(Number, Number)> = find!((b: Number, c: Number), pattern!(facts,
                [{ batch @ ds::batch::consultant: ?b, ds::batch::client: ?c }])).collect();
            assert_eq!(header, [(inlineencodings::I256BE::encode(10001i64),
                inlineencodings::I256BE::encode(20002i64))]);
            for (attribute, day) in [
                (&ds::batch::fiscal_year_start, "2031-01-01"),
                (&ds::batch::period_from, "2031-01-01"),
                (&ds::batch::period_to, "2031-12-31"),
            ] {
                let days: Vec<CivilDate> = find!(d: CivilDate,
                    pattern!(facts, [{ batch @ attribute: ?d }])).collect();
                assert_eq!(days, [CivilDate::parse(day).unwrap()]);
            }
            let markers: Vec<Text> = find!(m: Text,
                pattern!(facts, [{ batch @ ds::batch::marker: ?m }])).collect();
            assert_eq!(text(reader, markers[0]), "EXTF");

            let booked: Vec<(Id, Text)> = find!((b: Id, t: Text), pattern!(facts,
                [{ ?b @ metadata::tag: ds::KIND_BOOKING, ds::booking::batch: batch, ds::booking::text: ?t }])).collect();
            assert_eq!(booked.len(), 1);
            assert_eq!(text(reader, booked[0].1), LONG_TEXT, "long text is kept whole");
            let euros: Vec<Inline<Currency<Euro>>> = find!(a: Inline<Currency<Euro>>, pattern!(facts,
                [{ _?b @ metadata::tag: ds::KIND_BOOKING, ds::booking::amount: ?a }])).collect();
            assert_eq!(euros.len(), 2);
            let counts: Vec<Number> = find!(n: Number, pattern!(facts,
                [{ _?b @ ds::booking::discount: _?d, ds::booking::source_rows: ?n }])).collect();
            assert_eq!(counts, [inlineencodings::I256BE::encode(2i64)], "two identical rows, one booking");
        });
    }

    #[test]
    fn importing_the_same_export_again_writes_nothing() {
        let f = Fixture::new();
        let actor = genid().id;
        let first = f
            .ops()
            .import_datev(standard(), "synthetic-bookings.csv", actor)
            .unwrap();
        let before = f.length();
        let again = f
            .ops()
            .import_datev(standard(), "synthetic-bookings.csv", actor)
            .unwrap();
        assert_eq!(f.length(), before, "a replay must not grow the pile");
        assert!(!again.written);
        assert_eq!((first.batch, first.file), (again.batch, again.file));
    }

    #[test]
    fn one_unreadable_row_refuses_the_whole_export() {
        let f = Fixture::new();
        let before = f.length();
        let error = f
            .ops()
            .import_datev(
                bookings(
                    "119,00;S;EUR;;;;10000;8400;3;0512;\"RE-1\";\"\";;\"ok\"\n\
                          119,00;S;EUR;;;;10000;8400;3;3112x;\"RE-2\";\"\";;\"bad date\"\n",
                ),
                "synthetic.csv",
                genid().id,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("line 4"), "{error}");
        assert!(error.contains("nothing was imported"), "{error}");
        assert_eq!(f.length(), before);
    }

    #[test]
    fn a_dvshuttle_container_is_refused_and_nothing_is_written() {
        let f = Fixture::new();
        let before = f.length();
        let mut shuttle = b"Dvshuttle".to_vec();
        shuttle.extend_from_slice(&[0, 0, 1, 0xfe, 0xff]);
        let original = shuttle.clone();
        let bytes = Bytes::from(shuttle);
        for name in ["Mandant.dvsdSDD", "Mandant.csv"] {
            let error = f
                .ops()
                .import_datev(bytes.clone(), name, genid().id)
                .unwrap_err()
                .to_string();
            assert!(error.contains("'DATEV-Format'"), "{error}");
        }
        assert_eq!(
            &bytes[..],
            &original[..],
            "the container's bytes are untouched"
        );
        assert_eq!(f.length(), before, "no rows and no original were written");
    }

    #[test]
    fn a_foreign_currency_booking_is_kept_as_recorded_and_never_counted_as_euros() {
        let f = Fixture::new();
        f.ops()
            .import_datev(
                bookings("108,50;H;USD;1,085;100,00;EUR;1100;4100;;0204;\"US-1\";\"\";\"1,00\";\"Software\"\n"),
                "synthetic-usd.csv",
                genid().id,
            )
            .unwrap();
        f.read(|facts, _, reader| {
            assert!(!exists!(pattern!(facts, [{ _?b @ ds::booking::amount: _?a }])),
                "a dollar amount must not appear as euros");
            let rows: Vec<(Text, Ratio256, Ratio256, Ratio256, Ratio256, Text)> = find!(
                (c: Text, a: Ratio256, d: Ratio256, r: Ratio256, base: Ratio256, bc: Text),
                pattern!(facts, [{ _?b @ metadata::tag: ds::KIND_BOOKING, ds::booking::currency: ?c,
                    ds::booking::recorded_amount: ?a, ds::booking::recorded_discount: ?d,
                    ds::booking::rate: ?r, ds::booking::base_amount: ?base, ds::booking::base_currency: ?bc }])
            )
            .collect();
            assert_eq!(rows.len(), 1);
            let (c, a, d, r, base, bc) = rows[0];
            let exact = |n, d| inlineencodings::R256BE::encode(Ratio::new(n, d));
            assert_eq!(text(reader, c), "USD");
            assert_eq!((a, d, r, base), (exact(-10850, 100), exact(1, 1), exact(1085, 1000), exact(-100, 1)));
            assert_eq!(text(reader, bc), "EUR");
        });
    }

    #[test]
    fn business_partners_and_bookings_meet_on_the_same_account() {
        let f = Fixture::new();
        let actor = genid().id;
        let partners = f
            .ops()
            .import_datev(parties(), "synthetic-partners.csv", actor)
            .unwrap();
        assert_eq!(
            (
                partners.marker.as_str(),
                partners.category,
                partners.records
            ),
            ("DTVF", 16, 1)
        );
        f.ops()
            .import_datev(standard(), "synthetic-bookings.csv", actor)
            .unwrap();
        f.read(|facts, _, reader| {
            let joined: Vec<(Text, Text)> = find!((name: Text, vat: Text), pattern!(facts, [
                { _?p @ metadata::tag: ds::KIND_PARTY_RECORD, ds::party::account: _?a,
                  ds::party::company_name: ?name, ds::party::eu_vat_id: ?vat },
                { _?b @ metadata::tag: ds::KIND_BOOKING, ds::booking::account: _?a },
            ]))
            .collect();
            assert_eq!(joined.len(), 1);
            assert_eq!(text(reader, joined[0].0), "Synthetic Trading GmbH");
            assert_eq!(text(reader, joined[0].1), "DE123456789");
        });
    }
}
