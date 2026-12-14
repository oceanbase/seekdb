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


def initialize(binary, directory):
    directory.mkdir(parents=True, exist_ok=True)
    if not (directory / "etc" / "seekdb.conf").is_file():
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        subprocess.run([binary, "init", f"--pg-port={port}"], cwd=directory,
                       capture_output=True, text=True, check=True, timeout=10)


@contextmanager
def server(binary, directory, password, log, stop=signal.SIGKILL):
    initialize(binary, directory)
    environment = os.environ.copy()
    if password is None:
        environment.pop("SEEKDB_ROOT_PASSWORD", None)
    else:
        environment["SEEKDB_ROOT_PASSWORD"] = password
    with log.open("w") as stderr:
        process = subprocess.Popen(
            [binary], cwd=directory, stderr=stderr,
            env=environment,
        )
        try:
            match = wait_for_log(process, log, r"listening on 127\.0\.0\.1:(\d+)")
            yield process, int(match[1])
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


def reject_start(binary, directory, password, reason):
    initialize(binary, directory)
    rejected = subprocess.run(
        [binary], cwd=directory, env={**os.environ, "SEEKDB_ROOT_PASSWORD": password},
        capture_output=True, text=True, timeout=10,
    )
    assert rejected.returncode and reason in rejected.stderr, rejected


def run_local_login(binary, work):
    directory = work / "local-login"
    log = work / "local-login.log"
    for password in (None, ""):
        with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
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


def run_startup_validation(binary, work):
    password = secrets.token_hex(16)
    directory = work / "startup-validation"
    log = work / "startup-validation.log"
    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        try:
            connect(port, "wrong-password").close()
        except psycopg.OperationalError as error:
            assert "authentication failed" in str(error), error
        else:
            raise AssertionError("invalid PostgreSQL password was accepted")
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT 1")
            assert cursor.fetchone() == (1,)
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, value BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 10)")

    wal = directory / "wal"
    saved_wal = work / "saved-wal"
    wal.rename(saved_wal)
    reject_start(binary, directory, password, "MissingWal")
    assert not wal.exists(), "recovery must leave the missing WAL directory absent"
    saved_wal.rename(wal)

    tablets = directory / "tablet"
    saved = work / "saved-tablets"
    tablets.rename(saved)
    reject_start(binary, directory, password, "NotFound")
    assert not tablets.exists(), "recovery must leave the missing tablet directory absent"
    saved.rename(tablets)

    metadata = tablets / "tablet" / "manifest"
    saved_metadata = work / "saved-tablet-metadata"
    metadata.rename(saved_metadata)
    reject_start(binary, directory, password, "NotFound")
    assert not metadata.exists(), "recovery must leave the missing tablet metadata absent"
    saved_metadata.rename(metadata)

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT value FROM events WHERE id=1")
            assert cursor.fetchall() == [(10,),]


def run_crash_with_open_transaction(binary, work):
    password = secrets.token_hex(16)
    directory = work / "open-transaction"
    log = work / "open-transaction.log"
    with ExitStack() as sessions:
        with server(binary, directory, password, log) as (_, port):
            writer = sessions.enter_context(closing(connect(port, password)))
            with writer.cursor() as cursor:
                cursor.execute("CREATE TABLE recovery(id BIGINT PRIMARY KEY, data LONGBLOB)")
                cursor.execute("INSERT INTO recovery VALUES (1, X'01')")
                cursor.execute("START TRANSACTION")
                # The row is larger than one WAL record and cannot remain in the redo buffer.
                payload = "ab" * (4 * 1024 * 1024)
                cursor.execute(f"INSERT INTO recovery VALUES (2, X'{payload}')")
                cursor.execute("SELECT id FROM recovery WHERE id=2")
                assert cursor.fetchall() == [(2,),]

    select = "SELECT id, data FROM recovery ORDER BY id"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute(select)
            assert cursor.fetchall() == [(1, b"\x01"),]
            cursor.execute("INSERT INTO recovery VALUES (2, X'02')")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute(select)
            assert cursor.fetchall() == [(1, b"\x01"), (2, b"\x02")]


