"""Exercise the release server over the MySQL protocol and across SIGKILL."""

import argparse
from concurrent.futures import ThreadPoolExecutor, TimeoutError
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path
import os
import re
import secrets
import signal
import socket
import struct
import subprocess
import tempfile
import time

import pymysql
from pymysql.constants import COMMAND, FIELD_TYPE
from pymysql.protocol import FieldDescriptorPacket, OKPacketWrapper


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
        subprocess.run([binary, "init", f"--mysql-port={port}"], cwd=directory,
                       capture_output=True, text=True, check=True, timeout=10)


@contextmanager
def server(binary, directory, password, log, stop=signal.SIGKILL):
    initialize(binary, directory)
    with log.open("w") as stderr:
        process = subprocess.Popen(
            [binary], cwd=directory, stderr=stderr,
            env={**os.environ, "SEEKDB_ROOT_PASSWORD": password},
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
    return pymysql.connect(host="127.0.0.1", port=port, user="root", password=password,
                           database=database,
                           autocommit=True, connect_timeout=3, read_timeout=30, write_timeout=30)


def reject_start(binary, directory, password, reason):
    initialize(binary, directory)
    rejected = subprocess.run(
        [binary], cwd=directory, env={**os.environ, "SEEKDB_ROOT_PASSWORD": password},
        capture_output=True, text=True, timeout=10,
    )
    assert rejected.returncode and reason in rejected.stderr, rejected


def run_startup_validation(binary, work):
    password = secrets.token_hex(16)
    directory = work / "startup-validation"
    log = work / "startup-validation.log"
    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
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
            assert cursor.fetchall() == ((10,),)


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
                assert cursor.fetchall() == ((2,),)

    select = "SELECT id, data FROM recovery ORDER BY id"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute(select)
            assert cursor.fetchall() == ((1, b"\x01"),)
            cursor.execute("INSERT INTO recovery VALUES (2, X'02')")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute(select)
            assert cursor.fetchall() == ((1, b"\x01"), (2, b"\x02"))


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
            assert cursor.fetchall() == ((1, payload), (2, b"B"))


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
            with client.cursor(pymysql.cursors.SSCursor) as stream:
                stream.execute(read)
                for number in range(1, 4):
                    assert stream.fetchone() == (number, payload, payload)
                assert stream.fetchone() is None
                stream.execute("SELECT data FROM payloads WHERE id=99")
                assert stream.fetchone() is None

                stream.execute("SELECT id+9223372036854775806 FROM payloads")
                assert stream.fetchone() == (9223372036854775807,)
                try:
                    stream.fetchone()
                except pymysql.MySQLError as error:
                    assert error.args[0] == 1105 and "Overflow" in error.args[1], error
                else:
                    raise AssertionError("arithmetic error did not terminate the result stream")
                stream.execute("SELECT 1")
                assert stream.fetchone() == (1,)
                assert stream.fetchone() is None

            with closing(connect(port, password)) as abandoned:
                abandoned.begin()
                with abandoned.cursor() as cursor:
                    cursor.execute("INSERT INTO payloads VALUES (4, X'01')")
                # Read only the field count so the client cannot drain the result on close.
                abandoned._execute_command(COMMAND.COM_QUERY, read)
                assert abandoned._read_packet().read_length_encoded_integer() == 3
            with client.cursor() as cursor:
                cursor.execute("INSERT INTO payloads VALUES (4, X'02')")
                cursor.execute("SELECT data FROM payloads WHERE id=4")
                assert cursor.fetchall() == ((b"\x02",),)


def replica(binary, action, primary, standby):
    return subprocess.run([binary, "replica", action, primary, standby],
                          capture_output=True, text=True, timeout=60)


def expect_error(cursor, sql, code, message=None):
    try:
        cursor.execute(sql)
    except pymysql.MySQLError as error:
        assert error.args[0] == code, error
        if message is not None:
            assert error.args[1] == message, error
    else:
        raise AssertionError(f"expected MySQL error {code} executing {sql}")


def run_databases(binary, work):
    password = secrets.token_hex(16)
    directory = work / "databases"
    log = work / "databases.log"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as admin, admin.cursor() as ddl:
            ddl.execute("CREATE DATABASE app")
            ddl.execute("CREATE DATABASE app_next")
            expect_error(ddl, "CREATE DATABASE app", 1007)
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
                assert reader.fetchall() == ((10,),)
                app.select_db("app_next")
                reader.execute("SELECT value FROM events WHERE id=1")
                assert reader.fetchall() == ((20,),)

                reader.execute("USE app")
                reader.execute("START TRANSACTION")
                reader.execute("UPDATE events SET value=11 WHERE id=1")
                expect_error(ddl, "DROP DATABASE app", 1205)
                reader.execute("ROLLBACK")

                reader.execute("START TRANSACTION")
                reader.execute("SELECT id FROM events WHERE value=10")
                assert reader.fetchall() == ((1,),)
                ddl.execute("DROP DATABASE app")
                expect_error(ddl, "USE app", 1049)
                reader.execute("SELECT id FROM archive WHERE id=7")
                assert reader.fetchall() == ((7,),)
                reader.execute("SELECT id FROM events WHERE value=10")
                assert reader.fetchall() == ((1,),)
                reader.execute("ROLLBACK")
                expect_error(reader, "SELECT id FROM events", 1049)

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        try:
            connect(port, password, "app").close()
        except pymysql.MySQLError as error:
            assert error.args[0] == 1049, error
        else:
            raise AssertionError("a dropped database was accepted at login")
        with closing(connect(port, password, "app_next")) as client, client.cursor() as cursor:
            cursor.execute("SELECT value FROM events WHERE id=1")
            assert cursor.fetchall() == ((20,),)
            cursor.execute("CREATE DATABASE app")
            cursor.execute("USE app")
            expect_error(cursor, "SELECT id FROM events", 1146)
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY)")
            cursor.execute("INSERT INTO events VALUES (1)")


