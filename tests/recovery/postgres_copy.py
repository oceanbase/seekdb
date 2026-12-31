#!/usr/bin/env python3
"""COPY uses protocol messages that pgtest cannot send or consume."""
from contextlib import contextmanager
import os
from pathlib import Path
import signal
import struct
import sys
import tempfile

import psycopg

from psycopg.pq import ExecStatus


@contextmanager
def fails(state):
    try:
        yield
    except psycopg.Error as error:
        assert error.sqlstate == state, error
    else:
        raise AssertionError(f"missing SQLSTATE {state}")


def send(db, query, *chunks):
    with db.cursor() as cursor:
        with cursor.copy(query) as stream:
            for chunk in chunks:
                stream.write(chunk)
        assert cursor.statusmessage == f"COPY {cursor.rowcount}", cursor.statusmessage
        return cursor.rowcount


def read(db, query, rows=None):
    # Cursor.copy() exposes the data but discards the final CopyOut command tag.
    start = db.pgconn.exec_(query.encode())
    if start.status == ExecStatus.FATAL_ERROR:
        raise psycopg.errors.error_from_result(start)
    assert start.status == ExecStatus.COPY_OUT, start.error_message
    data = bytearray()
    while True:
        chunk = db.wait(psycopg.generators.copy_from(db.pgconn))
        if isinstance(chunk, psycopg.pq.PGresult):
            if rows is not None:
                assert chunk.command_status == f"COPY {rows}".encode(), chunk.command_status
            return bytes(data)
        data.extend(chunk)


def rejected(db, query, data, state):
    try:
        send(db, query, data)
    except psycopg.Error as error:
        assert error.sqlstate == state, error
        return error.diag
    raise AssertionError(f"{query} accepted {data!r}")


def check_options(db):
    db.execute("CREATE TEMP TABLE copy_opts (v text, n int)")
    csv = "COPY copy_opts (n,v) FROM STDIN WITH (HEADER MATCH, FORMAT csv, DELIMITER '|', QUOTE '$', ESCAPE '!')"
    assert send(db, csv, b"n|v\n1|$a!$b\nc$\n2|\n") == 2
    diag = rejected(db, csv, b"v|n\n3|wrong\n", "22P04")
    assert diag.context == 'COPY copy_opts, line 1: "v|n"'
    assert send(db, "COPY copy_opts FROM STDIN (FORMAT csv, HEADER 2, NULL 'NULL', FORCE_NOT_NULL(v), FORCE_NULL(v))",
                b'one\ntwo\nNULL,3\n"NULL",4\n') == 2
    assert read(db, "COPY (SELECT n,v FROM copy_opts ORDER BY n) TO STDOUT "
                "(FORMAT csv, FORCE_QUOTE(n), DELIMITER '|', QUOTE '$', ESCAPE '!')", 4) == (
                    b"$1$|$a!$b\nc$\n$2$|\n$3$|NULL\n$4$|\n")
    assert read(db, "COPY (SELECT n FROM copy_opts ORDER BY n) TO STDOUT (FORMAT json, FORCE_ARRAY)", 4) == (
        b'[\n {"n":1}\n,{"n":2}\n,{"n":3}\n,{"n":4}\n]\n')
    assert read(db, "COPY (SELECT v FROM copy_opts ORDER BY n) TO STDOUT (HEADER)", 4) == (
        b"v\na$b\\nc\n\\N\nNULL\n\\N\n")

    db.execute("CREATE TEMP TABLE input_filter(i int, j int)")
    for condition, token, state in (
        ("i > missing", "missing", "42703"),
        ("abs(i) = max(j)", "max", "42803"),
        ("i = row_number() OVER ()", "row_number", "42P20"),
        ("abs(j) IN (SELECT 1)", "IN (", "0A000"),
        ("abs(i) IN (generate_series(1,3))", "generate_series", "0A000"),
        ("tableoid IS NULL", None, "42P10"),
    ):
        query = "COPY input_filter FROM STDIN WHERE " + condition
        diag = rejected(db, query, b"1\t2\n", state)
        if token:
            assert diag.statement_position == str(query.index(token) + 1), condition
    rejected(db, "COPY input_filter (j) FROM STDIN (FORMAT CSV, FORCE_NULL(i))", b"value\n", "42P10")