def run_lob_after_recycling(binary, work):
    password = secrets.token_hex(16)
    directory = work / "recycled-lob"
    log = work / "recycled-lob.log"
    # Leave room for the encoded row while crossing a WAL segment boundary.
    payload = b"\x00\xff" * ((16 * 1024 * 1024 - 512) // 2)
    with server(binary, directory, password, log) as (process, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data LONGBLOB)")
            cursor.execute(f"INSERT INTO payloads VALUES (1, X'{payload.hex()}')")
            cursor.execute("INSERT INTO payloads VALUES (2, X'42')")
            wait_for_log(process, log, r"recycled WAL through [1-9]\d*")

    data = directory / "tablet" / "sstables"
    saved = work / "saved-lob-sstables"
    data.rename(saved)
    reject_start(binary, directory, password, "NotFound")
    assert not data.exists(), "recovery must leave the missing SSTable file absent"
    saved.rename(data)

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id, data FROM payloads ORDER BY id")
            assert cursor.fetchall() == [(1, payload), (2, b"B")]


def run_streamed_lobs(binary, work):
    password = secrets.token_hex(16)
    directory = work / "streamed-results"
    log = work / "streamed-results.log"
    payload = b"\x00\xff" * (4 * 1024 * 1024)
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data LONGBLOB)")
            literal = "X'" + payload.hex() + "'"
            for number in range(1, 4):
                cursor.execute(f"INSERT INTO payloads VALUES ({number}, {literal})")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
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
    else:
        raise AssertionError(f"expected PostgreSQL SQLSTATE {code} executing {sql}")


def run_databases(binary, work):
    password = secrets.token_hex(16)
    directory = work / "databases"
    log = work / "databases.log"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as admin, admin.cursor() as ddl:
            ddl.execute("CREATE DATABASE app")
            ddl.execute("CREATE DATABASE app_next")
            expect_error(ddl, "CREATE DATABASE app", '42P04')
            ddl.execute("CREATE DATABASE IF NOT EXISTS app")
            ddl.execute("CREATE TABLE app.events(id BIGINT PRIMARY KEY, value BIGINT)")
            ddl.execute("CREATE TABLE app.archive(id BIGINT PRIMARY KEY)")
            ddl.execute("CREATE TABLE app_next.events(id BIGINT PRIMARY KEY, value BIGINT)")
            ddl.execute("CREATE UNIQUE INDEX event_value ON app.events(value)")
            ddl.execute("INSERT INTO app_next.events VALUES (1, 20)")
            ddl.execute("USE app")
            ddl.execute("INSERT INTO events VALUES (1, 10)")
            ddl.execute("INSERT INTO archive VALUES (7)")
            with closing(connect(port, password, "app")) as app, app.cursor() as reader:
                reader.execute("SELECT value FROM events WHERE id=1")
                assert reader.fetchall() == [(10,),]
                reader.execute("USE app_next")
                reader.execute("SELECT value FROM events WHERE id=1")
                assert reader.fetchall() == [(20,),]

                reader.execute("USE app")
                reader.execute("START TRANSACTION")
                reader.execute("UPDATE events SET value=11 WHERE id=1")
                expect_error(ddl, "DROP DATABASE app", '55P03')
                reader.execute("ROLLBACK")

                reader.execute("START TRANSACTION")
                reader.execute("SELECT id FROM events WHERE value=10")
                assert reader.fetchall() == [(1,),]
                ddl.execute("DROP DATABASE app")
                expect_error(ddl, "USE app", '3D000')
                reader.execute("SELECT id FROM archive WHERE id=7")
                assert reader.fetchall() == [(7,),]
                reader.execute("SELECT id FROM events WHERE value=10")
                assert reader.fetchall() == [(1,),]
                reader.execute("ROLLBACK")
                expect_error(reader, "SELECT id FROM events", '3D000')

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        try:
            connect(port, password, "app").close()
        except psycopg.Error as error:
            assert 'does not exist' in str(error), error
        else:
            raise AssertionError("a dropped database was accepted at login")
        with closing(connect(port, password, "app_next")) as client, client.cursor() as cursor:
            cursor.execute("SELECT value FROM events WHERE id=1")
            assert cursor.fetchall() == [(20,),]
            cursor.execute("CREATE DATABASE app")
            cursor.execute("USE app")
            expect_error(cursor, "SELECT id FROM events", '42P01')
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY)")
            cursor.execute("INSERT INTO events VALUES (1)")


