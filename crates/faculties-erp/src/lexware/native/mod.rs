//! Catalog and typed captures from SQL Anywhere plaintext database files.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use sa_plaintext::chrono::Timelike;
use sa_plaintext::{Column, Columns, DataType, Database, TableDefinition, TableKind, Value};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
};

const MAX_DATABASE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn open(path: &Path) -> Result<(Database, String)> {
    let mut input = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let before = input.metadata()?;
    ensure!(
        before.is_file(),
        "native reader requires a regular offline database file"
    );
    ensure!(
        before.len() <= MAX_DATABASE_BYTES,
        "database exceeds the native reader's 2 GiB input limit"
    );
    let length = usize::try_from(before.len())?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .context("reserving space for the offline database")?;
    bytes.resize(length, 0);
    input
        .read_exact(&mut bytes)
        .context("reading complete offline database")?;
    let after = input.metadata()?;
    ensure!(
        input.read(&mut [0u8; 1])? == 0
            && after.len() == before.len()
            && after.modified()? == before.modified()?,
        "database changed during read; use an offline copy"
    );
    let digest = format!("{:x}", Sha256::digest(&bytes));
    Ok((Database::from_bytes(bytes)?, digest))
}

fn column_specs(table: &TableDefinition, positions: &[usize]) -> Result<Vec<Json>> {
    let key = table
        .primary_key()
        .filter(|key| key.iter().all(|index| positions.contains(index)));
    let mut specs = Vec::with_capacity(positions.len());
    for &index in positions {
        let column = &table.columns()[index];
        let key_position = key
            .and_then(|key| key.iter().position(|&i| i == index))
            .map(|i| i + 1);
        specs.push(json!({
            "name": column.name(), "sql_type": column.sql_type(), "type_code": odbc_type(column)?,
            "size": column.width(), "scale": column.scale(), "nullable": i32::from(column.is_nullable()),
            "key_position": key_position
        }));
    }
    Ok(specs)
}

fn odbc_type(column: &Column) -> Result<i32> {
    use DataType::*;
    Ok(match column.data_type() {
        SmallInt | UnsignedSmallInt => 5,
        Integer | UnsignedInt => 4,
        BigInt | UnsignedBigInt => -5,
        TinyInt => -6,
        Bit => -7,
        Numeric => 2,
        Decimal => 3,
        Float => 7,
        Double => 8,
        Date => 91,
        Time => 92,
        Timestamp => 93,
        Char => 1,
        VarChar => 12,
        LongVarChar => -1,
        Binary => -2,
        VarBinary => -3,
        LongBinary | LongVarBit => -4,
        _ => bail!(
            "unsupported domain {} on column {}",
            column.domain(),
            column.name()
        ),
    })
}

pub fn catalog(database: &Path) -> Result<Json> {
    let (db, digest) = open(database)?;
    let mut tables = Vec::new();
    for t in db
        .catalog()
        .iter()
        .filter(|t| !t.is_system() && t.kind() == TableKind::Base)
    {
        let schema: Vec<_> = t
            .columns()
            .iter()
            .map(|c| json!({"name":c.name(), "sql_type":c.sql_type(), "nullable":c.is_nullable()}))
            .collect();
        tables.push(json!({"owner":t.owner(), "owner_id":t.owner_id(), "table":t.name(), "table_id":t.id(),
                          "catalog_rows":t.row_count(), "columns":schema.len(), "schema":schema, "plaintext":t.is_plaintext()}));
    }
    let diagnostics: Vec<_> = db
        .catalog_problems()
        .iter()
        .map(ToString::to_string)
        .collect();
    Ok(
        json!({"dbms":"SQL Anywhere", "format":"3.201.12", "source_sha256":digest,
              "transaction_log_replayed":false, "catalog_objects":db.catalog().len(),
              "page_size":db.store().page_size(), "tables":tables, "catalog_diagnostics":diagnostics}),
    )
}

// Match Python float.hex(), including signed zero and subnormal numbers.
fn hex_float(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value.is_infinite() {
        return format!("{sign}inf");
    }
    if value == 0.0 {
        return format!("{sign}0x0.0p+0");
    }
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (integer, power) = if exponent == 0 {
        (0, -1022)
    } else {
        (1, exponent - 1023)
    };
    format!("{sign}0x{integer}.{fraction:013x}p{power:+}")
}