def check_encoding(db):
    assert read(db, "COPY (SELECT 'é' AS c) TO STDOUT (FORMAT JSON, ENCODING 'LATIN1')", 1) == b'{"c":"\xe9"}\n'
    db.execute("CREATE TEMP TABLE converted (v text)")
    assert send(db, "COPY converted FROM STDIN (FORMAT text, ENCODING 'GB18030')", b"\xba\xba\xd7\xd6\n") == 1
    diag = rejected(db, "COPY converted FROM STDIN (ENCODING 'EUC_JP')", b"ok\n\xe3\x81\x82\n", "22021")
    assert diag.context == "COPY converted, line 2"
    assert db.execute("SELECT v FROM converted").fetchall() == [("汉字",)]


def check_binary(db):
    # One int4, one NULL, and two arbitrary octets. Both malformed tails follow a valid tuple.
    header = b"PGCOPY\n\xff\r\n\0" + bytes(8)
    payload = header + struct.pack("!hiiii2sh", 3, 4, 42, -1, 2, b"\0\xff", -1)
    db.execute("CREATE TEMP TABLE binary_rows (k int, v text, b bytea)")
    load = "COPY BINARY binary_rows FROM STDIN"
    assert send(db, load, payload) == 1
    for bad in (payload[:-2] + b"\0\2", payload + b"\0"):
        rejected(db, load, bad, "22P04")
    assert read(db, "COPY BINARY binary_rows TO STDOUT", 1) == payload
    assert read(db, "COPY (SELECT k,v,b FROM binary_rows) TO STDOUT (FORMAT binary)", 1) == payload

    # Binary text follows client_encoding, even with an explicit COPY encoding.
    db.execute("CREATE TEMP TABLE encoded_rows(v text, b bytea, n text)")
    db.execute("SET client_encoding='LATIN1'")
    encoded = header + struct.pack("!hi1si2sih", 3, 1, b"\xe9", 2, b"\0\xff", -1, -1)
    assert send(db, "COPY encoded_rows FROM STDIN (FORMAT binary)", encoded) == 1
    output = "COPY encoded_rows TO STDOUT (FORMAT binary)"
    assert read(db, output, 1) == encoded
    assert read(db, "COPY (SELECT * FROM encoded_rows) TO STDOUT (FORMAT binary, ENCODING 'UTF8')", 1) == encoded
    db.execute("SET client_encoding='UTF8'")
    assert db.execute("SELECT v FROM encoded_rows").fetchall() == [("é",)]
    db.execute("INSERT INTO encoded_rows(v) VALUES ('€'); SET client_encoding='LATIN1'")
    with fails("22P05"):
        read(db, output)
    assert db.execute("SELECT 1").fetchone() == (1,)
    db.execute("RESET client_encoding")


