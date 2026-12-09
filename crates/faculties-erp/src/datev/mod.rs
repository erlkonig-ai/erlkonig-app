//! DATEV-Format exports (header EXTF or DTVF): Buchungsstapel (data category
//! 21) and Debitoren/Kreditoren (16). The header decides the format, never the
//! file name. Account identifiers retain their text form, and the debit/credit
//! column determines the signed amount. Amounts keep the currency the row
//! records. DATEV DVShuttle containers (`.dvsd*`) are recognised and refused.

pub mod schema;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};

const DATA_CATEGORY_BUCHUNGSSTAPEL: &str = "21";
const DATA_CATEGORY_PARTIES: &str = "16";

mod columns {
    pub const AMOUNT: usize = 0;
    pub const DEBIT_CREDIT: usize = 1;
    pub const CURRENCY: usize = 2;
    pub const RATE: usize = 3;
    pub const BASE_AMOUNT: usize = 4;
    pub const BASE_CURRENCY: usize = 5;
    pub const ACCOUNT: usize = 6;
    pub const CONTRA_ACCOUNT: usize = 7;
    pub const TAX_KEY: usize = 8;
    pub const POSTED_ON: usize = 9;
    pub const DOCUMENT_NUMBER: usize = 10;
    pub const DOCUMENT_FIELD_2: usize = 11;
    pub const SKONTO: usize = 12;
    pub const TEXT: usize = 13;
    pub const MINIMUM_WIDTH: usize = 14;
}

mod header {
    pub const MAGIC: usize = 0;
    pub const DATA_CATEGORY: usize = 2;
    pub const FORMAT_NAME: usize = 3;
    pub const FORMAT_VERSION: usize = 4;
    pub const CREATED_AT: usize = 5;
    pub const CONSULTANT: usize = 10;
    pub const CLIENT: usize = 11;
    pub const FISCAL_YEAR_START: usize = 12;
    pub const ACCOUNT_LENGTH: usize = 13;
    pub const PERIOD_FROM: usize = 14;
    pub const PERIOD_TO: usize = 15;
    pub const CURRENCY: usize = 21;
    pub const MINIMUM_WIDTH: usize = 16;
}

const CP1252_C1: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn decode_datev_bytes(bytes: &[u8]) -> String {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.strip_prefix('\u{feff}').unwrap_or(utf8).to_owned();
    }
    bytes
        .iter()
        .map(|&b| {
            if (0x80..=0x9F).contains(&b) {
                CP1252_C1[(b - 0x80) as usize]
            } else {
                b as char
            }
        })
        .collect()
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if leap { 29 } else { 28 }),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchHeader {
    pub consultant: i64,
    pub client: i64,
    pub fiscal_year_start: NaiveDate,
    pub period_from: NaiveDate,
    pub period_to: NaiveDate,
    pub currency: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NaiveDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl NaiveDate {
    fn from_ymd(year: i32, month: u32, day: u32) -> Result<Self> {
        let Some(max_day) = days_in_month(year, month) else {
            bail!("invalid month {month} in date {year:04}-{month:02}-{day:02}");
        };
        if day < 1 || day > max_day {
            bail!("invalid day {day} for {year:04}-{month:02} (expected 1..={max_day})");
        }
        Ok(Self { year, month, day })
    }

    fn parse_compact(text: &str) -> Result<Self> {
        if text.len() != 8 || !text.bytes().all(|b| b.is_ascii_digit()) {
            bail!("expected a YYYYMMDD date, found {text:?}");
        }
        let year: i32 = text[0..4].parse()?;
        let month: u32 = text[4..6].parse()?;
        let day: u32 = text[6..8].parse()?;
        Self::from_ymd(year, month, day)
    }

    fn parse_belegdatum(text: &str, fiscal_year_start: NaiveDate) -> Result<Self> {
        let digits = text.trim();
        if (digits.len() != 3 && digits.len() != 4) || !digits.bytes().all(|b| b.is_ascii_digit()) {
            bail!("expected a 3- or 4-digit TTMM Belegdatum, found {text:?}");
        }
        let (day_str, month_str) = if digits.len() == 3 {
            (&digits[0..1], &digits[1..3])
        } else {
            (&digits[0..2], &digits[2..4])
        };
        let day: u32 = day_str.parse()?;
        let month: u32 = month_str.parse()?;
        let year = if (month, day) < (fiscal_year_start.month, fiscal_year_start.day) {
            fiscal_year_start.year + 1
        } else {
            fiscal_year_start.year
        };
        Self::from_ymd(year, month, day)
    }
}

fn split_line(line: &str) -> Result<Vec<String>> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ';' if !quoted => fields.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    if quoted {
        bail!("unclosed quote in DATEV line");
    }
    fields.push(current);
    Ok(fields)
}

/// Every header field this importer reads, for any supported format category.
/// The format is identified by this header line, never by the file name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportHeader {
    /// EXTF (export from third-party software) or DTVF (export from DATEV).
    pub marker: String,
    pub category: u32,
    pub format_name: String,
    pub format_version: u32,
    /// Verbatim "Erzeugt am" (YYYYMMDDHHMMSSFFF); empty when not stated.
    pub created_at: String,
    pub consultant: i64,
    pub client: i64,
    pub fiscal_year_start: NaiveDate,
    pub account_length: Option<u32>,
    /// Datum von/bis. Booking exports state it; master-data exports leave it empty.
    pub period: Option<(NaiveDate, NaiveDate)>,
    pub currency: String,
}

fn supported_versions(category: u32) -> Option<&'static [u32]> {
    match category {
        21 => Some(&[12, 13]),
        16 => Some(&[5]),
        _ => None,
    }
}