fn cell(value: &Value) -> Result<Json> {
    let (kind, text) = match value {
        Value::Null => return Ok(json!(["null", null])),
        Value::Boolean(v) => ("boolean", v.to_string()),
        Value::Integer(v) => ("integer", v.to_string()),
        Value::Decimal(v) => ("decimal", v.to_string()),
        Value::Float(v) => ("float", hex_float(f64::from(*v))),
        Value::Double(v) => ("float", hex_float(*v)),
        Value::Text(v) => return Ok(json!(["text", v])),
        Value::Bytes(v) => ("binary", STANDARD.encode(v)),
        Value::Date(v) => ("date", v.to_string()),
        Value::Time(v) => (
            "time",
            v.format(if v.nanosecond() == 0 {
                "%H:%M:%S"
            } else if v.nanosecond() % 1000 == 0 {
                "%H:%M:%S%.6f"
            } else {
                "%H:%M:%S%.9f"
            })
            .to_string(),
        ),
        Value::Timestamp(v) => (
            "datetime",
            v.format(if v.nanosecond() == 0 {
                "%Y-%m-%dT%H:%M:%S"
            } else if v.nanosecond() % 1000 == 0 {
                "%Y-%m-%dT%H:%M:%S%.6f"
            } else {
                "%Y-%m-%dT%H:%M:%S%.9f"
            })
            .to_string(),
        ),
        Value::Undecoded(v) => bail!("unsupported value in domain {}", v.domain()),
        _ => bail!("unsupported SQL Anywhere value"),
    };
    Ok(json!([kind, text]))
}
fn record(output: &mut impl Write, value: &Json) -> Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
fn capture(database: &Path, owner: &str, table: &str, output: impl Write) -> Result<u64> {
    capture_columns(database, owner, table, &[], output)
}

pub fn capture_columns(
    database: &Path,
    owner: &str,
    table: &str,
    names: &[String],
    mut output: impl Write,
) -> Result<u64> {
    let (db, digest) = open(database)?;
    ensure!(
        db.catalog_problems().is_empty(),
        "incomplete SQL Anywhere catalog; inspect native-catalog diagnostics"
    );
    let mut matching = db
        .tables()
        .filter(|t| t.definition().owner() == owner && t.name() == table);
    let selected = matching
        .next()
        .context("table and owner absent from the native catalog")?;
    ensure!(matching.next().is_none(), "ambiguous table and owner");
    let definition = selected.definition();
    ensure!(
        !definition.is_system() && definition.kind() == TableKind::Base,
        "select an application base table"
    );
    ensure!(
        definition.is_plaintext(),
        "selected table requires an authorized engine export"
    );
    ensure!(!definition.columns().is_empty(), "missing table columns");
    let mut requested: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
    ensure!(requested.len() == names.len(), "duplicate column selection");
    let positions: Vec<_> = definition
        .columns()
        .iter()
        .enumerate()
        .filter_map(|(i, column)| {
            (names.is_empty() || requested.remove(column.name())).then_some(i)
        })
        .collect();
    ensure!(
        requested.is_empty(),
        "selected column absent from the table; use exact catalog spelling"
    );
    let scan_columns = Columns::at(definition, &positions)?;
    record(
        &mut output,
        &json!({"header":{"version":1,"dbms":"SQL Anywhere","owner":owner,"table":table,
           "columns":column_specs(definition, &positions)?,"source_sha256":digest,"transaction_log_replayed":false,
           "projection":!names.is_empty()}}),
    )?;
    let mut count = 0u64;
    for row in selected.scan(&scan_columns) {
        let cells = row?.values().iter().map(cell).collect::<Result<Vec<_>>>()?;
        record(&mut output, &json!({"row":cells}))?;
        count += 1;
    }
    ensure!(
        count == definition.row_count(),
        "read {count} rows; catalog declares {}",
        definition.row_count()
    );
    record(&mut output, &json!({"end":count}))?;
    Ok(count)
}

#[cfg(test)]
mod tests;
