"""Exercise the release server over the PostgreSQL protocol and across SIGKILL."""

import argparse
from concurrent.futures import ThreadPoolExecutor, TimeoutError
from contextlib import ExitStack, closing, contextmanager
from decimal import Decimal
from pathlib import Path
import os
import re
import secrets
import signal
import socket
import subprocess
import tempfile
import time

import psycopg
from psycopg.pq import TransactionStatus


def wait_for_log(process, log, pattern):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and process.poll() is None:
        match = re.search(pattern, log.read_text())
        if match:
            return match
        time.sleep(0.05)
    raise AssertionError(f"did not observe {pattern!r} in {log.read_text()}")


@contextmanager
def server(binary, directory, password, log, stop=signal.SIGKILL):
    directory.mkdir(parents=True, exist_ok=True)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    environment = os.environ.copy()
    if password is None:
        environment.pop("SEEKDB_ROOT_PASSWORD", None)
    else:
        environment["SEEKDB_ROOT_PASSWORD"] = password
    with log.open("w") as stderr:
        process = subprocess.Popen(
            [binary, f"--pg-port={port}"], cwd=directory, stderr=stderr,
            env=environment,
        )
        try:
            match = wait_for_log(process, log, r"listening on 127\.0\.0\.1:(\d+)")
            yield int(match[1])
        finally:
            if process.poll() is None:
                process.send_signal(stop)
            try:
                status = process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
            expected = 0 if stop == signal.SIGTERM else -stop
            if status != expected:
                raise AssertionError(f"server exited with {status}: {log.read_text()}")


def connect(port, password, database=None):
    return psycopg.connect(host="127.0.0.1", port=port, user="root", password=password,
                           dbname=database or "test", sslmode="disable",
                           autocommit=True, connect_timeout=3, prepare_threshold=None)


def run_local_login(binary, work):
    directory = work / "local-login"
    log = work / "local-login.log"
    for password in (None, ""):
        with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
            with closing(connect(port, "")) as client:
                assert client.execute("SELECT 1").fetchone() == (1,)
            try:
                connect(port, "", "missing").close()
            except psycopg.OperationalError as error:
                assert 'database "missing" does not exist' in str(error), error
            else:
                raise AssertionError("unknown database was accepted at login")
            try:
                psycopg.connect(host="127.0.0.1", port=port, user="unknown", dbname="test",
                                sslmode="disable", connect_timeout=3).close()
            except psycopg.OperationalError as error:
                assert "authentication failed" in str(error), error
            else:
                raise AssertionError("unknown user was accepted at login")

    environment = os.environ.copy()
    environment.pop("SEEKDB_ROOT_PASSWORD", None)
    rejected = subprocess.run(
        [binary, "--listen-address=0.0.0.0"], cwd=directory, env=environment,
        capture_output=True, text=True, timeout=10,
    )
    assert rejected.returncode and "non-loopback address" in rejected.stderr, rejected


def run_password_login(binary, work):
    password = secrets.token_hex(16)
    directory = work / "password-login"
    log = work / "password-login.log"
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        try:
            connect(port, "wrong-password").close()
        except psycopg.OperationalError as error:
            assert "authentication failed" in str(error), error
        else:
            raise AssertionError("invalid PostgreSQL password was accepted")
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT 1")
            assert cursor.fetchone() == (1,)


def run_streamed_lobs(binary, work):
    password = secrets.token_hex(16)
    directory = work / "streamed-results"
    log = work / "streamed-results.log"
    payload = b"\x00\xff" * (4 * 1024 * 1024)
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data LONGBLOB)")
            literal = "X'" + payload.hex() + "'"
            for number in range(1, 4):
                cursor.execute(f"INSERT INTO payloads VALUES ({number}, {literal})")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        read = "SELECT id, data, data FROM payloads"
        with closing(connect(port, password)) as client:
            with client.cursor() as stream:
                rows = stream.stream(read, binary=True)
                for number in range(1, 4):
                    assert next(rows) == (number, payload, payload)
                assert list(rows) == []
                assert list(stream.stream("SELECT data FROM payloads WHERE id=99")) == []

                rows = stream.stream("SELECT id+9223372036854775806 FROM payloads")
                assert next(rows) == (9223372036854775807,)
                try:
                    next(rows)
                except psycopg.Error as error:
                    assert error.sqlstate == "22003", error
                else:
                    raise AssertionError("arithmetic error did not terminate the result stream")
                assert list(stream.stream("SELECT 1")) == [(1,)]

            with closing(connect(port, password)) as abandoned:
                abandoned.execute("BEGIN")
                abandoned.execute("INSERT INTO payloads VALUES (4, X'01')")
                # Send the statement and disconnect without draining the result.
                abandoned.pgconn.send_query(read.encode())
                with socket.fromfd(abandoned.pgconn.socket, socket.AF_INET, socket.SOCK_STREAM) as fd:
                    fd.shutdown(socket.SHUT_RDWR)
            with client.cursor() as cursor:
                cursor.execute("INSERT INTO payloads VALUES (4, X'02')")
                cursor.execute("SELECT data FROM payloads WHERE id=4")
                assert cursor.fetchall() == [(b"\x02",),]