def check_binary_uuid(db):
    header = b"PGCOPY\n\xff\r\n\0" + bytes(8)

    def encode(*rows):
        # Each row holds an int4 key and the raw uuid payload, or None for NULL.
        return b"".join(struct.pack("!hii", 2, 4, key)
                        + (struct.pack("!i", -1) if raw is None else struct.pack("!i", len(raw)) + raw)
                        for key, raw in rows)

    # Payload bytes are invalid in UTF-8 and must bypass client_encoding.
    mixed = "00ff80aa-1122-3344-8877-6655deadbeef"
    nil, ones = "00000000-0000-0000-0000-000000000000", "ffffffff-ffff-ffff-ffff-ffffffffffff"
    values = [(1, mixed), (2, None), (3, nil), (4, ones)]
    rows = [(key, text and bytes.fromhex(text.replace("-", ""))) for key, text in values]
    payload = header + encode(*rows) + struct.pack("!h", -1)
    contents = "SELECT k,id::text FROM uuid_rows ORDER BY k"
    load = "COPY uuid_rows FROM STDIN (FORMAT binary)"
    export = "COPY (SELECT k,id FROM uuid_rows ORDER BY k) TO STDOUT (FORMAT binary)"
    db.execute("CREATE TEMP TABLE uuid_rows(k int PRIMARY KEY, id uuid UNIQUE)")
    db.execute("SET client_encoding='LATIN1'")
    # One byte per message splits every length prefix and value.
    assert send(db, load, *(payload[i:i + 1] for i in range(len(payload)))) == 4
    assert db.execute(contents).fetchall() == values
    assert db.execute("SELECT k FROM uuid_rows WHERE id=%s::uuid", (mixed,)).fetchall() == [(1,)]
    assert read(db, export, 4) == payload
    db.execute("CREATE TEMP TABLE uuid_reloaded(k int, id uuid)")
    assert send(db, "COPY uuid_reloaded FROM STDIN (FORMAT binary)",
                read(db, "COPY uuid_rows TO STDOUT (FORMAT binary)", 4)) == 4
    assert db.execute("SELECT k,id::text FROM uuid_reloaded ORDER BY k").fetchall() == values
    db.execute("RESET client_encoding")
    assert read(db, "COPY (SELECT id FROM uuid_rows ORDER BY k) TO STDOUT", 4) == (
        f"{mixed}\n\\N\n{nil}\n{ones}\n".encode())

    # Every malformed field follows valid rows with new keys.
    valid = header + encode((10, bytes(15) + b"\1"), (11, None))
    end = struct.pack("!h", -1)
    for tail, state, message in (
        (encode((12, b"")) + end, "08P01", "insufficient data left in message"),
        (encode((12, bytes(15))) + end, "08P01", "insufficient data left in message"),
        (encode((12, bytes(17))) + end, "22P03", "incorrect binary data format"),
        (struct.pack("!hiii", 2, 4, 12, -2) + end, "22P04", "invalid field size"),
        (encode((12, bytes(16)))[:-1], "22P04", "unexpected EOF in COPY data"),
    ):
        diag = rejected(db, load, valid + tail, state)
        assert diag.message_primary == message, diag.message_primary
        assert db.execute(contents).fetchall() == values
        db.execute("BEGIN; INSERT INTO uuid_rows VALUES (5,NULL); SAVEPOINT before_load")
        rejected(db, load, valid + tail, state)
        db.execute("ROLLBACK TO before_load")
        assert db.execute(contents).fetchall() == [*values, (5, None)]
        db.execute("ROLLBACK")
        assert db.execute(contents).fetchall() == values

    # Domains, reordered columns, generated columns and partitions share the same encoding.
    db.execute("""
        BEGIN;
        CREATE DOMAIN present_id AS uuid CHECK (value <> '00000000-0000-0000-0000-000000000000');
        CREATE TABLE uuid_parts(id present_id, twin uuid GENERATED ALWAYS AS (id) STORED, k int, PRIMARY KEY (id,k))
          PARTITION BY RANGE (k);
        CREATE TABLE uuid_low PARTITION OF uuid_parts FOR VALUES FROM (1) TO (4);
        CREATE TABLE uuid_high PARTITION OF uuid_parts FOR VALUES FROM (4) TO (8);
    """)
    load = "COPY uuid_parts(k,id) FROM STDIN (FORMAT binary)"
    keyed = header + encode(rows[0], rows[3]) + end
    assert send(db, load, keyed) == 2
    assert db.execute("SELECT tableoid::regclass::text,k,id::text,twin::text FROM uuid_parts ORDER BY k").fetchall() == [
        ("uuid_low", 1, mixed, mixed), ("uuid_high", 4, ones, ones)]
    assert read(db, "COPY (SELECT k,id FROM uuid_parts ORDER BY k) TO STDOUT (FORMAT binary)", 2) == keyed
    db.execute("SAVEPOINT before_load")
    rejected(db, load, header + encode((6, bytes(15) + b"\1"), rows[2]) + end, "23514")
    db.execute("ROLLBACK TO before_load")
    assert db.execute("SELECT count(*) FROM uuid_parts").fetchone() == (2,)
    db.execute("ROLLBACK")


def check_defaults(db):
    db.execute("CREATE TEMP TABLE markers (i int, v text DEFAULT 'fallback', w int DEFAULT 7)")
    db.execute("CREATE TEMP TABLE sized (v varchar(2) DEFAULT 'long', i int)")
    assert send(db, "COPY markers (v,i,w) FROM STDIN (DEFAULT 'D')", b"D\t1\t8\nvalue\t2\tD\n\\D\t3\t1\n") == 3
    assert send(db, "COPY markers (i,v) FROM STDIN (FORMAT CSV, DEFAULT 'D')", b'4,D\n5,"D"\n') == 2
    assert send(db, "COPY sized FROM STDIN", b"ok\t1\n") == 1
    rejected(db, "COPY markers FROM STDIN (DEFAULT 'D')", b"6\tx\t1\nD\ty\t2\n", "22P04")
    rejected(db, "COPY sized (i) FROM STDIN", b"2\n", "22001")
    rejected(db, "COPY sized FROM STDIN (DEFAULT 'D')", b"ok\t3\n", "22001")
    assert read(db, "COPY (SELECT i,v,w FROM markers ORDER BY i) TO STDOUT CSV", 5) == (
        b"1,fallback,8\n2,value,7\n3,D,1\n4,fallback,7\n5,D,7\n")


