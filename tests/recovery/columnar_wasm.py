"""Run the column ABI against the PostgreSQL protocol with real wasm32 modules."""

import argparse
from contextlib import closing, contextmanager
from collections import Counter
import json
from pathlib import Path
import os
import secrets
import shutil
import signal
import subprocess
import tempfile

import psycopg

from native_server import connect, server


# Both guests import the host's memory. Keep their stacks within the 64 KiB
# prefix reserved by the column ABI.
MEMORY_FLAGS = ("--import-memory", "-z", "stack-size=16384", "--initial-memory=131072", "--max-memory=16777216")


INVALID_MODULES = {
    "invalid_column_limit": "invalid column ABI function",
    "duplicate_signature": "duplicate column ABI signature",
    "duplicate_emit": "duplicate emit import",
    "wrong_arity": "incorrect machine signature for bad-arity",
    "missing_signature": "missing column ABI signature for bad-arity",
}


def install_scalar_component(package):
    # A valid component lifting and exporting add(a: f64, b: f64) -> f64.
    # Embed the 100-byte fixture so this rejection test needs no WIT toolchain.
    package.mkdir()
    (package / f"{package.name}.wasm").write_bytes(bytes.fromhex(
        "0061736d0d000100 0129 0061736d01000000 01070160027c7c017c 03020100 "
        "070701036164640000 0a0901070020002001a00b 020401000000 0609010000010003616464 "
        "070b0140020161750162750075 0806010000000000 0b09010003616464010000"
    ))


def install_math(package, target_dir):
    source = Path(__file__).resolve().parents[2] / "extensions" / "math"
    target = "wasm32-unknown-unknown"
    subprocess.run([
        "cargo", "rustc", "--locked", "--release", "--target", target, "--target-dir", str(target_dir),
        "--", *(f"-Clink-arg={flag}" for flag in MEMORY_FLAGS),
    ], cwd=source, check=True)
    package.mkdir(parents=True)
    for path in (source / "math.control", source / "math--1.0.sql", target_dir / target / "release/math.wasm"):
        shutil.copyfile(path, package / path.name)


def unsigned_leb128(value):
    encoded = bytearray()
    while value > 127:
        encoded.append((value & 127) | 128)
        value >>= 7
    encoded.append(value)
    return encoded


def install_fixture(package, fault=None):
    package.mkdir()
    module = package / f"{package.name}.wasm"
    subprocess.run([
        "clang", "--target=wasm32", "-O2", "-nostdlib",
        *(["-DSECOND_EMIT"] if fault == "duplicate_emit" else []),
        *(["-DBAD_ARITY"] if fault in ("wrong_arity", "missing_signature") else []),
        "-Wl,--no-entry", "-Wl," + ",".join(MEMORY_FLAGS),
        str(Path(__file__).with_name("fixtures") / "columnar_wasm.c"),
        "-o", str(module),
    ], check=True)
    if fault == "duplicate_emit":
        # wasm-ld merges identical imports. Rename the second one after linking.
        data = module.read_bytes().replace(b"\x03env\x04echo", b"\x03env\x04emit")
        assert data.count(b"\x03env\x04emit") == 2
        module.write_bytes(data)
    functions = {
        name: {
            "arguments": args, "result": result, "output_limit": limit,
            "max_rows": 1024, "independent": True,
        }
        for name, args, result, limit in (
            ("batch-width", ["float8"], "float8", 0),
            ("single-width", ["float8"], "float8", 0),
            ("segment-width", ["float8"], "float8", 0),
            ("work", ["float8"], "float8", 0),
            ("report", ["float8"], "float8", 0),
            ("report-single", ["float8"], "float8", 0),
            ("wide", ["float8"], "bytea", 4 << 20),
            ("pages", ["text"], "text", 1024),
            ("bad-header", ["float8"], "float8", 0),
            ("bad-tail", ["float8"], "float8", 0),
            ("bad-emit", ["text"], "text", 1024),
            ("limited", ["text"], "text", 5),
            ("grow", [], "float8", 0),
            ("repeat", ["text"], "text", 250000),
            ("ordered-repeat", ["text"], "text", 250000),
            ("bad-offsets", ["text"], "text", 250000),
        )
    }
    functions["single-width"]["independent"] = False
    functions["segment-width"]["max_rows"] = 3
    functions["work"]["max_rows"] = 1
    functions["pages"]["max_rows"] = 1
    functions["report"]["max_rows"] = 2
    functions["report-single"]["independent"] = False
    functions["wide"].update(max_rows=1, independent=False)
    functions["ordered-repeat"]["independent"] = False
    if fault == "invalid_column_limit":
        functions["batch-width"]["output_limit"] = 2000000
    if fault == "wrong_arity":
        functions["bad-arity"] = functions["batch-width"]
    functions["limited"]["max_rows"] = 1
    manifest = json.dumps({
        "version": 1, "base_bytes": 65536, "max_pages": 8, "functions": functions,
    }).encode()
    if fault == "duplicate_signature":
        extra = json.dumps(dict(functions["batch-width"], independent=False)).encode()
        manifest = manifest.replace(b'"batch-width":', b'"batch-width":' + extra + b',"batch-width":', 1)
    name = b"sql-column-abi"
    section = unsigned_leb128(len(name)) + name + manifest
    with module.open("ab") as output:
        output.write(b"\0" + unsigned_leb128(len(section)) + section)