def run_catalog(binary, work):
    directory = work / "catalog"
    log = work / "catalog.log"
    lookup = "SELECT oid, relnamespace, relkind FROM pg_class WHERE relname = %s"
    query = "SELECT payload FROM public.renamed_events WHERE id = %s"
    update = "UPDATE public.renamed_events SET payload = 'stale' WHERE id = %s"
    with server(binary, directory, None, log) as (_, port):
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

    with server(binary, directory, None, log, stop=signal.SIGTERM) as (_, port):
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


def run_column_changes(binary, work):
    directory = work / "column-changes"
    log = work / "column-changes.log"
    select = "SELECT id, payload, score FROM public.events ORDER BY id"
    with server(binary, directory, None, log) as (_, port):
        with closing(connect(port, "")) as client, closing(connect(port, "")) as old:
            client.execute("CREATE TABLE public.events (id BIGINT PRIMARY KEY, payload VARCHAR(30) NOT NULL)")
            client.execute("INSERT INTO public.events VALUES (1, 'old')")
            point_read = "SELECT payload FROM events WHERE id=1"
            assert client.execute(point_read).fetchone() == ("old",)
            old.execute("SET TRANSACTION READ ONLY, ISOLATION LEVEL REPEATABLE READ")
            old.execute("START TRANSACTION")
            assert old.execute("SELECT * FROM public.events").fetchall() == [(1, "old")]

            client.execute("ALTER TABLE public.events ADD COLUMN score BIGINT NOT NULL DEFAULT 7")
            assert client.execute(select).fetchall() == [(1, "old", 7)]
            client.execute("INSERT INTO public.events VALUES (2, 'new', 19)")
            client.execute("INSERT INTO public.events (id, payload) VALUES (3, 'default')")
            assert client.execute(select).fetchall() == [
                (1, "old", 7), (2, "new", 19), (3, "default", 7),
            ]
            client.execute("CREATE INDEX by_score ON public.events(score)")
            with client.cursor() as cursor:
                expect_error(cursor, "ALTER TABLE public.events ADD COLUMN score BIGINT", "42701")
                expect_error(cursor, "ALTER TABLE public.events DROP COLUMN missing", "42703")
                expect_error(cursor, "ALTER TABLE public.events DROP COLUMN id", "0A000")
                expect_error(cursor, "ALTER TABLE public.events ADD COLUMN invalid BIGINT NOT NULL", "0A000")
            client.execute("ALTER TABLE public.events ADD COLUMN indexed BIGINT DEFAULT 12")
            client.execute("CREATE INDEX by_indexed ON public.events(indexed)")
            client.execute("ALTER TABLE public.events DROP COLUMN indexed")
            with client.cursor() as cursor:
                expect_error(cursor, "DROP INDEX by_indexed ON public.events", "42704")
            client.execute("ALTER TABLE public.events DROP COLUMN payload")
            assert client.execute("SELECT * FROM public.events ORDER BY id").fetchall() == [
                (1, 7), (2, 19), (3, 7),
            ]
            with client.cursor() as cursor:
                expect_error(cursor, point_read, "42703")
            client.execute("ALTER TABLE public.events ADD COLUMN payload BIGINT")
            client.execute("INSERT INTO public.events VALUES (4, 8, 44)")
            client.execute("UPDATE public.events SET score = 9 WHERE id = 1")
            assert old.execute(point_read).fetchone() == ("old",)
            old.execute("ROLLBACK")
            assert client.execute(point_read).fetchone() == (None,)
            assert client.execute("SELECT id FROM public.events WHERE score = 19").fetchall() == [(2,)]
            assert client.execute(select).fetchall() == [
                (1, None, 9), (2, None, 19), (3, None, 7), (4, 44, 8),
            ]

    with server(binary, directory, None, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, "")) as client:
            assert client.execute(select).fetchall() == [
                (1, None, 9), (2, None, 19), (3, None, 7), (4, 44, 8),
            ]
            client.execute("DELETE FROM public.events WHERE id = 2")
            assert client.execute("SELECT id FROM public.events WHERE score = 19").fetchall() == []


