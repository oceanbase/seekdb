"""Compare the seeded signatures and libpq descriptors with a PG 19 instance."""

from pathlib import Path
import struct
import sys
import tempfile

import psycopg
from native_server import connect, server


def rows(result):
    assert result.status == psycopg.pq.ExecStatus.TUPLES_OK, result.error_message
    return [tuple(result.get_value(i, j) for j in range(result.nfields))
            for i in range(result.ntuples)]


def descriptors(result):
    return [(result.ftype(i), result.fmod(i)) for i in range(result.nfields)]


def compare_catalog(native, reference, table, fields):
    query = f"SELECT oid,{fields} FROM pg_catalog.{table}".encode()
    actual = rows(native.exec_(query))
    expected = rows(reference.exec_(query))
    by_oid = {oid: data for oid, *data in expected}
    # Composite row OIDs are local allocations. Compare their type data by name.
    composites = {data[0]: data for _, *data in expected
                  if table == "pg_type" and data[2] == b"c"}
    assert actual, table
    for oid, *data in actual:
        if table == "pg_type" and data[2] == b"c":
            wanted = composites[data[0]]
        else:
            wanted = by_oid[oid]
        assert data == wanted, (table, oid, data, wanted)
    print(table, len(actual), "rows matched")
    return actual


def operand(name, value):
    if name in ("date", "timestamp", "timestamptz"):
        return f"'2024-02-{value:02d}'::{name}"
    if name == "anynonarray":
        return f"{value}::int4"
    if name in ("anyarray", "anycompatiblearray"):
        return f"'{{{value}}}'::_int4"
    if name == "pg_lsn":
        return f"'0/{value:X}'::pg_lsn"
    if name == "bool":
        return "true" if value == 7 else "false"
    if name == "char":
        return f"'{value}'::\"char\""
    if name in ("text", "bpchar", "name", "varchar", "bytea", "xid", "xid8"):
        return f"'{value}'::{name}"
    # Use existing object OIDs so output also exercises symbol formatting.
    if name == "regclass":
        return "1259::regclass"
    if name == "regproc":
        return "65::regproc"
    if name == "regtype":
        return "23::regtype"
    return f"{value}::{name}"


def compare_expression(native, reference, expression):
    query = f"SELECT {expression}".encode()
    pg, db = reference.exec_(query), native.exec_(query)
    assert pg.status == db.status == psycopg.pq.ExecStatus.TUPLES_OK, (
        expression, pg.error_message, db.error_message)
    assert descriptors(db) == descriptors(pg), (expression, descriptors(db), descriptors(pg))
    assert rows(db) == rows(pg), (expression, rows(db), rows(pg))


def check_seed(native, reference):
    types = compare_catalog(native, reference, "pg_type",
                            "typname,typlen,typtype,typcategory,typispreferred,typcollation")
    names = {oid: name.decode() for oid, name, *_ in types}
    labels = b"SELECT oid,oid::regtype FROM pg_catalog.pg_type WHERE typtype IN ('b','p')"
    expected = dict(rows(reference.exec_(labels)))
    for oid, label in rows(native.exec_(labels)):
        assert label == expected[oid], (oid, label, expected[oid])
    compare_catalog(native, reference, "pg_proc",
                    "proname,proargtypes,provariadic,prorettype,pronargs,proisstrict,provolatile,oid::regproc")
    operators = compare_catalog(native, reference, "pg_operator",
                                "oprname,oprleft,oprright,oprresult,oprcode")
    casts = compare_catalog(native, reference, "pg_cast",
                            "castsource,casttarget,castfunc,castcontext,castmethod")
    for _, symbol, left, right, *_ in operators:
        lhs = "" if left == b"0" else operand(names[left], 7)
        rhs = operand(names[right], 2)
        compare_expression(native, reference, f"{lhs} {symbol.decode()} {rhs}")
    for _, source, target, *_ in casts:
        value = operand(names[source], 65 if names[source] == "int4" else 2)
        if names[target] == "regclass" and names[source] in ("text", "varchar"):
            value = f"'pg_class'::{names[source]}"
        dest = '"char"' if names[target] == "char" else names[target]
        compare_expression(native, reference, f"{value}::{dest}")
    print(len(operators), "operator and", len(casts), "cast results and descriptors matched")