def check_types(db):
    db.execute("""
        BEGIN;
        CREATE DOMAIN short_words AS varchar(4)[];
        CREATE TEMP TABLE words (v short_words);
        CREATE TYPE phase AS ENUM ('initial','in,progress','complete');
        CREATE TABLE jobs (stage phase);
    """)
    assert send(db, "COPY words FROM STDIN", b"{abcd,ef}\n") == 1
    db.execute("SAVEPOINT valid_words")
    diag = rejected(db, "COPY words FROM STDIN", b"{ok}\n{toolong}\n", "22001")
    assert "COPY words, line 2, column v" in diag.context
    db.execute("ROLLBACK TO valid_words")
    assert db.execute("SELECT v::text FROM words").fetchall() == [("{abcd,ef}",)]
    assert send(db, "COPY jobs FROM STDIN CSV", b'"in,progress"\n') == 1
    assert read(db, "COPY jobs TO STDOUT", 1) == b"in,progress\n"
    assert read(db, "COPY jobs TO STDOUT CSV", 1) == b'"in,progress"\n'
    db.execute("SAVEPOINT before_batch")
    diag = rejected(db, "COPY jobs FROM STDIN", b"initial\nwrong\n", "22P02")
    assert diag.message_primary == 'invalid input value for enum phase: "wrong"'
    assert diag.context == 'COPY jobs, line 2, column stage: "wrong"'
    db.execute("ROLLBACK TO before_batch")
    assert db.execute("SELECT stage FROM jobs").fetchall() == [("in,progress",)]
    db.execute("ROLLBACK")


def check_conversion_errors(db):
    db.execute("""
        BEGIN;
        CREATE DOMAIN required_pos AS int NOT NULL CHECK (value > 0);
        CREATE DOMAIN optional_pos AS int CHECK (value > 0);
        CREATE TEMP TABLE checked_input(i required_pos, v optional_pos);
    """)
    assert send(db, "COPY checked_input FROM STDIN (ON_ERROR ignore)", b"1\t3\n\\N\t7\n4\t-1\n") == 1
    set_null = "COPY checked_input FROM STDIN (ON_ERROR set_null)"
    assert send(db, set_null, b"5\t-5\n6\tbad\n7\t\\N\n") == 3
    assert read(db, "COPY (SELECT * FROM checked_input ORDER BY i) TO STDOUT CSV", 4) == b"1,3\n5,\n6,\n7,\n"
    diag = rejected(db, set_null, b"0\t1\n", "23502")
    assert "required_pos" in diag.message_detail and "column i" in diag.context
    db.execute("ROLLBACK")

    notices = []

    def record(diag):
        notices.append(diag.message_primary)

    db.execute("CREATE TEMP TABLE numbers (i int, j int)")
    db.add_notice_handler(record)
    query = "COPY numbers FROM STDIN (ON_ERROR ignore, REJECT_LIMIT 1)"
    assert send(db, query, b"2\t3\n\n4\t5\n") == 2
    assert notices == ["1 row was skipped due to data type incompatibility"], notices
    db.remove_notice_handler(record)
    diag = rejected(db, query, b"6\t7\nx\t1\n8\ty\n", "22P02")
    assert diag.message_primary == "skipped more than REJECT_LIMIT (1) rows due to data type incompatibility"
    rejected(db, query, b"x\t1\textra\n", "22P04")
    assert send(db, "COPY numbers FROM STDIN (ON_ERROR set_null)", b"9\ty\n") == 1
    rows = db.execute("SELECT i,j FROM numbers ORDER BY i; "
                      "SELECT count(*) FROM pg_stat_progress_copy WHERE pid=pg_backend_pid()")
    assert rows.fetchall() == [(2, 3), (4, 5), (9, None)]
    assert rows.nextset() and rows.fetchall() == [(0,)]
    assert not rows.nextset()