def run_prepared_statements(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "prepared", password, work / "prepared.log", stop=signal.SIGTERM) as (_, port):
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
    with server(binary, work / "char-defaults", password, work / "char-defaults.log") as (_, port):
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


def run_utf8_collations(binary, work):
    password = secrets.token_hex(16)
    directory = work / "collations"
    log = work / "collations.log"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as first, closing(connect(port, password)) as second:
            settings = ("SELECT @@character_set_client, @@character_set_connection, "
                        "@@character_set_results, @@character_set_filesystem, @@collation_connection")
            assert first.execute(settings).fetchone() == (45, 45, 45, 45, 45)
            first.execute("SET character_set_results = NULL")
            first.execute("SET NAMES utf8mb4 COLLATE utf8mb4_bin")
            assert first.execute(settings).fetchone() == (45, 45, 45, 45, 46)
            assert first.execute("SELECT 'a' = 'A'").fetchone() == (0,)
            assert second.execute("SELECT 'a' = 'A'").fetchone() == (1,)
            first.execute("SET character_set_connection = 'utf8'")
            assert first.execute("SELECT 'a' = 'A'").fetchone() == (1,)
            first.execute("SET collation_connection = 'utf8_bin'")
            assert first.execute("SELECT 'a' = 'A'").fetchone() == (0,)
            first.execute("SET NAMES utf8 COLLATE utf8_unicode_ci")
            for statement in [
                "SET character_set_client = 63",
                "SET character_set_connection = 'binary'",
                "SET character_set_results = 63",
                "SET character_set_filesystem = 63",
                "SET collation_connection = 63",
                "SET GLOBAL character_set_server = 63",
            ]:
                expect_error(first, statement, "22023")
            assert first.execute(settings).fetchone() == (45, 45, 45, 45, 224)
            for statement in [
                "SET NAMES utf8 COLLATE binary",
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
                "utf8mb4_unicode_ci", 1,
            )
            first.execute("CREATE DATABASE words CHARACTER SET utf8 COLLATE utf8_unicode_ci")
            first.execute("CREATE TABLE words.raw_bytes(id INT PRIMARY KEY, b VARBINARY(4))")
            first.execute("INSERT INTO words.raw_bytes VALUES (1, X'FF00'), (2, X'FF0020')")
            first.execute("CREATE TABLE words.items(id BIGINT PRIMARY KEY, "
                          "name VARCHAR(12), code VARCHAR(4) COLLATE utf8_bin)")
            first.execute("INSERT INTO words.items VALUES (1, 'straße', 'A'), (2, 'STRASSE', 'a')")
            first.execute("CREATE TABLE words.labels(id INT PRIMARY KEY) COLLATE utf8_bin")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password, "words")) as client:
            raw = client.execute("SELECT b, CHARSET(b), COLLATION(b) FROM raw_bytes WHERE b = X'FF00'")
            assert raw.fetchall() == [(b"\xff\x00", None, "binary")]
            rows = client.execute("SELECT id FROM items WHERE name = 'strasse' ORDER BY id")
            assert rows.fetchall() == [(1,), (2,)]
            assert client.execute("SELECT id FROM items WHERE code = 'a'").fetchall() == [(2,)]
            expect_error(client, "ALTER TABLE labels ADD COLUMN invalid VARCHAR(4) CHARACTER SET binary", "0A000")
            client.execute("ALTER TABLE labels ADD COLUMN code VARCHAR(4)")
            client.execute("ALTER TABLE labels ADD COLUMN name VARCHAR(12) COLLATE utf8_unicode_ci")
            client.execute("INSERT INTO labels VALUES (1, 'A', 'straße'), (2, 'a', 'STRASSE')")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password, "words")) as client:
            assert client.execute("SELECT id FROM labels WHERE code = 'a'").fetchall() == [(2,)]
            assert client.execute("SELECT id * 2 FROM labels WHERE name = 'strasse' ORDER BY id").fetchall() == [
                (2,), (4,),
            ]
            assert client.execute("SELECT CHARSET(code), COLLATION(code), COLLATION(name) FROM labels WHERE id=1").fetchone() == (
                "utf8mb4", "utf8mb4_bin", "utf8mb4_unicode_ci",
            )


