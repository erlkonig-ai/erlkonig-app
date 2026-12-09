//! Read-only SQL Anywhere catalog and row reader for plaintext 3.201.12 files.

pub mod calendar;

mod catalog;
mod database;
mod decimal;
mod error;
mod format_version;
mod from_value;
mod identity;
mod open_options;
mod page_size;
mod record;
mod row_address;
mod row_id;
mod row_key;
mod schema;
mod source;
mod store;
mod table;
mod value;
mod verification;
mod wide_product;

pub use chrono;

pub use database::Database;
pub use decimal::{Decimal, ParseDecimalError};
pub use error::{
    CatalogProblem, CompressionProblem, Error, FormatProblem, LongValueProblem, PageListProblem,
    PageProblem, Result, RowProblem, ValueProblem,
};
pub use format_version::FormatVersion;
pub use from_value::FromValue;
pub use identity::Identity;
pub use open_options::OpenOptions;
pub use record::{ColumnIndex, Columns, OwnedRowAddresses, OwnedRows, Row, RowAddresses, Rows};
pub use row_address::RowAddress;
pub use row_id::RowId;
pub use row_key::RowKey;
pub use schema::{
    Column, DataType, ForeignKey, Index, IndexColumn, IndexKind, IndexOrder, LengthUnit,
    TableDefinition, TableKind,
};
pub use source::Source;
pub use store::{Page, PageKind, PageState, PageStore, Record, Superblock, TextEncoding};
pub use table::Table;
pub use value::{Undecoded, Value};
pub use verification::{Verification, VerificationProblem};