pub fn parse_export_header(line: &str) -> Result<ExportHeader> {
    let clean_line = line.strip_prefix('\u{feff}').unwrap_or(line);
    let fields = split_line(clean_line).context("DATEV header")?;
    if fields.len() < header::MINIMUM_WIDTH {
        bail!(
            "header has {} fields, expected at least {}",
            fields.len(),
            header::MINIMUM_WIDTH
        );
    }
    let magic = fields[header::MAGIC].trim();
    if magic != "EXTF" && magic != "DTVF" {
        bail!(
            "not a DATEV-Format export: first field is {magic:?}, expected EXTF or DTVF. \
             Please export 'DATEV-Format' (CSV) from DATEV Rechnungswesen"
        );
    }
    let category_text = fields[header::DATA_CATEGORY].trim();
    let format_name = fields[header::FORMAT_NAME].trim().to_owned();
    let category: u32 = category_text.parse().map_err(|_| {
        anyhow::anyhow!("data category {category_text:?} is not a DATEV format category number")
    })?;
    let Some(versions) = supported_versions(category) else {
        bail!(
            "this is data category {category_text:?} ({format_name:?}). This importer reads \
             {DATA_CATEGORY_BUCHUNGSSTAPEL} (Buchungsstapel) and {DATA_CATEGORY_PARTIES} \
             (Debitoren/Kreditoren) only"
        );
    };
    let version_text = fields[header::FORMAT_VERSION].trim();
    let format_version = version_text
        .parse::<u32>()
        .ok()
        .filter(|version| versions.contains(version));
    let Some(format_version) = format_version else {
        let listed: Vec<String> = versions.iter().map(|v| v.to_string()).collect();
        bail!(
            "format version {version_text:?} of data category {category} is not one this ingest \
             has been checked against ({}). Reading it would take columns from the wrong \
             positions, so it stops here rather than mis-reading money",
            listed.join(" or ")
        );
    };
    let fiscal_year_start =
        NaiveDate::parse_compact(fields[header::FISCAL_YEAR_START].trim()).context("WJ-Beginn")?;
    let account_length_text = fields[header::ACCOUNT_LENGTH].trim();
    let account_length = if account_length_text.is_empty() {
        None
    } else {
        Some(
            account_length_text
                .parse()
                .with_context(|| format!("Sachkontenlänge {account_length_text:?}"))?,
        )
    };
    let from_text = fields[header::PERIOD_FROM].trim();
    let to_text = fields[header::PERIOD_TO].trim();
    let period = if from_text.is_empty() && to_text.is_empty() && category != 21 {
        None
    } else {
        let period_from = NaiveDate::parse_compact(from_text).context("Datum von")?;
        let period_to = NaiveDate::parse_compact(to_text).context("Datum bis")?;
        if period_from > period_to {
            bail!(
                "header period_from ({:04}-{:02}-{:02}) is after period_to ({:04}-{:02}-{:02})",
                period_from.year,
                period_from.month,
                period_from.day,
                period_to.year,
                period_to.month,
                period_to.day
            );
        }
        Some((period_from, period_to))
    };
    let currency = match fields.get(header::CURRENCY).map(|s| s.trim()) {
        None | Some("") => "EUR".to_owned(),
        Some(code) => parse_currency_code(code, "WKZ")?,
    };
    Ok(ExportHeader {
        marker: magic.to_owned(),
        category,
        format_name,
        format_version,
        created_at: fields[header::CREATED_AT].trim().to_owned(),
        consultant: fields[header::CONSULTANT].trim().parse().with_context(|| {
            format!("Beraternummer {:?}", fields[header::CONSULTANT])
        })?,
        client: fields[header::CLIENT]
            .trim()
            .parse()
            .with_context(|| format!("Mandantennummer {:?}", fields[header::CLIENT]))?,
        fiscal_year_start,
        account_length,
        period,
        currency,
    })
}

fn booking_header(export: &ExportHeader) -> Result<BatchHeader> {
    if export.category != 21 {
        bail!(
            "this is data category \"{}\", not {DATA_CATEGORY_BUCHUNGSSTAPEL} \
             (Buchungsstapel). Only bookings are read here",
            export.category
        );
    }
    let (period_from, period_to) = export
        .period
        .context("a Buchungsstapel header must state Datum von and Datum bis")?;
    Ok(BatchHeader {
        consultant: export.consultant,
        client: export.client,
        fiscal_year_start: export.fiscal_year_start,
        period_from,
        period_to,
        currency: export.currency.clone(),
    })
}

pub fn parse_header(line: &str) -> Result<BatchHeader> {
    booking_header(&parse_export_header(line)?)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BookingRow {
    pub amount_units: i128,
    pub amount_scale: u32,
    pub currency: String,
    pub account: String,
    pub contra_account: String,
    pub tax_key: String,
    pub posted_on: NaiveDate,
    pub document_number: String,
    pub document_field_2: String,
    pub skonto: Option<(i128, u32)>,
    pub text: String,
    /// Kurs as recorded (decimal units and scale), when the row states one.
    pub rate: Option<(i128, u32)>,
    /// Basis-Umsatz as recorded, signed like Umsatz, with its WKZ.
    pub base_amount: Option<(i128, u32, String)>,
}

/// A WKZ: three ASCII letters (ISO 4217), kept upper-case.
fn parse_currency_code(text: &str, label: &str) -> Result<String> {
    let trimmed = text.trim();
    if trimmed.len() != 3 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        bail!("{label} {text:?} is not a three-letter currency code");
    }
    Ok(trimmed.to_ascii_uppercase())
}

