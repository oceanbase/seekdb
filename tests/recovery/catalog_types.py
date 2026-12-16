"""Compare the seeded signatures and libpq descriptors with a PG 19 instance."""

from pathlib import Path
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
    if name == "bool":
        return "true" if value == 7 else "false"
    if name == "char":
        return f"'{value}'::\"char\""
    if name in ("text", "bpchar", "name", "varchar", "bytea"):
        return f"'{value}'::{name}"
    # Use existing object OIDs so output also exercises symbol formatting.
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
                    "proname,proargtypes,prorettype,pronargs,oid::regproc,prokind")
    compare_catalog(native, reference, "pg_am", "amname,amtype")
    compare_catalog(native, reference, "pg_opfamily", "opfmethod,opfname,opfnamespace,opfowner")
    compare_catalog(native, reference, "pg_opclass",
                    "opcmethod,opcname,opcnamespace,opcowner,opcfamily,opcintype,opcdefault")
    compare_catalog(native, reference, "pg_amop",
                    "amopfamily,amoplefttype,amoprighttype,amopstrategy,amoppurpose,"
                    "amopopr,amopmethod,amopsortfamily")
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


def check_parameters(native, reference):
    count = 0
    for expression in (
        "$1::int4", "abs($1)", "$1 + 1", "$1 > 2", "$1::varchar(3)", "pg_typeof($1)",
        "pg_typeof($1::int8)", "coalesce($1,1)", "$1::numeric(4,2)", "$1 + 2.3",
        "length($1)", "$1::text", "$1::int4 + $1", "$1 + $2", "$1, $1::int4",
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
                check_seed(db.pgconn, pg.pgconn)
                check_parameters(db.pgconn, pg.pgconn)
