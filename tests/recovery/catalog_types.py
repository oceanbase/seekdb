"""Compare the seeded signatures and libpq descriptors with a PG 19 instance."""

import argparse
from pathlib import Path
import struct
import tempfile

import psycopg
from native_server import connect, server


def rows(result):
    assert result.status == psycopg.pq.ExecStatus.TUPLES_OK, result.error_message
    return [tuple(result.get_value(i, j) for j in range(result.nfields))
            for i in range(result.ntuples)]


def descriptors(result):
    return [(result.ftype(i), result.fmod(i)) for i in range(result.nfields)]


def compare_catalog(native, reference, table, fields, key="oid", local_rows=()):
    query = f"SELECT {key},{fields} FROM pg_catalog.{table}".encode()
    actual = rows(native.exec_(query))
    expected = rows(reference.exec_(query))
    by_oid = {oid: data for oid, *data in expected}
    for oid, *data in local_rows:
        assert oid not in by_oid, (table, oid, "conflicts with PostgreSQL")
        assert (oid, *data) in actual, (table, oid, "missing local signature", data)
        by_oid[oid] = data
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
    if name == "tid":
        return f"'(0,{value})'::tid"
    if name == "uuid":
        return f"'00000000-0000-0000-0000-{value:012x}'::uuid"
    if name in ("json", "jsonb"):
        return f"""'{{"2":{value}}}'::{name}"""
    if name == "_text":
        return f"'{{{value}}}'::text[]"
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


def check_aggregate_catalog(native, reference, procedures, types):
    # pg_aggregate has no oid column. Its key is a regproc, and text
    # rendering of overloaded function names does not identify a signature.
    query = b"SELECT * FROM pg_catalog.pg_aggregate LIMIT 0"
    pg, db = reference.exec_(query), native.exec_(query)
    assert rows(pg) == rows(db) == []
    assert pg.nfields == db.nfields == 22, (pg.nfields, db.nfields)
    fields = [pg.fname(i) for i in range(pg.nfields)]
    assert fields == [db.fname(i) for i in range(db.nfields)]
    assert descriptors(db) == descriptors(pg), (descriptors(db), descriptors(pg))
    functions = [i for i in range(pg.nfields) if pg.ftype(i) == 24]  # regproc
    columns = [name.decode() + ("::oid" if i in functions else "")
               for i, name in enumerate(fields)]
    aggregates = compare_catalog(native, reference, "pg_aggregate", ",".join(columns[1:]),
                                 key=columns[0])
    kinds = {oid: kind for oid, *_, kind in procedures}
    keys = {row[0] for row in aggregates}
    assert len(keys) == len(aggregates), keys
    assert {b"2107", b"2108", b"2109", b"2110", b"2111", b"2114", b"2147", b"2803"} <= keys, keys
    aggregate_procedures = {oid for oid, kind in kinds.items() if kind == b"a"}
    assert keys == aggregate_procedures, (keys, aggregate_procedures)
    referenced = set(keys)
    for row in aggregates:
        for i in functions[1:]:
            if row[i] != b"0":
                assert kinds.get(row[i]) == b"f", (row[0], fields[i], row[i])
                referenced.add(row[i])
        for field in (b"aggtranstype", b"aggmtranstype"):
            oid = row[fields.index(field)]
            if oid != b"0":
                assert oid in types, (row[0], field, oid)
    for oid, _, arguments, result, *_ in procedures:
        if oid in referenced:
            for type_oid in [*arguments.split(), result]:
                assert type_oid in types, (oid, type_oid)


def check_aggregate_results(native, reference):
    def command(connection, sql):
        result = connection.exec_(sql.encode())
        assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, (sql, result.error_message)

    columns = "count(*),count(s+1),sum(s),sum(i),sum(b)"
    source = " FROM aggregate_inputs"
    for connection in (native, reference):
        assert connection.transaction_status == psycopg.pq.TransactionStatus.IDLE
    try:
        for connection, table in ((native, "TABLE"), (reference, "TEMP TABLE")):
            command(connection, "BEGIN")
            command(connection, f"CREATE {table} aggregate_inputs "
                    "(bucket integer, s smallint, i integer, b bigint)")
        compare_expression(native, reference, columns + source)
        # Widen int2/int4 sums to int8 and int8 sums beyond int8 to numeric.
        # The all-NULL group distinguishes COUNT(*) from COUNT(expression).
        for connection in (native, reference):
            command(connection, "INSERT INTO aggregate_inputs VALUES "
                    "(1,32767,2147483647,9223372036854775807),(1,1,1,1),"
                    "(1,NULL,NULL,NULL),(2,NULL,NULL,NULL)")
        compare_expression(native, reference, columns + source)
        compare_expression(native, reference, 'pg_catalog.count(*),pg_catalog.sum(i),"sum"(s)' + source)
        compare_expression(native, reference, "pg_catalog.row_number() OVER (ORDER BY bucket)" + source)
        compare_expression(native, reference, "bucket," + columns + source +
                           " GROUP BY bucket ORDER BY bucket")
    finally:
        for connection in (native, reference):
            command(connection, "ROLLBACK")
    print("empty, mixed and grouped aggregate results and descriptors matched")