fn parse_unsigned_decimal(text: &str, label: &str) -> Result<(i128, u32)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("empty {label}");
    }
    let (whole_raw, fraction) = match trimmed.split_once(',') {
        Some((whole, fraction)) => {
            if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                bail!("{label} {text:?} is not a valid German decimal");
            }
            (whole, fraction)
        }
        None => (trimmed, ""),
    };
    if whole_raw.is_empty() {
        bail!("{label} {text:?} is not a valid German decimal");
    }
    let whole: String = if whole_raw.contains('.') {
        let mut groups = whole_raw.split('.');
        let first = groups.next().unwrap_or("");
        if first.is_empty()
            || first.len() > 3
            || first.starts_with('0')
            || !first.bytes().all(|b| b.is_ascii_digit())
        {
            bail!("{label} {text:?} has invalid or ambiguous thousands grouping");
        }
        let mut out = String::with_capacity(whole_raw.len());
        out.push_str(first);
        for group in groups {
            if group.len() != 3 || !group.bytes().all(|b| b.is_ascii_digit()) {
                bail!("{label} {text:?} has invalid or ambiguous thousands grouping");
            }
            out.push_str(group);
        }
        out
    } else {
        if !whole_raw.bytes().all(|b| b.is_ascii_digit()) {
            bail!("{label} {text:?} is not a valid German decimal");
        }
        whole_raw.to_owned()
    };
    let digits = format!("{whole}{fraction}");
    let magnitude: i128 = digits
        .parse()
        .with_context(|| format!("{label} {text:?} does not fit"))?;
    Ok((magnitude, fraction.len() as u32))
}

fn parse_amount(text: &str, debit_credit: &str, label: &str) -> Result<(i128, u32)> {
    let (magnitude, scale) = parse_unsigned_decimal(text, label)?;
    let sign = match debit_credit.trim() {
        "S" | "s" => 1,
        "H" | "h" => -1,
        other => bail!("Soll/Haben-Kennzeichen {other:?} is neither S nor H"),
    };
    Ok((sign * magnitude, scale))
}

fn parse_optional_skonto(text: &str) -> Result<Option<(i128, u32)>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_unsigned_decimal(trimmed, "Skonto")?))
}

pub fn parse_row(line: &str, header: &BatchHeader) -> Result<BookingRow> {
    let fields = split_line(line)?;
    if fields.len() < columns::MINIMUM_WIDTH {
        bail!(
            "row has {} fields, expected at least {}",
            fields.len(),
            columns::MINIMUM_WIDTH
        );
    }
    let (amount_units, amount_scale) = parse_amount(
        &fields[columns::AMOUNT],
        &fields[columns::DEBIT_CREDIT],
        "Umsatz",
    )?;
    let wkz = fields[columns::CURRENCY].trim();
    let currency = if wkz.is_empty() {
        header.currency.clone()
    } else {
        parse_currency_code(wkz, "WKZ Umsatz")?
    };
    let rate = match fields[columns::RATE].trim() {
        "" => None,
        kurs => Some(parse_unsigned_decimal(kurs, "Kurs")?),
    };
    let base_amount = match fields[columns::BASE_AMOUNT].trim() {
        "" => {
            if !fields[columns::BASE_CURRENCY].trim().is_empty() {
                bail!("WKZ Basis-Umsatz is stated without a Basis-Umsatz");
            }
            None
        }
        basis => {
            let (units, scale) =
                parse_amount(basis, &fields[columns::DEBIT_CREDIT], "Basis-Umsatz")?;
            let code = parse_currency_code(&fields[columns::BASE_CURRENCY], "WKZ Basis-Umsatz")?;
            Some((units, scale, code))
        }
    };
    let skonto = parse_optional_skonto(&fields[columns::SKONTO])?;
    let account = parse_account_number(&fields[columns::ACCOUNT], "Konto")?;
    let contra_account = parse_account_number(&fields[columns::CONTRA_ACCOUNT], "Gegenkonto")?;
    Ok(BookingRow {
        amount_units,
        amount_scale,
        currency,
        account,
        contra_account,
        tax_key: fields[columns::TAX_KEY].trim().to_string(),
        posted_on: NaiveDate::parse_belegdatum(
            &fields[columns::POSTED_ON],
            header.fiscal_year_start,
        )?,
        document_number: fields[columns::DOCUMENT_NUMBER].trim().to_string(),
        document_field_2: fields[columns::DOCUMENT_FIELD_2].trim().to_string(),
        skonto,
        text: fields[columns::TEXT].trim().to_string(),
        rate,
        base_amount,
    })
}

#[derive(Clone, Debug)]
pub struct Buchungsstapel {
    pub header: BatchHeader,
    pub rows: Vec<BookingRow>,
    pub rejected: Vec<(usize, String)>,
}

/// A Konto or Gegenkonto: 1 to 9 digits, not all zero (DATEV-Format spec).
fn parse_account_number(text: &str, label: &str) -> Result<String> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.len() > 9
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
        || trimmed.bytes().all(|b| b == b'0')
    {
        bail!("{label} {text:?} is not a DATEV account number (1 to 9 digits, not all zero)");
    }
    Ok(trimmed.to_owned())
}

mod party_columns {
    pub const ACCOUNT: usize = 0;
    pub const COMPANY_NAME: usize = 1;
    pub const BUSINESS_PURPOSE: usize = 2;
    pub const PERSON_NAME: usize = 3;
    pub const PERSON_FIRST_NAME: usize = 4;
    pub const UNSPECIFIED_NAME: usize = 5;
    pub const ADDRESSEE_TYPE: usize = 6;
    pub const SHORT_NAME: usize = 7;
    pub const EU_COUNTRY: usize = 8;
    pub const EU_VAT_ID: usize = 9;
    pub const MINIMUM_WIDTH: usize = 10;
}

