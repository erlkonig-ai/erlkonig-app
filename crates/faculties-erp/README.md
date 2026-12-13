# Erlkönig ERP

This crate provides the ERP command and the bookkeeping adapter for Erlkönig. The command uses an explicit ERP collection descriptor for ordinary reads and writes. Bookkeeping operations that import originals also require the selected Files collection.

## Revolver

Print the ordered PostgreSQL COPY query for one table:

```sh
erlkonig erp source revolver import --show-sql --table l_261
```

For an existing workspace, supply its ERP descriptor. To try the importer in a disposable pile, run the following in an empty directory. Save the descriptor printed by the first command as `TRIBLESPACE_COLLECTION_ERP`.

```sh
export PILE="$PWD/demo.pile"
erlkonig erp source revolver init
```

The following example creates a synthetic five-column PostgreSQL COPY capture and imports it twice. The second run reports zero changed records.

```sh
mkdir -p sample
printf '1\tExample Operator\tEO\tExample\tOperator\n' > sample/userlist.copy
erlkonig erp source revolver import --table userlist --from-dir sample --as-of '2030-01-02 09:00:00'
erlkonig erp source revolver import --table userlist --from-dir sample --as-of '2030-01-02 09:00:00'
erlkonig erp source revolver census
```

For database reads, the importer starts `psql` locally or on the host supplied with `--ssh`. Use `--database` to select the database. `--mandant` selects one tenant for tables with tenant ownership. The user directory is shared. Offline replay reads the same ordered fields from `<table>.copy`. Apply tenant and deletion filters when producing the capture. `--dry-run` decodes and validates rows before publication.

Installations can bind five optional logical fields with repeated `--field FIELD=COLUMN` arguments.

| Field | Meaning |
| --- | --- |
| `levy_amount` | Purchase-line levy amount |
| `levy_amount_c` | Source currency selector for the levy. Bind together with `levy_amount`. |
| `levy_rate` | Purchase-line levy rate |
| `task_contact` | Task contact reference |
| `task_step` | Task step reference |

For example, `--field levy_amount=f_example_fee --field levy_amount_c=f_example_fee_c` selects both fields from that installation. Unbound fields occupy their original COPY positions as SQL NULL. When the selected tenant and table already have a current value for an optional field, live import asks for its mapping before writing. A mapped column can still report an actual SQL NULL. Offline captures retain any values already present in those positions. Use `--currency-code CODE=ISO` to supply currency selector mappings when needed.

## Lexware desktop backups and SQL Anywhere

Run these commands in private scratch. Use the same explicit ERP pile, signer and
collection descriptor as other ERP imports. Inventory, catalog and describe
operate without opening a pile.

```sh
erp source lexware backup inventory backup.zip
erp source lexware backup database backup.zip 'Example/lxcompany.db' --scratch ./private
erp source lexware native-catalog ./private-copy/lxcompany.db
erp source lexware import --database ./private-copy/lxcompany.db \
  --source example-company --owner EXAMPLE --table ExampleTable
erp source lexware summary SNAPSHOT_ID
```

Select the exact database member reported by inventory and the newly created
scratch directory reported by extraction. The database operation also extracts
its matching transaction log when present. The native reader supports plaintext
SQL Anywhere 3.201.12 database files. It observes the supplied database image
without replaying its transaction log. The snapshot records the SHA-256 of that
image and whether log replay occurred. Use a vendor-restored copy and ODBC for
a recovered database or a layout the native reader cannot decode.

On a host with Python 3, pyodbc and the compatible SQL Anywhere ODBC driver,
configure a private SELECT-only connection in `LEXWARE_ODBC_CONNECTION`. Use a
restored, stable copy for a reproducible snapshot. Discover the visible owner,
table, column types and primary key before selecting a table.

```sh
erp source lexware catalog
erp source lexware describe --owner EXAMPLE --table ExampleTable
erp source lexware import --source example-company --owner EXAMPLE --table ExampleTable
```

When the database driver and the ERP run on different hosts, `erp source lexware
reader` prints the same Python reader embedded in the command. Run it on the
database host with `capture --owner EXAMPLE --table ExampleTable` and redirect
stdout to a private file. Import it with `erp source lexware import --source
example-company --capture capture.jsonl`. A successful reader exit and the
trailing count record establish completion of the capture. The default wire
limit per selected table is 128 MiB. Set `--max-bytes` explicitly when the host
has room for a larger atomic import.

Each snapshot contains the SQL column descriptions, key positions, row
occurrences and individual cell values. Exact decimal strings, full binary
payloads, and SQL NULL are distinguishable from floating point, empty bytes and
empty text. Equal rows retain their multiplicity. Row fetch order does not
change the snapshot. An unsupported value, inconsistent row width or incomplete
capture fails before publication. Source rows retain their original meaning
for subsequent payroll or bookkeeping mapping. The importer does not infer a
currency, wage category, project allocation or eligible amount from a column name.

## Bookkeeping and finance

`erlkonig erp bookkeeping --help` lists account, Amex CSV, invoice, review, classification and matching operations. German Amex activity exports use the 11-column format or its extended 13-column cardholder variant. A CSV import preserves the original bytes under the Files route and records the explicitly selected reporting month. The account or cardholder mapping is supplied by the operator.

`erlkonig erp finance --help` lists operations for recording attributed observations, listing them and reconciling cash movements. The library also exposes the DATEV EXTF Buchungsstapel decoder.

The package is available under the MIT or Apache-2.0 license.
