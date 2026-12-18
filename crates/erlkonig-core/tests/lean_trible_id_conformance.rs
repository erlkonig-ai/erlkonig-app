//! Cross-language cryptographic identity conformance test:
//! verifies pure Lean 4 `Blake3.lean` + `TribleId.lean` (zero FFI, zero JSON)
//! bit-for-bit against live Rust `triblespace-core` + `faculties` schemas.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use faculties::schemas::compass::board;
use tempfile::TempDir;
use triblespace::core::blob::encodings::utf8string::UTF8String;
use triblespace::core::id::Id;
use triblespace::core::inline::InlineEncoding;
use triblespace::core::inline::encodings::genid::GenId;
use triblespace::core::inline::encodings::hash::{Blake3, Handle};
use triblespace::core::metadata::MetaDescribe;
use triblespace::core::trible::{
    IntrinsicEntityRow, build_intrinsic_entity, intrinsic_entity_id_v1,
};
use triblespace::prelude::attributes;

mod schema_alpha {
    use super::*;
    attributes! {
        "5F3C1A0E7B294D6685A0C1F2E3D40912" as anchored_genid: GenId;
        "5F3C1A0E7B294D6685A0C1F2E3D40912" as anchored_text: Handle<UTF8String>;
        bare_genid: GenId;
        bare_text: Handle<UTF8String>;
    }
}

mod schema_beta {
    use super::*;
    attributes! {
        "5F3C1A0E7B294D6685A0C1F2E3D40912" as renamed_anchored_genid: GenId;
        "5F3C1A0E7B294D6685A0C1F2E3D40912" as renamed_anchored_text: Handle<UTF8String>;
        bare_genid: GenId;
        bare_text: Handle<UTF8String>;
    }
}

fn lean_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("lean")
}

fn seq_bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

fn hex_upper(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02X}");
    }
    s
}