/// Fields 1 to 10 of a Debitoren/Kreditoren row (category 16, version 5).
/// Addresses, communication and bank details (fields 11 to 254) are not read.
/// Empty text means the export does not state the field.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PartyRow {
    pub account: String,
    pub company_name: String,
    pub business_purpose: String,
    pub person_name: String,
    pub person_first_name: String,
    pub unspecified_name: String,
    pub addressee_type: String,
    pub short_name: String,
    /// EU-Land and EU-UStID joined; empty unless the UStID is stated.
    pub eu_vat_id: String,
}

pub fn parse_party_row(line: &str) -> Result<PartyRow> {
    let fields = split_line(line)?;
    if fields.len() < party_columns::MINIMUM_WIDTH {
        bail!(
            "row has {} fields, expected at least {}",
            fields.len(),
            party_columns::MINIMUM_WIDTH
        );
    }
    let field = |index: usize| fields[index].trim().to_owned();
    let addressee_type = field(party_columns::ADDRESSEE_TYPE);
    if !matches!(addressee_type.as_str(), "" | "0" | "1" | "2") {
        bail!("Adressatentyp {addressee_type:?} is none of 0, 1 or 2");
    }
    let vat_id = field(party_columns::EU_VAT_ID);
    let eu_vat_id = if vat_id.is_empty() {
        String::new()
    } else {
        format!("{}{vat_id}", field(party_columns::EU_COUNTRY))
    };
    Ok(PartyRow {
        account: parse_account_number(&fields[party_columns::ACCOUNT], "Konto")?,
        company_name: field(party_columns::COMPANY_NAME),
        business_purpose: field(party_columns::BUSINESS_PURPOSE),
        person_name: field(party_columns::PERSON_NAME),
        person_first_name: field(party_columns::PERSON_FIRST_NAME),
        unspecified_name: field(party_columns::UNSPECIFIED_NAME),
        addressee_type,
        short_name: field(party_columns::SHORT_NAME),
        eu_vat_id,
    })
}

/// The records of one DATEV-Format export, by its format category.
#[derive(Clone, Debug)]
pub enum ExportRows {
    Bookings(Vec<BookingRow>),
    Parties(Vec<PartyRow>),
}

/// One decoded DATEV-Format export. Rejected rows carry their physical line
/// number (1-based, header is line 1) and the reason, never the row.
#[derive(Clone, Debug)]
pub struct DatevExport {
    pub header: ExportHeader,
    pub rows: ExportRows,
    pub rejected: Vec<(usize, String)>,
}

/// The opening bytes of a DATEV DVShuttle container (`.dvsd*`).
pub const DVSHUTTLE_MAGIC: &[u8] = b"Dvshuttle";

/// A DVShuttle container (`.dvsdSDD`, `.dvsdRW`, ...) is DATEV's own opaque
/// format, not a record source. Recognised by its opening bytes or its
/// extension; the answer says what it is and asks for DATEV-Format instead.
/// Encryption and contents are not claimed: they are not verified.
pub fn bestandssicherung_refusal(bytes: &[u8], name: &str) -> Option<String> {
    let extension = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| e.starts_with("dvsd"));
    if extension.is_none() && !bytes.starts_with(DVSHUTTLE_MAGIC) {
        return None;
    }
    let what = match extension.as_deref() {
        Some("dvsdsdd") => {
            "a DATEV .dvsdSDD container (DVShuttle). A DATEV community report describes it \
             as client master data that DATEV takes over when the file is opened in Windows \
             Explorer on a DATEV workstation; DATEV Rechnungswesen's backup restore did not \
             list it"
        }
        Some("dvsdrw") => {
            "a DATEV .dvsdRW container (DVShuttle): a DATEV Rechnungswesen data backup, \
             restored through DATEV Bestandsdienste"
        }
        _ => "a DATEV DVShuttle container (.dvsd*), read only by DATEV's own software",
    };
    Some(format!(
        "{name:?} is {what}. It is not a record source, so nothing was read from it and \
         nothing was imported; the file is unchanged. This importer reads DATEV-Format \
         exports (CSV whose header starts with EXTF or DTVF): please export 'DATEV-Format' \
         from DATEV Rechnungswesen, Buchungsstapel for bookings and Debitoren/Kreditoren for \
         business partners"
    ))
}

/// Decode one export from its exact bytes. `name` is used only to recognise a
/// DVShuttle container and to word refusals; the header decides the format.
pub fn read_export(bytes: &[u8], name: &str) -> Result<DatevExport> {
    if let Some(refusal) = bestandssicherung_refusal(bytes, name) {
        bail!(refusal);
    }
    let text = decode_datev_bytes(bytes);
    let mut lines = text.lines();
    let header_line = lines.next().context("file is empty")?;
    let header = parse_export_header(header_line)?;
    lines.next().context("file has a header but no captions row")?;
    let mut rejected = Vec::new();
    let rows = match header.category {
        21 => {
            let batch = booking_header(&header)?;
            let mut rows = Vec::new();
            for (offset, line) in lines.enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                match parse_row(line, &batch) {
                    Ok(row) => rows.push(row),
                    Err(error) => rejected.push((offset + 3, format!("{error:#}"))),
                }
            }
            ExportRows::Bookings(rows)
        }
        16 => {
            let mut rows = Vec::new();
            for (offset, line) in lines.enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                match parse_party_row(line) {
                    Ok(row) => rows.push(row),
                    Err(error) => rejected.push((offset + 3, format!("{error:#}"))),
                }
            }
            ExportRows::Parties(rows)
        }
        other => bail!("data category {other} has no reader"),
    };
    Ok(DatevExport {
        header,
        rows,
        rejected,
    })
}