def expect_error(cursor, sql, code, message=None):
    try:
        cursor.execute(sql)
    except psycopg.Error as error:
        assert error.sqlstate == code, error
        if message is not None:
            assert error.diag.message_primary == message, error
        return error.diag
    else:
        raise AssertionError(f"expected PostgreSQL SQLSTATE {code} executing {sql}")


def run_error_fields(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "diagnostics", password, work / "diagnostics.log") as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            # Binding, execution, and extended-protocol parameters use the same checks.
            for literal in ("DATE '2026-02-30'", "TIMESTAMP '2026-02-30 00:00:00'",
                            "TIME '-01:00:00'", "TIME '24:00:00.000001'",
                            "CAST('0000-00-00' AS DATETIME)", "CAST('2026-02-30' AS DATE)"):
                expect_error(cursor, f"SELECT {literal} IS NULL", "22008")
            expect_error(cursor, "SELECT CAST('oops' AS DATETIME) IS NULL", "22007")
            query = "SELECT CAST(%s AS DATETIME) IS NULL"
            for text, state in [("not-a-date", "22007"), ("2026-01-00", "22008")]:
                try:
                    cursor.execute(query, (text,), prepare=True)
                except psycopg.Error as error:
                    assert error.sqlstate == state, error
                else:
                    raise AssertionError(f"accepted invalid date {text}")
            for text, expected in [("2000-01-01", 0), (None, 1)]:
                cursor.execute(query, (text,), prepare=True)
                assert cursor.fetchall() == [(expected,)]
            cursor.execute("SELECT TIME '24:00:00' IS NULL, TIMESTAMP 'infinity' IS NULL,"
                           " UNIX_TIMESTAMP(TIMESTAMP '1999-12-31 23:59:59')")
            assert cursor.fetchall() == [(0, 0, 946684799)]
            cursor.execute("SELECT DATE '-infinity' < DATE '2000-01-01',"
                           " CAST(TIMESTAMP 'infinity' AS TIME) IS NULL, 3.5 = 3.50")
            assert cursor.fetchall() == [(1, 1, 1)]
            for binary in (False, True):
                with client.cursor(binary=binary) as numeric:
                    numeric.execute("SELECT 3.50, -3.50, 0.00")
                    assert [str(v) for v in numeric.fetchone()] == ["3.50", "-3.50", "0.00"]
            query = "   SELECT '测试', )"
            diag = expect_error(cursor, query, "42601")
            assert diag.statement_position == str(query.index(")") + 1)
            expect_error(cursor, "SELECT * FROM items", "42P01", 'relation "items" does not exist')
            cursor.execute("CREATE TABLE items(id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)")
            expect_error(cursor, "SELECT missing FROM items", "42703", 'column "missing" does not exist')
            cursor.execute("INSERT INTO items VALUES (1,10),(2,10)")
            diag = expect_error(cursor, "CREATE UNIQUE INDEX by_amount ON items(amount)", "23505")
            assert (diag.table_name, diag.constraint_name) == ("items", "by_amount")
            cursor.execute("UPDATE items SET amount=20 WHERE id=2")
            cursor.execute("CREATE UNIQUE INDEX by_amount ON items(amount)")
            diag = expect_error(cursor, "INSERT INTO items VALUES (1,30)", "23505")
            assert (diag.table_name, diag.constraint_name) == ("items", "items_pkey")
            assert diag.message_detail == "Key (id)=(1) already exists."
            diag = expect_error(cursor, "UPDATE items SET amount=10 WHERE id=2", "23505")
            assert (diag.table_name, diag.constraint_name) == ("items", "by_amount")
            assert diag.message_detail == "Key (amount)=(10) already exists."
            diag = expect_error(cursor, "INSERT INTO items VALUES (3,NULL)", "23502")
            assert (diag.schema_name, diag.table_name, diag.column_name) == ("public", "items", "amount")
            assert diag.severity_nonlocalized == "ERROR"