def run_transaction_modes(binary, work):
    password = secrets.token_hex(16)
    directory = work / "transaction-modes"
    log = work / "transaction-modes.log"
    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with ExitStack() as sessions:
            reader = sessions.enter_context(closing(connect(port, password)))
            writer = sessions.enter_context(closing(connect(port, password)))
            read = sessions.enter_context(reader.cursor())
            write = sessions.enter_context(writer.cursor())
            write.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)")
            write.execute("INSERT INTO events VALUES (1, 10)")
            select = "SELECT amount FROM events WHERE id=1"

            read.execute("SET TRANSACTION READ ONLY, ISOLATION LEVEL REPEATABLE READ")
            read.execute("START TRANSACTION")
            read.execute(select)
            assert read.fetchall() == [(10,),]
            write.execute("UPDATE events SET amount=20 WHERE id=1")
            read.execute(select)
            assert read.fetchall() == [(10,),]
            expect_error(read, "SET TRANSACTION READ WRITE", '25001')
            expect_error(read, "SELECT 1", "25P02")
            read.execute("ROLLBACK")
            read.execute("SET TRANSACTION READ ONLY, ISOLATION LEVEL REPEATABLE READ")
            read.execute("BEGIN")
            read.execute("SAVEPOINT read_only")
            expect_error(read, "UPDATE events SET amount=0 WHERE id=99", '25006')
            read.execute("ROLLBACK TO SAVEPOINT read_only")
            expect_error(read, "INSERT INTO events VALUES (2, 20)", '25006')
            read.execute("ROLLBACK")

            read.execute("SET SESSION TRANSACTION READ ONLY, ISOLATION LEVEL READ COMMITTED")
            read.execute("START TRANSACTION")
            read.execute(select)
            assert read.fetchall() == [(20,),]
            write.execute("START TRANSACTION")
            write.execute("UPDATE events SET amount=30 WHERE id=1")
            read.execute(select)
            assert read.fetchall() == [(20,),]
            write.execute("COMMIT")
            read.execute(select)
            assert read.fetchall() == [(30,),]
            read.execute("SET SESSION TRANSACTION READ WRITE")
            expect_error(read, "DELETE FROM events WHERE id=99", '25006')
            read.execute("COMMIT")
            read.execute("INSERT INTO events VALUES (2, 20)")

            read.execute("SET SESSION TRANSACTION READ ONLY")
            read.execute("SET TRANSACTION READ WRITE")
            read.execute("INSERT INTO events VALUES (3, 30)")
            expect_error(read, "INSERT INTO events VALUES (4, 40)", '25006')
            expect_error(read, "DROP TABLE events", '25006')
            read.execute("SELECT id, amount FROM events ORDER BY id")
            assert read.fetchall() == [(1, 30), (2, 20), (3, 30)]

            read.execute("SET SESSION TRANSACTION READ WRITE")
            read.execute("SET TRANSACTION READ ONLY")
            expect_error(read, "DELETE FROM events WHERE id=3", '25006')
            read.execute("DELETE FROM events WHERE id=3")
            assert read.rowcount == 1

            read.execute("SET autocommit=0")
            read.execute("SET SESSION TRANSACTION READ ONLY")
            expect_error(read, "DELETE FROM events WHERE id=2", '25006')
            read.execute("SET SESSION TRANSACTION READ WRITE")
            expect_error(read, "CREATE TABLE blocked(id BIGINT PRIMARY KEY)", '25006')
            read.execute("CREATE TABLE allowed(id BIGINT PRIMARY KEY)")