pub fn read(path: &Path) -> Result<Buchungsstapel> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let export = read_export(&bytes, name)?;
    let header = booking_header(&export.header)?;
    let ExportRows::Bookings(rows) = export.rows else {
        bail!("not a Buchungsstapel");
    };
    Ok(Buchungsstapel {
        header,
        rows,
        rejected: export.rejected,
    })
}

pub fn collapse<T: Ord + Clone>(rows: &[T]) -> BTreeMap<T, usize> {
    let mut counts: BTreeMap<T, usize> = BTreeMap::new();
    for row in rows {
        *counts.entry(row.clone()).or_default() += 1;
    }
    counts
}

impl Ord for BookingRow {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.posted_on,
            &self.currency,
            &self.account,
            &self.contra_account,
            self.amount_units,
            self.amount_scale,
            self.skonto,
            &self.tax_key,
            &self.document_number,
            &self.document_field_2,
            &self.text,
            (self.rate, &self.base_amount),
        )
            .cmp(&(
                other.posted_on,
                &other.currency,
                &other.account,
                &other.contra_account,
                other.amount_units,
                other.amount_scale,
                other.skonto,
                &other.tax_key,
                &other.document_number,
                &other.document_field_2,
                &other.text,
                (other.rate, &other.base_amount),
            ))
    }
}

impl PartialOrd for BookingRow {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_line(version: &str, category: &str) -> String {
        format!(
            "\"EXTF\";700;{category};\"Buchungsstapel\";{version};20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310101;4;20310101;20311231;\"Example Batch\";\"\";1;;0;\"EUR\""
        )
    }