def check_function_calls(native, reference):
    for expression in (
            "+NULL, 1 + NULL, NULL * 1, 1.0 / NULL",
            "'text[]'::regtype, 'time with time zone'::regtype, 'timestamp without time zone'::regtype",
            "lower(substr('ABCDE', 2, 3)), substr('ABC', 2), int4pl(1, 1)",
            "lower(NULL::text), concat('a', NULL, 'b'), 'a' || NULL::text",
            "pg_typeof(NULL::int4), pg_typeof('x'::text), pg_typeof(sqrt(9))",
            "current_schema()", "row_number(*) OVER ()",
            "sqrt(9), pg_catalog.sqrt('9'), sqrt(0.25::numeric), sqrt(0::numeric)",
            "concat('a', NULL, 2, true)", "pg_catalog.concat(NULL, NULL)",
            "INT4(2::bigint), INT8(2), INT2(2), FLOAT4(1), Float8(1)",
            "pg_catalog.substr('abc', 0, 2)", "SUBSTR('abc', 2, 1)", "substr('abc', 2)",
            "substring('abc' FROM 0 FOR 2)", "substring('abc' FROM 2)",
            "substring('abc' FOR 1 FROM 2)", "substring('abc' FOR '2')",
            "substring('界abc', 2)", "pg_catalog.upper('abc')", "abs(ALL -2)"):
        compare_expression(native, reference, expression)
    for expression in (
            "int4pl(1::int8, 2)", "pg_typeof(1 / 0)", "int4pl(NULL::int4, 1 / 0)",
            'current_schema(*)', 'count()', 'sum(*)', 'count(ALL *)', 'row_number()', 'abs(1) OVER ()',
            'abs(DISTINCT 1)', 'sum(sum(1))', 'sum(row_number() OVER ())',
            "sqrt(-1::float8)", "sqrt(-1::numeric)", "sqrt('1'::text)",
            "substr('abc' FROM 2)", "substr('abc' FROM 2 FOR 1)", "substr('abc', 2) OVER ()",
            "substring('abc', 2) OVER ()", "substring(ALL 'abc', 2)", "substring(*)",
            "numeric(2)", "varchar(2)", "true + true", "-NULL", "-'1'",
            "NULL + NULL", "NULL - NULL", "NULL * NULL", "NULL / NULL", "'1' - '2'",
            '"SUM"(1)', 'concat()', "substring('abc', 1, -1)", '+true'):
        query = f"SELECT {expression}".encode()
        pg, db = reference.exec_(query), native.exec_(query)
        state = psycopg.pq.DiagnosticField.SQLSTATE
        assert pg.error_field(state) and pg.error_field(state) == db.error_field(state), (
            expression, pg.error_message, db.error_message)
    print("function resolution, modifiers and SQLSTATEs matched")


def check_indexes(native, reference):
    compare_catalog(native, reference, "pg_am", "amname,amtype")
    compare_catalog(native, reference, "pg_opfamily", "opfmethod,opfname,opfnamespace,opfowner")
    compare_catalog(native, reference, "pg_opclass",
                    "opcmethod,opcname,opcnamespace,opcowner,opcfamily,opcintype,opcdefault")
    compare_catalog(native, reference, "pg_amop",
                    "amopfamily,amoplefttype,amoprighttype,amopstrategy,amoppurpose,"
                    "amopopr,amopmethod,amopsortfamily")