def prepare_statement(connection, sql, parameters, columns):
    connection._execute_command(COMMAND.COM_STMT_PREPARE, sql)
    status, statement, actual_columns, actual_parameters, _, warnings = struct.unpack(
        "<BIHHBH", connection._read_packet()._data
    )
    assert (status, actual_columns, actual_parameters, warnings) == (0, columns, parameters, 0)
    fields = []
    for count in (parameters, columns):
        fields.append([connection._read_packet(FieldDescriptorPacket) for _ in range(count)])
        if count:
            assert connection._read_packet().is_eof_packet()
    return statement, fields[1]


def execute_statement(connection, statement, payload=b""):
    connection._execute_command(COMMAND.COM_STMT_EXECUTE, struct.pack("<IBI", statement, 0, 1) + payload)
    header = connection._read_packet()
    if header.is_ok_packet():
        reply = OKPacketWrapper(header)
        return reply.affected_rows, reply.server_status
    count = header.read_length_encoded_integer()
    fields = [connection._read_packet(FieldDescriptorPacket) for _ in range(count)]
    assert connection._read_packet().is_eof_packet()
    rows = []
    while True:
        packet = connection._read_packet()
        if packet.is_eof_packet():
            return fields, rows
        assert packet.read_uint8() == 0
        nulls = int.from_bytes(packet.read((count + 9) // 8), "little")
        values = []
        for slot, field in enumerate(fields):
            if nulls & (1 << (slot + 2)):
                value = None
            elif field.type_code == FIELD_TYPE.LONGLONG:
                value = int.from_bytes(packet.read(8), "little", signed=not field.flags & 32)
            else:
                value = packet.read_length_coded_string()
            values.append(value)
        rows.append(tuple(values))


def run_prepared_statements(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "prepared", password, work / "prepared.log", stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as connection, closing(connect(port, password)) as observer:
            with connection.cursor() as sql, observer.cursor() as read:
                sql.execute("CREATE TABLE prepared_rows(id BIGINT PRIMARY KEY, payload LONGBLOB)")
                sql.execute("INSERT INTO prepared_rows VALUES (1, NULL)")
                query, fields = prepare_statement(
                    connection, b"SELECT p.id, p.payload FROM prepared_rows AS p WHERE p.id=?", 1, 2
                )
                assert [(f.name, f.table_name, f.type_code) for f in fields] == [
                    ("id", "p", FIELD_TYPE.LONGLONG), ("payload", "p", FIELD_TYPE.BLOB)
                ]
                value = struct.pack("<i", 1)
                new_types = bytes((0, 1, FIELD_TYPE.LONG, 0))
                actual_fields, rows = execute_statement(connection, query, new_types + value)
                assert [(f.name, f.type_code) for f in actual_fields] == [(f.name, f.type_code) for f in fields]
                assert rows == [(1, None)]
                assert execute_statement(connection, query, b"\x00\x00" + value)[1] == [(1, None)]
                assert execute_statement(connection, query, b"\x01\x00")[1] == []
                for payload in (b"", b"\x00\x00" + value + b"extra"):
                    try:
                        execute_statement(connection, query, payload)
                    except pymysql.MySQLError as error:
                        assert error.args[0] == 1210, error
                    else:
                        raise AssertionError("malformed execute packet was accepted")
                assert execute_statement(connection, query, b"\x00\x00" + value)[1] == [(1, None)]

                sql.execute("CREATE DATABASE another_db")
                sql.execute("USE another_db")
                sql.execute("CREATE TABLE prepared_rows(id BIGINT PRIMARY KEY, payload LONGBLOB)")
                sql.execute("INSERT INTO prepared_rows VALUES (1, X'6F74686572')")
                assert execute_statement(connection, query, b"\x00\x00" + value)[1] == [(1, None)]
                sql.execute("USE test")

                begin, _ = prepare_statement(connection, b"START TRANSACTION", 0, 0)
                commit, _ = prepare_statement(connection, b"COMMIT", 0, 0)
                rollback, _ = prepare_statement(connection, b"ROLLBACK", 0, 0)
                insert, _ = prepare_statement(connection, b"INSERT INTO prepared_rows VALUES (?, ?)", 2, 0)
                insert_types = bytes((0, 1, FIELD_TYPE.LONG, 0, FIELD_TYPE.BLOB, 0))
                assert execute_statement(connection, begin)[1] & 1
                assert execute_statement(connection, insert, insert_types + struct.pack("<i", 2) + b"\x01x")[0] == 1
                read.execute("SELECT payload FROM prepared_rows WHERE id=2")
                assert read.fetchall() == ()
                assert not execute_statement(connection, rollback)[1] & 1
                assert execute_statement(connection, begin)[1] & 1
                for chunk in (b"a\x00", b"b"):
                    connection._execute_command(COMMAND.COM_STMT_SEND_LONG_DATA, struct.pack("<IH", insert, 1) + chunk)
                assert execute_statement(connection, insert, b"\x00\x00" + struct.pack("<i", 2))[0] == 1
                assert not execute_statement(connection, commit)[1] & 1
                read.execute("SELECT payload FROM prepared_rows WHERE id=2")
                assert read.fetchall() == ((b"a\x00b",),)

                connection._execute_command(COMMAND.COM_STMT_SEND_LONG_DATA, struct.pack("<IH", insert, 1) + b"discard")
                connection._execute_command(COMMAND.COM_STMT_RESET, struct.pack("<I", insert))
                assert connection._read_packet().is_ok_packet()
                assert execute_statement(connection, insert, b"\x00\x00" + struct.pack("<i", 3) + b"\x04keep")[0] == 1
                read.execute("SELECT payload FROM prepared_rows WHERE id=3")
                assert read.fetchall() == ((b"keep",),)
                connection._execute_command(COMMAND.COM_STMT_CLOSE, struct.pack("<I", query))
                try:
                    execute_statement(connection, query)
                except pymysql.MySQLError as error:
                    assert error.args[0] == 1243, error
                else:
                    raise AssertionError("closed statement remained executable")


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
            assert read.fetchall() == ((10,),)
            write.execute("UPDATE events SET amount=20 WHERE id=1")
            read.execute(select)
            assert read.fetchall() == ((10,),)
            expect_error(read, "SET TRANSACTION READ WRITE", 1568)
            expect_error(read, "UPDATE events SET amount=0 WHERE id=99", 1792)
            expect_error(read, "INSERT INTO events VALUES (2, 20)", 1792)
            read.execute("ROLLBACK")

            read.execute("SET SESSION TRANSACTION READ ONLY, ISOLATION LEVEL READ COMMITTED")
            read.execute("START TRANSACTION")
            read.execute(select)
            assert read.fetchall() == ((20,),)
            write.execute("START TRANSACTION")
            write.execute("UPDATE events SET amount=30 WHERE id=1")
            read.execute(select)
            assert read.fetchall() == ((20,),)
            write.execute("COMMIT")
            read.execute(select)
            assert read.fetchall() == ((30,),)
            read.execute("SET SESSION TRANSACTION READ WRITE")
            expect_error(read, "DELETE FROM events WHERE id=99", 1792)
            read.execute("COMMIT")
            read.execute("INSERT INTO events VALUES (2, 20)")

            read.execute("SET SESSION TRANSACTION READ ONLY")
            read.execute("SET TRANSACTION READ WRITE")
            read.execute("INSERT INTO events VALUES (3, 30)")
            expect_error(read, "INSERT INTO events VALUES (4, 40)", 1792)
            expect_error(read, "DROP TABLE events", 1792)
            read.execute("SELECT id, amount FROM events ORDER BY id")
            assert read.fetchall() == ((1, 30), (2, 20), (3, 30))

            read.execute("SET SESSION TRANSACTION READ WRITE")
            read.execute("SET TRANSACTION READ ONLY")
            expect_error(read, "DELETE FROM events WHERE id=3", 1792)
            read.execute("DELETE FROM events WHERE id=3")
            assert read.rowcount == 1

            read.execute("SET autocommit=0")
            read.execute("SET SESSION TRANSACTION READ ONLY")
            expect_error(read, "DELETE FROM events WHERE id=2", 1792)
            read.execute("SET SESSION TRANSACTION READ WRITE")
            expect_error(read, "CREATE TABLE blocked(id BIGINT PRIMARY KEY)", 1792)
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
            update_id, _ = prepare_statement(
                connections[1], b"UPDATE locked_rows SET value=value+1 WHERE id=?", 1, 0
            )
            parameter = bytes((0, 1, FIELD_TYPE.LONG, 0)) + struct.pack("<i", 1)
            update = pool.submit(execute_statement, connections[1], update_id, parameter)
            waiting(update)
            holder.execute("COMMIT")
            affected, status = update.result(timeout=5)
            assert affected == 1 and status & 1
            observer.execute("SELECT value FROM locked_rows ORDER BY id")
            assert observer.fetchall() == ((15,), (20,))
            waiter.execute("SELECT value FROM locked_rows ORDER BY id")
            assert waiter.fetchall() == ((16,), (25,))
            waiter.execute("COMMIT")
            observer.execute("SELECT value FROM locked_rows ORDER BY id")
            assert observer.fetchall() == ((16,), (25,))

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=19 WHERE id=1")
            waiter.execute("SET ob_trx_lock_timeout=160000")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=26 WHERE id=2")
            started = time.monotonic()
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", 1205)
            assert time.monotonic() - started >= 0.12
            waiter.execute("COMMIT")
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == ((26,),)

            waiter.execute("SET ob_trx_lock_timeout=-1")
            waiter.execute("SET ob_query_timeout=160000")
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", 4012, "Statement timeout")
            waiter.execute("SET ob_query_timeout=10000000")
            waiter.execute("SET ob_trx_timeout=500000")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=29 WHERE id=2")
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", 4012, "Transaction timeout")
            waiter.execute("SET ob_trx_timeout=86400000000")
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == ((26,),)
            holder.execute("ROLLBACK")

            holder.execute("CREATE UNIQUE INDEX locked_value ON locked_rows(value)")
            holder.execute("BEGIN")
            holder.execute("INSERT INTO locked_rows VALUES (3,30)")
            duplicate = pool.submit(
                expect_error, waiter, "INSERT INTO locked_rows VALUES (4,40),(5,30)", 1062
            )
            waiting(duplicate)
            holder.execute("COMMIT")
            duplicate.result(timeout=5)
            observer.execute("SELECT id FROM locked_rows ORDER BY id")
            assert observer.fetchall() == ((1,), (2,), (3,))

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=17 WHERE id=1")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=27 WHERE id=2")
            older = pool.submit(holder.execute, "UPDATE locked_rows SET value=28 WHERE id=2")
            waiting(older)
            expect_error(waiter, "UPDATE locked_rows SET value=18 WHERE id=1", 1213)
            assert older.result(timeout=5) == 1
            holder.execute("COMMIT")
            observer.execute("SELECT value FROM locked_rows ORDER BY id")
            assert observer.fetchall() == ((17,), (28,), (30,))

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=18 WHERE id=1")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=40 WHERE id=2")
            disconnected = pool.submit(waiter.execute, "UPDATE locked_rows SET value=19 WHERE id=1")
            waiting(disconnected)
            connections[1]._sock.shutdown(socket.SHUT_RDWR)
            try:
                disconnected.result(timeout=5)
            except pymysql.MySQLError as error:
                assert error.args[0] == 2013, error
            else:
                raise AssertionError("closed connection returned a result")
            observer.execute("SET ob_trx_lock_timeout=2000000")
            observer.execute("UPDATE locked_rows SET value=value+1 WHERE id=2")
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == ((29,),)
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
                expect_error(cursor, "DROP INDEX by_value ON events", 1205)
                writer.execute("ROLLBACK")
            cursor.execute("DROP INDEX BY_VALUE ON events")
            expect_error(cursor, "DROP INDEX by_value ON events", 1091)
            cursor.execute("UPDATE events SET value=30 WHERE id=2")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE INDEX by_value ON events(value)")
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == ((2,),)
            cursor.execute("SELECT id FROM events WHERE value=20")
            assert cursor.fetchall() == ()


def run_unique_index(binary, work):
    password = secrets.token_hex(16)
    directory = work / "unique-index"
    log = work / "unique-index.log"
    with server(binary, directory, password, log) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, value BIGINT)")
            cursor.execute("INSERT INTO events VALUES (1, 10), (2, 10), (3, NULL), (4, NULL)")
            ddl = "CREATE UNIQUE INDEX by_value ON events(value)"
            expect_error(cursor, ddl, 1062)
            cursor.execute("UPDATE events SET value=20 WHERE id=2")
            cursor.execute(ddl)
            expect_error(cursor, "UPDATE events SET value=10 WHERE id=2", 1062)
            expect_error(cursor, "INSERT INTO events VALUES (5, 50), (6, 10)", 1062)
            cursor.execute("SELECT id FROM events WHERE value=20")
            assert cursor.fetchall() == ((2,),)
            cursor.execute("SELECT id FROM events WHERE value=50")
            assert cursor.fetchall() == ()

        def claim(number):
            with closing(connect(port, password)) as client, client.cursor() as cursor:
                try:
                    cursor.execute("INSERT INTO events VALUES (%s, 30)", (number,))
                except pymysql.MySQLError as error:
                    assert error.args[0] == 1062, error
                    return None
                return number

        with ThreadPoolExecutor(max_workers=2) as pool:
            winners = [number for number in pool.map(claim, (7, 8)) if number is not None]
        assert len(winners) == 1

    with server(binary, directory, password, log, stop=signal.SIGTERM) as (_, port):
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == ((winners[0],),)
            expect_error(cursor, "INSERT INTO events VALUES (9, 30)", 1062)
            cursor.execute("START TRANSACTION")
            cursor.execute("SAVEPOINT before_transfer")
            cursor.execute("DELETE FROM events WHERE value=30")
            cursor.execute("INSERT INTO events VALUES (9, 30)")
            cursor.execute("ROLLBACK TO SAVEPOINT before_transfer")
            cursor.execute("COMMIT")
            cursor.execute("SELECT id FROM events WHERE value=30")
            assert cursor.fetchall() == ((winners[0],),)
            cursor.execute("DROP INDEX by_value ON events")
            cursor.execute("INSERT INTO events VALUES (9, 30)")