    fn captions() -> &'static str {
        "Umsatz;S/H;WKZ;Kurs;Basis;WKZ-Basis;Konto;Gegenkonto;BU;Belegdatum;Belegfeld1;Belegfeld2;Skonto;Buchungstext"
    }

    #[test]
    fn an_unchecked_format_version_refuses_rather_than_shifting_columns() {
        let error = parse_header(&header_line("9", "21")).unwrap_err().to_string();
        assert!(error.contains("format version"), "{error}");
        assert!(
            error.contains("mis-reading money"),
            "the refusal should say why it matters: {error}"
        );
    }

    #[test]
    fn another_data_category_is_not_read_as_bookings() {
        let error = parse_header(&header_line("13", "20")).unwrap_err().to_string();
        assert!(error.contains("data category"), "{error}");
    }

    #[test]
    fn a_header_states_the_client_and_the_period() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        assert_eq!(header.consultant, 10001);
        assert_eq!(header.client, 20002);
        assert_eq!(header.fiscal_year_start.year, 2031);
        assert_eq!(header.period_to.month, 12);
    }

    #[test]
    fn the_direction_character_carries_the_sign() {
        assert_eq!(parse_amount("1234,56", "S", "Umsatz").unwrap(), (123456, 2));
        assert_eq!(
            parse_amount("1234,56", "H", "Umsatz").unwrap(),
            (-123456, 2)
        );
        assert_eq!(
            parse_amount("1.234,56", "S", "Umsatz").unwrap(),
            (123456, 2)
        );
        assert_eq!(parse_amount("1000", "S", "Umsatz").unwrap(), (1000, 0));
        assert!(parse_amount("1234,56", "X", "Umsatz").is_err());
    }

    #[test]
    fn a_belegdatum_takes_its_year_from_the_financial_year() {
        let july = NaiveDate {
            year: 2025,
            month: 7,
            day: 1,
        };
        let august = NaiveDate::parse_belegdatum("1508", july).unwrap();
        assert_eq!((august.year, august.month, august.day), (2025, 8, 15));
        let march = NaiveDate::parse_belegdatum("0303", july).unwrap();
        assert_eq!((march.year, march.month, march.day), (2026, 3, 3));
    }

    #[test]
    fn a_quoted_field_may_contain_the_separator() {
        let fields = split_line("1;\"a;b\";\"say \"\"hi\"\"\";4").unwrap();
        assert_eq!(fields, vec!["1", "a;b", "say \"hi\"", "4"]);
    }

    #[test]
    fn a_row_reads_against_its_header() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        let row = parse_row(
            "4,25;S;EUR;;;;1100;4100;9;0204;\"SAMPLE-A\";\"\";;\"Example token\"",
            &header,
        )
        .unwrap();
        assert_eq!(row.amount_units, 425);
        assert_eq!(row.amount_scale, 2);
        assert_eq!(row.account, "1100");
        assert_eq!(row.contra_account, "4100");
        assert_eq!(row.tax_key, "9");
        assert_eq!((row.posted_on.year, row.posted_on.month), (2031, 4));
        assert_eq!(row.document_number, "SAMPLE-A");
        assert_eq!(row.text, "Example token");
    }

    #[test]
    fn an_unreadable_row_is_reported_rather_than_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("EXTF_Buchungsstapel.csv");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n{}\n",
                header_line("13", "21"),
                captions(),
                "4,25;S;EUR;;;;1100;4100;9;0204;\"SAMPLE-A\";\"\";;\"ok\"",
                "not;a;booking"
            ),
        )
        .unwrap();
        let stapel = read(&path).unwrap();
        assert_eq!(stapel.rows.len(), 1);
        assert_eq!(stapel.rejected.len(), 1);
        assert_eq!(stapel.rejected[0].0, 4, "reports the file's own line number");
    }

    #[test]
    fn identical_rows_collapse_and_say_how_many() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        let line = "100,00;S;EUR;;;;10000;8400;9;1503;\"RE-1\";\"\";;\"same\"";
        let rows = vec![
            parse_row(line, &header).unwrap(),
            parse_row(line, &header).unwrap(),
            parse_row(
                "100,00;S;EUR;;;;10000;8400;9;1503;\"RE-2\";\"\";;\"different\"",
                &header,
            )
            .unwrap(),
        ];
        let collapsed = collapse(&rows);
        assert_eq!(collapsed.len(), 2);
        assert_eq!(*collapsed.values().max().unwrap(), 2);
    }

    #[test]
    fn re_reading_the_same_export_yields_the_same_bookings() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        let line = "42,00;H;EUR;;;;8400;10000;;0102;\"G-1\";\"\";;\"Gutschrift\"";
        let first = parse_row(line, &header).unwrap();
        let second = parse_row(line, &header).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.amount_units, -4200, "Haben is negative");
    }

    #[test]
    fn utf8_bom_and_cp1252_exports_decode_cleanly() {
        let dir = tempfile::tempdir().unwrap();

        // 1. UTF-8 with BOM + Euro sign and umlauts
        let utf8_path = dir.path().join("EXTF_utf8_bom.csv");
        let utf8_content = format!(
            "\u{feff}{}\r\n{}\r\n120,00;S;EUR;;;;10000;8400;9;0512;\"RE-1\";\"\";;\"Müller € 120\"\r\n",
            header_line("13", "21"),
            captions(),
        );
        std::fs::write(&utf8_path, utf8_content.as_bytes()).unwrap();
        let stapel_utf8 = read(&utf8_path).unwrap();
        assert_eq!(stapel_utf8.rows.len(), 1);
        assert!(stapel_utf8.rejected.is_empty());
        assert_eq!(stapel_utf8.rows[0].text, "Müller € 120");

        // 2. Windows-1252 bytes: 0xFC='ü', 0x80='€', 0x96='–'
        let cp_path = dir.path().join("EXTF_cp1252.csv");
        let mut raw = Vec::new();
        raw.extend_from_slice(header_line("13", "21").as_bytes());
        raw.extend_from_slice(b"\r\n");
        raw.extend_from_slice(captions().as_bytes());
        raw.extend_from_slice(b"\r\n50,00;S;EUR;;;;10000;8400;9;0512;\"RE-2\";\"\";;\"B");
        raw.push(0xFC); // ü
        raw.extend_from_slice(b"ro ");
        raw.push(0x96); // – (en dash)
        raw.extend_from_slice(b" 50 ");
        raw.push(0x80); // € (CP1252 Euro sign)
        raw.extend_from_slice(b"\"\r\n");
        std::fs::write(&cp_path, &raw).unwrap();
        let stapel_cp = read(&cp_path).unwrap();
        assert_eq!(stapel_cp.rows.len(), 1);
        assert!(stapel_cp.rejected.is_empty());
        assert_eq!(stapel_cp.rows[0].text, "Büro – 50 €");
    }

    #[test]
    fn three_digit_belegdatum_and_calendar_validation() {
        let jan_2031 = NaiveDate {
            year: 2031,
            month: 1,
            day: 1,
        };
        let dec5 = NaiveDate::parse_belegdatum("512", jan_2031).unwrap();
        assert_eq!((dec5.year, dec5.month, dec5.day), (2031, 12, 5));
        let apr1 = NaiveDate::parse_belegdatum("104", jan_2031).unwrap();
        assert_eq!((apr1.year, apr1.month, apr1.day), (2031, 4, 1));
        // Invalid calendar dates must be refused
        assert!(NaiveDate::parse_belegdatum("3102", jan_2031).is_err());
        assert!(NaiveDate::parse_belegdatum("2902", jan_2031).is_err()); // 2031 not leap
        assert!(NaiveDate::parse_belegdatum("1513", jan_2031).is_err());
        assert!(NaiveDate::parse_belegdatum("0001", jan_2031).is_err());
        // Leap year 2028 accepts Feb 29
        let jan_2028 = NaiveDate {
            year: 2028,
            month: 1,
            day: 1,
        };
        let feb29 = NaiveDate::parse_belegdatum("2902", jan_2028).unwrap();
        assert_eq!((feb29.year, feb29.month, feb29.day), (2028, 2, 29));
        // Reversed period or impossible compact date in header refused
        let bad_period = "\"EXTF\";700;21;\"Buchungsstapel\";13;20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310101;4;20311231;20310101;\"Bad Period\";\"\";1;;0;\"EUR\"";
        assert!(parse_header(bad_period).is_err());
        let bad_date = "\"EXTF\";700;21;\"Buchungsstapel\";13;20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310230;4;20310101;20311231;\"Bad Date\";\"\";1;;0;\"EUR\"";
        assert!(parse_header(bad_date).is_err());
    }

    #[test]
    fn currency_wkz_and_skonto_are_preserved_and_validated() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        assert_eq!(header.currency, "EUR");
        let usd_row = parse_row(
            "100,00;S;usd;;;;1100;4100;;512;\"RE-USD\";\"\";\"2,50\";\"Foreign payment\"",
            &header,
        )
        .unwrap();
        assert_eq!(usd_row.currency, "USD");
        assert_eq!(usd_row.skonto, Some((250, 2)));

        // Blank WKZ inherits header currency
        let chf_header = parse_header(
            "\"EXTF\";700;21;\"Buchungsstapel\";13;20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310101;4;20310101;20311231;\"CHF Batch\";\"\";1;;0;\"CHF\"",
        )
        .unwrap();
        assert_eq!(chf_header.currency, "CHF");
        let inherited = parse_row(
            "42,00;H;;;;;8400;10000;;104;\"G-CHF\";\"\";;\"Inherited currency\"",
            &chf_header,
        )
        .unwrap();
        assert_eq!(inherited.currency, "CHF");
        assert_eq!(inherited.skonto, None);

        // Malformed Skonto is refused
        assert!(parse_row(
            "100,00;S;EUR;;;;1100;4100;;512;\"RE-BAD\";\"\";\"bad\";\"Bad skonto\"",
            &header,
        )
        .is_err());
    }

    #[test]
    fn unclosed_quote_in_row_is_rejected_not_silently_shifted() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        let err = parse_row(
            "100,00;S;EUR;;;;1100;4100;;0204;\"unclosed;field;;text",
            &header,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unclosed quote"),
            "expected unclosed quote refusal, got: {err:#}"
        );
    }

    #[test]
    fn malformed_or_decimal_point_amounts_enter_rejected_for_umsatz_and_skonto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("EXTF_amount_separators.csv");
        let lines = [
            header_line("13", "21"),
            captions().to_string(),
            // Line 3: valid German grouped Umsatz & Skonto
            "1.234,56;S;EUR;;;;10000;8400;9;0512;\"OK-1\";\"\";\"1.000,05\";\"Grouped both\"".to_string(),
            // Line 4: valid multi-group Umsatz & grouped integer Skonto
            "12.345.678,90;H;EUR;;;;8400;10000;9;0512;\"OK-2\";\"\";\"1.000\";\"Multi-group\"".to_string(),
            // Line 5: valid zero-leading decimal
            "0,50;S;EUR;;;;10000;8400;9;0512;\"OK-3\";\"\";\"0,00\";\"Zero leading\"".to_string(),
            // Line 6: decimal-point Umsatz (must NOT silently become 1234)
            "12.34;S;EUR;;;;10000;8400;9;0512;\"BAD-6\";\"\";;\"Dot Umsatz\"".to_string(),
            // Line 7: decimal-point Skonto (must NOT silently become 1234)
            "100,00;S;EUR;;;;10000;8400;9;0512;\"BAD-7\";\"\";\"12.34\";\"Dot Skonto\"".to_string(),
            // Line 8: leading zero with dot in Umsatz (looks like English 0.123)
            "0.123;S;EUR;;;;10000;8400;9;0512;\"BAD-8\";\"\";;\"Leading zero dot\"".to_string(),
            // Line 9: leading zero with dot in Skonto
            "100,00;S;EUR;;;;10000;8400;9;0512;\"BAD-9\";\"\";\"0.500\";\"Leading zero Skonto\"".to_string(),
            // Line 10: malformed thousands group (2 digits)
            "1.23,45;S;EUR;;;;10000;8400;9;0512;\"BAD-10\";\"\";;\"Short group\"".to_string(),
            // Line 11: malformed leading group (4 digits)
            "1234.567,89;S;EUR;;;;10000;8400;9;0512;\"BAD-11\";\"\";;\"Long lead group\"".to_string(),
            // Line 12: double dot
            "1..234,56;S;EUR;;;;10000;8400;9;0512;\"BAD-12\";\"\";;\"Double dot\"".to_string(),
            // Line 13: dot inside fraction
            "12,3.4;S;EUR;;;;10000;8400;9;0512;\"BAD-13\";\"\";;\"Dot in fraction\"".to_string(),
            // Line 14: trailing comma in Skonto
            "100,00;S;EUR;;;;10000;8400;9;0512;\"BAD-14\";\"\";\"12,\";\"Trailing comma\"".to_string(),
            // Line 15: leading dot
            ".234,56;S;EUR;;;;10000;8400;9;0512;\"BAD-15\";\"\";;\"Leading dot\"".to_string(),
            // Line 16: trailing dot before comma
            "1.234.,56;S;EUR;;;;10000;8400;9;0512;\"BAD-16\";\"\";;\"Trailing dot\"".to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let stapel = read(&path).unwrap();
        assert_eq!(stapel.rows.len(), 3, "only the 3 valid German decimal rows should parse: {:?}", stapel.rows);
        assert_eq!((stapel.rows[0].amount_units, stapel.rows[0].amount_scale, stapel.rows[0].skonto), (123456, 2, Some((100005, 2))));
        assert_eq!((stapel.rows[1].amount_units, stapel.rows[1].amount_scale, stapel.rows[1].skonto), (-1234567890, 2, Some((1000, 0))));
        assert_eq!((stapel.rows[2].amount_units, stapel.rows[2].amount_scale, stapel.rows[2].skonto), (50, 2, Some((0, 2))));
        let rejected_lines: Vec<usize> = stapel.rejected.iter().map(|(line, _)| *line).collect();
        assert_eq!(
            rejected_lines,
            vec![6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            "all malformed Umsatz and Skonto rows must be rejected with exact line numbers: {:?}",
            stapel.rejected
        );
    }

    fn party_header(version: &str) -> String {
        format!(
            "\"DTVF\";700;16;\"Debitoren/Kreditoren\";{version};20310502103000000;;\"\";\"\";\"\";\
             10001;20002;20310101;5;;;\"\";\"\";;;;\"\""
        )
    }

    fn party_captions() -> &'static str {
        "Konto;Name (Unternehmen);Unternehmensgegenstand;Name (natuerliche Person);\
         Vorname (natuerliche Person);Name (Adressatentyp keine Angabe);Adressatentyp;\
         Kurzbezeichnung;EU-Land;EU-UStID"
    }

    #[test]
    fn dtvf_and_extf_are_both_datev_format_and_the_header_decides() {
        let dtvf = header_line("13", "21").replacen("\"EXTF\"", "\"DTVF\"", 1);
        let export = read_export(
            format!(
                "{dtvf}\n{}\n4,25;S;EUR;;;;1100;4100;;0204;\"A\";\"\";;\"T\"\n",
                captions()
            )
            .as_bytes(),
            "bookings-without-a-prefix.csv",
        )
        .unwrap();
        assert_eq!(export.header.marker, "DTVF");
        assert!(matches!(&export.rows, ExportRows::Bookings(rows) if rows.len() == 1));
        let error =
            parse_export_header(&header_line("13", "21").replacen("\"EXTF\"", "\"XXXX\"", 1))
                .unwrap_err()
                .to_string();
        assert!(error.contains("'DATEV-Format'"), "{error}");
    }

    #[test]
    fn a_dvshuttle_container_is_refused_by_its_bytes_or_its_name() {
        let valid = format!(
            "{}\n{}\n4,25;S;EUR;;;;1100;4100;;0204;\"A\";\"\";;\"T\"\n",
            header_line("13", "21"),
            captions()
        );
        // By name, even when the bytes would read: the container is what was handed in.
        let sdd = read_export(valid.as_bytes(), "Mandant.dvsdSDD")
            .unwrap_err()
            .to_string();
        assert!(sdd.contains("community report"), "{sdd}");
        assert!(sdd.contains("'DATEV-Format'"), "{sdd}");
        assert!(sdd.contains("nothing was imported"), "{sdd}");
        assert!(!sdd.to_lowercase().contains("encrypt"), "unverified: {sdd}");
        let rw = read_export(valid.as_bytes(), "backup.DVSDRW")
            .unwrap_err()
            .to_string();
        assert!(rw.contains("Bestandsdienste"), "{rw}");
        // By bytes, whatever the name.
        let mut shuttle = b"Dvshuttle".to_vec();
        shuttle.extend_from_slice(&[0, 1, 2, 0xff]);
        let magic = read_export(&shuttle, "renamed.csv")
            .unwrap_err()
            .to_string();
        assert!(magic.contains("DVShuttle"), "{magic}");
        assert!(bestandssicherung_refusal(valid.as_bytes(), "EXTF_Buchungsstapel.csv").is_none());
    }

    #[test]
    fn a_debitoren_kreditoren_export_is_read_from_its_first_ten_fields() {
        let text = format!(
            "{}\n{}\n\
             10000;\"Synthetic Trading GmbH\";\"\";\"\";\"\";\"\";2;\"SynTrade\";\"DE\";\"123456789\";\"Street 1\"\n\
             70000;\"\";\"\";\"Example\";\"Erika\";\"\";1;\"\";\"\";\"\"\n\
             7000a;\"Bad account\";\"\";\"\";\"\";\"\";2;\"\";\"\";\"\"\n\
             70001;\"Bad type\";\"\";\"\";\"\";\"\";7;\"\";\"\";\"\"\n",
            party_header("5"),
            party_captions()
        );
        let export = read_export(text.as_bytes(), "parties.csv").unwrap();
        assert_eq!(export.header.category, 16);
        assert_eq!(export.header.period, None);
        let ExportRows::Parties(rows) = &export.rows else {
            panic!("not parties")
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].account, "10000");
        assert_eq!(rows[0].company_name, "Synthetic Trading GmbH");
        assert_eq!(rows[0].eu_vat_id, "DE123456789");
        assert_eq!(rows[1].person_first_name, "Erika");
        assert_eq!(rows[1].eu_vat_id, "");
        let lines: Vec<usize> = export.rejected.iter().map(|(line, _)| *line).collect();
        assert_eq!(lines, vec![5, 6]);
        // Another version of category 16 is refused, not read by position.
        let error = parse_export_header(&party_header("4"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("format version \"4\""), "{error}");
        // A master-data export is not a Buchungsstapel.
        assert!(parse_header(&party_header("5")).is_err());
    }

    #[test]
    fn an_account_number_is_digits_only() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        for (konto, gegenkonto) in [
            ("11a0", "4100"),
            ("1100", ""),
            ("0000", "4100"),
            ("1234567890", "4100"),
        ] {
            let line = format!("4,25;S;EUR;;;;{konto};{gegenkonto};;0204;\"A\";\"\";;\"T\"");
            assert!(
                parse_row(&line, &header).is_err(),
                "{konto}/{gegenkonto} was accepted"
            );
        }
        let row = parse_row(
            "4,25;S;EUR;;;; 01100 ;4100;;0204;\"A\";\"\";;\"T\"",
            &header,
        )
        .unwrap();
        assert_eq!(row.account, "01100", "kept verbatim, leading zero included");
    }

    #[test]
    fn a_foreign_currency_row_keeps_its_rate_and_base_amount_as_recorded() {
        let header = parse_header(&header_line("13", "21")).unwrap();
        let row = parse_row(
            "108,50;H;USD;1,085;100,00;EUR;1100;4100;;0204;\"US-1\";\"\";;\"Software\"",
            &header,
        )
        .unwrap();
        assert_eq!(
            (row.amount_units, row.amount_scale, row.currency.as_str()),
            (-10850, 2, "USD")
        );
        assert_eq!(row.rate, Some((1085, 3)));
        assert_eq!(row.base_amount, Some((-10000, 2, "EUR".to_owned())));
        for bad in [
            "108,50;H;US;;;;1100;4100;;0204;\"A\";\"\";;\"T\"",
            "108,50;H;USD;;100,00;;1100;4100;;0204;\"A\";\"\";;\"T\"",
            "108,50;H;USD;;;EUR;1100;4100;;0204;\"A\";\"\";;\"T\"",
            "108,50;H;USD;1.08;;;1100;4100;;0204;\"A\";\"\";;\"T\"",
        ] {
            assert!(parse_row(bad, &header).is_err(), "{bad} was accepted");
        }
    }
}
