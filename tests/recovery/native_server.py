"""Exercise the release server over the PostgreSQL protocol and across SIGKILL."""

import argparse
from collections import Counter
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

    metadata = tablets / "data"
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


def replica(binary, action, primary, standby):
    return subprocess.run([binary, "replica", action, primary, standby],
                          capture_output=True, text=True, timeout=60)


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
            read.execute("SET TRANSACTION READ ONLY")
            read.execute("BEGIN")
            read.execute("SAVEPOINT ddl_guard")
            expect_error(read, "CREATE TABLE forbidden(id int)", "25006")
            read.execute("ROLLBACK TO SAVEPOINT ddl_guard")
            expect_error(read, "INSERT INTO allowed VALUES (1)", "25006")
            read.execute("ROLLBACK")
            read.execute("SET TRANSACTION READ ONLY")
            expect_error(read, "CREATE TABLE forbidden(id int)", "25006")
            read.execute("CREATE TABLE once_only(id int)")
            read.execute("SET SESSION TRANSACTION READ ONLY")
            read.execute("SET TRANSACTION READ WRITE")
            read.execute("DROP TABLE once_only")
            expect_error(read, "DROP TABLE allowed", "25006")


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


def index_columns(cursor, index):
    # Follow psql's catalog lookup so OID allocation can change across restarts.
    cursor.execute(f"""SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c
                       LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                       WHERE c.relname OPERATOR(pg_catalog.~) '^({index})$' COLLATE pg_catalog.default
                       AND pg_catalog.pg_table_is_visible(c.oid) ORDER BY 2, 3""")
    oid = int(cursor.fetchone()[0])
    cursor.execute(f"""SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
                       CASE WHEN a.attnum <= (SELECT i.indnkeyatts FROM pg_catalog.pg_index i
                       WHERE i.indexrelid = '{oid}') THEN 'yes' ELSE 'no' END AS is_key,
                       pg_catalog.pg_get_indexdef(a.attrelid, a.attnum, TRUE) AS indexdef, a.attstorage,
                       CASE WHEN a.attstattarget=-1 THEN NULL ELSE a.attstattarget END AS attstattarget
                       FROM pg_catalog.pg_attribute a
                       WHERE a.attrelid = '{oid}' AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum""")
    return cursor.fetchall()


