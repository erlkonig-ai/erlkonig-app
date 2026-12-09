//! DATEV EXTF and DTVF Buchungsstapel records. Account identifiers retain
//! their text form, and the debit/credit column determines the signed amount.

pub mod schema;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};

const DATA_CATEGORY_BUCHUNGSSTAPEL: &str = "21";
const SUPPORTED_FORMAT_VERSIONS: [&str; 2] = ["12", "13"];

mod columns {
    pub const AMOUNT: usize = 0;
    pub const DEBIT_CREDIT: usize = 1;
    pub const CURRENCY: usize = 2;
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
    pub const FORMAT_VERSION: usize = 4;
    pub const CONSULTANT: usize = 10;
    pub const CLIENT: usize = 11;
    pub const FISCAL_YEAR_START: usize = 12;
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

pub fn parse_header(line: &str) -> Result<BatchHeader> {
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
        bail!("not a DATEV export: first field is {magic:?}, expected EXTF or DTVF");
    }
    let category = fields[header::DATA_CATEGORY].trim();
    if category != DATA_CATEGORY_BUCHUNGSSTAPEL {
        bail!(
            "this is data category {category:?}, not {DATA_CATEGORY_BUCHUNGSSTAPEL} \
             (Buchungsstapel). Only bookings are read here"
        );
    }
    let version = fields[header::FORMAT_VERSION].trim();
    if !SUPPORTED_FORMAT_VERSIONS.contains(&version) {
        bail!(
            "format version {version:?} is not one this ingest has been checked against \
             ({}). Reading it would take columns from the wrong positions, so it stops here \
             rather than mis-reading money",
            SUPPORTED_FORMAT_VERSIONS.join(" or ")
        );
    }
    let fiscal_year_start =
        NaiveDate::parse_compact(fields[header::FISCAL_YEAR_START].trim()).context("WJ-Beginn")?;
    let period_from =
        NaiveDate::parse_compact(fields[header::PERIOD_FROM].trim()).context("Datum von")?;
    let period_to =
        NaiveDate::parse_compact(fields[header::PERIOD_TO].trim()).context("Datum bis")?;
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
    let currency = fields
        .get(header::CURRENCY)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("EUR")
        .to_ascii_uppercase();
    Ok(BatchHeader {
        consultant: fields[header::CONSULTANT].trim().parse().with_context(|| {
            format!("Beraternummer {:?}", fields[header::CONSULTANT])
        })?,
        client: fields[header::CLIENT]
            .trim()
            .parse()
            .with_context(|| format!("Mandantennummer {:?}", fields[header::CLIENT]))?,
        fiscal_year_start,
        period_from,
        period_to,
        currency,
    })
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

fn parse_amount(text: &str, debit_credit: &str) -> Result<(i128, u32)> {
    let (magnitude, scale) = parse_unsigned_decimal(text, "Umsatz")?;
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
    )?;
    let wkz = fields[columns::CURRENCY].trim();
    let currency = if wkz.is_empty() {
        header.currency.clone()
    } else {
        wkz.to_ascii_uppercase()
    };
    let skonto = parse_optional_skonto(&fields[columns::SKONTO])?;
    Ok(BookingRow {
        amount_units,
        amount_scale,
        currency,
        account: fields[columns::ACCOUNT].trim().to_string(),
        contra_account: fields[columns::CONTRA_ACCOUNT].trim().to_string(),
        tax_key: fields[columns::TAX_KEY].trim().to_string(),
        posted_on: NaiveDate::parse_belegdatum(
            &fields[columns::POSTED_ON],
            header.fiscal_year_start,
        )?,
        document_number: fields[columns::DOCUMENT_NUMBER].trim().to_string(),
        document_field_2: fields[columns::DOCUMENT_FIELD_2].trim().to_string(),
        skonto,
        text: fields[columns::TEXT].trim().to_string(),
    })
}

#[derive(Clone, Debug)]
pub struct Buchungsstapel {
    pub header: BatchHeader,
    pub rows: Vec<BookingRow>,
    pub rejected: Vec<(usize, String)>,
}

pub fn read(path: &Path) -> Result<Buchungsstapel> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let text = decode_datev_bytes(&bytes);
    let mut lines = text.lines();
    let header_line = lines.next().context("file is empty")?;
    let header = parse_header(header_line)?;
    lines.next().context("file has a header but no captions row")?;

    let mut rows = Vec::new();
    let mut rejected = Vec::new();
    for (offset, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_row(line, &header) {
            Ok(row) => rows.push(row),
            Err(error) => rejected.push((offset + 3, format!("{error:#}"))),
        }
    }
    Ok(Buchungsstapel {
        header,
        rows,
        rejected,
    })
}

pub fn collapse(rows: &[BookingRow]) -> BTreeMap<BookingRow, usize> {
    let mut counts: BTreeMap<BookingRow, usize> = BTreeMap::new();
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
        assert_eq!(parse_amount("1234,56", "S").unwrap(), (123456, 2));
        assert_eq!(parse_amount("1234,56", "H").unwrap(), (-123456, 2));
        assert_eq!(parse_amount("1.234,56", "S").unwrap(), (123456, 2));
        assert_eq!(parse_amount("1000", "S").unwrap(), (1000, 0));
        assert!(parse_amount("1234,56", "X").is_err());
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
}