#[test]
fn pure_lean_blake3_and_trible_id_match_rust_bit_for_bit() {
    let tmp = TempDir::new().expect("tempdir");
    let lean_root = lean_dir();

    // 1. Compile Blake3.lean and TribleId.lean to .olean (kernel-checks all proofs).
    let status = Command::new("lean")
        .arg("-o")
        .arg(tmp.path().join("Blake3.olean"))
        .arg(lean_root.join("Blake3.lean"))
        .status()
        .expect("invoke lean on Blake3.lean");
    assert!(status.success(), "Blake3.lean failed to compile");

    let status = Command::new("lean")
        .env("LEAN_PATH", tmp.path())
        .arg("-o")
        .arg(tmp.path().join("TribleId.olean"))
        .arg(lean_root.join("TribleId.lean"))
        .status()
        .expect("invoke lean on TribleId.lean");
    assert!(status.success(), "TribleId.lean failed to compile");

    // 2. Build a realistic intrinsic entity in Rust (shuffled & duplicated in Lean).
    let goal_id = Id::from_hex("112233445566778899AABBCCDDEEFF00").expect("goal id");
    let status_val =
        <Handle<UTF8String> as triblespace::core::inline::Encodes<&str>>::encode("doing");
    let tag_val = <Handle<UTF8String> as triblespace::core::inline::Encodes<&str>>::encode("lean");
    let goal_val = GenId::inline_from(goal_id);

    let (rust_entity_id, _) = build_intrinsic_entity(vec![
        IntrinsicEntityRow::new(board::status_of.id(), goal_val.raw),
        IntrinsicEntityRow::new(board::status.id(), status_val.raw),
        IntrinsicEntityRow::new(board::tag.id(), tag_val.raw),
    ]);
    let rust_entity_v1_id = intrinsic_entity_id_v1(vec![
        (board::status_of.id(), goal_val.raw),
        (board::status.id(), status_val.raw),
        (board::tag.id(), tag_val.raw),
    ]);

    // Verify module-rename invariance on the Rust side too.
    assert_eq!(
        schema_alpha::anchored_genid.id(),
        schema_beta::renamed_anchored_genid.id()
    );
    assert_eq!(
        schema_alpha::anchored_text.id(),
        schema_beta::renamed_anchored_text.id()
    );
    assert_ne!(
        schema_alpha::anchored_genid.id(),
        schema_alpha::anchored_text.id()
    );
    assert_eq!(schema_alpha::bare_genid.id(), schema_beta::bare_genid.id());
    assert_eq!(schema_alpha::bare_text.id(), schema_beta::bare_text.id());

    // 3. Run pure Lean conformance driver emitting `key=HEX` lines (zero JSON).
    let driver_path = tmp.path().join("Conformance.lean");
    let driver_src = r#"import Blake3
import TribleId

open TribleId

def seqBytes (n : Nat) : ByteArray := Id.run do
  let mut out := ByteArray.empty
  for i in [:n] do
    out := out.push (i % 251).toUInt8
  return out

def main : IO Unit := do
  for n in [0, 64, 65, 1024, 1025, 2049, 4096] do
    IO.println s!"blake3_seq_{n}={toHexUpper (Blake3.hash (seqBytes n))}"
  IO.println s!"blake3_abc={toHexUpper (Blake3.hashString "abc")}"
  IO.println s!"handle_utf8={toHexUpper ENCODING_HANDLE_UTF8STRING}"

  let statusOf := anchoredAttrIdHex "9EB26577A63788E805B2C2F7792EF307" ENCODING_GENID
  let status   := anchoredAttrIdHex "61C44E0F8A73443ED592A713151E99A4" ENCODING_HANDLE_UTF8STRING
  let tag      := anchoredAttrIdHex "5FF4941DCC3F6C35E9B3FD57216F69ED" ENCODING_HANDLE_UTF8STRING
  let mention  := anchoredAttrIdHex "8D328575788173EDF8D4CA9373B5BB6F" ENCODING_GENID
  let prioOf   := anchoredAttrIdHex "EE948F80ADFC868B199CB08CD5CABB8E" ENCODING_GENID
  let over     := anchoredAttrIdHex "BB7B76202D661BC6B637F220DAA4CD55" ENCODING_GENID

  IO.println s!"board_status_of={toHexUpper statusOf}"
  IO.println s!"board_status={toHexUpper status}"
  IO.println s!"board_tag={toHexUpper tag}"
  IO.println s!"board_mention={toHexUpper mention}"
  IO.println s!"board_priority_of={toHexUpper prioOf}"
  IO.println s!"board_over={toHexUpper over}"

  IO.println s!"anchored_genid={toHexUpper (anchoredAttrIdHex "5F3C1A0E7B294D6685A0C1F2E3D40912" ENCODING_GENID)}"
  IO.println s!"anchored_text={toHexUpper (anchoredAttrIdHex "5F3C1A0E7B294D6685A0C1F2E3D40912" ENCODING_HANDLE_UTF8STRING)}"
  IO.println s!"bare_genid={toHexUpper (derivedAttrId "bare_genid" ENCODING_GENID)}"
  IO.println s!"bare_text={toHexUpper (derivedAttrId "bare_text" ENCODING_HANDLE_UTF8STRING)}"

  -- Shuffled order with duplicate row: must match Rust build_intrinsic_entity & intrinsic_entity_id_v1.
  let goalVal := genIdValue (fromHex! "112233445566778899AABBCCDDEEFF00")
  let statusVal := utf8Handle "doing"
  let tagVal := utf8Handle "lean"
  let pairs : List (Id16 × Val32) := [
    (tag, tagVal),
    (statusOf, goalVal),
    (status, statusVal),
    (statusOf, goalVal)
  ]
  IO.println s!"entity_v2={toHexUpper (intrinsicId pairs)}"
  IO.println s!"entity_v1={toHexUpper (intrinsicIdV1 pairs)}"
"#;
    std::fs::write(&driver_path, driver_src).expect("write Conformance.lean");

    let output = Command::new("lean")
        .env("LEAN_PATH", tmp.path())
        .arg("--run")
        .arg(&driver_path)
        .output()
        .expect("run Conformance.lean");
    assert!(
        output.status.success(),
        "Conformance.lean failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let mut got = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((k, v)) = line.split_once('=') {
            got.insert(k.to_string(), v.to_string());
        }
    }

    // 4. Assert exact bit-for-bit parity on every vector.
    for n in [0usize, 64, 65, 1024, 1025, 2049, 4096] {
        let expected = hex_upper(&Blake3::digest(&seq_bytes(n)));
        assert_eq!(
            got.get(&format!("blake3_seq_{n}")).map(String::as_str),
            Some(expected.as_str()),
            "BLAKE3 mismatch at len={n}"
        );
    }
    assert_eq!(
        got.get("blake3_abc").map(String::as_str),
        Some(hex_upper(&Blake3::digest(b"abc")).as_str())
    );
    assert_eq!(
        got.get("handle_utf8").map(String::as_str),
        Some(format!("{:X}", <Handle<UTF8String> as MetaDescribe>::id()).as_str())
    );

    // Astra's explicit conformance vectors + all other anchored board attributes:
    assert_eq!(
        got.get("board_status_of").map(String::as_str),
        Some("181B4BE2787C2826C3AEB4B9A2508174")
    );
    assert_eq!(
        got.get("board_status").map(String::as_str),
        Some("77833B5C71AF13D89183684EF8341EF6")
    );
    assert_eq!(
        got.get("board_status_of").map(String::as_str),
        Some(format!("{:X}", board::status_of.id()).as_str())
    );
    assert_eq!(
        got.get("board_status").map(String::as_str),
        Some(format!("{:X}", board::status.id()).as_str())
    );
    assert_eq!(
        got.get("board_tag").map(String::as_str),
        Some(format!("{:X}", board::tag.id()).as_str())
    );
    assert_eq!(
        got.get("board_mention").map(String::as_str),
        Some(format!("{:X}", board::mention.id()).as_str())
    );
    assert_eq!(
        got.get("board_priority_of").map(String::as_str),
        Some(format!("{:X}", board::priority_of.id()).as_str())
    );
    assert_eq!(
        got.get("board_over").map(String::as_str),
        Some(format!("{:X}", board::over.id()).as_str())
    );

    // Language-neutral module-rename & schema-sensitivity checks:
    assert_eq!(
        got.get("anchored_genid").map(String::as_str),
        Some(format!("{:X}", schema_alpha::anchored_genid.id()).as_str())
    );
    assert_eq!(
        got.get("anchored_text").map(String::as_str),
        Some(format!("{:X}", schema_alpha::anchored_text.id()).as_str())
    );
    assert_eq!(
        got.get("bare_genid").map(String::as_str),
        Some(format!("{:X}", schema_alpha::bare_genid.id()).as_str())
    );
    assert_eq!(
        got.get("bare_text").map(String::as_str),
        Some(format!("{:X}", schema_alpha::bare_text.id()).as_str())
    );

    // Intrinsic entity ID parity (v2 current + v1 legacy) with shuffled/duplicate rows:
    assert_eq!(
        got.get("entity_v2").map(String::as_str),
        Some(format!("{:X}", rust_entity_id).as_str())
    );
    assert_eq!(
        got.get("entity_v1").map(String::as_str),
        Some(format!("{:X}", rust_entity_v1_id).as_str())
    );
}