def run_database_login(binary, work):
    # Database selection in the startup packet is distinct from a SQL USE.
    directory = work / "database-login"
    password = secrets.token_hex(16)
    log = work / "database-login.log"
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as admin:
            admin.execute("CREATE DATABASE app")
            admin.execute("CREATE DATABASE app_next")
            for database, value in (("app", 10), ("app_next", 20)):
                admin.execute(f"CREATE TABLE {database}.events(id BIGINT PRIMARY KEY, value BIGINT)")
                admin.execute(f"INSERT INTO {database}.events VALUES (1, {value})")
            with closing(connect(port, password, "app")) as client:
                assert client.execute("SELECT value FROM events WHERE id=1").fetchall() == [(10,)]
                client.execute("USE app_next")
                assert client.execute("SELECT value FROM events WHERE id=1").fetchall() == [(20,)]
            admin.execute("DROP DATABASE app")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        try:
            connect(port, password, "app").close()
        except psycopg.Error as error:
            assert 'does not exist' in str(error), error
        else:
            raise AssertionError("a dropped database was accepted at login")
        with closing(connect(port, password, "app_next")) as client:
            assert client.execute("SELECT value FROM events WHERE id=1").fetchall() == [(20,)]


def run_catalog(binary, work):
    directory = work / "catalog"
    log = work / "catalog.log"
    lookup = "SELECT oid, relnamespace, relkind FROM pg_class WHERE relname = %s"
    query = "SELECT payload FROM public.renamed_events WHERE id = %s"
    update = "UPDATE public.renamed_events SET payload = 'stale' WHERE id = %s"
    with server(binary, directory, None, log) as port:
        with closing(connect(port, "")) as client:
            client.prepare_threshold = 5
            client.execute(
                "CREATE TABLE public.events (id BIGINT PRIMARY KEY, payload VARCHAR(30) DEFAULT 'kept')"
            )
            client.execute("INSERT INTO public.events (id) VALUES (1)")
            assert client.execute(
                "SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = 'public'"
            ).fetchone() == (2200,)
            relation = client.execute(lookup, ("events",), prepare=True).fetchone()
            assert relation is not None and relation[1:] == (2200, "r")
            client.execute("CREATE TABLE public.taken (id BIGINT PRIMARY KEY)")
            with client.cursor() as cursor:
                expect_error(cursor, "ALTER TABLE public.events RENAME TO taken", "42P07")
            assert client.execute(lookup, ("events",), prepare=True).fetchone() == relation
            with closing(connect(port, "")) as reader:
                reader.execute("SET TRANSACTION READ ONLY, ISOLATION LEVEL REPEATABLE READ")
                reader.execute("START TRANSACTION")
                assert reader.execute(lookup, ("events",)).fetchone() == relation
                client.execute("ALTER TABLE public.events RENAME TO renamed_events")
                assert reader.execute(lookup, ("events",)).fetchone() == relation
                assert reader.execute("SELECT payload FROM public.events").fetchone() == ("kept",)
                reader.execute("ROLLBACK")
                assert reader.execute(lookup, ("events",)).fetchone() is None
            assert client.execute(lookup, ("events",), prepare=True).fetchone() is None
            assert client.execute(lookup, ("renamed_events",), prepare=True).fetchone() == relation
            assert client.execute(query, (1,)).fetchone() == ("kept",)

    with server(binary, directory, None, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client, closing(connect(port, "")) as ddl:
            client.prepare_threshold = 5
            assert client.execute(lookup, ("renamed_events",)).fetchone() == relation
            assert client.execute(query, (1,), prepare=True).fetchone() == ("kept",)
            client.execute(update, (99,), prepare=True)
            ddl.execute("DROP TABLE public.renamed_events")
            ddl.execute(
                "CREATE TABLE public.renamed_events (id BIGINT PRIMARY KEY, payload VARCHAR(30))"
            )
            ddl.execute("INSERT INTO public.renamed_events VALUES (1, 'replacement')")
            new_relation = client.execute(lookup, ("renamed_events",)).fetchone()
            assert new_relation is not None and new_relation[0] > relation[0]
            for statement in (query, update):
                try:
                    client.execute(statement, (1,), prepare=True)
                except psycopg.Error as error:
                    assert error.sqlstate == "0A000" and "changed relation" in str(error), error
                else:
                    raise AssertionError(f"prepared statement reused a replaced relation: {statement}")
            assert ddl.execute(query, (1,)).fetchone() == ("replacement",)


def run_prepared_statements(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "prepared", password, work / "prepared.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as connection, closing(connect(port, password)) as observer:
            with connection.cursor(binary=True) as prepared, observer.cursor() as read:
                connection.execute("CREATE TABLE prepared_rows(id BIGINT PRIMARY KEY, payload LONGBLOB)")
                connection.execute("INSERT INTO prepared_rows VALUES (1, NULL)")
                query = "SELECT p.id, p.payload FROM prepared_rows AS p WHERE p.id=%s"
                prepared.execute(query, (1,), prepare=True)
                assert [(field.name, field.type_code) for field in prepared.description] == [
                    ("id", 20), ("payload", 17)
                ]
                assert prepared.fetchall() == [(1, None)]
                prepared.execute(query, (1,), prepare=True)
                assert prepared.fetchall() == [(1, None)]
                prepared.execute(query, (None,), prepare=True)
                assert prepared.fetchall() == []

                begin = "BEGIN"
                insert = "INSERT INTO prepared_rows VALUES (%s, %s)"
                prepared.execute(begin, prepare=True)
                assert connection.info.transaction_status == TransactionStatus.INTRANS
                prepared.execute(insert, (2, b"x"), prepare=True)
                assert prepared.rowcount == 1
                read.execute("SELECT payload FROM prepared_rows WHERE id=2")
                assert read.fetchall() == []
                prepared.execute("ROLLBACK", prepare=True)
                assert connection.info.transaction_status == TransactionStatus.IDLE

                prepared.execute(begin, prepare=True)
                prepared.execute(insert, (2, b"a\x00b"), prepare=True)
                assert prepared.rowcount == 1
                prepared.execute("COMMIT", prepare=True)
                assert connection.info.transaction_status == TransactionStatus.IDLE
                read.execute("SELECT payload FROM prepared_rows WHERE id=2")
                assert read.fetchall() == [(b"a\x00b",)]

                prepared.execute("SELECT -123456789012345678901234567890.00001230", prepare=True)
                assert prepared.fetchone() == (Decimal("-123456789012345678901234567890.00001230"),)

                # libpq sends these "$n" slots directly, including repeated and reordered slots.
                connection.pgconn.send_query_params(
                    b"SELECT id FROM prepared_rows WHERE id=$2 OR id=$1 OR id=$2 ORDER BY id",
                    [b"2", b"1"], [20, 20],
                )
                results = connection.wait(psycopg.generators.execute(connection.pgconn))
                assert results[0].ntuples == 2
                assert [results[0].get_value(i, 0) for i in range(2)] == [b"1", b"2"]


def run_char_defaults(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "char-defaults", password, work / "char-defaults.log") as port:
        with closing(connect(port, password)) as connection, connection.cursor(binary=True) as cursor:
            connection.execute(
                "CREATE TABLE fixed_defaults (id INT NOT NULL, k INT DEFAULT '0' NOT NULL, "
                "c CHAR(8) DEFAULT 'default' NOT NULL, PRIMARY KEY (id))"
            )
            connection.execute("CREATE INDEX k_1 ON fixed_defaults (k)")
            connection.execute("INSERT INTO fixed_defaults (id) VALUES (1)")
            cursor.execute("INSERT INTO fixed_defaults VALUES (2, DEFAULT, DEFAULT)", prepare=True)
            cursor.execute("INSERT INTO fixed_defaults VALUES (3, 7, 'abc  ')", prepare=True)
            cursor.execute("SELECT id, k, c, LENGTH(c) FROM fixed_defaults ORDER BY id", prepare=True)
            assert cursor.fetchall() == [(1, 0, "default", 7), (2, 0, "default", 7), (3, 7, "abc", 3)]
            cursor.execute("UPDATE fixed_defaults SET c = 'z  ' WHERE id = 2", prepare=True)
            cursor.execute("SELECT id, c, LENGTH(c) FROM fixed_defaults WHERE id = 2", prepare=True)
            assert cursor.fetchall() == [(2, "z", 1)]
            connection.execute("DROP TABLE fixed_defaults")


def run_text_restart(binary, work, reader=None):
    password = secrets.token_hex(16)
    directory = work / "text-restart"
    log = work / "text-restart.log"
    query = "SELECT id, s, c, b FROM texts ORDER BY id"
    first = (1, "中😀", "好", b"\xff\x00")
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client:
            client.execute("CREATE TABLE texts(id BIGINT PRIMARY KEY, s VARCHAR(2), b BLOB)")
            client.execute("INSERT INTO texts VALUES (1, '中😀', X'FF00')")
            client.execute("ALTER TABLE texts ADD COLUMN c CHAR(3) DEFAULT '好 '")
            expect_error(client, "INSERT INTO texts(id,s) VALUES (2,'x'), (3,'中😀é')", "22001")
    # Verify the pre-ALTER row, then write a new row and force crash recovery.
    with server(reader or binary, directory, password, log) as port:
        with closing(connect(port, password)) as client:
            assert client.execute(query, binary=True).fetchall() == [first]
            client.execute("INSERT INTO texts(id,s) VALUES (2,'é ')")
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client:
            assert client.execute(query, binary=True).fetchall() == [first, (2, "é ", "好", None)]


def run_utf8_collations(binary, work):
    password = secrets.token_hex(16)
    directory = work / "collations"
    log = work / "collations.log"
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as first, closing(connect(port, password)) as second:
            settings = ("SELECT @@character_set_client, @@character_set_connection, "
                        "@@character_set_results, @@character_set_filesystem, @@collation_connection")
            defaults = ("utf8mb4", "utf8mb4", "utf8mb4", "utf8mb4", "C")
            assert first.execute(settings).fetchone() == defaults
            assert first.execute("SELECT @@collation_database, @@collation_server, "
                                 "@@default_collation_for_utf8mb4, @@ncharacter_set_connection").fetchone() == (
                "C", "C", "C", None,
            )
            first.execute("SET character_set_results = NULL")
            assert first.execute("SELECT @@character_set_results").fetchone() == (None,)
            for name in ("utf8mb4_general_ci", "utf8mb4_bin", "utf8mb4_unicode_ci", "utf8mb4_name_case",
                         "utf8_general_ci", "utf8_bin", "utf8_unicode_ci", "utf8mb3_bin",
                         "utf8mb3_general_ci", "utf8mb3_unicode_ci", "binary"):
                expect_error(first, f"SET NAMES utf8 COLLATE {name}", "0A000")
                expect_error(first, f"SET collation_connection = '{name}'", "22023")
                expect_error(first, f"SELECT 'a' COLLATE {name}", "0A000")
                expect_error(first, f"CREATE DATABASE bad COLLATE {name}", "0A000")
                expect_error(first, f"CREATE TABLE bad(id INT PRIMARY KEY, s VARCHAR(4) COLLATE {name})", "0A000")
            for number in (45, 46, 224, 63):
                expect_error(first, f"SET collation_connection = {number}", "22023")
                expect_error(first, f"SET GLOBAL collation_server = {number}", "22023")
                expect_error(first, f"SET character_set_connection = {number}", "22023")
            # A failed SET NAMES must not reset the previous NULL result charset.
            assert first.execute("SELECT @@character_set_results").fetchone() == (None,)
            assert second.execute(settings).fetchone() == defaults
            first.execute("SET NAMES utf8mb4 COLLATE C")
            assert first.execute(settings).fetchone() == defaults
            first.execute("SET character_set_connection = 'utf8'")
            first.execute("SET collation_connection = 'C'")
            first.execute("SET collation_connection = DEFAULT")
            first.execute("SET GLOBAL collation_server = 'C'")
            first.execute("SET NAMES utf8mb3 COLLATE C")
            for statement in [
                "SET character_set_client = 63",
                "SET character_set_connection = 'binary'",
                "SET character_set_results = 63",
                "SET character_set_filesystem = 63",
                "SET collation_connection = 63",
                "SET GLOBAL character_set_server = 63",
            ]:
                expect_error(first, statement, "22023")
            assert first.execute(settings).fetchone() == defaults
            for statement in [
                "SET NAMES binary",
                "SELECT _binary'x'",
                "SELECT _binary X'FF'",
                "SELECT CONVERT('a' USING binary)",
                "CREATE DATABASE bad CHARACTER SET binary",
                "CREATE TABLE bad(id INT PRIMARY KEY) CHARACTER SET binary",
                "CREATE TABLE bad(id INT PRIMARY KEY, s VARCHAR(4) CHARACTER SET binary)",
            ]:
                expect_error(first, statement, "0A000")
            assert first.execute("SELECT COLLATION('a'), 'straße' = 'STRASSE'").fetchone() == (
                "C", 0,
            )
            first.execute("CREATE DATABASE words CHARACTER SET utf8 COLLATE C")
            first.execute("CREATE TABLE words.raw_bytes(id INT PRIMARY KEY, b VARBINARY(4))")
            first.execute("INSERT INTO words.raw_bytes VALUES (1, X'FF00'), (2, X'FF0020')")
            first.execute("CREATE TABLE words.items(id BIGINT PRIMARY KEY, "
                          "name VARCHAR(12), code VARCHAR(4) COLLATE C)")
            first.execute("INSERT INTO words.items VALUES (1, 'straße', 'A'), (2, 'STRASSE', 'a')")
            first.execute("CREATE TABLE words.labels(id INT PRIMARY KEY) COLLATE C")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password, "words")) as client:
            raw = client.execute("SELECT b, CHARSET(b), COLLATION(b) FROM raw_bytes WHERE b = X'FF00'")
            assert raw.fetchall() == [(b"\xff\x00", None, "binary")]
            rows = client.execute("SELECT id FROM items WHERE name = 'strasse' ORDER BY id")
            assert rows.fetchall() == []
            assert client.execute("SELECT id FROM items WHERE name = 'straße'").fetchall() == [(1,)]
            assert client.execute("SELECT @@collation_server").fetchone() == ("C",)
            assert client.execute("SELECT id FROM items WHERE code = 'a'").fetchall() == [(2,)]
            expect_error(client, "ALTER TABLE labels ADD COLUMN invalid VARCHAR(4) CHARACTER SET binary", "0A000")
            expect_error(client, "ALTER TABLE labels ADD COLUMN invalid VARCHAR(4) COLLATE utf8_bin", "0A000")
            client.execute("ALTER TABLE labels ADD COLUMN code VARCHAR(4)")
            client.execute("ALTER TABLE labels ADD COLUMN name VARCHAR(12) COLLATE C")
            client.execute("INSERT INTO labels VALUES (1, 'A', 'straße'), (2, 'a', 'STRASSE')")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password, "words")) as client:
            assert client.execute("SELECT id FROM labels WHERE code = 'a'").fetchall() == [(2,)]
            assert client.execute("SELECT id * 2 FROM labels WHERE name = 'strasse' ORDER BY id").fetchall() == []
            assert client.execute("SELECT id * 2 FROM labels WHERE name = 'STRASSE'").fetchall() == [(4,)]
            assert client.execute("SELECT CHARSET(code), COLLATION(code), COLLATION(name) FROM labels WHERE id=1").fetchone() == (
                "utf8mb4", "C", "C",
            )