def expect_guest_error(client, query, detail):
    try:
        client.execute(query).fetchall()
    except psycopg.Error as error:
        assert error.sqlstate == "38000" and detail in str(error), error
    else:
        raise AssertionError(f"missing {detail} for {query}")


def check(client):
    # The extension must still be able to register the same SQL signature.
    expect_guest_error(client, """
        CREATE FUNCTION wasm_add(float8, float8) RETURNS float8
        AS '$libdir/scalar_component', 'add' LANGUAGE WASM IMMUTABLE STRICT
    """, "expected a wasm32 core module")
    client.execute("CREATE EXTENSION math")
    expect_guest_error(client, """
        CREATE FUNCTION wrong_math_result(float8, float8) RETURNS bool
        AS '$libdir/math', 'add' LANGUAGE WASM IMMUTABLE STRICT
    """, "column ABI signature mismatch for add")
    client.execute("""
        CREATE DOMAIN bounded_wasm AS float8
        CHECK (wasm_in_range(VALUE, 1::float8, 3::float8))
    """)
    assert client.execute("SELECT 2::float8::bounded_wasm, NULL::float8::bounded_wasm").fetchone() == (2, None)
    try:
        client.execute("SELECT 4::float8::bounded_wasm")
    except psycopg.Error as error:
        assert error.sqlstate == "23514", error
    else:
        raise AssertionError("domain skipped its WASM check")
    for package, detail in INVALID_MODULES.items():
        expect_guest_error(client, f"""
            CREATE FUNCTION invalid_limit(float8) RETURNS float8
            AS '$libdir/{package}', 'batch-width' LANGUAGE WASM IMMUTABLE STRICT
        """, detail)
    client.execute("""
        CREATE FUNCTION batch_width(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'batch-width' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION single_width(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'single-width' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION segment_width(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'segment-width' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION use_fuel(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'work' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION report_row(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'report' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION report_single(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'report-single' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION wide_output(float8) RETURNS bytea
        AS '$libdir/columnar_fixture', 'wide' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION page_count(text) RETURNS text
        AS '$libdir/columnar_fixture', 'pages' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION bad_header(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'bad-header' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION bad_tail(float8) RETURNS float8
        AS '$libdir/columnar_fixture', 'bad-tail' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION bad_emit(text) RETURNS text
        AS '$libdir/columnar_fixture', 'bad-emit' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION limited_wasm(text) RETURNS text
        AS '$libdir/columnar_fixture', 'limited' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION grow_wasm() RETURNS float8
        AS '$libdir/columnar_fixture', 'grow' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION ordered_repeat(text) RETURNS text
        AS '$libdir/columnar_fixture', 'ordered-repeat' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION repeat_wasm(text) RETURNS text
        AS '$libdir/columnar_fixture', 'repeat' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE FUNCTION bad_wasm(text) RETURNS text
        AS '$libdir/columnar_fixture', 'bad-offsets' LANGUAGE WASM IMMUTABLE STRICT;
        CREATE TABLE measurement(id int PRIMARY KEY, a float8, b float8);
        INSERT INTO measurement VALUES (1,1,10),(2,NULL,20),(3,3,NULL),
            (4,4,40),(5,NULL,50),(6,6,60);
    """)
    rows = client.execute("""
        SELECT a, wasm_add(a, b) * 2::float8 FROM measurement WHERE a IS NOT NULL
    """).fetchall()
    assert sorted(rows) == [(1, 22), (3, None), (4, 88), (6, 132)], rows

    # STRICT removes two rows before calling math. The guest must write
    # more than one byte of boolean values and the host must restore NULLs.
    result = client.execute("""
        SELECT wasm_sub(x, 1), wasm_in_range(x, 4, 12)
        FROM (SELECT CASE WHEN i IN (3, 10) THEN NULL ELSE i::float8 END AS x
              FROM generate_series(1, 16) g(i)) s
    """)
    assert [field.type_code for field in result.description] == [701, 16]
    assert result.fetchall() == [
        (None, None) if i in (3, 10) else (i - 1, 4 <= i <= 12) for i in range(1, 17)
    ]

    rows = client.execute("""
        SELECT batch_width(i::float8) FROM generate_series(1, 6) i
    """).fetchall()
    assert rows == [(6,)] * 6, rows
    rows = client.execute("""
        SELECT batch_width(a) + 1::float8 FROM measurement
    """).fetchall()
    assert rows.count((5,)) == 4 and rows.count((None,)) == 2, rows
    rows = client.execute("""
        SELECT greatest(batch_width(a), 0::float8),
               batch_width(a) BETWEEN 4::float8 AND 4::float8,
               batch_width(a) IN (4::float8, 5::float8)
        FROM measurement
    """).fetchall()
    assert Counter(rows) == {(4, True, True): 4, (0, None, None): 2}, rows
    rows = client.execute("SELECT NULL::int4, batch_width(a) FROM measurement").fetchall()
    assert Counter(rows) == {(None, 4): 4, (None, None): 2}, rows
    rows = client.execute("""
        SELECT CASE WHEN b IS NOT NULL THEN batch_width(a) ELSE 0::float8 END,
               CASE b WHEN 10 THEN batch_width(a) ELSE batch_width(b) END,
               COALESCE(a, batch_width(b))
        FROM measurement
    """).fetchall()
    assert rows == [(3, 1, 1), (None, 4, 2), (0, None, 3), (3, 4, 4), (None, 4, 2), (3, 4, 6)], rows
    rows = client.execute("""
        SELECT a IS NULL OR batch_width(a) = 4::float8,
               a IS NOT NULL AND batch_width(a) = 4::float8,
               a = 6 OR report_row(a) > 0::float8,
               a <> 6 AND report_row(a) > 0::float8
        FROM measurement
    """).fetchall()
    assert Counter(rows) == {
        (True, True, True, True): 3, (True, False, None, None): 2, (True, True, True, False): 1,
    }, rows
    rows = client.execute("SELECT a+b, batch_width(a+b), a+b FROM measurement").fetchall()
    assert rows == [(11, 3, 11), (None, None, None), (None, None, None), (44, 3, 44),
                    (None, None, None), (66, 3, 66)], rows
    rows = client.execute("SELECT id FROM measurement WHERE batch_width(a) = 4::float8").fetchall()
    assert sorted(rows) == [(1,), (3,), (4,), (6,)], rows
    nested = client.execute("""
        SELECT missing, marker, raw_missing, batch_width(a) FROM
          (SELECT NULL::int4 AS missing, TRUE AS marker, NULL AS raw_missing, a FROM measurement LIMIT 6) s
    """)
    assert nested.description[0].type_code == 23
    assert nested.description[1].type_code == 16
    assert nested.description[2].type_code == 25
    assert Counter(nested.fetchall()) == {(None, True, None, 4): 4, (None, True, None, None): 2}
    rows = client.execute("""
        SELECT batch_width(a + b) FROM measurement WHERE a IS NOT NULL
    """).fetchall()
    assert rows.count((3,)) == 3 and rows.count((None,)) == 1, rows
    assert client.execute("SELECT grow_wasm(), wasm_sub(3, 1), wasm_in_range(2, 1, 3)").fetchone() == (-1, 2, True)
    client.execute("""
        CREATE TABLE wide_scan(id int PRIMARY KEY, a float8);
        INSERT INTO wide_scan SELECT n, n::float8 FROM generate_series(1, 1500) AS n;
    """)
    client.execute("""
        CREATE TABLE projected_width(w float8);
        INSERT INTO projected_width SELECT batch_width(a) FROM measurement;
    """)
    assert Counter(client.execute("SELECT w FROM projected_width").fetchall()) == {(4,): 4, (None,): 2}
    captured = client.execute("""
        INSERT INTO projected_width SELECT batch_width(a) FROM measurement RETURNING w
    """).fetchall()
    assert Counter(captured) == {(4,): 4, (None,): 2}, captured
    # Enabling per-leaf accounting must not change the source batch sizes.
    measured = client.execute("""
        EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF)
        SELECT id FROM wide_scan WHERE batch_width(a) = 32::float8
    """).fetchone()[0]
    if isinstance(measured, str):
        measured = json.loads(measured)
    assert measured[0]["Plan"]["Actual Rows"] == 32, measured
    # Filtering an integer column keeps the selected positions from each
    # source batch together until the plugin receives its dense arguments.
    client.execute("CREATE TEMP TABLE selected_ids(id int, tag int)")
    client.execute("INSERT INTO selected_ids SELECT i, i%8 FROM generate_series(1,1312) AS g(i)")
    for condition in ("tag = 1", "tag = 1 OR id = 0", "tag % 8 = 1"):
        selected = client.execute(f"""
            SELECT batch_width(id::float8) FROM selected_ids WHERE {condition}
        """).fetchall()
        assert Counter(selected) == {(4,): 4, (32,): 32, (128,): 128}, Counter(selected)

    with client.transaction():
        client.execute("""
            DO $$ DECLARE c refcursor := 'saved_tags'; BEGIN
                OPEN c SCROLL FOR
                    SELECT batch_width(id::float8) FROM selected_ids WHERE tag = 1
                    UNION ALL SELECT 0::float8;
            END $$
        """)
        client.execute("MOVE FORWARD ALL IN saved_tags")
        assert client.execute("FETCH ABSOLUTE 1 FROM saved_tags").fetchone() == (4,)

        # A later, ordered arm must not shrink this arm's live demand.
        client.execute("""
            DO $$ DECLARE c refcursor := 'mixed_widths'; BEGIN
                OPEN c SCROLL FOR
                    SELECT batch_width(a) FROM wide_scan
                    UNION ALL SELECT batch_width(id::float8) FROM selected_ids WHERE tag = 1;
            END $$
        """)
        assert client.execute("FETCH 32 FROM mixed_widths").fetchall() == [(32,)] * 32

    prefix = client.execute("""
        SELECT batch_width(a) FROM
        (SELECT a, row_number() OVER (ORDER BY a) AS rn FROM wide_scan) s WHERE rn <= 1024
    """).fetchall()
    assert Counter(prefix) == {(1024,): 1024}, Counter(prefix)
    for expression in ("lag(id,1,0)", "nth_value(id,1)", "ntile(4)"):
        values = client.execute(f"""
            SELECT batch_width(v::float8) FROM
            (SELECT {expression} OVER (ORDER BY a) AS v FROM wide_scan) s LIMIT 1024
        """).fetchall()
        assert Counter(values) == {(1024,): 1024}, (expression, Counter(values))
    widths = client.execute("SELECT batch_width(a) FROM wide_scan").fetchall()
    assert Counter(widths) == {(32,): 32, (256,): 256, (1024,): 1024, (188,): 188}, Counter(widths)
    rows = client.execute("""
        SELECT id, wasm_add(a, a), wasm_sub(a, 1), wasm_in_range(a, 289, 1312)
        FROM wide_scan
    """).fetchall()
    assert sorted(rows) == [(i, 2 * i, i - 1, 289 <= i <= 1312) for i in range(1, 1501)]

    assert client.execute("""
        SELECT count(*) FROM wide_scan WHERE batch_width(a) = 32::float8
    """).fetchone() == (32,)
    assert client.execute("""
        SELECT max(CASE WHEN a IS NOT NULL THEN batch_width(a) END) FROM wide_scan
    """).fetchone() == (1024,)

    group = client.execute("""
        SELECT * FROM (
            SELECT max(batch_width(a)) OVER () AS w, count(*) OVER () AS c FROM wide_scan
        ) AS peers WHERE c <= 1500
    """).fetchall()
    assert Counter(group) == {(1024, 1500): 1500}, Counter(group)

    # A global sort buffers all rows before the first transition.
    with client.transaction():
        client.execute("SET LOCAL enable_presorted_aggregate=off")
        client.execute("CREATE FUNCTION rr_add(bigint,int) RETURNS bigint LANGUAGE SQL IMMUTABLE AS 'SELECT $1 + $2'")
        client.execute("CREATE AGGREGATE rr_sum(int) (sfunc=rr_add,stype=bigint,initcond='0')")
        ordered = client.execute("SELECT rr_sum(id ORDER BY id), max(batch_width(a)) FROM wide_scan").fetchone()
        assert ordered == (1125750, 1024), ordered
        widths = client.execute("""
            SELECT batch_width(v::float8) FROM
            (SELECT rr_sum(id) OVER () AS v FROM wide_scan) s LIMIT 1024
        """).fetchall()
        assert Counter(widths) == {(1024,): 1024}, Counter(widths)

        client.execute("""
            CREATE FUNCTION rr_finish(bigint) RETURNS text LANGUAGE SQL IMMUTABLE
              AS $$SELECT repeat('x',131072)$$;
            CREATE AGGREGATE rr_wide(int)
              (sfunc=rr_add,stype=bigint,finalfunc=rr_finish,initcond='0')
        """)
        lengths = client.execute("""
            SELECT octet_length(v) FROM
            (SELECT rr_wide(id) OVER () AS v FROM wide_scan) s LIMIT 1024
        """).fetchall()
        assert lengths == [(131072,)] * 1024, Counter(lengths)

        # Three payloads almost fill the byte target. Their offsets cross
        # it. The fourth peer must begin a fresh three-row batch.
        client.execute("""
            CREATE FUNCTION rr_tail_text(bigint) RETURNS text LANGUAGE SQL IMMUTABLE
              AS $$SELECT repeat('x',87380)$$;
            CREATE AGGREGATE rr_tail(int)
              (sfunc=rr_add,stype=bigint,finalfunc=rr_tail_text,initcond='0')
        """)
        pairs = client.execute("""
            SELECT batch_width(a), octet_length(v) FROM
            (SELECT a, rr_tail(id) OVER () AS v FROM wide_scan) s LIMIT 6
        """).fetchall()
        assert pairs == [(3, 87380)] * 6, pairs

    # MOVE retains completed peers without having to send each one.
    with client.transaction():
        client.execute("""
            DO $$ DECLARE c refcursor := 'saved_peers'; BEGIN
                OPEN c SCROLL FOR SELECT batch_width(v::float8) FROM (
                    SELECT rr_sum(id) OVER () AS v FROM wide_scan
                ) AS peers;
            END $$
        """)
        client.execute("MOVE FORWARD 1024 IN saved_peers")
        assert client.execute("FETCH BACKWARD FROM saved_peers").fetchone() == (1024,)

    # A live cursor can expose the first peer before the next one fails.
    with client.transaction():
        client.execute("CREATE SEQUENCE peer_failure")
        client.execute("""
            DO $$ DECLARE c refcursor := 'live_peers'; BEGIN
                OPEN c NO SCROLL FOR SELECT n, 10/(2-nextval('peer_failure')) FROM (
                    SELECT rr_sum(id) OVER (PARTITION BY a) AS n
                    FROM (VALUES (1,1),(2,1)) AS t(id,a)
                ) AS peers;
            END $$
        """)
        client.execute("SAVEPOINT before_peer")
        delivered = []
        try:
            for row in client.cursor().stream("FETCH 2 FROM live_peers"):
                delivered.append(row)
        except psycopg.errors.DivisionByZero:
            client.execute("ROLLBACK TO before_peer")
        else:
            raise AssertionError("the second peer should fail")
        assert delivered == [(3, 10)], delivered

        client.execute("CREATE SEQUENCE tag_failure")
        client.execute("""
            DO $$ DECLARE c refcursor := 'live_tags'; BEGIN
                OPEN c NO SCROLL FOR SELECT 10/(2-nextval('tag_failure'))
                FROM selected_ids WHERE tag = 1;
            END $$
        """)
        client.execute("SAVEPOINT before_tag")
        delivered.clear()
        try:
            for row in client.cursor().stream("FETCH 2 FROM live_tags"):
                delivered.append(row)
        except psycopg.errors.DivisionByZero:
            client.execute("ROLLBACK TO before_tag")
        else:
            raise AssertionError("the second selected row should fail")
        assert delivered == [(10,)], delivered

    # A presort below the aggregate would evaluate every argument
    # before json_object_agg is given its first key.
    client.execute("SET enable_presorted_aggregate=off")
    client.execute("CREATE SEQUENCE agg_calls")
    for prefix in ("rr_sum(id ORDER BY id), ", ""):
        try:
            client.execute(f"""
                SELECT {prefix}json_object_agg(NULL::text, nextval('agg_calls')) FROM wide_scan
            """)
        except psycopg.Error as error:
            assert error.sqlstate == "22004", error
        else:
            raise AssertionError("expected a NULL JSON key error")
    assert client.execute("SELECT nextval('agg_calls')").fetchone() == (3,)
    client.execute("RESET enable_presorted_aggregate")

    client.execute("""
        CREATE FUNCTION cursor_width() RETURNS float8 LANGUAGE plpgsql AS $$
        DECLARE
            c SCROLL CURSOR FOR SELECT batch_width(a) FROM wide_scan;
            width float8;
        BEGIN
            OPEN c;
            MOVE FORWARD 260 IN c;
            FETCH BACKWARD FROM c INTO width;
            CLOSE c;
            RETURN width;
        END;
        $$;
    """)
    # MOVE requests exactly 260 rows. The cursor retains a 32-row batch
    # followed by 228 rows, then steps back inside the retained tail.
    cursor_result = client.execute("SELECT cursor_width()").fetchone()
    assert cursor_result == (228,), cursor_result
    with client.transaction():
        client.execute("DECLARE widths SCROLL CURSOR FOR SELECT batch_width(i::float8) FROM generate_series(1,6) i")
        assert client.execute("FETCH 3 FROM widths").fetchall() == [(3,)] * 3
        assert client.execute("FETCH 2 FROM widths").fetchall() == [(2,)] * 2
        assert client.execute("FETCH BACKWARD 2 FROM widths").fetchall() == [(2,), (3,)]
        assert client.execute("FETCH ALL FROM widths").fetchall() == [(2,), (2,), (1,)]
    # Each pull references the same 1 MiB literal. Counting its allocation
    # per batch would exhaust the 64 MiB session limit before the rewind.
    literal = "x" * (1024 * 1024)
    for cast in ("", "::text"):
        with client.transaction():
            client.execute(f"DECLARE shared SCROLL CURSOR FOR "
                           f"SELECT '{literal}'{cast}, i FROM generate_series(1, 80) g(i)")
            for _ in range(80):
                client.execute("MOVE 1 FROM shared")
            assert client.execute("FETCH FIRST FROM shared").fetchone() == (literal, 1)
            assert client.execute("FETCH LAST FROM shared").fetchone() == (literal, 80)
    # ABSOLUTE -3 exhausts the scan. The next motion reads only cached
    # rows and must release them to make room for the second cursor.
    with client.transaction():
        for name in ("suffix_a", "suffix_b"):
            client.execute(f"DECLARE {name} NO SCROLL CURSOR FOR "
                           "SELECT repeat('x', 12582912+i) FROM generate_series(1,3) g(i)")
            assert client.execute(f"MOVE ABSOLUTE -3 FROM {name}").rowcount == 1
            assert client.execute(f"MOVE ALL FROM {name}").rowcount == 2
    with client.transaction():
        client.execute("DECLARE measurements CURSOR FOR SELECT a FROM measurement WHERE a IS NOT NULL")
        assert client.execute("FETCH 2 FROM measurements").fetchall() == [(1,), (3,)]
        assert client.execute("FETCH ALL FROM measurements").fetchall() == [(4,), (6,)]

    client.execute("""
        CREATE TABLE payload(id int PRIMARY KEY, value text);
        INSERT INTO payload VALUES (1, repeat('é', 30560)), (2, repeat('x', 61121)), (3,NULL), (4,'');
    """)
    rows = client.execute("SELECT id, octet_length(repeat_wasm(value)) FROM payload").fetchall()
    assert sorted(rows) == [(1, 122240), (2, 122242), (3, None), (4, 0)], rows
    widths = client.execute("SELECT segment_width(a) FROM measurement").fetchall()
    assert Counter(widths) == {(3,): 3, (1,): 1, (None,): 2}, widths
    widths = client.execute("SELECT single_width(a) FROM measurement").fetchall()
    assert Counter(widths) == {(1,): 4, (None,): 2}, widths
    for length, expected in [(61120, "2"), (61121, "3")]:
        assert client.execute(f"SELECT page_count(repeat('x', {length}))").fetchone() == (expected,)
    # Each segment contains one row. The guest observes its actual memory size.
    assert client.execute("""
        SELECT page_count(repeat('x', 10000+i)) FROM generate_series(1,200) g(i)
    """).fetchall() == [("2",)] * 200
    # A later row that needs another page must fit before the first call.
    assert client.execute("""
        SELECT page_count(repeat('x', 61118+i)) FROM generate_series(1,3) g(i)
    """).fetchall() == [("3",)] * 3
    client.execute("""
        CREATE TABLE tiny_strings(id int PRIMARY KEY, value text);
        INSERT INTO tiny_strings VALUES (1, 'a'), (2, 'b'), (3, 'c');
    """)
    assert client.execute("SELECT use_fuel(1)").fetchone() == (1,)
    expect_guest_error(client, "SELECT use_fuel(a) FROM wide_scan", "all fuel consumed by WebAssembly")
    expect_guest_error(client, "SELECT report_row(a) FROM measurement", "input row 4 (physical index 5)")
    expect_guest_error(client, "SELECT report_single(a) FROM measurement", "input row 1 (physical index 5)")
    expect_guest_error(client, """
        SELECT CASE WHEN a = 6 THEN report_row(a) ELSE 0::float8 END FROM measurement
    """, "input row 1 (physical index 5)")
    expect_guest_error(client, "SELECT id FROM measurement WHERE report_single(a) > 0::float8",
                       "input row 1 (physical index 5)")
    client.execute("CREATE DOMAIN report_domain AS float8 CHECK (report_single(VALUE) > 0::float8)")
    expect_guest_error(client, "SELECT a::report_domain FROM measurement", "input row 1 (physical index 5)")
    client.execute("""
        CREATE FUNCTION checked_result() RETURNS report_domain LANGUAGE SQL
        AS 'SELECT a FROM measurement WHERE id = 6'
    """)
    expect_guest_error(client, "SELECT checked_result()", "input row 1 (physical index 0)")
    expect_guest_error(client, "SELECT pg_input_is_valid(a::text, 'report_domain') FROM measurement",
                       "input row 1 (physical index 5)")
    expect_guest_error(client, "SELECT pg_input_error_info(a::text, 'report_domain') FROM measurement",
                       "input row 1 (physical index 5)")
    client.execute("CREATE TYPE validation_row AS (v report_domain)")
    expect_guest_error(client, """
        SELECT json_populate_record(NULL::validation_row, ('{"v":' || a::text || '}')::json)
        FROM measurement
    """, "input row 1 (physical index 5)")
    # The first non-NULL argument determines the size of this ordered guest.
    # Evaluating column a before b would bind a two-page instance too early.
    client.execute("""
        CREATE TABLE ordered_text(id int PRIMARY KEY, a text, b text);
        INSERT INTO ordered_text VALUES (1, NULL, repeat('x', 61121)), (2, 'y', 'z');
    """)
    ordered = client.execute("SELECT ordered_repeat(a), ordered_repeat(b) FROM ordered_text").fetchall()
    assert ordered == [(None, "x" * 122242), ("yy", "zz")]
    client.execute("UPDATE ordered_text SET a = 'a' WHERE id = 1")
    expect_guest_error(client, "SELECT ordered_repeat(a), ordered_repeat(b) FROM ordered_text", "batch cannot be split")
    # Reopening a guest for the second movement would silently choose
    # more pages. One stateful instance must span the two FETCH calls.
    with client.transaction():
        client.execute("""
            DECLARE fixed_pages SCROLL CURSOR FOR
            SELECT ordered_repeat(repeat('x', CASE WHEN i=1 THEN 1 ELSE 61121 END))
            FROM generate_series(1,2) i
        """)
        assert client.execute("FETCH 1 FROM fixed_pages").fetchone() == ("xx",)
        expect_guest_error(client, "FETCH 1 FROM fixed_pages", "batch cannot be split")
    # A short SQL payload batch cannot shrink or replay an independent
    # call, and a skipped ordered call cannot force retention of all text.
    mixed = client.execute("""
        SELECT batch_width(a), repeat('x',131072+id) FROM wide_scan LIMIT 32
    """).fetchall()
    assert [(width,len(value)) for width,value in mixed] == [
        (32,131072+i) for i in range(1,33)
    ]
    # COALESCE evaluated the SQL root on every position. Retaining
    # another 34 MiB copy of it would exceed the session limit.
    client.execute("""
        CREATE TABLE expanded_guest(s text,n int);
        INSERT INTO expanded_guest VALUES ('a',35651584), ('b',0);
    """)
    client.execute("""
        EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF)
        SELECT repeat(s,n), COALESCE(repeat(s,n),repeat_wasm(s)) FROM expanded_guest
    """)
    # A session expression forces ordered evaluation. The two immutable
    # targets must still share the same 34 MiB output under the 64 MiB limit.
    client.execute("""
        EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF)
        SELECT CURRENT_TIMESTAMP, repeat(s,n), repeat(s,n) FROM expanded_guest
    """)
    # A stored constraint must use its caller's memory accounting.
    client.execute("CREATE DOMAIN measured AS int CHECK (octet_length(repeat('x', VALUE)) = VALUE)")
    try:
        client.execute("SELECT 70000000::measured")
    except psycopg.Error as error:
        assert error.sqlstate == "53200", error
    else:
        raise AssertionError("unaccounted domain check")
    # A tiny shared result can have a large operand. Recomputing it after
    # the first target has been written exceeds the same budget.
    client.execute("""
        CREATE TABLE shared_cmp(s text,m int,n int);
        INSERT INTO shared_cmp VALUES ('x',50331648,18874368),('x',0,0);
    """)
    for expression in (
        "repeat(s,n)=s, (repeat(s,n)=s) OR (repeat_wasm(s)=s)",
        "repeat(repeat(s,n),0), repeat(repeat(s,n),0)=repeat_wasm(s)",
    ):
        client.execute(f"""
            EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF)
            SELECT repeat(s,m), {expression} FROM shared_cmp
        """)
    client.execute("CREATE TABLE mixed_input AS SELECT id,a FROM wide_scan WHERE id<=32")
    client.execute("""
        EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF)
        SELECT CASE WHEN id < 0 THEN single_width(a) ELSE 0::float8 END,
               repeat('x',3145728+id) FROM mixed_input
    """)
    try:
        client.execute("""
            EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF)
            SELECT wide_output(a), repeat('x',262144+id) FROM mixed_input
        """)
    except psycopg.Error as error:
        assert error.sqlstate == "53200", error
    else:
        raise AssertionError("ordered guest budget reset on a short SQL batch")
    try:
        client.execute("SELECT wide_output(a) FROM wide_scan LIMIT 32").fetchall()
    except psycopg.Error as error:
        assert error.sqlstate == "53200", error
    else:
        raise AssertionError("unaccounted wide output")
    assert client.execute("SELECT repeat_wasm('ok')").fetchone() == ("okok",)
    expect_guest_error(client, "SELECT bad_wasm('x')", "invalid byte result length")
    expect_guest_error(client, "SELECT bad_header(1)", "guest modified descriptors")
    expect_guest_error(client, "SELECT bad_tail(1)", "invalid validity bits")
    expect_guest_error(client, "SELECT bad_emit('a')", "emit outside declared result area")
    expect_guest_error(client, "SELECT count(*) FROM tiny_strings WHERE limited_wasm(value) IS NOT NULL",
                       "result byte limit exceeded")
    expect_guest_error(client, """
        SELECT limited_wasm(value), v FROM
        (SELECT value, rr_sum(id) OVER () AS v FROM tiny_strings) s
    """, "result byte limit exceeded")
    # Two expanded rows are just under the column target. Including
    # scalar headers would split the three calls into two byte budgets.
    client.execute("""
        CREATE FUNCTION rr_fedge(bigint) RETURNS text LANGUAGE SQL IMMUTABLE
          AS $$SELECT repeat('x',131010)$$;
        CREATE AGGREGATE rr_edge(int)
          (sfunc=rr_add,stype=bigint,finalfunc=rr_fedge,initcond='0')
    """)
    expect_guest_error(client, """
        SELECT limited_wasm(value), v FROM
        (SELECT value, rr_edge(id) OVER () AS v FROM tiny_strings) s
    """, "result byte limit exceeded")
    client.execute("CREATE TABLE window_destination(w text,n bigint)")
    for aggregate in ("count(*)", "rr_sum(id)"):
        expect_guest_error(client, f"""
            INSERT INTO window_destination
            SELECT limited_wasm(value), n FROM
            (SELECT value, {aggregate} OVER (PARTITION BY octet_length(value)) AS n FROM tiny_strings) s
            RETURNING w
        """, "result byte limit exceeded")
    assert client.execute("SELECT count(*) FROM window_destination").fetchone() == (0,)
    expect_guest_error(client, "SELECT limited_wasm(value) FROM tiny_strings", "result byte limit exceeded")
    expect_guest_error(client, "SELECT limited_wasm(value) FROM tiny_strings WHERE octet_length(value) > 0",
                       "result byte limit exceeded")
    expect_guest_error(client, "SELECT NULL::int4, limited_wasm(value) FROM tiny_strings",
                       "result byte limit exceeded")
    client.execute("""
        CREATE TABLE arguments(n int, s text);
        INSERT INTO arguments VALUES (3, 'a');
        CREATE TABLE generated_text(i int, w text);
    """)
    expect_guest_error(client, """
        INSERT INTO generated_text
        SELECT g.i, limited_wasm(a.s) FROM arguments a
          LEFT JOIN LATERAL generate_series(1,a.n) g(i) ON TRUE
    """, "result byte limit exceeded")
    assert client.execute("SELECT count(*) FROM generated_text").fetchone() == (0,)
    client.execute("CREATE TABLE captured_text(w text)")
    expect_guest_error(client, """
        INSERT INTO captured_text SELECT limited_wasm(value) FROM tiny_strings RETURNING w
    """, "result byte limit exceeded")
    assert client.execute("SELECT count(*) FROM captured_text").fetchone() == (0,)
    client.execute("""
        CREATE TABLE routed_text(w text) PARTITION BY LIST(w);
        CREATE TABLE routed_leaf PARTITION OF routed_text DEFAULT;
        CREATE FUNCTION unused_trigger() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'unreachable'; END $$;
        CREATE TRIGGER update_only BEFORE UPDATE ON routed_leaf FOR EACH ROW
            EXECUTE FUNCTION unused_trigger();
    """)
    expect_guest_error(client, """
        INSERT INTO routed_text SELECT limited_wasm(value) FROM tiny_strings
    """, "result byte limit exceeded")
    client.execute("""
        CREATE VIEW checked_view AS SELECT w FROM captured_text WHERE w IS NOT NULL WITH CHECK OPTION;
        CREATE TABLE checked_text(w text CHECK (length(w) > 0));
        CREATE TABLE checked_range(w text CHECK (length(w) BETWEEN 1 AND 255));
        CREATE TABLE checked_list(w text CHECK (length(w) IN (2, 4, 6)));
        CREATE TABLE checked_like(w text CHECK (w LIKE '__'));
        CREATE TABLE checked_extreme(w text CHECK (greatest(length(w), 0) < 100));
    """)
    for destination in ("checked_view", "checked_text", "checked_range", "checked_list",
                        "checked_like", "checked_extreme"):
        expect_guest_error(client,
                           f"INSERT INTO {destination} SELECT limited_wasm(value) FROM tiny_strings",
                           "result byte limit exceeded")
    client.execute("""
        CREATE DOMAIN plain_number AS int;
        CREATE TYPE plain_pair AS (v plain_number);
        CREATE TABLE pairs(id int PRIMARY KEY, p plain_pair, s text);
        INSERT INTO pairs VALUES (1,'(1)','a'),(2,'(2)','b'),(3,'(3)','c');
        CREATE TABLE pairs_dest(p plain_pair, w text);
    """)
    expect_guest_error(client, """
        INSERT INTO pairs_dest SELECT p,limited_wasm(s) FROM pairs
    """, "result byte limit exceeded")
    expect_guest_error(client, "SELECT page_count(repeat('x', 500000))", "input exceeds WASM memory limit")
    assert client.execute("SELECT repeat_wasm('ok')").fetchone() == ("okok",)
    storage = client.execute("""
        SELECT pg_column_compression(value), pg_column_compression(value || ''),
          pg_column_size(value) < pg_column_size(value || '')
        FROM payload WHERE id = 2
    """).fetchone()
    assert storage == ("pglz", None, True), storage