def check_freeze(db):
    load = "COPY frozen_input FROM STDIN (FREEZE)"
    data = b"11\n12\n"
    db.execute("BEGIN; CREATE TEMP TABLE frozen_input(i int)")
    assert send(db, load, data) == 2
    db.execute("COMMIT")
    rejected(db, load, data, "55000")
    db.execute("BEGIN; TRUNCATE frozen_input; SAVEPOINT s")
    rejected(db, load, data, "55000")
    db.execute("ROLLBACK TO s; TRUNCATE frozen_input")
    assert send(db, load, data) == 2
    db.execute("ROLLBACK TO s")
    rejected(db, load, data, "55000")
    db.execute("ROLLBACK TO s; TRUNCATE frozen_input; RELEASE SAVEPOINT s")
    assert send(db, load, data) == 2
    db.execute("COMMIT; BEGIN; TRUNCATE frozen_input; DECLARE c CURSOR FOR SELECT 1")
    rejected(db, load, data, "25000")
    db.execute("ROLLBACK")
    assert read(db, "COPY frozen_input TO STDOUT", 2) == data


def check_query(db):
    db.execute("BEGIN; CREATE TABLE returning_copy (id int, label text)")
    for sql, count, data in (
        (r"COPY (SELECT E'a\nb' AS value) TO STDOUT CSV HEADER", 1, b'value\n"a\nb"\n'),
        ("COPY (SELECT id, label FROM returning_copy) TO STDOUT CSV HEADER", 0, b"id,label\n"),
        ("COPY (INSERT INTO returning_copy VALUES (2,'b'),(1,'a') RETURNING label, id) TO STDOUT", 2, b"b\t2\na\t1\n"),
        ("COPY (SELECT label AS val, id FROM returning_copy ORDER BY id) TO STDOUT CSV HEADER FORCE QUOTE val",
         2, b'val,id\n"a",1\n"b",2\n'),
        ("COPY (UPDATE returning_copy SET label=NULL WHERE id=2 RETURNING id,label) TO STDOUT", 1, b"2\t\\N\n"),
        ("COPY (DELETE FROM returning_copy WHERE id=1 RETURNING label) TO STDOUT", 1, b"a\n"),
    ):
        assert read(db, sql, count) == data, sql
    db.execute("SAVEPOINT before_export")
    with fails("0A000"):
        read(db, "COPY (DELETE FROM returning_copy) TO STDOUT")
    db.execute("ROLLBACK TO before_export")
    assert db.execute("SELECT id FROM returning_copy").fetchall() == [(2,)]
    db.execute("ROLLBACK")


def check_table_columns(db):
    # Neither the heap locator nor the physical order of a partition may leak into COPY.
    db.execute("""
        BEGIN;
        CREATE TABLE loads(id int, label text, present bool DEFAULT true);
        CREATE TABLE branches (k int, v int) PARTITION BY RANGE (k);
        CREATE TABLE west (v int, k int);
        ALTER TABLE branches ATTACH PARTITION west FOR VALUES FROM (1) TO (8);
        INSERT INTO branches VALUES (2,22);
        SET TIME ZONE 'America/Los_Angeles';
    """)
    assert send(db, "COPY loads FROM STDIN", b"1\talpha\tf\n") == 1
    assert send(db, "COPY loads(label,id) FROM STDIN WHERE id > 1", b"skip\t0\nbeta\t2\n") == 1
    assert db.execute("SELECT * FROM loads ORDER BY id").fetchall() == [(1, "alpha", False), (2, "beta", True)]
    assert read(db, "COPY branches TO STDOUT (HEADER)", 1) == b"k\tv\n2\t22\n"
    assert read(db, "COPY (SELECT '2024-06-03 12:34:56+00'::timestamptz AS t) TO STDOUT (FORMAT json)", 1) == (
        b'{"t":"2024-06-03T05:34:56-07:00"}\n')
    db.execute("ROLLBACK")


def check_copy_snapshot(db):
    db.execute("""
        CREATE TEMP TABLE h(i int);
        INSERT INTO h VALUES (1),(2),(3),(4);
        UPDATE h SET i=9 WHERE i=1;
        INSERT INTO h VALUES(5);
        UPDATE h SET i=8 WHERE i=3;
        BEGIN;
        DECLARE cur CURSOR FOR SELECT i FROM h ORDER BY i;
        SAVEPOINT s;
        UPDATE h SET i=7 WHERE i=2;
    """)
    original = [(2,), (4,), (5,), (8,), (9,)]
    assert db.execute("FETCH ALL FROM cur").fetchall() == original
    export = "COPY (SELECT i FROM h ORDER BY i) TO STDOUT"
    assert read(db, export, 5) == b"4\n5\n7\n8\n9\n"
    db.execute("ROLLBACK TO s")
    assert read(db, export, 5) == b"2\n4\n5\n8\n9\n"
    db.execute("COMMIT")
    assert db.execute("SELECT i FROM h ORDER BY i").fetchall() == original