def run_c_ordering(binary, work):
    ordered = ["A", "Z", "a", "a ", "e\u0301", "é", "中", "😀"]
    password = secrets.token_hex(16)
    with server(binary, work / "c-order", password, work / "c-order.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client:
            assert client.execute("SELECT 'A' < 'a', 'A' COLLATE \"C\" < 'a', 'a' = 'a ', "
                                  "'e\u0301' = 'é', 'e' < 'é'").fetchone() == (1, 1, 0, 0, 1)
            client.execute("CREATE TABLE samples(id BIGINT PRIMARY KEY, s VARCHAR(32))")
            values = ",".join(f"({i},'{s}')" for i, s in enumerate(ordered[::-1] * 2))
            client.execute("INSERT INTO samples VALUES " + values + ",(16,NULL)")
            expect_error(client, "CREATE INDEX invalid_key ON samples(s)", "0A000")
            expected = [(None,)] + [(s,) for s in ordered for _ in range(2)]
            for suffix in ("", " COLLATE C", ' COLLATE "C"'):
                assert client.execute("SELECT s FROM samples ORDER BY s" + suffix).fetchall() == expected
            assert client.execute("SELECT DISTINCT s FROM samples ORDER BY s").fetchall() == expected[::2]
            assert client.execute("SELECT s, count(*) FROM samples GROUP BY s ORDER BY s").fetchall() == (
                [(None, 1)] + [(s, 2) for s in ordered]
            )
            assert client.execute("SELECT s, ROW_NUMBER() OVER (PARTITION BY s ORDER BY id) "
                                  "FROM samples ORDER BY s,id").fetchall() == (
                [(None, 1)] + [(s, n) for s in ordered for n in (1, 2)]
            )
            assert client.execute("SELECT s FROM samples WHERE s IN ('a', 'A') ORDER BY s").fetchall() == [
                ("A",), ("A",), ("a",), ("a",)
            ]
            assert client.execute("SELECT CHAR_LENGTH(s) FROM samples WHERE s = '猫'").fetchall() == []
            assert client.execute("SELECT CHAR_LENGTH(%s)", ("中😀",), prepare=True).fetchone() == (2,)
            expect_error(client, "SELECT CONVERT(X'410042' USING utf8)", "22000")
            for s in ordered + [None]:
                result = client.execute("SELECT s FROM samples WHERE s=%s", (s,), prepare=True)
                assert result.fetchall() == ([] if s is None else [(s,), (s,)])
            client.execute("CREATE TABLE letters(id INT PRIMARY KEY, a CHAR(2), b CHAR(6), t VARCHAR(10) BINARY)")
            client.execute("INSERT INTO letters VALUES (1,'a','a   ','a '),(2,'a','a\t ','a'),(3,'a','a\u00a0','a')")
            assert client.execute("SELECT a=b,a=t,COLLATION(t) FROM letters ORDER BY id").fetchall() == [
                (1, 0, "C"), (0, 1, "C"), (0, 1, "C"),
            ]


def run_delete_tag(binary, work):
    # Check the command tag as well as the row contents covered by transaction.modes.
    with server(binary, work / "delete-tag", None, work / "delete-tag.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)")
            cursor.execute("INSERT INTO events VALUES (3, 30)")
            cursor.execute("SET SESSION TRANSACTION READ WRITE")
            cursor.execute("SET TRANSACTION READ ONLY")
            expect_error(cursor, "DELETE FROM events WHERE id=3", '25006')
            cursor.execute("DELETE FROM events WHERE id=3")
            assert cursor.rowcount == 1


def run_row_lock_waits(binary, work):
    password = secrets.token_hex(16)

    def waiting(future):
        try:
            future.result(timeout=0.08)
        except TimeoutError:
            return
        raise AssertionError("conflicting write completed before the holder released its lock")

    with server(binary, work / "row-locks", password, work / "row-locks.log", stop=signal.SIGTERM) as port:
        with ExitStack() as resources:
            connections = [resources.enter_context(closing(connect(port, password))) for _ in range(3)]
            holder, waiter, observer = [resources.enter_context(c.cursor()) for c in connections]
            pool = resources.enter_context(ThreadPoolExecutor(max_workers=2))
            holder.execute("CREATE TABLE locked_rows(id BIGINT PRIMARY KEY, value BIGINT)")
            holder.execute("INSERT INTO locked_rows VALUES (1,10),(2,20)")
            waiter.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=15 WHERE id=1")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=25 WHERE id=2")
            def update_waiting_row():
                waiter.execute("UPDATE locked_rows SET value=value+1 WHERE id=%s", (1,), prepare=True)
                return waiter.rowcount

            update = pool.submit(update_waiting_row)
            waiting(update)
            holder.execute("COMMIT")
            assert update.result(timeout=5) == 1
            assert connections[1].info.transaction_status == TransactionStatus.INTRANS
            observer.execute("SELECT value FROM locked_rows ORDER BY id")
            assert observer.fetchall() == [(15,), (20,)]
            waiter.execute("SELECT value FROM locked_rows ORDER BY id")
            assert waiter.fetchall() == [(16,), (25,)]
            waiter.execute("COMMIT")
            observer.execute("SELECT value FROM locked_rows ORDER BY id")
            assert observer.fetchall() == [(16,), (25,)]

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=19 WHERE id=1")
            waiter.execute("SET ob_trx_lock_timeout=160000")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=26 WHERE id=2")
            waiter.execute("SAVEPOINT before_wait")
            started = time.monotonic()
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", '55P03')
            assert time.monotonic() - started >= 0.12
            waiter.execute("ROLLBACK TO SAVEPOINT before_wait")
            waiter.execute("COMMIT")
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == [(26,),]

            waiter.execute("SET ob_trx_lock_timeout=-1")
            waiter.execute("SET ob_query_timeout=160000")
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", '57014', "statement timeout")
            waiter.execute("SET ob_query_timeout=10000000")
            waiter.execute("SET ob_trx_timeout=500000")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=29 WHERE id=2")
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", '57014', "transaction timeout")
            waiter.execute("ROLLBACK")
            waiter.execute("SET ob_trx_timeout=86400000000")
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == [(26,),]
            holder.execute("ROLLBACK")

            holder.execute("CREATE UNIQUE INDEX locked_value ON locked_rows(value)")
            holder.execute("BEGIN")
            holder.execute("INSERT INTO locked_rows VALUES (3,30)")
            duplicate = pool.submit(
                expect_error, waiter, "INSERT INTO locked_rows VALUES (4,40),(5,30)", '23505'
            )
            waiting(duplicate)
            holder.execute("COMMIT")
            duplicate.result(timeout=5)
            observer.execute("SELECT id FROM locked_rows ORDER BY id")
            assert observer.fetchall() == [(1,), (2,), (3,)]

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=17 WHERE id=1")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=27 WHERE id=2")
            older = pool.submit(holder.execute, "UPDATE locked_rows SET value=28 WHERE id=2")
            waiting(older)
            expect_error(waiter, "UPDATE locked_rows SET value=18 WHERE id=1", '40P01')
            older.result(timeout=5)
            assert holder.rowcount == 1
            waiter.execute("ROLLBACK")
            holder.execute("COMMIT")
            observer.execute("SELECT value FROM locked_rows ORDER BY id")
            assert observer.fetchall() == [(17,), (28,), (30,)]

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=18 WHERE id=1")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=40 WHERE id=2")
            disconnected = pool.submit(waiter.execute, "UPDATE locked_rows SET value=19 WHERE id=1")
            waiting(disconnected)
            with socket.fromfd(connections[1].pgconn.socket, socket.AF_INET, socket.SOCK_STREAM) as fd:
                fd.shutdown(socket.SHUT_RDWR)
            try:
                disconnected.result(timeout=5)
            except psycopg.OperationalError:
                pass
            else:
                raise AssertionError("closed connection returned a result")
            observer.execute("SET ob_trx_lock_timeout=2000000")
            observer.execute("UPDATE locked_rows SET value=value+1 WHERE id=2")
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == [(29,),]
            holder.execute("ROLLBACK")