def run_row_lock_waits(binary, work):
    password = secrets.token_hex(16)

    def waiting(future):
        try:
            future.result(timeout=0.08)
        except TimeoutError:
            return
        raise AssertionError("conflicting write completed before the holder released its lock")

    with server(binary, work / "row-locks", password, work / "row-locks.log", stop=signal.SIGTERM) as (_, port):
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


def run_index_lifecycle(binary, work):
    password = secrets.token_hex(16)
    directory = work / "index-lifecycle"
    log = work / "index-lifecycle.log"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, value BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 10), (2, 20)")
            cursor.execute("CREATE INDEX by_value ON events(value)")
            with closing(connect(port, password)) as other, other.cursor() as writer:
                writer.execute("START TRANSACTION")
                writer.execute("UPDATE events SET value=11 WHERE id=1")
                expect_error(cursor, "DROP INDEX by_value ON events", '55P03')
                writer.execute("ROLLBACK")
            cursor.execute("DROP INDEX BY_VALUE ON events")
            expect_error(cursor, "DROP INDEX by_value ON events", '42704')
            cursor.execute("UPDATE events SET value=30 WHERE id=2")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE INDEX by_value ON events(value)")
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == [(2,),]
            cursor.execute("SELECT id FROM events WHERE value=20")
            assert cursor.fetchall() == []


def run_unique_index(binary, work):
    password = secrets.token_hex(16)
    directory = work / "unique-index"
    log = work / "unique-index.log"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, value BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 10), (2, 10), (3, NULL), (4, NULL)")
            ddl = "CREATE UNIQUE INDEX by_value ON events(value)"
            expect_error(cursor, ddl, '23505')
            cursor.execute("UPDATE events SET value=20 WHERE id=2")
            cursor.execute(ddl)
            expect_error(cursor, "UPDATE events SET value=10 WHERE id=2", '23505')
            expect_error(cursor, "INSERT INTO events VALUES (5, 50), (6, 10)", '23505')
            cursor.execute("SELECT id FROM events WHERE value=20")
            assert cursor.fetchall() == [(2,),]
            cursor.execute("SELECT id FROM events WHERE value=50")
            assert cursor.fetchall() == []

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

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == [(winners[0],),]
            expect_error(cursor, "INSERT INTO events VALUES (9, 30)", '23505')
            cursor.execute("START TRANSACTION")
            cursor.execute("SAVEPOINT before_transfer")
            cursor.execute("DELETE FROM events WHERE value=30")
            cursor.execute("INSERT INTO events VALUES (9, 30)")
            cursor.execute("ROLLBACK TO SAVEPOINT before_transfer")
            cursor.execute("COMMIT")
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == [(winners[0],),]
            cursor.execute("DROP INDEX by_value ON events")
            cursor.execute("INSERT INTO events VALUES (9, 30)")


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


