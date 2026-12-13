use super::*;
use std::io::Cursor;

const IMAGE: &[u8] = include_bytes!("fixtures/plaintext.db");

#[test]
fn reads_only_the_live_plaintext_rows_and_keeps_types() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(IMAGE).unwrap();
    let catalog = catalog(file.path()).unwrap();
    assert_eq!(catalog["catalog_diagnostics"], json!([]));
    assert_eq!(catalog["tables"][0]["catalog_rows"], 2);
    let mut bytes = Vec::new();
    assert_eq!(
        capture(file.path(), "id:101", "Bookings", &mut bytes).unwrap(),
        2
    );
    let records: Vec<Json> = serde_json::Deserializer::from_reader(Cursor::new(&bytes))
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        records[0]["header"]["source_sha256"],
        catalog["source_sha256"]
    );
    assert_eq!(records[0]["header"]["transaction_log_replayed"], false);
    assert_eq!(
        records[1]["row"],
        json!([
            ["date", "2022-01-01"],
            ["decimal", "-12.34"],
            ["null", null],
            ["binary", "AP8="]
        ])
    );
    assert_eq!(
        records[2]["row"],
        json!([
            ["date", "2023-01-01"],
            ["decimal", "45.67"],
            ["text", "café"],
            ["binary", ""]
        ])
    );
    assert_eq!(records[3], json!({"end":2}));
    assert_eq!(records.len(), 4);
    assert!(capture(file.path(), "id:101", "Protected", Vec::new()).is_err());
}

#[test]
fn damaged_active_page_does_not_complete_capture() {
    let mut image = IMAGE.to_vec();
    image[11 * 4096 + 512] ^= 0x40;
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(&image).unwrap();
    let mut bytes = Vec::new();
    assert!(capture(file.path(), "id:101", "Bookings", &mut bytes).is_err());
    assert!(!String::from_utf8(bytes).unwrap().contains("\"end\""));
}

#[test]
fn uses_canonical_float_encoding() {
    assert_eq!(hex_float(-0.0), "-0x0.0p+0");
    assert_eq!(hex_float(-12.5), "-0x1.9000000000000p+3");
    assert_eq!(hex_float(f64::from_bits(1)), "0x0.0000000000001p-1022");
}

#[test]
fn selected_columns_follow_the_catalog_and_keep_row_multiplicity() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(IMAGE).unwrap();
    let select = |names: &[&str], out: &mut Vec<u8>| {
        let names = names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        capture_columns(file.path(), "id:101", "Bookings", &names, out)
    };
    let mut bytes = Vec::new();
    assert_eq!(select(&["note", "book_date"], &mut bytes).unwrap(), 2);
    let records = serde_json::Deserializer::from_slice(&bytes)
        .into_iter::<Json>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(records[0]["header"]["projection"], true);
    assert_eq!(records[0]["header"]["columns"][0]["name"], "book_date");
    assert_eq!(
        records[1]["row"],
        json!([["date", "2022-01-01"], ["null", null]])
    );
    for invalid in [
        &["book_date", "book_date"][..],
        &["Book_Date"],
        &["missing"],
    ] {
        assert!(select(invalid, &mut Vec::new()).is_err());
    }
}

#[test]
fn input_limit_is_checked_on_the_file_before_allocation() {
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(MAX_DATABASE_BYTES + 1).unwrap();
    let result = catalog(file.path()).unwrap_err().to_string();
    assert!(result.contains("2 GiB"));
}