def check_instead_of(db):
    db.execute("""
        BEGIN;
        CREATE TABLE copy_log(id int, note text);
        CREATE VIEW copy_dispatch AS SELECT 0 AS id, 'unused'::text AS note;
        ALTER VIEW copy_dispatch ALTER note SET DEFAULT 'default';
        CREATE FUNCTION dispatch_copy() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          IF TG_LEVEL = 'STATEMENT' THEN
            INSERT INTO copy_log VALUES (0,TG_WHEN);
            RETURN NULL;
          END IF;
          IF NEW.id = 2 THEN RETURN NULL; END IF;
          IF NEW.id = 9 THEN RAISE EXCEPTION 'bad shipment'; END IF;
          INSERT INTO copy_log VALUES (NEW.id,NEW.note);
          RETURN NEW;
        END;
        $$;
        CREATE TRIGGER before_copy BEFORE INSERT ON copy_dispatch FOR EACH STATEMENT EXECUTE FUNCTION dispatch_copy();
        CREATE TRIGGER do_copy INSTEAD OF INSERT ON copy_dispatch FOR EACH ROW EXECUTE FUNCTION dispatch_copy();
        CREATE TRIGGER after_copy AFTER INSERT ON copy_dispatch FOR EACH STATEMENT EXECUTE FUNCTION dispatch_copy();
    """)
    # The command counts the row suppressed by INSTEAD OF, but not the one filtered by WHERE.
    load = "COPY copy_dispatch(id) FROM STDIN"
    assert send(db, load + " WHERE id > 0", b"-1\n1\n2\n3\n") == 3
    assert send(db, "COPY copy_dispatch FROM STDIN CSV HEADER", b"id,note\n5,received\n") == 1
    db.execute("SAVEPOINT before_error")
    diag = rejected(db, load, b"8\n9\n", "P0001")
    assert "COPY copy_dispatch, line 2" in diag.context
    db.execute("ROLLBACK TO before_error")
    assert db.execute("SELECT id,note FROM copy_log ORDER BY id,note").fetchall() == [
        (0, "AFTER"), (0, "AFTER"), (0, "BEFORE"), (0, "BEFORE"), (1, "default"), (3, "default"), (5, "received"),
    ]
    db.execute("ROLLBACK")


def check_trigger_notices(db):
    db.execute("""
        BEGIN;
        CREATE TABLE notice_input (a int);
        CREATE FUNCTION announce() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          RAISE NOTICE '% %', TG_WHEN,TG_LEVEL;
          IF NEW.a=3 THEN RAISE EXCEPTION 'bad row'; END IF;
          RETURN NEW;
        END;
        $$;
        CREATE TRIGGER start_load BEFORE INSERT ON notice_input FOR EACH STATEMENT EXECUTE FUNCTION announce();
        CREATE TRIGGER load BEFORE INSERT ON notice_input FOR EACH ROW EXECUTE FUNCTION announce();
        CREATE TRIGGER end_load AFTER INSERT ON notice_input FOR EACH STATEMENT EXECUTE FUNCTION announce();
    """)
    notices = []

    def record(diag):
        notices.append((diag.severity, diag.message_primary))

    db.add_notice_handler(record)
    load = "COPY notice_input FROM STDIN"
    assert send(db, load, b"1\n") == 1
    assert notices == [("NOTICE", "BEFORE STATEMENT"), ("NOTICE", "BEFORE ROW"), ("NOTICE", "AFTER STATEMENT")]
    db.execute("SAVEPOINT safe")
    notices.clear()
    rejected(db, load, b"2\n3\n", "P0001")
    assert notices == [("NOTICE", "BEFORE STATEMENT"), ("NOTICE", "BEFORE ROW"), ("NOTICE", "BEFORE ROW")]
    notices.clear()
    db.execute("ROLLBACK TO safe; SELECT 1")
    assert not notices
    db.execute("SET client_min_messages = warning")
    assert send(db, load, b"4\n") == 1
    assert not notices
    db.remove_notice_handler(record)
    db.execute("ROLLBACK")


