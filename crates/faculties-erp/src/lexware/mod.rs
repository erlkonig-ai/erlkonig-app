//! Source-table observations from a restored Lexware SQL Anywhere database.
//! Labels, SQL type descriptors and source values are retained without assigning
//! payroll or accounting meaning to unverified source columns.
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use triblespace::core::collection::{CollectionHandle, CollectionSnapshotExt};
use triblespace::core::metadata;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;

use crate::access::{commit_as, load_node_key, open_collection_as, open_pile_strict_as};
mod native;

const READER: &str = include_str!("odbc.py");
const KIND_TABLE: Id = id_hex!("256BBAC410B3617FFAD8CF3241C0E41A");
const KIND_SNAPSHOT: Id = id_hex!("EFC0F03BB9A283C77F101B1BAD1C9EE4");

pub mod schema {
    use triblespace::prelude::*;

    attributes! {
        "B8EFCD1E4BDE6B1A954C723F38F2EF31" as pub source_database: inlineencodings::Handle<blobencodings::UTF8String>;
        "E9C9DB7E472C0A638DCCF654A625EC2A" as pub owner: inlineencodings::Handle<blobencodings::UTF8String>;
        "4272AABBEDCD8754CF964BB138F678BB" as pub source_table: inlineencodings::GenId;
        "A67B8F56853011598CD5B9C2E0CF4ED7" as pub column: inlineencodings::GenId;
        "F46B36D43B2B13BECD2121899A52BBAB" as pub sql_description: inlineencodings::Handle<blobencodings::UTF8String>;
        "67618A21D7467DE3386E753D297DB914" as pub cell: inlineencodings::GenId;
        "0264DDC109F619AFCA6AF34B299AF476" as pub representation: inlineencodings::Handle<blobencodings::UTF8String>;
        "3BD4F8395B969B34EBE0E15BD2EBEB3F" as pub scalar: inlineencodings::Handle<blobencodings::UTF8String>;
        "4331609EC8A844FF6ABF3756318C9BA1" as pub binary: inlineencodings::Handle<blobencodings::RawBytes>;
        "9CCB25D1A7187B2145F0A52E10511303" as pub row_values: inlineencodings::GenId;
        "3D2DB4D894F3B178C3D83DC7F5F19E3A" as pub occurrence: inlineencodings::U256BE;
        "317D89EABA040B877D70DBE1B2A65C06" as pub observed_row: inlineencodings::GenId;
        "6B19DAE997F32F8F69A1B2F24733AD10" as pub primary_key: inlineencodings::GenId;
        "EA25131BA9372F158978B9A182AD5B28" as pub dbms: inlineencodings::Handle<blobencodings::UTF8String>;
        "A7E1D7392852FC8B2F250291C890088B" as pub ordinal: inlineencodings::U256BE;
        "310156DB3B104516F2DB5B77C7506867" as pub source_sha256: inlineencodings::Handle<blobencodings::UTF8String>;
        "13B2264D531EFA024A61319441FAB5B1" as pub transaction_log_replayed: inlineencodings::Boolean;
        "FB11D66DBE981D4D2EC57AE3E6CC92CB" as pub projected_columns: inlineencodings::Boolean;
    }
}

#[derive(Args)]
pub struct Driver {
    /// Interpreter on the machine with pyodbc and the database driver.
    #[arg(long, default_value = "python3")]
    python: PathBuf,
}