def run_ddl_constraints(binary, work):
    directory = work / "ddl-constraints"
    log = work / "ddl-constraints.log"
    password = secrets.token_hex(16)
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("BEGIN")
            cursor.execute("CREATE TABLE staged(id int)")
            cursor.execute("INSERT INTO staged VALUES (1), (2)")
            cursor.execute("CREATE TABLE copied AS SELECT * FROM staged")
            cursor.execute("INSERT INTO copied VALUES (3)")
            cursor.execute("SELECT id FROM staged ORDER BY id")
            assert cursor.fetchall() == [(1,), (2,)]
            with closing(connect(port, password)) as other, other.cursor() as observer:
                expect_error(observer, "SELECT * FROM copied", "42P01")
            cursor.execute("COMMIT")
            cursor.execute("BEGIN")
            cursor.execute("CREATE TABLE discarded AS SELECT * FROM copied")
            cursor.execute("ROLLBACK")
            expect_error(cursor, "SELECT * FROM discarded", "42P01")
            cursor.execute("CREATE TABLE coords(x int, y int)")
            cursor.execute("CREATE TABLE units(id int)")
            cursor.execute("CREATE TABLE points(label text, p coords, u units)")
            cursor.execute("INSERT INTO points VALUES ('point', ROW(3,4), ROW(7))")
            messages = []

            def collect_notice(diag):
                messages.append(diag.message_primary)

            client.add_notice_handler(collect_notice)
            cursor.execute("""DO $$
                DECLARE point points; saved coords; copy record;
                BEGIN
                  point := t FROM points t WHERE label = 'point';
                  saved = point.p;
                  SELECT * INTO copy FROM points WHERE label = 'point';
                  RAISE NOTICE 'before % / %', point, saved;
                  ALTER TABLE coords DROP COLUMN x;
                  ALTER TABLE units DROP COLUMN id;
                  RAISE NOTICE 'after % / % / %', point, saved, copy;
                END;
            $$""")
            client.remove_notice_handler(collect_notice)
            assert messages == ['before (point,"(3,4)","(7)") / (3,4)',
                                'after (point,"(4)","()") / (4) / (point,"(4)","()")']
            cursor.execute("INSERT INTO points VALUES ('next', ROW(5), ROW())")
            expect_error(cursor, """DO $$ DECLARE p record;
                BEGIN
                  ALTER TABLE coords DROP COLUMN y;
                  ALTER TABLE units DROP COLUMN missing;
                END; $$""", "42703")
            cursor.execute("SELECT (p).y FROM points ORDER BY label")
            assert cursor.fetchall() == [(5,), (4,)]
            cursor.execute("CREATE TABLE transient_rows(id int)")
            cursor.execute("CREATE UNIQUE INDEX transient_key ON transient_rows(id)")
            cursor.execute("INSERT INTO transient_rows VALUES (5)")
            cursor.execute("ALTER TABLE transient_rows SET UNLOGGED")
            cursor.execute("BEGIN")
            cursor.execute("ALTER TABLE transient_rows SET LOGGED")
            cursor.execute("ROLLBACK")
            cursor.execute("SELECT * FROM transient_rows")
            assert cursor.fetchall() == [(5,)]
            cursor.execute("CREATE UNLOGGED TABLE durable_rows(id int)")
            cursor.execute("INSERT INTO durable_rows VALUES (9)")
            cursor.execute("ALTER TABLE durable_rows SET LOGGED")
            cursor.execute("CREATE TABLE source_row(n int)")
            cursor.execute("CREATE VIEW source_view AS SELECT '(31)'::source_row AS datum")
            cursor.execute("BEGIN")
            cursor.execute("DROP VIEW source_view")
            cursor.execute("ALTER TABLE source_row ADD m int DEFAULT 4")
            cursor.execute("ROLLBACK")
            cursor.execute("SELECT datum FROM source_view")
            assert cursor.fetchall() == [("(31)",)]
            cursor.execute("ALTER TABLE source_row ADD m int")
            expect_error(cursor, "ALTER TABLE source_row ADD z int DEFAULT 4", "0A000")
            expect_error(cursor, "ALTER TABLE source_row ADD z int GENERATED ALWAYS AS (n) STORED", "0A000")
            expect_error(cursor, "DROP TABLE source_row", "2BP01")
            cursor.execute("CREATE VIEW origin AS SELECT 'a' AS tag")
            cursor.execute("CREATE TYPE wrapper AS (item origin, n int)")
            cursor.execute("CREATE TABLE captures(payload wrapper, direct origin)")
            cursor.execute("INSERT INTO captures VALUES (ROW(ROW('old'), 1), ROW('plain'))")
            expect_error(cursor, "DROP VIEW origin", "2BP01")
            expect_error(cursor, "DROP TYPE wrapper", "2BP01")
            replace = "CREATE OR REPLACE VIEW origin AS SELECT 'b' AS tag, 2 AS seq"
            cursor.execute("BEGIN")
            cursor.execute(replace)
            cursor.execute("SELECT direct, payload FROM captures")
            assert cursor.fetchall() == [('(plain,)', '("(old,)",1)')]
            cursor.execute("ROLLBACK")
            cursor.execute("SELECT direct, payload FROM captures")
            assert cursor.fetchall() == [('(plain)', '("(old)",1)')]
            cursor.execute(replace)
            expect_error(cursor, "INSERT INTO captures VALUES (ROW(ROW('bad'), 2), NULL)", "22P02")
            expect_error(cursor, "CREATE OR REPLACE VIEW origin AS SELECT 'c' AS tag", "42P16")
            cursor.execute("INSERT INTO captures VALUES (ROW(ROW('new', 5), 2), ROW('later', 6))")
            expect_error(cursor, "CREATE TABLE rejected(amount int DEFAULT (sum (amount)))", "42703")
            expect_error(cursor, "CREATE TABLE rejected(amount int DEFAULT (sum (42)))", "0A000")
            expect_error(cursor, "CREATE TABLE rejected(amount int DEFAULT (SELECT 1))", "0A000")
            expect_error(cursor, "CREATE TABLE rejected(amount int DEFAULT (generate_series (2,4)))", "0A000")
            expect_error(cursor, 'CREATE TABLE rejected(a int) WITH ("FillFactor" = 5)', "42704")
            expect_error(cursor, "CREATE TABLE rejected(a int) WITH (oids = true)", "0A000")
            cursor.execute("CREATE DOMAIN score_domain AS int")
            cursor.execute("CREATE TABLE ratings(score_domain score_domain)")
            cursor.execute("CREATE TABLE unrelated(score_domain text)")
            cursor.execute("INSERT INTO ratings VALUES (7)")
            expect_error(cursor, "DROP DOMAIN score_domain", "2BP01")
            cursor.execute("BEGIN")
            cursor.execute("DROP DOMAIN score_domain CASCADE")
            cursor.execute("ROLLBACK")
            cursor.execute("SELECT score_domain FROM ratings")
            assert cursor.fetchall() == [(7,)]
            cursor.execute("CREATE TABLE sales(amount money) PARTITION BY LIST(amount)")
            cursor.execute("CREATE TABLE ten PARTITION OF sales FOR VALUES IN (10)")
            expect_error(cursor, "CREATE TABLE ten_again PARTITION OF sales FOR VALUES IN ('10.00')", "42P17")
            cursor.execute("INSERT INTO sales VALUES (10), ('10.00')")
            cursor.execute("SELECT amount FROM ten")
            assert cursor.fetchall() == [("$10.00",), ("$10.00",)]
            cursor.execute("DROP TABLE sales")
            cursor.execute("CREATE TABLE classifications(flag boolean) PARTITION BY LIST (flag)")
            expect_error(cursor, "CREATE TABLE invalid_flag PARTITION OF classifications FOR VALUES IN (42)", "42804")
            cursor.execute("CREATE TABLE zones(code bigint, label text) PARTITION BY LIST(code)")
            cursor.execute("CREATE TABLE east PARTITION OF zones FOR VALUES IN ('001')")
            expect_error(cursor, "CREATE TABLE duplicate_code PARTITION OF zones FOR VALUES IN (1)", "42P17")
            cursor.execute("INSERT INTO zones VALUES (1, 'ok')")
            cursor.execute("SELECT * FROM east")
            assert cursor.fetchall() == [(1, "ok")]
            cursor.execute("BEGIN")
            cursor.execute("CREATE FUNCTION bump(i int) RETURNS int AS $$ SELECT i + 1; $$ LANGUAGE sql")
            cursor.execute("ROLLBACK")
            cursor.execute("CREATE FUNCTION bump(i int) RETURNS int AS $$ SELECT i + 4; $$ LANGUAGE sql IMMUTABLE")
            cursor.execute("CREATE TABLE shifted(value int, k int) PARTITION BY RANGE(bump(k))", prepare=True)
            cursor.execute("/* partition */ CREATE TABLE shifted_leaf PARTITION OF shifted FOR VALUES FROM (4) TO (10)", prepare=True)
            cursor.execute("INSERT INTO shifted VALUES (11,2)")
            expect_error(cursor, "INSERT INTO shifted VALUES (3,6)", "23514")
            expect_error(cursor, "DROP FUNCTION bump(int)", "2BP01")
            cursor.execute("CREATE TABLE busy(k int) PARTITION BY LIST(k)")
            cursor.execute("""CREATE FUNCTION try_attach() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    EXECUTE 'CREATE TABLE blue PARTITION OF busy FOR VALUES IN (7)';
                    RETURN NULL;
                END $$""")
            cursor.execute("""CREATE TRIGGER guard BEFORE INSERT ON busy
                              FOR EACH STATEMENT EXECUTE PROCEDURE try_attach()""")
            try:
                cursor.execute("INSERT INTO busy(k) VALUES (7)")
            except psycopg.Error as error:
                assert error.sqlstate == "0A000", error
                assert "CREATE TABLE blue PARTITION OF busy FOR VALUES IN (7)" in error.diag.context
                assert "try_attach() line 3" in error.diag.context
            else:
                raise AssertionError("trigger changed the routing of a running INSERT")
            expect_error(cursor, "SELECT * FROM blue", "42P01")
            cursor.execute("DROP TABLE busy")
            cursor.execute("DROP FUNCTION try_attach()")
            cursor.execute("CREATE TABLE pair_partition(a int, b int) PARTITION BY LIST ((row(a,b)::pair_partition))")
            cursor.execute("CREATE TABLE first_pair PARTITION OF pair_partition FOR VALUES IN ('(1,2)'::pair_partition)")
            cursor.execute("CREATE TABLE second_pair PARTITION OF pair_partition FOR VALUES IN ('(1,3)'::pair_partition)")
            expect_error(cursor, "CREATE TABLE duplicate_pair PARTITION OF pair_partition FOR VALUES IN ('(01,2)')", "42P17")
            cursor.execute("INSERT INTO pair_partition VALUES (1,2), (1,3)")
            cursor.execute("CREATE TABLE coordinate_partition(x int, y int) PARTITION BY LIST ((coordinate_partition))")
            cursor.execute("CREATE TABLE origin_point PARTITION OF coordinate_partition FOR VALUES IN ('(0,0)')")
            cursor.execute("INSERT INTO coordinate_partition VALUES (0,0)")
            expect_error(cursor, "INSERT INTO coordinate_partition VALUES (0,1)", "23514")
            cursor.execute("CREATE TABLE money_partition(p money) PARTITION BY LIST(p)")
            cursor.execute("CREATE TABLE thirteen PARTITION OF money_partition FOR VALUES IN (to_char(13,'999')::int)")
            expect_error(cursor, "CREATE TABLE price_conflict PARTITION OF money_partition FOR VALUES IN ('13')", "42P17")
            cursor.execute("CREATE TABLE tree(a text, b int DEFAULT 1) PARTITION BY LIST(a)")
            expect_error(cursor, "CREATE TABLE repeated PARTITION OF tree (b NOT NULL, b DEFAULT 5) DEFAULT", "42701")
            cursor.execute("CREATE TABLE branch PARTITION OF tree (b NOT NULL DEFAULT 2) FOR VALUES IN ('x') PARTITION BY RANGE(b)")
            cursor.execute("CREATE TABLE leaf PARTITION OF branch FOR VALUES FROM (0) TO (3)")
            cursor.execute("INSERT INTO tree(a) VALUES ('x')")
            cursor.execute("INSERT INTO branch(a) VALUES ('x')")
            expect_error(cursor, "INSERT INTO tree VALUES ('x', 8)", "23514")
            cursor.execute("CREATE TABLE spare PARTITION OF branch DEFAULT")
            cursor.execute("INSERT INTO tree VALUES ('x', 8)")
            cursor.execute("SELECT * FROM leaf ORDER BY b")
            assert cursor.fetchall() == [('x', 1), ('x', 2)]
            expect_error(cursor, "CREATE TEMP TABLE mixed PARTITION OF tree DEFAULT", "0A000")
            cursor.execute("CREATE TEMP TABLE transient(k int) PARTITION BY LIST(k)")
            cursor.execute("CREATE TEMP TABLE transient_default PARTITION OF transient DEFAULT")
            cursor.execute("INSERT INTO transient VALUES (19)")
            cursor.execute("SELECT * FROM transient_default")
            assert cursor.fetchall() == [(19,)]
            cursor.execute("DROP TABLE transient")
            cursor.execute("CREATE TABLE dates(d date) PARTITION BY RANGE(d)")
            cursor.execute("CREATE TABLE feb PARTITION OF dates FOR VALUES FROM ('2024-02-01') TO ('2024-03-01')")
            cursor.execute("INSERT INTO dates VALUES ('2024-02-29'), (DATE '2024-02-12')")
            expect_error(cursor, "INSERT INTO dates VALUES ('2024-03-01')", "23514")
            cursor.execute("SELECT * FROM feb")
            assert sorted(str(row[0]) for row in cursor.fetchall()) == ["2024-02-12", "2024-02-29"]
            cursor.execute("CREATE TABLE buckets(a int, b int) PARTITION BY RANGE(abs(a), (b+2))")
            expect_error(cursor, "INSERT INTO buckets VALUES (1, 0)", "23514")
            cursor.execute("CREATE TABLE low PARTITION OF buckets FOR VALUES FROM (1, MINVALUE) TO (1, 5)")
            cursor.execute("CREATE TABLE high PARTITION OF buckets FOR VALUES FROM (1, 5) TO (1, MAXVALUE)")
            expect_error(cursor, "CREATE TABLE straddle PARTITION OF buckets FOR VALUES FROM (1, 4) TO (1, 7)", "42P17")
            cursor.execute("CREATE TABLE outside PARTITION OF buckets DEFAULT")
            cursor.execute("INSERT INTO buckets VALUES (-1, 2), (1, 3), (-2, 4)")
            expect_error(cursor, "CREATE TABLE covered PARTITION OF buckets FOR VALUES FROM (2, 5) TO (2, 8)", "23514")
            cursor.execute("CREATE TABLE prefixes(a int, b text) PARTITION BY RANGE((a+2), substr(b, 2, 3))")
            cursor.execute("CREATE TABLE letters PARTITION OF prefixes FOR VALUES FROM (5, 'abc') TO (5, 'abd')")
            cursor.execute("INSERT INTO prefixes VALUES (3, 'zabcde')")
            cursor.execute("SELECT * FROM letters")
            assert cursor.fetchall() == [(3, 'zabcde')]
            cursor.execute("CREATE TABLE shards(k int) PARTITION BY HASH(k)")
            cursor.execute("CREATE TABLE odd PARTITION OF shards FOR VALUES WITH (MODULUS 2, REMAINDER 1)")
            cursor.execute("CREATE TABLE even PARTITION OF shards FOR VALUES WITH (MODULUS 2, REMAINDER 0)")
            expect_error(cursor, "CREATE TABLE clash PARTITION OF shards FOR VALUES WITH (MODULUS 4, REMAINDER 3)", "42P17")
            expect_error(cursor, "CREATE TABLE bad_factor PARTITION OF shards FOR VALUES WITH (MODULUS 3, REMAINDER 2)", "42P17")
            expect_error(cursor, "CREATE TABLE bad_mod PARTITION OF shards FOR VALUES WITH (MODULUS 0, REMAINDER 0)", "22023")
            cursor.execute("INSERT INTO shards VALUES (-1), (2), (3)")
            cursor.execute("SELECT * FROM odd ORDER BY k")
            assert cursor.fetchall() == [(-1,), (3,)]
            cursor.execute("CREATE TABLE arithmetic(n int) PARTITION BY LIST(n)")
            cursor.execute("CREATE TABLE three PARTITION OF arithmetic FOR VALUES IN ((2+1))")
            expect_error(cursor, "CREATE TABLE duplicate_three PARTITION OF arithmetic FOR VALUES IN (3)", "42P17")
            expect_error(cursor, "CREATE TABLE bad_sum PARTITION OF arithmetic FOR VALUES IN (sum(1))", "0A000")
            cursor.execute("INSERT INTO arithmetic VALUES (3)")
            cursor.execute("SELECT * FROM three")
            assert cursor.fetchall() == [(3,)]
            cursor.execute("CREATE TABLE events(at_time timestamp) PARTITION BY RANGE(at_time)")
            cursor.execute("CREATE TABLE future_events PARTITION OF events FOR VALUES FROM (CURRENT_TIMESTAMP) TO (MAXVALUE)")
            cursor.execute("SELECT tableoid::regclass FROM events")
            assert cursor.fetchall() == []
            cursor.execute("INSERT INTO events VALUES (CURRENT_TIMESTAMP), (CURRENT_TIMESTAMP)")
            cursor.execute("SELECT tableoid::regclass FROM events")
            assert cursor.fetchall() == [("future_events",)] * 2
            cursor.execute("CREATE TABLE spans(n int) PARTITION BY RANGE(n)")
            cursor.execute("CREATE TABLE band PARTITION OF spans FOR VALUES FROM (3) TO (9)")
            expect_error(cursor, "CREATE TABLE intersects PARTITION OF spans FOR VALUES FROM (0) TO (10)", "42P17")
            cursor.execute("CREATE TABLE adjacent PARTITION OF spans FOR VALUES FROM (9) TO (12)")
            cursor.execute("INSERT INTO spans VALUES (9)")
            cursor.execute("SELECT * FROM adjacent")
            assert cursor.fetchall() == [(9,)]
            cursor.execute("CREATE TABLE incompatible(code bigint, label text)")
            cursor.execute("INSERT INTO incompatible VALUES (1, 'in east')")
            expect_error(cursor, "ALTER TABLE zones ATTACH PARTITION incompatible DEFAULT", "23514")
            cursor.execute("CREATE TABLE overflow_zone(code bigint, label text)")
            cursor.execute("BEGIN")
            cursor.execute("ALTER TABLE zones ATTACH PARTITION overflow_zone DEFAULT")
            cursor.execute("INSERT INTO zones VALUES (8, 'transient')")
            cursor.execute("ROLLBACK")
            expect_error(cursor, "INSERT INTO zones VALUES (8, 'absent')", "23514")
            cursor.execute("ALTER TABLE zones ATTACH PARTITION overflow_zone DEFAULT")
            cursor.execute("INSERT INTO zones VALUES (8, 'other')")
            cursor.execute("SELECT * FROM overflow_zone")
            assert cursor.fetchall() == [(8, "other")]
            cursor.execute("DROP TABLE incompatible")
            cursor.execute("DROP TABLE classifications, spans")
            cursor.execute("CREATE TABLE opt_out(a int) WITH ( oids = FALSE )")
            cursor.execute("INSERT INTO opt_out VALUES (9)")
            cursor.execute("SELECT * FROM opt_out")
            assert cursor.fetchall() == [(9,)]
            cursor.execute("CREATE TABLE catalog_copy AS SELECT relname, relkind FROM pg_catalog.pg_class WHERE relname='opt_out'")
            cursor.execute("SELECT * FROM catalog_copy")
            assert cursor.fetchall() == [("opt_out", "r")]
            cursor.execute("PREPARE copy_rows AS SELECT a FROM opt_out")
            expect_error(cursor, "PREPARE copy_rows AS SELECT 42", "42P05")
            cursor.execute("BEGIN")
            cursor.execute("CREATE TABLE snapshot_copy AS EXECUTE copy_rows")
            cursor.execute("SELECT a FROM snapshot_copy")
            assert cursor.fetchall() == [(9,)]
            cursor.execute("ROLLBACK")
            expect_error(cursor, "SELECT a FROM snapshot_copy", "42P01")
            cursor.execute("CREATE TABLE snapshot_copy AS EXECUTE copy_rows")
            cursor.execute("DEALLOCATE copy_rows")
            expect_error(cursor, "CREATE TABLE absent_copy AS EXECUTE copy_rows", "26000")
            cursor.execute("DROP TABLE opt_out")
            cursor.execute("CREATE TABLE pair(x int, y text)")
            cursor.execute("CREATE TABLE pairs(p pair, q pair)")
            cursor.execute("""INSERT INTO pairs VALUES ('(1,"a,b")', '(2,c)')""")
            expect_error(cursor, "INSERT INTO pairs VALUES ('(bad,a)', NULL)", "22P02")
            expect_error(cursor, "INSERT INTO pairs VALUES ('(1)', NULL)", "22P02")
            expect_error(cursor, "ALTER TABLE pair ADD z int DEFAULT 7", "0A000")
            expect_error(cursor, "DROP TABLE pair", "2BP01")
            cursor.execute("BEGIN")
            cursor.execute("ALTER TABLE pair DROP COLUMN x")
            cursor.execute("SELECT p,q FROM pairs")
            assert cursor.fetchall() == [('("a,b")', "(c)")]
            cursor.execute("ROLLBACK")
            cursor.execute("ALTER TABLE pair ADD z int")
            cursor.execute("INSERT INTO pairs VALUES (NULL, ROW(3, 'd', 5))")
            cursor.execute("SELECT (p).y, (q).x, (q).z FROM pairs ORDER BY q")
            assert cursor.fetchall() == [("a,b", 2, None), (None, 3, 5)]
            cursor.execute("SELECT * FROM pairs ORDER BY q")
            assert [field.name for field in cursor.description] == ["p", "q"]
            assert cursor.fetchall() == [('(1,"a,b",)', "(2,c,)"), (None, "(3,d,5)")]
            cursor.execute("BEGIN")
            cursor.execute("UPDATE pairs SET p.x=-(p).x, p.y=(p).y||'-new', q.z=9 WHERE (q).x=2")
            cursor.execute("SELECT p,q FROM pairs WHERE (q).z=9")
            assert cursor.fetchall() == [('(-1,"a,b-new",)', "(2,c,9)")]
            cursor.execute("ROLLBACK")
            cursor.execute("CREATE TABLE prices(id int, base float8, extra float4, label name)")
            cursor.execute("INSERT INTO prices VALUES (1, 1.5, 2.5, 'a')")
            cursor.execute("CREATE UNIQUE INDEX by_price ON prices(id, (base + extra), label)")
            duplicate = "INSERT INTO prices VALUES (1, 2, 2, 'a')"
            expect_error(cursor, duplicate, "23505")
            cursor.execute("INSERT INTO prices VALUES (1, 2, 2, 'b')")
            expect_error(cursor, "UPDATE prices SET label='a' WHERE base=2", "23505")
            cursor.execute("INSERT INTO prices VALUES (1, NULL, 2, 'b'), (1, NULL, 2, 'b')")
            for number, code in [(0, "22023"), (1, "0A000"), (3, "0A000"), (4, "42703")]:
                expect_error(cursor, f"ALTER INDEX by_price ALTER COLUMN {number} SET STATISTICS 50", code)
            alter = "ALTER INDEX by_price ALTER COLUMN 2 SET STATISTICS "
            cursor.execute(alter + "87")
            cursor.execute("BEGIN")
            cursor.execute(alter + "-1")
            assert index_columns(cursor, "by_price")[1][-1] is None
            cursor.execute("ROLLBACK")
            assert index_columns(cursor, "by_price")[1][-1] == "87"
            cursor.execute("CREATE TABLE readings(id int)")
            cursor.execute("INSERT INTO readings VALUES (1)")
            cursor.execute("ALTER TABLE readings ADD lo float4")
            cursor.execute("ALTER TABLE readings ADD hi float8")
            cursor.execute("ALTER TABLE readings ADD unit char")
            cursor.execute("ALTER TABLE readings ADD CONSTRAINT positive CHECK (lo > 0)")
            cursor.execute("INSERT INTO readings VALUES (2, 1.25, 2.75, 'm')")
            expect_error(cursor, "UPDATE readings SET lo=-1 WHERE id=2", "23514")
            cursor.execute("CREATE TABLE samples(id int, active boolean DEFAULT true, taken timestamp)")
            expect_error(cursor, "COMMENT ON TABLE absent IS 'no table'", "42P01")
            cursor.execute("COMMENT ON TABLE samples IS 'sensor''s readings'")
            cursor.execute("BEGIN")
            cursor.execute("COMMENT ON TABLE samples IS NULL")
            cursor.execute("SELECT obj_description('samples'::regclass)")
            assert cursor.fetchone() == (None,)
            cursor.execute("ROLLBACK")
            cursor.execute("ALTER TABLE samples ADD coords point")
            cursor.execute("ALTER TABLE samples ADD bins int2[]")
            cursor.execute("ALTER TABLE samples ADD weights float8[]")
            cursor.execute("INSERT INTO samples(id,taken,coords,bins,weights) "
                           "VALUES (1,'2000-02-29 03:04:05.12','(2, 5)','{1,NULL,-2}','{1.0,2.5}')")
            expect_error(cursor, "UPDATE samples SET taken='2001-02-29'", "22007")
            expect_error(cursor, "UPDATE samples SET bins='{40000}'", "22P02")
            expect_error(cursor, "UPDATE samples SET coords='(1,2,3)'", "22P02")
            cursor.execute("SET client_min_messages TO 'warning'")
            cursor.execute("DROP ROLE IF EXISTS analyst")
            cursor.execute("SHOW client_min_messages")
            assert cursor.fetchone() == ("warning",)
            cursor.execute("RESET client_min_messages")
            cursor.execute("CREATE USER analyst")
            expect_error(cursor, "CREATE ROLE analyst", "42710")
            cursor.execute("BEGIN")
            cursor.execute("CREATE ROLE transient_reader")
            cursor.execute("SET ROLE transient_reader")
            cursor.execute("SHOW role")
            assert cursor.fetchone() == ("transient_reader",)
            cursor.execute("ROLLBACK")
            cursor.execute("SHOW role")
            assert cursor.fetchone() == ("none",)
            expect_error(cursor, "SET ROLE transient_reader", "22023")
            cursor.execute("CREATE TABLE parent_qty(a int CONSTRAINT positive CHECK (a>0), b int)")
            cursor.execute("CREATE TABLE child_qty(a int CONSTRAINT positive CHECK (a>0), c int) "
                           "INHERITS (parent_qty)")
            cursor.execute("INSERT INTO child_qty VALUES (1,-1,3)")
            expect_error(cursor, "ALTER TABLE child_qty RENAME CONSTRAINT positive TO child_pos", "42P16")
            expect_error(cursor, "ALTER TABLE ONLY parent_qty RENAME CONSTRAINT positive TO local_pos", "42P16")
            cursor.execute("BEGIN")
            cursor.execute("ALTER TABLE parent_qty RENAME CONSTRAINT positive TO rolled_back")
            cursor.execute("ROLLBACK")
            cursor.execute("ALTER TABLE parent_qty RENAME CONSTRAINT positive TO inherited_pos")
            expect_error(cursor, "ALTER TABLE parent_qty ADD CONSTRAINT bpos CHECK (b>0)", "23514")
            cursor.execute("INSERT INTO parent_qty VALUES (2,-2)")
            cursor.execute("ALTER TABLE parent_qty ADD CONSTRAINT upper_b CHECK (b<10) NO INHERIT")
            cursor.execute("ALTER TABLE ONLY parent_qty RENAME CONSTRAINT upper_b TO local_upper")
            cursor.execute("INSERT INTO child_qty VALUES (3,10,4)")
            expect_error(cursor, "INSERT INTO parent_qty VALUES (3,10)", "23514")
            cursor.execute('CREATE TABLE "Scale_Values"(v int)')
            cursor.execute('INSERT INTO "Scale_Values" VALUES (31)')
            cursor.execute("CREATE TABLE SCALE_VALUES(v float8)")
            cursor.execute("INSERT INTO scale_values VALUES ('1.25e+200'), (' -1.25e-200 ')")
            cursor.execute("ALTER TABLE scale_values ADD correction float4 DEFAULT -2.5")
            expect_error(cursor, "INSERT INTO scale_values(v) VALUES ('bad')", "22P02")
            expect_error(cursor, "INSERT INTO scale_values(v) VALUES ('1e1000')", "22003")
            expect_error(cursor, "INSERT INTO scale_values(v) VALUES ('1e-1000')", "22003")
            cursor.execute("CREATE TABLE inventory(bucket int DEFAULT 3, qty int) PARTITION BY LIST(bucket)")
            cursor.execute("CREATE TABLE bin3 PARTITION OF inventory FOR VALUES IN (3)")
            cursor.execute("CREATE TABLE overflow PARTITION OF inventory DEFAULT")
            cursor.execute("INSERT INTO inventory VALUES (3, 9), (7, -1)")
            expect_error(cursor, "ALTER TABLE inventory ADD CONSTRAINT positive CHECK (qty > 0)", "23514")
            cursor.execute("UPDATE inventory SET qty=5 WHERE bucket=7")
            cursor.execute("ALTER TABLE inventory ADD CONSTRAINT positive CHECK (qty > 0)")
            expect_error(cursor, "INSERT INTO bin3 VALUES (3, -2)", "23514")
            expect_error(cursor, "INSERT INTO inventory VALUES (3, 1), (7, -2)", "23514")
            cursor.execute("BEGIN")
            cursor.execute("ALTER TABLE inventory DROP CONSTRAINT positive")
            cursor.execute("INSERT INTO inventory VALUES (3, -1)")
            cursor.execute("ROLLBACK")
            expect_error(cursor, "UPDATE inventory SET qty=0", "23514")
            cursor.execute("CREATE TABLE metrics(id int, value int DEFAULT 2)")
            expect_error(cursor, "INSERT INTO metrics VALUES ('bad', NULL)", "22P02")
            expect_error(cursor, "INSERT INTO metrics VALUES ('2147483648', NULL)", "22003")
            cursor.execute("INSERT INTO metrics VALUES ('  +1  ', NULL)")
            expect_error(cursor, "ALTER TABLE metrics ALTER value SET NOT NULL", "23502")
            cursor.execute("UPDATE metrics SET value=1")
            cursor.execute("ALTER TABLE metrics ALTER value SET NOT NULL")
            cursor.execute("ALTER TABLE metrics ALTER value SET DEFAULT 8")
            expect_error(cursor, "ALTER TABLE metrics ADD COLUMN missing int NOT NULL", "23502")
            cursor.execute("ALTER TABLE metrics ADD COLUMN old_qty int DEFAULT 6")
            cursor.execute("BEGIN")
            cursor.execute("ALTER TABLE metrics DROP COLUMN old_qty")
            cursor.execute("ROLLBACK")
            cursor.execute("SELECT old_qty FROM metrics")
            assert cursor.fetchall() == [(6,)]
            cursor.execute("ALTER TABLE metrics DROP COLUMN old_qty")
            cursor.execute("ALTER TABLE metrics ADD CONSTRAINT high CHECK(value > 3) NOT VALID")
            expect_error(cursor, "INSERT INTO metrics VALUES (4, 2)", "23514")
            expect_error(cursor, "ALTER TABLE metrics VALIDATE CONSTRAINT high", "23514")
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            expect_error(cursor, "INSERT INTO metrics VALUES (2, NULL)", "23502")
            cursor.execute("INSERT INTO metrics(id) VALUES (2)")
            expect_error(cursor, "CREATE TABLE bin7 PARTITION OF inventory FOR VALUES IN (7)", "23514")

    with server(binary, directory, password, log, signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT label,p,u FROM points ORDER BY label")
            assert cursor.fetchall() == [("next", "(5)", "()"), ("point", "(4)", "()")]
            cursor.execute("SELECT * FROM source_view")
            assert cursor.fetchall() == [("(31,)",)]
            cursor.execute("SELECT (payload).*, (direct).* FROM captures ORDER BY direct")
            assert cursor.fetchall() == [('(new,5)', 2, 'later', 6), ('(old,)', 1, 'plain', None)]
            cursor.execute("SELECT * FROM origin")
            assert cursor.fetchall() == [('b', 2)]
            cursor.execute("SELECT tableoid::regclass FROM events")
            assert cursor.fetchall() == [("future_events",)] * 2
            cursor.execute("SELECT * FROM future_events", binary=True)
            events = cursor.fetchall()
            assert len(events) == 2 and events[0][0] is not None and events[0] == events[1]
            cursor.execute("SELECT tableoid::regclass FROM arithmetic WHERE n = 3")
            assert cursor.fetchall() == [("three",)]
            cursor.execute("DROP TABLE arithmetic, events")
            cursor.execute("SELECT k, tableoid::regclass FROM shards ORDER BY k")
            assert cursor.fetchall() == [(-1, "odd"), (2, "even"), (3, "odd")]
            cursor.execute("DROP TABLE shards")
            cursor.execute("SELECT b, tableoid::regclass FROM buckets ORDER BY b")
            assert cursor.fetchall() == [(2, "low"), (3, "high"), (4, "outside")]
            cursor.execute("DROP TABLE buckets, prefixes")
            cursor.execute("SELECT * FROM dates", binary=True)
            assert sorted(str(row[0]) for row in cursor.fetchall()) == ["2024-02-12", "2024-02-29"]
            cursor.execute("DROP TABLE dates")
            cursor.execute("SELECT b, tableoid::regclass FROM tree ORDER BY b")
            assert cursor.fetchall() == [(1, "leaf"), (2, "leaf"), (8, "spare")]
            cursor.execute("DROP TABLE tree")
            cursor.execute("SELECT b, tableoid::regclass FROM pair_partition ORDER BY b")
            assert cursor.fetchall() == [(2, "first_pair"), (3, "second_pair")]
            cursor.execute("SELECT * FROM origin_point")
            assert cursor.fetchall() == [(0, 0)]
            cursor.execute("DROP TABLE pair_partition, coordinate_partition, money_partition")
            cursor.execute("INSERT INTO shifted VALUES (12, 5)")
            cursor.execute("SELECT * FROM shifted_leaf ORDER BY k")
            assert cursor.fetchall() == [(11, 2), (12, 5)]
            expect_error(cursor, "DROP FUNCTION bump(integer)", "2BP01")
            cursor.execute("DROP TABLE shifted")
            cursor.execute("DROP FUNCTION bump(int)")
            cursor.execute("SELECT * FROM catalog_copy")
            assert cursor.fetchall() == [("opt_out", "r")]
            cursor.execute("SELECT a FROM snapshot_copy")
            assert cursor.fetchall() == [(9,)]
            cursor.execute("SELECT * FROM zones ORDER BY code")
            assert cursor.fetchall() == [(1, "ok"), (8, "other")]
            expect_error(cursor, "CREATE TABLE conflict PARTITION OF zones FOR VALUES IN (8)", "23514")
            cursor.execute("CREATE TABLE more_ratings(n score_domain)")
            cursor.execute("DROP DOMAIN score_domain CASCADE")
            expect_error(cursor, "SELECT * FROM more_ratings", "42P01")
            expect_error(cursor, "SELECT * FROM ratings", "42P01")
            cursor.execute("SELECT score_domain FROM unrelated")
            assert cursor.fetchall() == []
            cursor.execute("DROP TABLE unrelated")
            cursor.execute("DROP TABLE zones")
            cursor.execute("DROP TABLE snapshot_copy, catalog_copy")
            cursor.execute("DROP TABLE captures")
            cursor.execute("DROP TYPE wrapper")
            cursor.execute("DROP VIEW origin")
            cursor.execute("DROP VIEW source_view")
            cursor.execute("ALTER TABLE source_row ADD z int DEFAULT 4")
            cursor.execute("DROP TABLE source_row")
            cursor.execute("SELECT * FROM transient_rows")
            assert cursor.fetchall() == []
            cursor.execute("INSERT INTO transient_rows VALUES (5)")
            expect_error(cursor, "INSERT INTO transient_rows VALUES (5)", "23505")
            cursor.execute("SELECT * FROM durable_rows")
            assert cursor.fetchall() == [(9,)]
            cursor.execute("SELECT p,q FROM pairs ORDER BY q")
            assert cursor.fetchall() == [('(1,"a,b",)', "(2,c,)"), (None, "(3,d,5)")]
            cursor.execute("ALTER TABLE pair DROP COLUMN y")
            cursor.execute("SELECT p,q FROM pairs ORDER BY q")
            assert cursor.fetchall() == [("(1,)", "(2,)"), (None, "(3,5)")]
            cursor.execute("SELECT (p).*, (q).* FROM pairs ORDER BY q")
            assert [field.name for field in cursor.description] == ["x", "z", "x", "z"]
            assert cursor.fetchall() == [(1, None, 2, None), (None, None, 3, 5)]
            cursor.execute("SELECT (q).x FROM pairs WHERE (q).z = 5")
            assert cursor.fetchall() == [(3,)]
            cursor.execute("UPDATE pairs SET q.x=-(q).x, q.z=8 WHERE (q).z=5")
            cursor.execute("SELECT q FROM pairs WHERE (q).z=8")
            assert cursor.fetchall() == [("(-3,8)",)]
            cursor.execute("DROP TABLE pairs, pair")
            assert index_columns(cursor, "by_price")[1] == (
                "expr", "double precision", "yes", "(base + extra)", "p", "87")
            expect_error(cursor, duplicate, "23505")
            cursor.execute("DELETE FROM prices WHERE base=1.5")
            cursor.execute(duplicate)
            cursor.execute(alter + "-1")
            assert index_columns(cursor, "by_price")[1][-1] is None
            cursor.execute("SELECT lo,hi,lo+hi,unit FROM readings ORDER BY id")
            assert cursor.fetchall() == [(None, None, None, None), (1.25, 2.75, 4.0, "m")]
            cursor.execute("SELECT active,coords,bins,weights FROM samples")
            assert cursor.fetchall() == [(True, "(2,5)", "{1,NULL,-2}", "{1,2.5}")]
            with client.cursor(binary=True) as binary_cursor:
                binary_cursor.execute("SELECT taken FROM samples")
                assert binary_cursor.fetchone()[0].isoformat() == "2000-02-29T03:04:05.120000"
            cursor.execute("SET ROLE analyst")
            expect_error(cursor, "DROP TABLE samples", "42501")
            cursor.execute("RESET ROLE")
            cursor.execute("DROP ROLE analyst")
            expect_error(cursor, "SET ROLE analyst", "22023")
            cursor.execute("SELECT obj_description('samples'::regclass)")
            assert cursor.fetchone() == ("sensor's readings",)
            cursor.execute("COMMENT ON TABLE samples IS NULL")
            cursor.execute("SELECT obj_description('samples'::regclass)")
            assert cursor.fetchone() == (None,)
            expect_error(cursor, "INSERT INTO child_qty VALUES (-1,2,3)", "23514",
                         'new row for relation "child_qty" violates check constraint "inherited_pos"')
            cursor.execute("ALTER TABLE parent_qty DROP CONSTRAINT inherited_pos")
            cursor.execute("INSERT INTO child_qty VALUES (-1,2,3)")
            cursor.execute("SELECT a FROM child_qty ORDER BY a")
            assert cursor.fetchall() == [(-1,), (1,), (3,)]
            cursor.execute('SELECT v FROM "Scale_Values"')
            assert cursor.fetchall() == [(31,)]
            cursor.execute("SELECT v,correction FROM Scale_Values ORDER BY v")
            assert cursor.fetchall() == [(-1.25e-200, -2.5), (1.25e200, -2.5)]
            cursor.execute("INSERT INTO copied VALUES (4)")
            cursor.execute("SELECT id FROM copied ORDER BY id")
            assert cursor.fetchall() == [(1,), (2,), (3,), (4,)]
            cursor.execute("SELECT * FROM inventory ORDER BY bucket")
            assert cursor.fetchall() == [(3, 9), (7, 5)]
            cursor.execute("SELECT * FROM overflow")
            assert cursor.fetchall() == [(7, 5)]
            expect_error(cursor, "INSERT INTO inventory(qty) VALUES (-1)", "23514")
            cursor.execute("ALTER TABLE inventory DROP CONSTRAINT positive")
            cursor.execute("INSERT INTO inventory(qty) VALUES (-1)")
            cursor.execute("SELECT * FROM metrics ORDER BY id")
            assert cursor.fetchall() == [(1, 1), (2, 8)]
            cursor.execute("UPDATE metrics SET value=9 WHERE id=1")
            cursor.execute("ALTER TABLE metrics VALIDATE CONSTRAINT high")
            cursor.execute("ALTER TABLE metrics ALTER value DROP NOT NULL")
            cursor.execute("ALTER TABLE metrics ALTER value DROP DEFAULT")
            cursor.execute("INSERT INTO metrics(id) VALUES (3)")
            cursor.execute("SELECT value FROM metrics WHERE id=3")
            assert cursor.fetchall() == [(None,)]

    with server(binary, directory, password, log, signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT * FROM transient_rows")
            assert cursor.fetchall() == [(5,)]


def run_heap_rows(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "heap-rows", password, work / "heap-rows.log") as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE samples(v INTEGER)")
            cursor.execute("INSERT INTO samples VALUES (7), (7), (NULL)")
            cursor.execute("SELECT * FROM samples")
            assert [col.name for col in cursor.description] == ["v"]
            assert Counter(cursor.fetchall()) == {(7,): 2, (None,): 1}
            cursor.execute("UPDATE samples SET v=8 WHERE v=7")
            assert cursor.rowcount == 2
            cursor.execute("DELETE FROM samples WHERE v=8")
            assert cursor.rowcount == 2
            cursor.execute("SELECT * FROM samples")
            assert cursor.fetchall() == [(None,)]

            cursor.execute("CREATE TABLE labels(label VARCHAR(6))")
            cursor.execute("INSERT INTO labels VALUES ('foo'), ('foo'), (NULL)")
            cursor.execute("SELECT label FROM labels")
            assert Counter(cursor.fetchall()) == {("foo",): 2, (None,): 1}

            cursor.execute("CREATE TABLE keyed(id BIGINT PRIMARY KEY, v INTEGER)")
            cursor.execute("INSERT INTO keyed VALUES (1, 10), (2, 20)")
            expect_error(cursor, "UPDATE keyed SET id=2 WHERE id=1", "23505")
            cursor.execute("UPDATE keyed SET id=3 WHERE id=1")
            cursor.execute("SELECT id,v FROM keyed ORDER BY id")
            assert cursor.fetchall() == [(2, 20), (3, 10)]


def run_hash_heap(binary, work, single_node):
    password = secrets.token_hex(16)
    directory = work / "hash-heap"
    log = work / "hash-heap.log"
    ddl = "CREATE TABLE events(bucket INTEGER, v INTEGER) PARTITION BY HASH(bucket) PARTITIONS 4"
    indexed = "SELECT bucket FROM events FORCE INDEX(by_value) WHERE v=7 ORDER BY bucket"
    with ExitStack() as sessions:
        with server(binary, directory, password, log) as (_, port):
            client = sessions.enter_context(closing(connect(port, password)))
            cursor = sessions.enter_context(client.cursor())
            for clause in ("HASH(bucket) PARTITIONS 0", "HASH(missing) PARTITIONS 4",
                           "HASH(bucket+1) PARTITIONS 4"):
                try:
                    cursor.execute(f"CREATE TABLE events(bucket INTEGER, v INTEGER) PARTITION BY {clause}")
                except psycopg.Error as error:
                    assert error.sqlstate in ("0A000", "22023", "42703"), error
                else:
                    raise AssertionError(f"accepted unsupported partition clause {clause}")
            cursor.execute(ddl)
            cursor.execute("INSERT INTO events VALUES (1,7), (1,7), (2,7), (-3,7), (NULL,9)")
            cursor.execute("CREATE INDEX by_value ON events(v)")
            cursor.execute(indexed)
            assert cursor.fetchall() == [(-3,), (1,), (1,), (2,)]
            cursor.execute("SELECT bucket FROM events WHERE v=9")
            assert cursor.fetchall() == [(None,)]
            cursor.execute("BEGIN")
            cursor.execute("UPDATE events SET bucket=2 WHERE bucket=1")
            assert cursor.rowcount == 2
            cursor.execute(indexed)
            assert cursor.fetchall() == [(-3,), (2,), (2,), (2,)]
            cursor.execute("ROLLBACK")
            cursor.execute(indexed)
            assert cursor.fetchall() == [(-3,), (1,), (1,), (2,)]
            cursor.execute("UPDATE events SET bucket=3 WHERE bucket=1")
            assert cursor.rowcount == 2
            expect_error(cursor, "CREATE UNIQUE INDEX bad ON events(v)", "0A000")
            cursor.execute("CREATE TABLE claims(bucket INTEGER, v INTEGER) PARTITION BY HASH(bucket) PARTITIONS 4")
            cursor.execute("CREATE UNIQUE INDEX by_bucket ON claims(bucket)")
            cursor.execute("INSERT INTO claims VALUES (1,10), (2,20)")
            expect_error(cursor, "UPDATE claims SET bucket=2 WHERE bucket=1", "23505")
            cursor.execute("SELECT bucket,v FROM claims ORDER BY bucket")
            assert cursor.fetchall() == [(1, 10), (2, 20)]

            cursor.execute("CREATE TABLE keyed(id INTEGER PRIMARY KEY, v INTEGER) PARTITION BY HASH(id) PARTITIONS 4")
            cursor.execute("INSERT INTO keyed VALUES (1,10), (2,20), (5,50)")
            expect_error(cursor, "UPDATE keyed SET id=2 WHERE id=5", "23505")
            cursor.execute("UPDATE keyed SET id=3 WHERE id=1")
            assert cursor.rowcount == 1
            expect_error(cursor, "INSERT INTO keyed VALUES (3,99)", "23505")

            def insert_batch(value):
                with closing(connect(port, password)) as writer:
                    writer.execute("INSERT INTO events VALUES (1,%s),(2,%s),(1,%s)", (value, value, value))

            with ThreadPoolExecutor(max_workers=4) as pool:
                list(pool.map(insert_batch, range(10, 18)))
            cursor.execute("BEGIN")
            cursor.execute("INSERT INTO events VALUES (1,99), (2,99)")
            cursor.execute("UPDATE events SET bucket=0 WHERE v=7")

    standby = work / "hash-heap-standby"
    if not single_node:
        result = replica(binary, "seed", directory, standby)
        assert result.returncode == 0, result.stderr

    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute(indexed)
            assert cursor.fetchall() == [(-3,), (2,), (3,), (3,)]
            cursor.execute("SELECT id,v FROM keyed ORDER BY id")
            assert cursor.fetchall() == [(2, 20), (3, 10), (5, 50)]
            cursor.execute("SELECT bucket FROM events WHERE v=99")
            assert cursor.fetchall() == []
            cursor.execute("INSERT INTO events VALUES (1,18),(2,18),(1,18)")
            for value in range(10, 19):
                cursor.execute("SELECT bucket FROM events WHERE v=%s ORDER BY bucket", (value,))
                assert cursor.fetchall() == [(1,), (1,), (2,)], value
            cursor.execute("DELETE FROM events WHERE bucket=3")
            assert cursor.rowcount == 2
            cursor.execute(indexed)
            assert cursor.fetchall() == [(-3,), (2,)]

    if not single_node:
        result = replica(binary, "switchover", directory, standby)
        assert result.returncode == 0, result.stderr
        directory = standby
    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute(indexed)
            assert cursor.fetchall() == [(-3,), (2,)]
            cursor.execute("INSERT INTO events VALUES (1,18),(2,18)")
            cursor.execute("SELECT bucket FROM events WHERE v=18 ORDER BY bucket")
            assert cursor.fetchall() == [(1,), (1,), (1,), (2,), (2,)]
            cursor.execute("DROP TABLE events")
            cursor.execute(ddl)
            cursor.execute("SELECT v FROM events")
            assert cursor.fetchall() == []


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


def run(binary, work, single_node):
    primary, standby = work / "primary", work / "standby"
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

    if not single_node:
        for action in ("seed", "catch-up"):
            result = replica(binary, action, primary, standby)
            assert result.returncode == 0, result.stderr
        reject_start(binary, standby, password, "StandbyRole")

    with server(binary, primary, password, log) as (_, port):
        def increment(_):
            with closing(connect(port, password)) as client, client.cursor() as cursor:
                for _ in range(20):
                    increment_with_retry(cursor)

        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(increment, range(8)))
        if not single_node:
            assert replica(binary, "switchover", primary, standby).returncode != 0

    active = primary
    if not single_node:
        result = replica(binary, "switchover", primary, standby)
        assert result.returncode == 0, result.stderr
        reject_start(binary, primary, password, "DemotedRole")
        active = standby

    with server(binary, active, password, log) as (_, port):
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
        with server(binary, active, password, log, stop=signal.SIGTERM) as (_, port):
            client = sessions.enter_context(closing(connect(port, password)))
            with client.cursor() as cursor:
                cursor.execute("START TRANSACTION")
                cursor.execute("INSERT INTO events VALUES (4, 40)")

    with server(binary, active, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id, amount FROM events ORDER BY id")
            assert cursor.fetchall() == [(1, 171), (2, 200), (3, 30)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--single-node", action="store_true", help="exercise recovery on a single server")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="seekdb-native-") as directory:
        binary = options.binary.resolve(strict=True)
        run_local_login(binary, Path(directory))
        run_startup_validation(binary, Path(directory))
        run_crash_with_open_transaction(binary, Path(directory))
        run_streamed_lobs(binary, Path(directory))
        run_lob_after_recycling(binary, Path(directory))
        run_databases(binary, Path(directory))
        run_transaction_modes(binary, Path(directory))
        run_row_lock_waits(binary, Path(directory))
        run_prepared_statements(binary, Path(directory))
        run_char_defaults(binary, Path(directory))
        run_index_lifecycle(binary, Path(directory))
        run_unique_index(binary, Path(directory))
        run_ddl_constraints(binary, Path(directory))
        run_heap_rows(binary, Path(directory))
        run_hash_heap(binary, Path(directory), options.single_node)
        run(binary, Path(directory), options.single_node)
    recovery = "single-node recovery" if options.single_node else "switchover"
    print("Native PostgreSQL startup validation, open-transaction crash, streamed LOBs, database "
          "namespaces, transaction modes, row lock waits, prepared statements, index lifecycle, heap tables, HASH partitions, savepoints, concurrent writes, "
          f"WAL recycling with a near-limit LOB, {recovery}, and shutdown passed")


if __name__ == "__main__":
    main()