def check_copy_protocol(db):
    check_options(db)
    check_encoding(db)
    check_binary(db)
    check_binary_uuid(db)
    check_defaults(db)
    check_types(db)
    check_conversion_errors(db)
    check_freeze(db)
    check_query(db)
    check_table_columns(db)
    check_copy_snapshot(db)
    check_instead_of(db)
    check_trigger_notices(db)


def exercise_csv(db):
    db.execute("CREATE TABLE records (id int PRIMARY KEY, note text)")
    data = b'id,note\n1,"a,b"\n2,""\n3,\n4,"a""b"\n5,"one\ntwo"\n'
    assert send(db, "COPY records FROM STDIN WITH (FORMAT csv, HEADER true)",
                data[:8], data[8:-5], data[-5:]) == 5
    assert db.execute("SELECT id FROM records WHERE note IS NULL").fetchall() == [(3,)]
    assert db.execute("SELECT note FROM records WHERE id = 4").fetchone() == ('a"b',)
    with fails("22P04"):
        send(db, "COPY records FROM STDIN CSV", b'6,ok\n7,"unterminated\n')
    assert read(db, "COPY records TO STDOUT CSV HEADER") == data
    assert read(db, "COPY records(id) TO STDOUT WITH (FORMAT csv, HEADER false)") == b"1\n2\n3\n4\n5\n"


def exercise(db, root):
    db.execute("CREATE TABLE events (gone int, id int PRIMARY KEY, note text, active bool DEFAULT true)")
    db.execute("ALTER TABLE events DROP COLUMN gone")
    assert send(db, "COPY events (note, id) FROM STDIN",
                b"left\\", b"tright\\nend\t1\r", b"\n\\N\t2\n") == 2
    assert read(db, "COPY public.events TO STDOUT") == b"1\tleft\\tright\\nend\tt\n2\t\\N\tt\n"
    with fails("23505"):
        send(db, "COPY events(id) FROM STDIN", b"3\n1\n")
    with fails("22P04"):
        send(db, "COPY events(id) FROM STDIN", b"4\n5\t6\n")
    with fails("22P04"):
        send(db, "COPY events FROM STDIN", b"6\n")
    with fails("22P02"):
        send(db, "COPY events(id) FROM STDIN", b"garbage\n")
    with fails("22003"):
        send(db, "COPY events(id) FROM STDIN", b"2147483648\n")
    db.execute("CREATE TABLE widths (x varchar(2))")
    with fails("22001"):
        send(db, "COPY widths FROM STDIN", b"abc\n")
    try:
        with db.cursor().copy("COPY events(id) FROM STDIN") as stream:
            stream.write(b"7\n")
            raise RuntimeError("client cancelled")
    except RuntimeError:
        pass
    assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n"
    db.execute("BEGIN")
    db.execute("SAVEPOINT before_copy")
    send(db, "COPY events(id) FROM STDIN", b"8\n")
    assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n8\n"
    db.execute("ROLLBACK TO before_copy")
    with fails("23505"):
        send(db, "COPY events(id) FROM STDIN", b"10\n1\n")
    db.execute("ROLLBACK TO before_copy")
    db.execute("COMMIT")
    (root / "input").write_text("9\n")
    (root / "link").symlink_to(root / "input")
    for path in [root / "link", root / ".." / "fixtures" / "input", root.parent / "other"]:
        with fails("42501"):
            db.execute(f"COPY events(id) FROM '{path}'")
    db.execute(f"COPY events(id) FROM '{root / 'input'}'")
    assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n9\n"


def main(binary):
    from native_server import connect, server

    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        root = work / "fixtures"
        root.mkdir()
        os.environ["SEEKDB_COPY_ROOT"] = str(root)
        with server(binary, work, None, work / "log", signal.SIGTERM) as port, connect(port, None) as db:
            exercise(db, root)
            exercise_csv(db)
        del os.environ["SEEKDB_COPY_ROOT"]
        with server(binary, work, None, work / "restart", signal.SIGTERM) as port, connect(port, None) as db:
            with fails("42501"):
                db.execute(f"COPY events(id) FROM '{root / 'input'}'")
            assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n9\n"


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
