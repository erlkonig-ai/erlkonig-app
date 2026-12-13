"""Read a restored database using its installed ODBC driver and SELECT access."""
import argparse
import base64
import datetime
import decimal
import json
import os
import sys
import uuid


def emit(value):
    # ASCII framing also works with a redirected Windows console.
    print(json.dumps(value, ensure_ascii=True, allow_nan=False, separators=(",", ":")))


def cell(value):
    if value is None:
        return ["null", None]
    if isinstance(value, bytes):
        return ["binary", base64.b64encode(value).decode("ascii")]
    if isinstance(value, bool):
        return ["boolean", str(value).lower()]
    if isinstance(value, int):
        return ["integer", str(value)]
    if isinstance(value, decimal.Decimal):
        return ["decimal", str(value)]
    if isinstance(value, float):
        return ["float", value.hex()]
    if isinstance(value, str):
        return ["text", value]
    if isinstance(value, (datetime.datetime, datetime.date, datetime.time)):
        return [type(value).__name__, value.isoformat()]
    if isinstance(value, uuid.UUID):
        return ["uuid", str(value)]
    raise ValueError("unsupported ODBC value type")


def quote(name):
    return '"' + name.replace('"', '""') + '"'


def read(connection, args):
    import pyodbc

    cursor = connection.cursor()
    tables = sorted({(row.table_schem or "", row.table_name)
                     for row in cursor.tables(tableType="TABLE")
                     if row.table_type.strip().upper() == "TABLE"})
    backend = str(connection.getinfo(pyodbc.SQL_DBMS_NAME))
    if args.operation == "catalog":
        for owner, name in tables:
            emit({"owner": owner, "table": name, "dbms": backend})
        return
    target = (args.owner, args.table)
    if target not in tables:
        raise ValueError("selected table is absent from the visible catalog")
    owner_arg = args.owner or None
    columns = sorted((row for row in cursor.columns(table=args.table, schema=owner_arg)
                      if (row.table_schem or "", row.table_name) == target),
                     key=lambda row: row.ordinal_position)
    keys = sorted((row for row in cursor.primaryKeys(args.table, schema=owner_arg)
                   if (row.table_schem or "", row.table_name) == target),
                  key=lambda row: row.key_seq)
    names = [row.column_name for row in columns]
    if not names or len(set(names)) != len(names):
        raise ValueError("catalog does not identify a unique set of columns")
    key_names = [row.column_name for row in keys]
    description = [{"name": row.column_name, "sql_type": row.type_name,
                    "type_code": row.data_type, "size": row.column_size,
                    "scale": row.decimal_digits, "nullable": row.nullable,
                    "key_position": key_names.index(row.column_name) + 1
                    if row.column_name in key_names else None}
                   for row in columns]
    if args.operation == "describe":
        emit({"owner": args.owner, "table": args.table, "columns": description, "dbms": backend})
        return
    for spec in description:
        # pyodbc returns Python datetime/time objects. Reject precision which
        # those objects or the ODBC TIME_STRUCT cannot carry.
        scale = spec["scale"] or 0
        if (spec["type_code"] in (10, 92) and scale > 0) or (
                spec["type_code"] in (11, 93) and scale > 6):
            raise ValueError("unsupported temporal precision")
    qualified = ".".join(quote(part) for part in target if part)
    cursor.execute("SELECT " + ", ".join(quote(name) for name in names) + " FROM " + qualified)
    if [column[0] for column in cursor.description] != names:
        raise ValueError("query result disagrees with catalog")
    emit({"header": {"version": 1, "dbms": backend, "owner": args.owner,
                     "table": args.table, "columns": description}})
    count = 0
    for row in cursor:
        if cursor.messages:
            raise ValueError("driver reported a warning while reading")
        emit({"row": [cell(value) for value in row]})
        count += 1
    if cursor.messages:
        raise ValueError("driver reported a warning while reading")
    emit({"end": count})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=("catalog", "describe", "capture"))
    parser.add_argument("--owner", default="")
    parser.add_argument("--table")
    args = parser.parse_args()
    if args.operation != "catalog" and not args.table:
        parser.error("--table is required")
    try:
        import pyodbc
    except ImportError:
        sys.exit("Install pyodbc and a compatible ODBC driver on the reader host.")
    spec = os.environ.get("LEXWARE_ODBC_CONNECTION")
    if not spec:
        sys.exit("Set LEXWARE_ODBC_CONNECTION in the reader environment.")
    try:
        connection = pyodbc.connect(spec, readonly=True, autocommit=False, timeout=15)
        try:
            read(connection, args)
        finally:
            connection.close()
    except pyodbc.Error as exc:
        # Vendor error text can carry values, usernames and connection details.
        state = str(exc.args[0]) if exc.args else ""
        state = state if len(state) == 5 and state.isalnum() else "unknown"
        sys.exit("ODBC read failed (SQLSTATE " + state + ").")
    except (ValueError, TypeError, OverflowError) as exc:
        sys.exit("Cannot encode this source using the supported catalog and value types (" +
                 type(exc).__name__ + ").")


if __name__ == "__main__":
    main()