def run(binary, work):
    primary = work / "primary"
    password = secrets.token_hex(16)
    log = work / "server.log"
    payload = b"\x00\xff" * (512 * 1024)

    with server(binary, primary, password, log) as (process, port):
        with ExitStack() as sessions:
            client = sessions.enter_context(closing(connect(port, password)))
            reader = sessions.enter_context(closing(connect(port, password)))
            cursor = sessions.enter_context(client.cursor())
            old = sessions.enter_context(reader.cursor())
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 10)")
            cursor.execute("START TRANSACTION")
            cursor.execute("SAVEPOINT before_insert")
            cursor.execute("INSERT INTO events VALUES (9, 90)")
            cursor.execute("ROLLBACK TO SAVEPOINT before_insert")
            cursor.execute("INSERT INTO events VALUES (2, 200)")
            cursor.execute("COMMIT")
            cursor.execute("CREATE UNIQUE INDEX by_amount ON events(amount)")
            cursor.execute("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data LONGBLOB)")
            old.execute("START TRANSACTION")
            old.execute("SELECT amount FROM events WHERE id=1")
            assert old.fetchall() == [(10,),]
            cursor.execute("UPDATE events SET amount=11 WHERE id=1")
            literal = "X'" + payload.hex() + "'"
            for number in range(1, 21):
                cursor.execute(f"INSERT INTO payloads VALUES ({number}, {literal})")
            wait_for_log(process, log, r"recycled WAL through [1-9]\d*")
            old.execute("SELECT id FROM events WHERE amount=10")
            assert old.fetchall() == [(1,),]
            old.execute("INSERT INTO events VALUES (90, 900)")
            old.execute("SAVEPOINT before_duplicate")
            expect_error(old, "INSERT INTO events VALUES (91, 200)", '23505')
            old.execute("ROLLBACK TO SAVEPOINT before_duplicate")
            old.execute("SELECT id FROM events WHERE amount=900")
            assert old.fetchall() == [(90,),]
            expect_error(old, "UPDATE events SET amount=100 WHERE id=1", '40001')
            old.execute("ROLLBACK")
            old.execute("SELECT id, amount FROM events ORDER BY id")
            assert old.fetchall() == [(1, 11), (2, 200)]

    with server(binary, primary, password, log) as (_, port):
        def increment(_):
            with closing(connect(port, password)) as client, client.cursor() as cursor:
                for _ in range(20):
                    increment_with_retry(cursor)

        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(increment, range(8)))
    with server(binary, primary, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id, amount FROM events ORDER BY id")
            assert cursor.fetchall() == [(1, 171), (2, 200)]
            cursor.execute("SELECT id FROM events WHERE amount=200")
            assert cursor.fetchall() == [(2,),]
            expect_error(cursor, "INSERT INTO events VALUES (7, 200)", '23505')
            cursor.execute("SELECT data FROM payloads WHERE id=20")
            assert cursor.fetchall() == [(payload,),]
            cursor.execute("INSERT INTO events VALUES (3, 30)")

    with ExitStack() as sessions:
        with server(binary, primary, password, log, stop=signal.SIGTERM) as (_, port):
            client = sessions.enter_context(closing(connect(port, password)))
            with client.cursor() as cursor:
                cursor.execute("START TRANSACTION")
                cursor.execute("INSERT INTO events VALUES (4, 40)")

    with server(binary, primary, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id, amount FROM events ORDER BY id")
            assert cursor.fetchall() == [(1, 171), (2, 200), (3, 30)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="seekdb-native-") as directory:
        binary = options.binary.resolve(strict=True)
        run_local_login(binary, Path(directory))
        run_startup_validation(binary, Path(directory))
        run_crash_with_open_transaction(binary, Path(directory))
        run_streamed_lobs(binary, Path(directory))
        run_lob_after_recycling(binary, Path(directory))
        run_databases(binary, Path(directory))
        run_catalog(binary, Path(directory))
        run_column_changes(binary, Path(directory))
        run_transaction_modes(binary, Path(directory))
        run_row_lock_waits(binary, Path(directory))
        run_prepared_statements(binary, Path(directory))
        run_char_defaults(binary, Path(directory))
        run_utf8_collations(binary, Path(directory))
        run_index_lifecycle(binary, Path(directory))
        run_unique_index(binary, Path(directory))
        run(binary, Path(directory))
    print("Native PostgreSQL startup validation, open-transaction crash, streamed LOBs, database "
          "namespaces, catalog identity, column changes, transaction modes, row lock waits, prepared statements, index lifecycle, savepoints, concurrent writes, "
          "WAL recycling with a near-limit LOB, single-node recovery, and shutdown passed")


if __name__ == "__main__":
    main()