@contextmanager
def packages_at(path):
    previous = os.environ.get("SEEKDB_PLUGIN_DIR")
    os.environ["SEEKDB_PLUGIN_DIR"] = str(path)
    try:
        yield
    finally:
        if previous is None:
            os.environ.pop("SEEKDB_PLUGIN_DIR", None)
        else:
            os.environ["SEEKDB_PLUGIN_DIR"] = previous


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=lambda path: str(Path(path).resolve()))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="columnar-wasm-") as tmp:
        directory = Path(tmp)
        packages = directory / "packages"
        install_math(packages / "math", directory / "target")
        install_scalar_component(packages / "scalar_component")
        install_fixture(packages / "columnar_fixture")
        for package in INVALID_MODULES:
            install_fixture(packages / package, package)
        password = secrets.token_hex(20)
        with packages_at(packages):
            with server(args.server, directory / "data", password, directory / "server.log", stop=signal.SIGTERM) as port:
                with closing(connect(port, password)) as client:
                    check(client)
                    module = packages / "columnar_fixture" / "columnar_fixture.wasm"
                    original = module.read_bytes()
                    replacement = (packages / "invalid_column_limit" / "invalid_column_limit.wasm").read_bytes()
                    with client.transaction():
                        client.execute("""
                            DO $$ DECLARE c refcursor := 'procedural_width'; BEGIN
                                OPEN c SCROLL FOR SELECT batch_width(i::float8) FROM generate_series(1,6) i;
                            END $$
                        """)
                        assert client.execute("FETCH 4 FROM procedural_width").fetchall() == [(4,)] * 4
                        assert client.execute("FETCH ALL FROM procedural_width").fetchall() == [(2,)] * 2
                    for declaration in [
                        "DECLARE check_digest SCROLL CURSOR FOR SELECT ordered_repeat(i::text) FROM generate_series(1,2) i",
                        """DO $$ DECLARE c refcursor := 'check_digest'; BEGIN
                            OPEN c SCROLL FOR SELECT ordered_repeat(i::text) FROM generate_series(1,2) i;
                        END $$""",
                    ]:
                        with client.transaction():
                            client.execute(declaration)
                            assert client.execute("FETCH NEXT FROM check_digest").fetchone() == ("11",)
                            client.execute("SAVEPOINT before_change")
                            module.write_bytes(replacement)
                            assert client.execute("FETCH RELATIVE 0 FROM check_digest").fetchone() == ("11",)
                            expect_guest_error(client, "FETCH NEXT FROM check_digest", "changed since registration")
                            client.execute("ROLLBACK TO before_change")
                            module.write_bytes(original)
                            for motion in ["RELATIVE 0", "NEXT"]:
                                try:
                                    client.execute(f"FETCH {motion} FROM check_digest")
                                except psycopg.Error as error:
                                    assert error.sqlstate == "55000", error
                                    client.execute("ROLLBACK TO before_change")
                                else:
                                    raise AssertionError("failed cursor delivered another row")

    print("Arrow scan, sparse STRICT projection, batched call, Portal and fixed WASM memory: PASS")


if __name__ == "__main__":
    main()