#[derive(Subcommand)]
pub enum Command {
    /// Inspect or extract members of a Lexware desktop backup.
    Backup {
        #[command(subcommand)]
        command: crate::lexware_backup::Command,
    },
    /// List visible base tables over LEXWARE_ODBC_CONNECTION.
    Catalog(Driver),
    /// Read the catalog of a supported plaintext database file.
    NativeCatalog { database: PathBuf },
    /// Stream a complete table or selected columns to stdout as private JSON Lines.
    NativeExport {
        database: PathBuf,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        table: String,
        #[arg(long = "column")]
        columns: Vec<String>,
    },
    /// Show SQL columns, key order and types for a visible table.
    Describe {
        #[command(flatten)]
        driver: Driver,
        #[arg(long, default_value = "")]
        owner: String,
        #[arg(long)]
        table: String,
    },
    /// Print the portable reader for use on the database host with Python and pyodbc.
    Reader,
    /// Count table columns, row occurrences and cells visible in one imported snapshot.
    Summary { snapshot: String },
    /// Import a complete selected table or a capture emitted by the portable reader.
    Import {
        /// Stable nonsecret label for the database/company whose rows are being read.
        #[arg(long)]
        source: String,
        #[command(flatten)]
        driver: Driver,
        #[arg(long, requires = "table")]
        owner: Option<String>,
        #[arg(long, required_unless_present = "capture", conflicts_with = "capture")]
        table: Option<String>,
        #[arg(long)]
        capture: Option<PathBuf>,
        /// Read this plaintext database file directly instead of connecting over ODBC.
        #[arg(long, requires = "table", conflicts_with = "capture")]
        database: Option<PathBuf>,
        /// Select columns from the database file. Omitting this imports all columns.
        #[arg(long = "column", requires = "database")]
        columns: Vec<String>,
        /// Maximum bytes in a single atomic table capture. Larger inputs fail before publication.
        #[arg(long, default_value_t = 134_217_728)]
        max_bytes: u64,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Column {
    name: String,
    sql_type: String,
    type_code: i32,
    size: Option<i64>,
    scale: Option<i32>,
    nullable: Option<i32>,
    key_position: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    dbms: String,
    owner: String,
    table: String,
    columns: Vec<Column>,
    source_sha256: Option<String>,
    transaction_log_replayed: Option<bool>,
    projection: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Record {
    Header(Header),
    Row(Vec<(String, Option<String>)>),
    End(u64),
}

fn reader(driver: Driver, operation: &str, selection: Option<(&str, &str)>) -> Process {
    let mut command = Process::new(driver.python);
    command.args(["-c", READER, operation]);
    if let Some((owner_name, table)) = selection {
        command.args(["--owner", owner_name, "--table", table]);
    }
    command.stdin(Stdio::null());
    command
}

fn read_table(input: impl Read, source: &str, max_bytes: u64) -> Result<(Fragment, Id, u64)> {
    ensure!(!source.trim().is_empty(), "source database label is empty");
    let limit = max_bytes
        .checked_add(1)
        .context("invalid capture byte limit")?;
    let mut input = BufReader::new(input.take(limit));
    let mut consumed = 0u64;
    let mut line = Vec::new();
    let mut next_record = || -> Result<Option<Record>> {
        line.clear();
        let n = input.read_until(b'\n', &mut line)?;
        consumed += n as u64;
        ensure!(
            consumed <= max_bytes,
            "table exceeds --max-bytes; no facts published"
        );
        if n == 0 {
            return Ok(None);
        }
        serde_json::from_slice(&line)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("invalid capture record"))
    };
    let Some(Record::Header(header)) = next_record()? else {
        bail!("capture header is missing")
    };
    ensure!(
        header.version == 1 && !header.table.is_empty() && !header.dbms.is_empty(),
        "unsupported or incomplete capture header"
    );
    ensure!(
        !header.columns.is_empty(),
        "capture contains no column descriptors"
    );
    let mut names = HashSet::new();
    if let Some(hash) = &header.source_sha256 {
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid database source fingerprint"
        );
    }
    let mut key_order = Vec::new();
    for spec in &header.columns {
        ensure!(
            !spec.name.is_empty() && names.insert(&spec.name),
            "unusable column names"
        );
        if let Some(position) = spec.key_position {
            key_order.push(position);
        }
    }
    key_order.sort_unstable();
    ensure!(
        key_order.iter().copied().eq(1..=key_order.len()),
        "invalid primary key order"
    );
    let mut facts = entity! {
        metadata::tag: KIND_TABLE, schema::source_database: source, schema::owner: header.owner.as_str(),
        metadata::name: header.table.as_str(),
    };
    let table_id = facts.root().context("table entity")?;
    let mut columns = Vec::with_capacity(header.columns.len());
    for (position, spec) in header.columns.iter().enumerate() {
        let description = serde_json::to_string(spec)?;
        let descriptor = entity! {
            schema::source_table: table_id, metadata::name: spec.name.as_str(),
            schema::ordinal: position as u64 + 1, schema::sql_description: description.as_str(),
        };
        columns.push(descriptor.root().context("column descriptor")?);
        facts += descriptor;
    }
    // Occurrence ranks are local to this one read and count equal-valued rows
    // independently of fetch order. No row number doubles as a business key.
    let mut occurrences: HashMap<Id, u64> = HashMap::new();
    let mut rows = Vec::new();
    loop {
        let record = next_record()?.context("incomplete capture: missing end record")?;
        let values = match record {
            Record::Row(values) => values,
            Record::End(count) => {
                ensure!(count == rows.len() as u64, "capture row count mismatch");
                ensure!(next_record()?.is_none(), "unexpected data after end record");
                break;
            }
            Record::Header(_) => bail!("unexpected second header"),
        };
        ensure!(
            values.len() == columns.len(),
            "row width disagrees with catalog"
        );
        let mut cells = Vec::with_capacity(values.len());
        let mut keys = Vec::new();
        for (index, (kind, value)) in values.into_iter().enumerate() {
            let col = columns[index];
            let field = match (kind.as_str(), value.as_deref()) {
                ("null", None) => entity! { schema::column: col, schema::representation: "null" },
                ("binary", Some(value)) => {
                    let bytes = STANDARD.decode(value).context("invalid binary cell")?;
                    let mut field = Fragment::empty();
                    let content =
                        field.put::<blobencodings::RawBytes, _>(anybytes::Bytes::from(bytes));
                    field += entity! { schema::column: col, schema::representation: "binary", schema::binary: content };
                    field
                }
                (
                    "text" | "boolean" | "integer" | "decimal" | "float" | "datetime" | "date"
                    | "time" | "uuid",
                    Some(value),
                ) => {
                    entity! { schema::column: col, schema::representation: kind.as_str(), schema::scalar: value }
                }
                _ => bail!("unsupported cell representation or null shape"),
            };
            let id = field.root().context("cell entity")?;
            if header.columns[index].key_position.is_some() {
                keys.push(id);
            }
            cells.push(id);
            facts += field;
        }
        let values = entity! { schema::source_table: table_id, schema::cell*: &cells };
        let values_id = values.root().context("row value entity")?;
        facts += values;
        let key = if keys.is_empty() {
            None
        } else {
            let key = entity! { schema::source_table: table_id, schema::cell*: &keys };
            let id = key.root().context("key entity")?;
            facts += key;
            Some(id)
        };
        let rank = occurrences.entry(values_id).or_default();
        *rank += 1;
        let row = entity! { schema::row_values: values_id, schema::occurrence: *rank, schema::primary_key?: key };
        rows.push(row.root().context("row occurrence")?);
        facts += row;
    }
    let snapshot = entity! {
        metadata::tag: KIND_SNAPSHOT, schema::source_table: table_id, schema::dbms: header.dbms.as_str(),
        schema::source_sha256?: header.source_sha256.as_deref(),
        schema::transaction_log_replayed?: header.transaction_log_replayed,
        schema::projected_columns?: header.projection,
        schema::column*: &columns, schema::observed_row*: &rows,
    };
    let snapshot_id = snapshot.root().context("snapshot entity")?;
    facts += snapshot;
    Ok((facts, snapshot_id, rows.len() as u64))
}

pub fn run(
    command: Command,
    pile_path: Option<&Path>,
    key: Option<&Path>,
    route: Option<CollectionHandle>,
) -> Result<()> {
    match command {
        Command::NativeExport {
            database,
            owner: schema,
            table,
            columns,
        } => {
            let mut output = BufWriter::new(std::io::stdout().lock());
            native::capture_columns(&database, &schema, &table, &columns, &mut output)?;
            output.flush()?;
            Ok(())
        }
        Command::NativeCatalog { database } => {
            println!("{}", native::catalog(&database)?);
            Ok(())
        }
        Command::Backup { command } => crate::lexware_backup::run(command),
        Command::Reader => {
            print!("{READER}");
            Ok(())
        }
        Command::Summary { snapshot } => {
            let snapshot_id =
                Id::from_hex(&snapshot).context("expected a full snapshot entity ID")?;
            let path = pile_path.context("supply the private ERP pile")?;
            let node_key = load_node_key(path, key)?;
            let mut pile = open_pile_strict_as(path, node_key.id().host())?;
            let result: Result<_> = (|| {
                let view = pile.snapshot()?;
                let collection = open_collection_as(
                    &view,
                    route.context("supply the ERP descriptor")?,
                    &node_key.id(),
                    false,
                )?;
                let facts: TribleSet = view.collection(collection)?.view()?;
                ensure!(
                    exists!(pattern!(&facts, [{ snapshot_id @ metadata::tag: KIND_SNAPSHOT }])),
                    "snapshot is absent from the selected collection"
                );
                let columns =
                    find!(c: Id, pattern!(&facts, [{ snapshot_id @ schema::column: ?c }])).count();
                let rows = find!(
                    r: Id,
                    pattern!(&facts, [{ snapshot_id @ schema::observed_row: ?r }])
                )
                .count();
                let cells = find!((r: Id, c: Id), pattern!(&facts, [
                    { snapshot_id @ schema::observed_row: ?r }, { ?r @ schema::row_values: _?values },
                    { _?values @ schema::cell: ?c }
                ]))
                .count();
                Ok(
                    serde_json::json!({"snapshot":snapshot, "columns":columns, "rows":rows, "cells":cells}),
                )
            })();
            let close = pile.close();
            let summary = result?;
            close?;
            println!("{summary}");
            Ok(())
        }
        Command::Catalog(driver) => {
            ensure!(
                reader(driver, "catalog", None).status()?.success(),
                "ODBC catalog failed"
            );
            Ok(())
        }
        Command::Describe {
            driver,
            owner: schema,
            table,
        } => {
            ensure!(
                reader(driver, "describe", Some((&schema, &table)))
                    .status()?
                    .success(),
                "ODBC catalog description failed"
            );
            Ok(())
        }
        Command::Import {
            source,
            driver,
            owner: schema,
            table,
            capture,
            database,
            columns: selected_columns,
            max_bytes,
        } => {
            let path = pile_path.context("supply the private ERP pile")?;
            let route = route.context("supply the exact private ERP descriptor")?;
            let node_key = load_node_key(path, key)?;
            let mut pile = open_pile_strict_as(path, node_key.id().host())?;
            let result: Result<(Id, u64, bool)> = (|| {
                let view = pile.snapshot()?;
                let collection = open_collection_as(&view, route, &node_key.id(), true)?;
                let (facts, snapshot, count) = if let Some(path) = capture {
                    read_table(
                        File::open(path).context("open private table capture")?,
                        &source,
                        max_bytes,
                    )?
                } else if let Some(database) = database {
                    let table = table.context("select the source table")?;
                    let (input, output) = std::io::pipe()?;
                    std::thread::scope(|scope| -> Result<_> {
                        let writer = scope.spawn(|| {
                            native::capture_columns(
                                &database,
                                schema.as_deref().unwrap_or(""),
                                &table,
                                &selected_columns,
                                BufWriter::new(output),
                            )
                        });
                        let capture = read_table(input, &source, max_bytes);
                        let written = writer
                            .join()
                            .map_err(|_| anyhow::anyhow!("source reader failed"))?;
                        let (result, count) = match (capture, written) {
                            (Ok(result), Ok(count)) => (result, count),
                            (Err(read), Err(write)) => return Err(write.context(read)),
                            (Err(error), _) | (_, Err(error)) => return Err(error),
                        };
                        ensure!(result.2 == count, "native reader row count mismatch");
                        Ok(result)
                    })?
                } else {
                    let table = table.context("select the source table")?;
                    let mut child = reader(
                        driver,
                        "capture",
                        Some((schema.as_deref().unwrap_or(""), &table)),
                    )
                    .stdout(Stdio::piped())
                    .spawn()
                    .context("launch ODBC reader")?;
                    let result = read_table(
                        child.stdout.take().context("reader stdout")?,
                        &source,
                        max_bytes,
                    );
                    if result.is_err() {
                        let _ = child.kill();
                    }
                    let status = child.wait()?;
                    let decoded = result?;
                    ensure!(status.success(), "ODBC reader failed; no facts published");
                    decoded
                };
                let existing: TribleSet = view.collection(collection)?.view()?;
                let changed = !facts.facts().difference(&existing).is_empty();
                drop(view);
                if changed {
                    commit_as(&mut pile, collection, &node_key, facts)?;
                }
                Ok((snapshot, count, changed))
            })();
            let close = pile.close();
            let (snapshot, count, changed) = result?;
            close?;
            println!(
                "{}",
                serde_json::json!({"snapshot":format!("{snapshot:X}"),"rows":count,
                                               "changed":changed})
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = r#"{"header":{"version":1,"dbms":"fixture","owner":"","table":"example","columns":[{"name":"v","sql_type":"VARCHAR","type_code":12}]}}"#;

    fn capture(rows: &[&str], count: usize) -> String {
        format!(
            "{HEADER}\n{}{}\n",
            rows.join("\n") + if rows.is_empty() { "" } else { "\n" },
            serde_json::json!({"end":count})
        )
    }

    #[test]
    fn equal_rows_retain_multiplicity_and_order_does_not_change_snapshot() {
        let null = r#"{"row":[["null",null]]}"#;
        let empty = r#"{"row":[["text",""]]}"#;
        let a = capture(&[null, null, empty], 3);
        let b = capture(&[empty, null, null], 3);
        let (fragment, id, count) = read_table(a.as_bytes(), "fixture", 4096).unwrap();
        let (other, second, _) = read_table(b.as_bytes(), "fixture", 4096).unwrap();
        assert_eq!(id, second);
        assert_eq!(fragment.facts(), other.facts());
        assert_eq!(count, 3);
        assert_eq!(
            find!(
                r: Id,
                pattern!(fragment.facts(), [{ id @ schema::observed_row: ?r }])
            )
            .count(),
            3
        );
        assert_ne!(
            id,
            read_table(capture(&[null, empty], 2).as_bytes(), "fixture", 4096)
                .unwrap()
                .1
        );
    }

    #[test]
    fn malformed_incomplete_and_oversize_captures_return_no_snapshot() {
        let row = r#"{"row":[["binary","not base64"]]}"#;
        assert!(read_table(capture(&[row], 1).as_bytes(), "fixture", 4096).is_err());
        assert!(read_table(capture(&[], 1).as_bytes(), "fixture", 4096).is_err());
        assert!(read_table(HEADER.as_bytes(), "fixture", 4096).is_err());
        assert!(read_table(capture(&[], 0).as_bytes(), "fixture", 30).is_err());
        assert!(read_table(capture(&[], 0).as_bytes(), "fixture", 4096).is_ok());
    }

    #[test]
    fn native_capture_imports_provenance_and_projection_flags() {
        const IMAGE: &[u8] = include_bytes!("native/fixtures/plaintext.db");
        let mut db = tempfile::NamedTempFile::new().unwrap();
        db.write_all(IMAGE).unwrap();

        let mut full_bytes = Vec::new();
        let full_written =
            native::capture_columns(db.path(), "id:101", "Bookings", &[], &mut full_bytes).unwrap();
        let (full_frag, full_id, full_rows) =
            read_table(full_bytes.as_slice(), "fixture-db", 65_536).unwrap();
        assert_eq!(full_written, 2);
        assert_eq!(full_rows, 2);
        assert!(exists!(pattern!(full_frag.facts(), [{
            full_id @
            schema::transaction_log_replayed: false,
            schema::projected_columns: false,
        }])));
        assert_eq!(
            find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(full_frag.facts(), [{ full_id @ schema::source_sha256: ?h }])
            )
            .count(),
            1
        );

        let mut proj_bytes = Vec::new();
        let cols = vec!["book_date".to_string(), "note".to_string()];
        let proj_written =
            native::capture_columns(db.path(), "id:101", "Bookings", &cols, &mut proj_bytes)
                .unwrap();
        let (proj_frag, proj_id, proj_rows) =
            read_table(proj_bytes.as_slice(), "fixture-db", 65_536).unwrap();
        assert_eq!(proj_written, 2);
        assert_eq!(proj_rows, 2);
        assert_ne!(full_id, proj_id);
        assert!(exists!(pattern!(proj_frag.facts(), [{
            proj_id @
            schema::transaction_log_replayed: false,
            schema::projected_columns: true,
        }])));
    }
}