def check_seed(native, reference):
    types = compare_catalog(native, reference, "pg_type",
                            "typname,typlen,typtype,typcategory,typispreferred,typcollation")
    names = {oid: name.decode() for oid, name, *_ in types}
    labels = b"SELECT oid,oid::regtype FROM pg_catalog.pg_type WHERE typtype IN ('b','p')"
    expected = dict(rows(reference.exec_(labels)))
    for oid, label in rows(native.exec_(labels)):
        assert label == expected[oid], (oid, label, expected[oid])
    # Check the two local (any) -> text declarations and every PG signature.
    procedures = compare_catalog(
        native, reference, "pg_proc",
        "proname,proargtypes,prorettype,pronargs,oid::regproc,provariadic,proisstrict,provolatile,prokind",
        local_rows=[
            (oid, name, b"2276", b"25", b"1", label, b"0", b"f", b"i", b"f")
            for oid, name, label in ((b"16382", b"charset", b"charset"),
                                     (b"16383", b"collation", b'"collation"'))
        ])
    check_aggregate_catalog(native, reference, procedures, names)
    check_aggregate_results(native, reference)
    check_function_calls(native, reference)
    compare_expression(native, reference,
                       "typtype='base', NULLIF(typtype,'base') IS NULL FROM pg_type WHERE oid=23")
    compare_expression(native, reference,
                       "aggfnoid::oid FROM pg_aggregate WHERE aggfnoid::oid=2107 AND aggkind='normal'")
    check_indexes(native, reference)
    operators = compare_catalog(native, reference, "pg_operator",
                                "oprname,oprleft,oprright,oprresult,oprcode,oprcode::oid")
    # A missing overload can change the result even for a fully supported
    # expression. Compare the complete set in both directions for these names.
    arithmetic = {b"+", b"-", b"*", b"/"}
    expected = rows(reference.exec_(
        b"SELECT oid FROM pg_catalog.pg_operator WHERE oprname IN ('+', '-', '*', '/')"))
    assert {oid for oid, name, *_ in operators if name in arithmetic} == {oid for (oid,) in expected}
    assert {row[-1] for row in operators} <= {row[0] for row in procedures}
    casts = compare_catalog(native, reference, "pg_cast",
                            "castsource,casttarget,castfunc,castcontext,castmethod")
    numeric = {"int2", "int4", "int8", "float4", "float8", "numeric"}
    executed = 0
    for _, symbol, left, right, *_ in operators:
        # Non-numeric arithmetic signatures participate in resolution only.
        if symbol in arithmetic and any(names[t] not in numeric for t in (left, right) if t != b"0"):
            continue
        executed += 1
        lhs = "" if left == b"0" else operand(names[left], 7)
        rhs = operand(names[right], 2)
        compare_expression(native, reference, f"{lhs} {symbol.decode()} {rhs}")
    for _, source, target, *_ in casts:
        value = operand(names[source], 65 if names[source] == "int4" else 2)
        if names[target] == "regclass" and names[source] in ("text", "varchar"):
            value = f"'pg_class'::{names[source]}"
        dest = '"char"' if names[target] == "char" else names[target]
        compare_expression(native, reference, f"{value}::{dest}")
    assert executed == 298 and len(operators) - executed == 86
    assert len(casts) == 127
    # JSONB now has an input function and executable deletion operators.
    # Compare their NULL results and descriptors to the reference as well.
    for expression in ("date(NULL)", "NULL - 'key'::text", "jsonb_delete(NULL, 'x'::text)", "NULL::jsonb"):
        compare_expression(native, reference, expression)
    result = native.exec_(b"SELECT interval_um(NULL)")
    assert result.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"0A000", result.error_message
    print(executed, "operator and", len(casts), "cast results and descriptors matched")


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
        "length($1)", "sqrt($1)", "$1::text", "$1::int4 + $1", "$1 + $2", "$1, $1::int4",
        "$1 - $2", "$1 * $2", "$1 / $2", "-$1", "+$1",
        "current_setting($1,true)", "upper(current_setting($1,true))", "set_config('application_name',$1,false)",
        "$1::int4, $1::int8", "$1::int4, $1", "$1, $1::int2", "$1::text = $1", "$1 = $1",
        "concat($1)", "concat($1,$1::int4)", "concat($1::int4,$1)", "concat($1::text)",
        "upper(concat($1)), $1::text", "pg_typeof($1), $1::int4",
        "count($1) FROM pg_catalog.pg_type WHERE oid=23",
        "$1 BETWEEN 1 AND 3.5", "$1 NOT BETWEEN 1 AND 3.5",
    ):
        for hints in ([], [21], [23], [20], [25], [701], [1043], [16]):
            expected = prepared(reference, expression, hints)
            actual = prepared(native, expression, hints)
            assert expected == actual, (expression, hints, expected, actual)
            count += 1
    print(count, "prepared parameter cases matched")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("dsn")
    parser.add_argument("--indexes-only", action="store_true",
                        help="Compare access methods, operator families, classes and strategies.")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp, psycopg.connect(args.dsn, autocommit=True) as pg:
        assert pg.info.server_version // 10000 == 19, pg.info.server_version
        with server(args.binary.resolve(), Path(tmp) / "db", "", Path(tmp) / "log") as port:
            with connect(port, "") as db:
                if args.indexes_only:
                    check_indexes(db.pgconn, pg.pgconn)
                else:
                    # Date-to-timestamptz casts depend on both sessions' time zones.
                    pg.execute("SET TIME ZONE 'UTC'")
                    db.execute("SET TIME ZONE 'UTC'")
                    check_array_parameters(db.pgconn, pg.pgconn)
                    check_seed(db.pgconn, pg.pgconn)
                    check_parameters(db.pgconn, pg.pgconn)
                    check_system_ids(db.pgconn, pg.pgconn)