def run_unique_index_race(binary, work):
    password = secrets.token_hex(16)
    directory = work / "unique-index"
    log = work / "unique-index.log"
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, value BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 10), (2, 20), (3, NULL), (4, NULL)")
            cursor.execute("CREATE UNIQUE INDEX by_value ON events(value)")

        def claim(number):
            with closing(connect(port, password)) as client, client.cursor() as cursor:
                try:
                    cursor.execute("INSERT INTO events VALUES (%s, 30)", (number,))
                except psycopg.Error as error:
                    assert error.sqlstate == '23505', error
                    return None
                return number

        with ThreadPoolExecutor(max_workers=2) as pool:
            winners = [number for number in pool.map(claim, (7, 8)) if number is not None]
        assert len(winners) == 1

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == [(winners[0],),]
            expect_error(cursor, "INSERT INTO events VALUES (9, 30)", '23505')


def increment_with_retry(cursor):
    deadline = time.monotonic() + 10
    while True:
        try:
            cursor.execute("UPDATE events SET amount=amount+1 WHERE id=1")
        except psycopg.OperationalError as error:
            # The implicit transaction rolled back on these conflicts.
            # A disconnect or uncertain commit must fail the test.
            if error.sqlstate not in ('55P03', '40P01', '40001') or time.monotonic() >= deadline:
                raise
        else:
            assert cursor.rowcount == 1, cursor.rowcount
            return


