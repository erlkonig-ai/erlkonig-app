# SQL Anywhere plaintext reader

The typed catalog, page-list, row and scalar decoders derive from the MIT-licensed [sa17 202611.24.0](https://crates.io/crates/sa17/202611.24.0), copyright 2026 2xf.org. The published crate has SHA-256 `2e60212414d4f25ff4f5412a4563d4ed714b11c741b78a608d09fa5c20c8b76a`. Its license accompanies the source.

The ERP fork reads plaintext 4 KiB pages with format triple 3.201.12. It validates each accessed page's CRC against the original bytes. The local adapter in `src/store/page_store.rs` assembles a row page's payload from the two header regions displaced by its metadata trailer. The catalog root on page 10 carries the page-list length in the trailer. The reader traverses the catalog's page lists and occupied slots, and follows referenced extension records. It skips records marked dead and ignores stale pages outside the table's list. The system catalog checks its bootstrap table and column definitions against their stored definitions.

The fork omits the upstream cipher and key selection, account-catalog reader, related APIs and tests for those paths. The table catalog supplies numeric owner identifiers and the table encryption flag. Native captures accept plaintext application base tables. The API reports owner identifiers as `id:<number>`. A damaged catalog, unsupported type or value, checksum failure, and row-count mismatch prevent the ERP capture from publishing a completed snapshot.

The capture describes one database file, identified by SHA-256. It does not replay a separate SQL Anywhere transaction log or attest a clean shutdown. For the authoritative transaction state, use a properly recovered copy with the authorized SQL Anywhere server or application. Diagnostic catalog counts are distinct from a successful table scan.

Use a frozen, offline copy. The native adapter loads at most 2 GiB into a single byte buffer that backs both the SHA-256 digest and the parser. It checks size before allocation and rejects changes in file length or modification time observed during acquisition. Table capture streams each selected row to the caller. A named-column projection preserves catalog column order and records a primary key only when every key column is present.

The synthetic multi-page test image and its stdlib-only generator are in the adjacent `fixtures` directory. They contain invented rows for positive and negative decimals, dates, NULL, non-ASCII text and binary data, a stale page, a deleted slot, and a table marked encrypted.