def prepared(connection, expression, hints):
    result = connection.prepare(b"", f"SELECT {expression}".encode(), hints)
    if result.error_message:
        return "parse", result.error_field(psycopg.pq.DiagnosticField.SQLSTATE)
    description = connection.describe_prepared(b"")
    assert not description.error_message, description.error_message
    params = [description.param_type(i) for i in range(description.nparams)]
    values = [{16: b"t", 17: b"abc"}.get(oid, b"3") for oid in params]
    result = connection.exec_prepared(b"", values)
    output = (result.error_field(psycopg.pq.DiagnosticField.SQLSTATE)
              if result.error_message else rows(result))
    return params, descriptors(description), output


def check_system_ids(native, reference):
    query = b"SELECT $1::tid, $2::xid, $3::cid, $4::regclass, $5::money, $6::point"
    for conn in (native, reference):
        result = conn.prepare(b"", query, [27, 28, 29, 2205, 790, 600])
        assert not result.error_message, result.error_message
    text = [b"(4294967294,42)", b"4000000001", b"123", b"pg_catalog.pg_class", b"-$1,234.56", b"(-1.5,2e-13)"]
    binary = [struct.pack("!IH", 4294967294, 42), struct.pack("!I", 4000000001),
              struct.pack("!I", 123), struct.pack("!I", 1259), struct.pack("!q", -123456), struct.pack("!dd", -1.5, 2e-13)]
    for input_format, values in enumerate((text, binary)):
        for output_format in (0, 1):
            def execute(conn):
                result = conn.exec_prepared(b"", values, [input_format] * len(values), output_format)
                assert not result.error_message, result.error_message
                return descriptors(result), rows(result)
            expected = execute(reference)
            assert execute(native) == expected, (input_format, output_format, expected)
    print("tid, xid, cid, regclass, money and point text and binary round trips matched")


def check_array_parameters(native, reference):
    # SQL alone cannot select Bind's input and result formats. Use the PG
    # encoder for binary inputs so the comparison also covers lower bounds.
    cases = [
        (2210, b'[-2:1]={pg_catalog.pg_class,NULL,0,pg_type}'),
        (2210, b'{}'),
        (2210, None),
        (1028, b'{0,4000000000,NULL}'),
        (1005, b'{-32768,NULL,32767}'),
        (1007, b'[0:1]={1,2}'),
        (1021, b'{1.5,NULL,-1.25}'),
        (1022, b'{2.25,-7}'),
        (1009, b'{"NULL","a,b",NULL,""}'),
        (1003, b'{one,two}'),
        (1002, b'{a,b}'),
    ]
    for oid, text in cases:
        for conn in (reference, native):
            parsed = conn.prepare(b"", b"SELECT $1", [oid])
            assert not parsed.error_message, (oid, parsed.error_message)
        binary = rows(reference.exec_prepared(b"", [text], [0], 1))[0][0]
        for src, value in enumerate((text, binary)):
            for dest in (0, 1):
                pg = reference.exec_prepared(b"", [value], [src], dest)
                db = native.exec_prepared(b"", [value], [src], dest)
                assert descriptors(db) == descriptors(pg) == [(oid, -1)], (oid, db.error_message)
                assert rows(db) == rows(pg), (oid, src, dest, rows(db), rows(pg))
    print(len(cases) * 4, "array parameter formats matched")


def check_parameters(native, reference):
    count = 0
    for expression in (
        "$1::int4", "abs($1)", "$1 + 1", "$1 > 2", "$1::varchar(3)", "pg_typeof($1)",
        "pg_typeof($1::int8)", "coalesce($1,1)", "$1::numeric(4,2)", "$1 + 2.3",
        "length($1)", "$1::text", "$1::int4 + $1", "$1 + $2", "$1, $1::int4",
        "current_setting($1,true)", "upper(current_setting($1,true))", "set_config('application_name',$1,false)",
        "$1::int4, $1::int8", "$1::int4, $1", "$1, $1::int2", "$1::text = $1", "$1 = $1",
    ):
        for hints in ([], [21], [23], [20], [25], [701], [1043], [16]):
            expected = prepared(reference, expression, hints)
            actual = prepared(native, expression, hints)
            assert expected == actual, (expression, hints, expected, actual)
            count += 1
    print(count, "prepared parameter cases matched")


if __name__ == "__main__":
    binary, dsn = sys.argv[1:]
    with tempfile.TemporaryDirectory() as tmp, psycopg.connect(dsn, autocommit=True) as pg:
        assert pg.info.server_version // 10000 == 19, pg.info.server_version
        with server(Path(binary).resolve(), Path(tmp) / "db", "", Path(tmp) / "log") as port:
            with connect(port, "") as db:
                check_array_parameters(db.pgconn, pg.pgconn)
                check_seed(db.pgconn, pg.pgconn)
                check_parameters(db.pgconn, pg.pgconn)
                check_system_ids(db.pgconn, pg.pgconn)