def run_concurrent_clients(binary, work):
    primary = work / "concurrent-clients"
    password = secrets.token_hex(16)
    log = work / "concurrent-clients.log"
    with server(binary, primary, password, log) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 11), (2, 200)")
            cursor.execute("CREATE UNIQUE INDEX by_amount ON events(amount)")

    with server(binary, primary, password, log) as port:
        def increment(_):
            with closing(connect(port, password)) as client, client.cursor() as cursor:
                for _ in range(20):
                    increment_with_retry(cursor)

        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(increment, range(8)))
    with server(binary, primary, password, log) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id, amount FROM events ORDER BY id")
            assert cursor.fetchall() == [(1, 171), (2, 200)]
            cursor.execute("SELECT id FROM events WHERE amount=200")
            assert cursor.fetchall() == [(2,),]
            expect_error(cursor, "INSERT INTO events VALUES (7, 200)", '23505')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="seekdb-native-") as directory:
        binary = options.binary.resolve(strict=True)
        run_local_login(binary, Path(directory))
        run_password_login(binary, Path(directory))
        run_streamed_lobs(binary, Path(directory))
        run_error_fields(binary, Path(directory))
        run_database_login(binary, Path(directory))
        run_catalog(binary, Path(directory))
        run_delete_tag(binary, Path(directory))
        run_row_lock_waits(binary, Path(directory))
        run_prepared_statements(binary, Path(directory))
        run_char_defaults(binary, Path(directory))
        run_text_restart(binary, Path(directory))
        run_utf8_collations(binary, Path(directory))
        run_c_ordering(binary, Path(directory))
        run_unique_index_race(binary, Path(directory))
        run_concurrent_clients(binary, Path(directory))
    print("Native PostgreSQL login, streamed LOBs, catalog identity, command tags, "
          "row lock waits, prepared statements, unique index contention and concurrent writes passed")


if __name__ == "__main__":
    main()