def increment_with_retry(cursor):
    deadline = time.monotonic() + 10
    while True:
        try:
            cursor.execute("UPDATE events SET amount=amount+1 WHERE id=1")
        except pymysql.OperationalError as error:
            # The implicit transaction rolled back on these conflicts.
            # A disconnect or uncertain commit must fail the test.
            if error.args[0] not in (1205, 1213) or time.monotonic() >= deadline:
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
            assert old.fetchall() == ((10,),)
            cursor.execute("UPDATE events SET amount=11 WHERE id=1")
            literal = "X'" + payload.hex() + "'"
            for number in range(1, 21):
                cursor.execute(f"INSERT INTO payloads VALUES ({number}, {literal})")
            wait_for_log(process, log, r"recycled WAL through [1-9]\d*")
            old.execute("SELECT id FROM events WHERE amount=10")
            assert old.fetchall() == ((1,),)
            old.execute("INSERT INTO events VALUES (90, 900)")
            expect_error(old, "INSERT INTO events VALUES (91, 200)", 1062)
            old.execute("SELECT id FROM events WHERE amount=900")
            assert old.fetchall() == ((90,),)
            expect_error(old, "UPDATE events SET amount=100 WHERE id=1", 1213)
            old.execute("SELECT id, amount FROM events ORDER BY id")
            assert old.fetchall() == ((1, 11), (2, 200))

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
            assert cursor.fetchall() == ((1, 171), (2, 200))
            cursor.execute("SELECT id FROM events WHERE amount=200")
            assert cursor.fetchall() == ((2,),)
            expect_error(cursor, "INSERT INTO events VALUES (7, 200)", 1062)
            cursor.execute("SELECT data FROM payloads WHERE id=20")
            assert cursor.fetchall() == ((payload,),)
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
            assert cursor.fetchall() == ((1, 171), (2, 200), (3, 30))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--single-node", action="store_true", help="exercise recovery on a single server")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="seekdb-native-") as directory:
        binary = options.binary.resolve(strict=True)
        run_startup_validation(binary, Path(directory))
        run_crash_with_open_transaction(binary, Path(directory))
        run_streamed_lobs(binary, Path(directory))
        run_lob_after_recycling(binary, Path(directory))
        run_databases(binary, Path(directory))
        run_transaction_modes(binary, Path(directory))
        run_row_lock_waits(binary, Path(directory))
        run_prepared_statements(binary, Path(directory))
        run_index_lifecycle(binary, Path(directory))
        run_unique_index(binary, Path(directory))
        run(binary, Path(directory), options.single_node)
    recovery = "single-node recovery" if options.single_node else "switchover"
    print("Native MySQL startup validation, open-transaction crash, streamed LOBs, database "
          "namespaces, transaction modes, row lock waits, prepared statements, index lifecycle, savepoints, concurrent writes, "
          f"WAL recycling with a near-limit LOB, {recovery}, and shutdown passed")


if __name__ == "__main__":
    main()
