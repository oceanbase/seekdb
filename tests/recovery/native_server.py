"""Exercise the release server over the PostgreSQL protocol and across SIGKILL."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager
from datetime import datetime, timedelta, timezone
from decimal import Decimal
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
from threading import Barrier, Event
from uuid import UUID

import psycopg
from psycopg.pq import DiagnosticField, ExecStatus, TransactionStatus

from postgres_copy import check_copy_protocol


def wait_for_log(process, log, pattern):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and process.poll() is None:
        match = re.search(pattern, log.read_text())
        if match:
            return match
        time.sleep(0.05)
    raise AssertionError(f"did not observe {pattern!r} in {log.read_text()}")


def server_command(binary, directory):
    directory.mkdir(parents=True, exist_ok=True)
    with socket.socket() as listener:
        listener.bind(("0.0.0.0", 0))
        port = listener.getsockname()[1]
    return [binary, f"--port={port}"]


@contextmanager
def server(binary, directory, password, log, stop=signal.SIGKILL, *, options=()):
    command = [*server_command(binary, directory), *options]
    environment = os.environ.copy()
    if password is None:
        environment.pop("SEEKDB_ROOT_PASSWORD", None)
    else:
        environment["SEEKDB_ROOT_PASSWORD"] = password
    with log.open("w") as stderr:
        process = subprocess.Popen(
            command, cwd=directory, stderr=stderr,
            env=environment,
        )
        try:
            match = wait_for_log(process, log, r"listening on 0\.0\.0\.0:(\d+)")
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


def connect(port, password, database=None, **startup):
    return psycopg.connect(host="127.0.0.1", port=port, user="root", password=password,
                           dbname=database or "test", sslmode="disable",
                           autocommit=True, connect_timeout=3, prepare_threshold=None, **startup)


def check_named_time_zones(client):
    # pgcli sends a quoted identifier after comparing SHOW with the client zone.
    client.execute('SET TIME ZONE "Asia/Shanghai"')
    assert client.info.parameter_status("TimeZone") == "Asia/Shanghai"
    client.execute("BEGIN")
    client.execute("SET LOCAL TIME ZONE 'America/New_York'")
    assert client.info.parameter_status("TimeZone") == "America/New_York"
    for month, hours in ((1, -5), (7, -4)):
        instant = datetime(2024, month, 1, 12, tzinfo=timezone.utc)
        for binary in (False, True):
            value, = client.execute("SELECT %s::timestamptz", (instant,), binary=binary).fetchone()
            assert value == instant and value.utcoffset() == timedelta(hours=hours)
    client.execute("ROLLBACK")
    assert client.info.parameter_status("TimeZone") == "Asia/Shanghai"
    client.execute("RESET TIME ZONE")


def check_parameter_encoding(client):
    warnings = []

    def record(diag):
        warnings.append((diag.sqlstate, diag.severity, diag.message_primary, diag.message_detail))

    client.add_notice_handler(record)
    client.execute("SET client_encoding='LATIN1'")
    client.execute(r"SET timezone=U&'<\00E9>-4'")
    assert client.pgconn.parameter_status(b"TimeZone") == b"<\xe9>-4"
    client.execute(r"SET timezone=U&'<\20AC>-2'")
    assert warnings == [("22P05", "WARNING", 'could not report value of parameter "TimeZone" to the client',
                         'The value cannot be converted to client encoding "LATIN1".')], warnings
    assert client.pgconn.parameter_status(b"TimeZone") == b"<\xe9>-4"
    client.execute("RESET client_encoding")
    assert client.execute("SHOW TimeZone").fetchone() == ("<€>-2",)
    client.remove_notice_handler(record)


def check_parameter_status(port, password):
    with closing(connect(port, password)) as client:
        check_parameter_encoding(client)
    # Check libpq's own cache, which can only be updated by ParameterStatus.
    with closing(connect(port, password)) as client:
        # psycopg uses the advertised zoneinfo key for binary timestamptz.
        assert client.info.parameter_status("TimeZone") == "Etc/GMT-8"
        before = datetime.now(timezone.utc)
        client.execute("BEGIN")
        now = client.execute("SELECT now()", binary=True).fetchone()[0]
        assert before <= now <= datetime.now(timezone.utc)
        assert now.utcoffset() == timedelta(hours=8)
        assert client.execute("SELECT localtimestamp").fetchone()[0] == now.replace(tzinfo=None)
        client.execute("SET LOCAL TIME ZONE 'UTC'")
        assert client.execute("SELECT now()", binary=True).fetchone()[0] == now
        client.execute("SET LOCAL TIME ZONE '-05:45'")
        # Check the server's raw value even when the driver has no zoneinfo key.
        for fmt in (0, 1):
            row = client.pgconn.exec_params(b"SELECT now()", [], result_format=fmt)
            field = row.get_value(0, 0)
            if fmt:
                epoch = datetime(2000, 1, 1, tzinfo=timezone.utc)
                assert epoch + timedelta(microseconds=int.from_bytes(field, "big", signed=True)) == now
            else:
                assert field.endswith(b"+05:45") and datetime.fromisoformat(field.decode()) == now
        client.execute("ROLLBACK")
    with closing(connect(port, password, application_name="initial",
                         options="-c TimeZone=+05:00 -c statement_timeout=5s -c intervalstyle=postgres_verbose")) as client:
        status = client.info.parameter_status
        assert status("application_name") == "initial"
        assert status("IntervalStyle") == "postgres_verbose"
        client.execute("SET IntervalStyle TO iso_8601")
        assert status("IntervalStyle") == "iso_8601"
        client.execute("RESET IntervalStyle")
        assert status("IntervalStyle") == "postgres_verbose"
        assert status("TimeZone") == "Etc/GMT+5"
        assert client.execute("SHOW statement_timeout").fetchone() == ("5s",)
        client.execute("BEGIN")
        client.execute("SET LOCAL application_name='outer'")
        assert status("application_name") == "outer"
        client.execute("SAVEPOINT s")
        client.execute("SELECT set_config(%s, %s, false)", ("application_name", "inner"), prepare=True)
        assert status("application_name") == "inner"
        statement = "SELECT upper(current_setting(%s)), current_schema()"
        args = ("application_name",)
        assert client.execute(statement, args, prepare=True).fetchone() == ("INNER", "public")
        client.execute("ROLLBACK TO s")
        assert status("application_name") == "outer"
        client.execute("SET LOCAL search_path=pg_catalog,public")
        assert client.execute(statement, args, prepare=True).fetchone() == ("OUTER", "pg_catalog")
        client.execute("COMMIT")
        assert status("application_name") == "initial"
        client.execute("BEGIN")
        client.execute("SET LOCAL TimeZone='UTC'")
        assert status("TimeZone") == "UTC"
        try:
            client.execute("SHOW unknown_parameter")
        except psycopg.errors.UndefinedObject:
            assert status("TimeZone") == "Etc/GMT+5"
        else:
            raise AssertionError("unknown parameter accepted")
        client.execute("ROLLBACK")
        for binary in (True, False):
            now = client.execute("SELECT now()", binary=binary).fetchone()[0]
            assert now.utcoffset() == timedelta(hours=-5)
    with closing(connect(port, password, options="-c client_encoding=LATIN1")) as latin:
        assert latin.info.parameter_status("client_encoding") == "LATIN1"
    try:
        connect(port, password, options="-c client_encoding=unknown").close()
    except psycopg.OperationalError as error:
        assert "client_encoding" in str(error), error
    else:
        raise AssertionError("unsupported startup encoding accepted")


def run_local_login(binary, work):
    directory = work / "local-login"
    log = work / "local-login.log"
    for password in (None, ""):
        with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
            check_parameter_status(port, "")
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


def run_password_login(binary, work):
    password = secrets.token_hex(16)
    directory = work / "password-login"
    log = work / "password-login.log"
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        check_parameter_status(port, password)
        try:
            connect(port, "wrong-password").close()
        except psycopg.OperationalError as error:
            assert "authentication failed" in str(error), error
        else:
            raise AssertionError("invalid PostgreSQL password was accepted")
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("SELECT 1")
            assert cursor.fetchone() == (1,)


def run_role_login(binary, work):
    directory = work / "role-login"
    log = work / "role-login.log"
    bootstrap, root, first, second = (secrets.token_hex(16) for _ in range(4))

    def fresh(port, password, user="app_login"):
        return psycopg.connect(host="127.0.0.1", port=port, user=user, password=password,
                               dbname="test", sslmode="disable", autocommit=True, connect_timeout=3)

    def rejected(port, password, user="app_login"):
        try:
            fresh(port, password, user).close()
        except psycopg.OperationalError as error:
            assert "authentication failed" in str(error), error
        else:
            raise AssertionError(f"unexpected login as {user}")

    def check_identity(client):
        assert client.execute("SELECT current_user, session_user").fetchone() == ("app_login", "app_login")
        assert client.info.parameter_status("session_authorization") == "app_login"

    with server(binary, directory, bootstrap, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, bootstrap)) as admin:
            admin.execute("SET scram_iterations = 8192")
            admin.execute("BEGIN")
            admin.execute(f"CREATE ROLE app_login LOGIN PASSWORD '{first}'")
            rejected(port, first)
            admin.execute("ROLLBACK")
            rejected(port, first)
            admin.execute(f"CREATE ROLE app_login LOGIN PASSWORD '{first}'")
            with closing(fresh(port, first)) as user:
                check_identity(user)
                for query in ("SET ROLE root", "SET SESSION AUTHORIZATION root", "SELECT rolpassword FROM pg_authid"):
                    try:
                        user.execute(query)
                    except psycopg.errors.InsufficientPrivilege:
                        pass
                    else:
                        raise AssertionError(f"unexpected privilege for {query}")
                user.execute("RESET SESSION AUTHORIZATION")
                check_identity(user)
                user.execute("BEGIN")
                user.execute(f"ALTER USER app_login PASSWORD '{second}'")
                rejected(port, second)
                with closing(fresh(port, first)) as previous:
                    check_identity(previous)
                user.execute("ROLLBACK")
                rejected(port, second)
                with closing(fresh(port, first)) as previous:
                    check_identity(previous)
                user.execute(f"ALTER USER app_login PASSWORD '{second}'")
            rejected(port, first)
            with closing(fresh(port, second)) as user:
                check_identity(user)
            admin.execute("ALTER ROLE app_login NOLOGIN")
            rejected(port, second)
            admin.execute("ALTER ROLE app_login LOGIN")
            admin.execute("REVOKE CONNECT ON DATABASE test FROM PUBLIC")
            try:
                fresh(port, second).close()
            except psycopg.OperationalError as error:
                assert "permission denied" in str(error), error
            else:
                raise AssertionError("login without database CONNECT privilege")
            admin.execute("GRANT CONNECT ON DATABASE test TO app_login")
            with closing(fresh(port, second)) as user:
                check_identity(user)
            admin.execute("BEGIN")
            admin.execute(f"ALTER USER root PASSWORD '{root}'")
            admin.execute("ROLLBACK")
            rejected(port, root, "root")
            with closing(connect(port, bootstrap)) as original:
                original.execute(f"ALTER USER root PASSWORD '{root}'")
            rejected(port, bootstrap, "root")
            with closing(connect(port, root)) as current:
                assert current.execute("SELECT current_user").fetchone() == ("root",)

    # The bootstrap environment is never a password reset mechanism.
    for environment in (bootstrap, None):
        with server(binary, directory, environment, log, stop=signal.SIGTERM) as port:
            rejected(port, bootstrap, "root")
            rejected(port, first)
            with closing(connect(port, root)), closing(fresh(port, second)) as user:
                check_identity(user)
    with server(binary, directory, None, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, root)) as admin:
            admin.execute("ALTER USER app_login PASSWORD NULL")
            rejected(port, second)


def run_streamed_lobs(binary, work):
    password = secrets.token_hex(16)
    directory = work / "streamed-results"
    log = work / "streamed-results.log"
    payload = b"\x00\xff" * (4 * 1024 * 1024)
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            cursor.execute("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data BYTEA)")
            literal = "'\\x" + payload.hex() + "'::bytea"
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
                abandoned.execute("INSERT INTO payloads VALUES (4, '\\x01'::bytea)")
                # Send the statement and disconnect without draining the result.
                abandoned.pgconn.send_query(read.encode())
                with socket.fromfd(abandoned.pgconn.socket, socket.AF_INET, socket.SOCK_STREAM) as fd:
                    fd.shutdown(socket.SHUT_RDWR)
            with client.cursor() as cursor:
                cursor.execute("INSERT INTO payloads VALUES (4, '\\x02'::bytea)")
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


def check_query_diagnostics(client):
    for sql, token, context in (
        ("SELECT repeat('字',20)::json", "字" * 20, "JSON data, line 1: ..." + "字" * 16),
        (r"SELECT E'  \n  nope \n'::json", "nope", "JSON data, line 2:   nope..."),
        ("SELECT '[abc]'::jsonb", "abc", "JSON data, line 1: [abc..."),
    ):
        diag = expect_error(client, sql, "22P02")
        assert diag.message_detail == f'Token "{token}" is invalid.'
        assert diag.context == context, diag.context

    client.execute("CREATE TEMP TABLE probe_alias(id int)")
    for sql in (
        "DELETE FROM probe_alias AS p WHERE probe_alias.id = 0",
        "UPDATE probe_alias p SET id = 1 WHERE probe_alias.id = 0",
        "SELECT probe_alias.id FROM probe_alias p",
    ):
        diag = expect_error(client, sql, "42P01")
        assert diag.statement_position == str(sql.index("probe_alias.id") + 1)
        assert diag.message_hint == 'Perhaps you meant to reference the table alias "p".'
    client.execute("SELECT id FROM probe_alias WHERE EXISTS (SELECT 1 FROM probe_alias p WHERE p.id = probe_alias.id)")

    # A syntax error anywhere in a simple query batch must precede all results.
    for sql in ("SELECT 5 ; SELECT 6 + ; SELECT 7", "select '树;叶'; /* 注释 */ select 1; select 2 + ;"):
        client.pgconn.send_query(sql.encode())
        result, = client.wait(psycopg.generators.execute(client.pgconn))
        assert result.error_field(DiagnosticField.SQLSTATE) == b"42601", result.error_message
        assert result.error_field(DiagnosticField.STATEMENT_POSITION) == str(sql.rindex("+ ;") + 3).encode()


def check_trigger_notices(client):
    notices = []

    def record(diag):
        notices.append((diag.severity, diag.sqlstate, diag.message_primary))

    client.add_notice_handler(record)
    client.execute("""
        BEGIN;
        CREATE TABLE sender(k int);
        CREATE TABLE receiver(k int);
        CREATE FUNCTION receive_packet() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          RAISE WARNING 'receive %', pg_trigger_depth();
          RAISE EXCEPTION SQLSTATE 'U9999';
        END;
        $$;
        CREATE TRIGGER receive BEFORE INSERT ON receiver FOR EACH ROW EXECUTE FUNCTION receive_packet();
        CREATE FUNCTION send_packet() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          RAISE NOTICE 'send %', pg_trigger_depth();
          BEGIN
            INSERT INTO receiver VALUES (NEW.k);
          EXCEPTION WHEN SQLSTATE 'U9999' THEN
            RAISE NOTICE 'caught % %', SQLSTATE,pg_trigger_depth();
          END;
          IF NEW.k=2 THEN
            INSERT INTO receiver VALUES (NEW.k);
          END IF;
          RETURN NEW;
        END;
        $$;
        CREATE TRIGGER send BEFORE INSERT ON sender FOR EACH ROW EXECUTE FUNCTION send_packet();
        INSERT INTO sender VALUES (1);
        SAVEPOINT safe;
    """)
    expected = [("NOTICE", "00000", "send 1"), ("WARNING", "01000", "receive 2"),
                ("NOTICE", "00000", "caught U9999 1")]
    assert notices == expected, notices
    notices.clear()
    diag = expect_error(client, "INSERT INTO sender VALUES (2)", "U9999", "U9999")
    assert diag.context == """PL/pgSQL function receive_packet() line 4 at RAISE
SQL statement "INSERT INTO receiver VALUES (NEW.k)"
PL/pgSQL function send_packet() line 10 at SQL statement""", diag.context
    assert notices == [*expected, ("WARNING", "01000", "receive 2")], notices
    client.execute("ROLLBACK TO safe")
    counts = client.execute("SELECT pg_trigger_depth(),(SELECT count(*) FROM sender),(SELECT count(*) FROM receiver)")
    assert counts.fetchone() == (0, 1, 0)
    client.execute("ROLLBACK")
    client.remove_notice_handler(record)


def check_function_context(client):
    client.execute("""
        BEGIN;
        CREATE FUNCTION test_quotient(x float8) RETURNS float8 LANGUAGE plpgsql AS $$
        BEGIN
          RETURN 8/x;
        END
        $$;
        CREATE FUNCTION outer_quotient() RETURNS void LANGUAGE plpgsql AS $$
        BEGIN
          PERFORM test_quotient(0.0);
        END
        $$;
    """)
    diag = expect_error(client, "SELECT outer_quotient()", "22012")
    assert diag.context == """PL/pgSQL function test_quotient(double precision) line 3 at RETURN
SQL statement "SELECT test_quotient(0.0)"
PL/pgSQL function outer_quotient() line 3 at PERFORM""", diag.context
    client.execute("ROLLBACK")

    client.execute("""
        BEGIN;
        CREATE TABLE src(i int);
        CREATE TABLE aux(i int);
        CREATE TABLE dest(i int);
        CREATE FUNCTION wrap_query() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          INSERT INTO aux VALUES(NEW.i);
          RETURN NEW;
        END;
        $$;
        CREATE TRIGGER bx AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION wrap_query();
        CREATE FUNCTION inner_query() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
        CREATE TRIGGER by_row AFTER INSERT ON aux FOR EACH ROW EXECUTE FUNCTION inner_query();
    """)
    caller = """
SQL statement "INSERT INTO aux VALUES(NEW.i)"
PL/pgSQL function wrap_query() line 3 at SQL statement"""
    # Only the innermost command owns the cursor position. Each caller adds context.
    for statement, operation, state, query, position in (
        ("INSERT INTO no_such_table VALUES(NEW.i)", "SQL statement", "42P01",
         "INSERT INTO no_such_table VALUES(NEW.i)", "13"),
        ("INSERT INTO dest(unknown_field) VALUES(NEW.i)", "SQL statement", "42703",
         "INSERT INTO dest(unknown_field) VALUES(NEW.i)", "18"),
        ("INSERT INTO dest VALUES(no_such_column)", "SQL statement", "42703",
         "INSERT INTO dest VALUES(no_such_column)", "25"),
        ("PERFORM upper('效'), no_such_column FROM dest", "PERFORM", "42703",
         "SELECT upper('效'), no_such_column FROM dest", "20"),
        ("EXECUTE 'SELECT µ FROM not_there'", "EXECUTE", "42P01", "SELECT µ FROM not_there", "15"),
        ("EXECUTE 'SELECT 1 + '", "EXECUTE", "42601", "SELECT 1 + ", "12"),
        ("NEW.i := no_such_column + 1", "assignment", "42703", "NEW.i := no_such_column + 1", "10"),
        ("RETURN no_such_column", "RETURN", "42703", "no_such_column", "1"),
        ("SELECT x INTO NEW.i FROM dest", "SQL statement", "42703", "SELECT x            FROM dest", "8"),
        ("PERFORM does_not_exist(NEW.i)", "PERFORM", "42883", "SELECT does_not_exist(NEW.i)", "8"),
        ("EXECUTE 'SELECT 1/0'", "EXECUTE", "22012", "SELECT 1/0", None),
        ("INSERT INTO dest VALUES (NEW.bad)", "SQL statement", "42703", "INSERT INTO dest VALUES (NEW.bad)", None),
        ("INSERT INTO dest SELECT new.bad FROM dest new", "SQL statement", "42703",
         "INSERT INTO dest SELECT new.bad FROM dest new", None),
    ):
        client.execute("SAVEPOINT p")
        client.execute(f"""CREATE OR REPLACE FUNCTION inner_query() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  {statement};
  RETURN NEW;
END;
$$""")
        diag = expect_error(client, "INSERT INTO src VALUES(0)", state)
        context = f"PL/pgSQL function inner_query() line 3 at {operation}" + caller
        if position is None:
            if state == "42703":
                assert diag.message_primary == 'record "new" has no field "bad"'
            context = f'SQL statement "{query}"\n' + context
            query = None
        assert diag.statement_position is None
        assert (diag.internal_position, diag.internal_query) == (position, query), statement
        assert diag.context == context, (statement, diag.context)
        client.execute("ROLLBACK TO p")
    client.execute("ROLLBACK")


def check_trigger_cancellation(client, observer):
    client.execute("""
        BEGIN;
        CREATE TABLE delay_source(i int);
        CREATE TABLE delay_target(i int);
        CREATE FUNCTION delay_write() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          INSERT INTO delay_target VALUES(NEW.i);
          IF NEW.i=1 THEN
            PERFORM pg_sleep(10);
          ELSE
            PERFORM pg_sleep(0.2);
          END IF;
          RETURN NEW;
        END;
        $$;
        CREATE TRIGGER delay BEFORE INSERT ON delay_source FOR EACH ROW EXECUTE FUNCTION delay_write();
        SAVEPOINT clean;
    """)

    def check(diag, reason):
        assert diag.message_primary == "canceling statement due to " + reason
        assert client.info.transaction_status == TransactionStatus.INERROR
        assert "PL/pgSQL function delay_write()" in diag.context and "at PERFORM" in diag.context
        client.execute("ROLLBACK TO clean")
        counts = client.execute("SELECT pg_trigger_depth(), (SELECT count(*) FROM delay_source), "
                                "(SELECT count(*) FROM delay_target)")
        assert counts.fetchone() == (0, 0, 0)

    pid = client.info.backend_pid
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(expect_error, client, "INSERT INTO delay_source VALUES(1)", "57014")
        deadline = time.monotonic() + 5
        while not observer.execute("SELECT 1 FROM pg_stat_activity WHERE pid=%s "
                                   "AND state='active' AND wait_event='PgSleep'", (pid,)).fetchone():
            assert not pending.done() and time.monotonic() < deadline, "trigger did not enter pg_sleep"
            time.sleep(0.005)
        sent = time.monotonic()
        client.cancel()
        diag = pending.result(timeout=5)
        assert time.monotonic() - sent < 5
        check(diag, "user request")
    client.execute("SET LOCAL statement_timeout='500ms'")
    check(expect_error(client, "INSERT INTO delay_source VALUES(2),(3),(4),(5),(6)", "57014"), "statement timeout")
    client.execute("ROLLBACK")


def run_error_fields(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "diagnostics", password, work / "diagnostics.log") as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            check_query_diagnostics(client)
            check_function_context(client)
            check_trigger_notices(client)
            with closing(connect(port, password)) as observer:
                check_trigger_cancellation(client, observer)
            expect_error(cursor, "SELECT DATE '2026-02-30' IS NULL", "22008")
            cursor.execute("SELECT TIMESTAMP 'infinity'::text")
            assert cursor.fetchone() == ("infinity",)
            cursor.execute("SELECT CAST('2026-02-28' AS DATE) IS NULL")
            assert cursor.fetchone() == (False,)
            cursor.execute("SELECT TIME '24:00:00'::text")
            assert cursor.fetchone() == ("24:00:00",)
            expect_error(cursor, "SELECT TIME '24:00:00.01' IS NULL", "22008")
            expect_error(cursor, "SELECT CAST(NULL AS DATETIME(3)) IS NULL", "0A000")
            for text in ("not-a-date", "2000-01-01", None):
                try:
                    cursor.execute("SELECT CAST(%s AS DATETIME) IS NULL", (text,), prepare=True)
                except psycopg.Error as error:
                    assert error.sqlstate == "0A000", error
                else:
                    raise AssertionError(f"accepted an unsupported DATETIME cast for {text!r}")
            cursor.execute("SELECT 3.5 = 3.50")
            assert cursor.fetchall() == [(1,)]
            for binary in (False, True):
                with client.cursor(binary=binary) as numeric:
                    numeric.execute("SELECT 3.50, -3.50, 0.00")
                    assert [str(v) for v in numeric.fetchone()] == ["3.50", "-3.50", "0.00"]
            # The wire reports character positions, even after multibyte text.
            for query, state, token in (
                ("SELECT 123 /* gap */ || 2.5", "42883", "||"),
                ("SELECT '1'::xid /* gap */   >= '2'::xid", "42883", ">="),
                ("SELECT 1::oid8 /* gap */   ::oid", "42846", "::oid"),
                ("SELECT 'x'::xid8", "22P02", "'x'"),
                ("SELECT 1 GROUP BY 4", "42P10", "4"),
                ("SELECT 1 ORDER BY 2", "42P10", "2"),
                ("SELECT count(*) FROM (VALUES(1)) r(b), (VALUES(2)) s(b) GROUP BY b ORDER BY b", "42702", "b"),
                ("SET search_path = NULL, NULL", "42601", ","),
                ("SET LOCAL search_path TO NULL, foo", "42601", ","),
                ("SET work_mem TO DEFAULT, '4MB'", "42601", ","),
                ("DO $tag$begin; end;$TAG$", "42601", "$tag$"),
                (r"SELECT E'a\'", "42601", "E'"),
                (r"SELECT E'\uD800\u0041'", "42601", r"\u0041"),
                (r"SELECT E'\uD800'", "42601", "'"),
                (r"SELECT '中文', E'\u123g'", "22025", r"\u123"),
                (r"CREATE FUNCTION f() RETURNS int AS E'\u0000' LANGUAGE plpgsql", "42601", r"\u0000"),
                ("SELECT $1$tag$open", "42601", "$tag$"),
                ("SELECT $q$literal $4$q$, $1", "42P02", "$1"),
            ):
                diag = expect_error(cursor, query, state)
                assert diag.statement_position == str(query.rindex(token) + 1), (query, diag.statement_position)
            diag = expect_error(cursor, r"SELECT E'\400'", "22021")
            assert diag.statement_position is None
            query = "   SELECT '测试', )"
            diag = expect_error(cursor, query, "42601")
            assert diag.statement_position == str(query.index(")") + 1)
            query = '   CREATE TABLE bad_decl ("测试" missing_type)'
            diag = expect_error(cursor, query, "42704", 'type "missing_type" does not exist')
            assert diag.statement_position == str(query.index("missing_type") + 1)
            query = "CREATE TABLE bad_decl (v int, )"
            diag = expect_error(cursor, query, "42601")
            assert diag.statement_position == str(query.index(")") + 1)
            for query in ("  SELECT '字' FROM items", "TABLE items"):
                diag = expect_error(cursor, query, "42P01", 'relation "items" does not exist')
                assert diag.statement_position == str(query.index("items") + 1), diag.statement_position
            cursor.execute("CREATE TABLE items(id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)")
            expect_error(cursor, "SELECT missing FROM items", "42703", 'column "missing" does not exist')
            cursor.execute("INSERT INTO items VALUES (1,10),(2,10)")
            # A hash must never consume the WHERE clause as a line comment.
            query = "UPDATE items SET amount = 8 # 3 WHERE false"
            cursor.execute(query)
            assert cursor.rowcount == 0
            cursor.execute("SELECT amount FROM items ORDER BY id")
            assert cursor.fetchall() == [(10,), (10,)]
            diag = expect_error(cursor, "CREATE UNIQUE INDEX by_amount ON items(amount)", "23505")
            assert (diag.schema_name, diag.table_name, diag.constraint_name) == ("public", "items", "by_amount")
            assert diag.message_detail == "Key (amount)=(10) is duplicated."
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
            assert diag.message_detail == "Failing row contains (3, null)."

            # Check which relation and column are reported after partition routing.
            cursor.execute("CREATE TABLE routed(k int, v text, n int NOT NULL) PARTITION BY LIST(k)")
            cursor.execute("CREATE TABLE leaf_row(n int NOT NULL, v text, k int)")
            cursor.execute("ALTER TABLE routed ATTACH PARTITION leaf_row DEFAULT")
            prefix = "x" * 62
            diag = expect_error(cursor, f"INSERT INTO routed VALUES (1, '{prefix}内容', NULL)", "23502")
            assert (diag.table_name, diag.column_name) == ("leaf_row", "n")
            assert diag.message_detail == f"Failing row contains (1, {prefix}..., null)."
            cursor.execute("DROP TABLE routed")

            # A cached descriptor can outlive a schema name. Check the actual
            # key slot and constraint name as well as the new namespace.
            cursor.execute("CREATE SCHEMA original")
            cursor.execute("CREATE TABLE original.orders(amount BIGINT NOT NULL, "
                           "id BIGINT, CONSTRAINT orders_id PRIMARY KEY(id))")
            cursor.execute("INSERT INTO original.orders VALUES (10, 7)")
            cursor.execute("ALTER SCHEMA original RENAME TO renamed")
            diag = expect_error(cursor, "INSERT INTO renamed.orders VALUES (20, 7)", "23505")
            assert (diag.schema_name, diag.table_name, diag.constraint_name) == (
                "renamed", "orders", "orders_id")
            assert diag.message_detail == "Key (id)=(7) already exists."
            diag = expect_error(cursor, "INSERT INTO renamed.orders VALUES (NULL, 8)", "23502")
            assert (diag.schema_name, diag.table_name, diag.column_name) == (
                "renamed", "orders", "amount")


def run_database_login(binary, work):
    # Only the SCRAM startup exchange and its diagnostic need libpq.
    # pgtest catalog.databases exercises admission and data across restarts.
    directory = work / "database-login"
    password = secrets.token_hex(16)
    log = work / "database-login.log"
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as admin:
            admin.execute("CREATE DATABASE app")
            with closing(connect(port, password, "app")) as client:
                assert client.execute("SELECT 1").fetchone() == (1,)
            admin.execute("DROP DATABASE app")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        try:
            connect(port, password, "app").close()
        except psycopg.Error as error:
            assert 'does not exist' in str(error), error
        else:
            raise AssertionError("a dropped database was accepted at login")


def check_type_metadata(client):
    # pgtest catalog.row_description covers text results. Check binary values and Parse/Describe here.
    # pg_attribute.attmissingval and pg_statistic.stavalues* use the anyarray pseudo-type.
    types = dict(client.execute(
        "SELECT oid,typlen FROM pg_type WHERE typtype='b' OR (typtype='p' AND typname='anyarray')"))
    assert types[2277] == -1

    def check_fields(result):
        assert result.nfields > 0
        for slot in range(result.nfields):
            oid = result.ftype(slot)
            assert oid in types, (result.fname(slot), oid)
            assert result.fsize(slot) == types[oid], (oid, result.fsize(slot), types[oid])

    result = client.execute("SELECT abs(-1.5)", binary=True)
    check_fields(result.pgresult)
    assert result.fetchone() == (Decimal("1.5"),)
    assert result.description[0].type_code == 1700
    literal = client.execute("SELECT 'abc'", binary=True)
    check_fields(literal.pgresult)
    assert literal.description[0].type_code == 25

    for (name,) in client.execute("SELECT relname FROM pg_class WHERE relkind='r'").fetchall():
        assert re.fullmatch(r"pg_[a-z_]+", name)
        result = client.execute(f"SELECT * FROM pg_catalog.{name} LIMIT 0", binary=True)
        check_fields(result.pgresult)

    client.execute("CREATE TABLE type_probe(i SMALLINT, j INT, k BIGINT, v VARCHAR(8), c CHAR(4), t TEXT)")
    client.execute("INSERT INTO type_probe VALUES (1,2,3,'value','test','text')")
    declared = [oid for (oid,) in client.execute(
        "SELECT a.atttypid FROM pg_class r JOIN pg_attribute a ON r.oid=a.attrelid "
        "WHERE r.relname='type_probe' AND a.attnum>0 ORDER BY a.attnum")]
    result = client.execute("SELECT * FROM type_probe", binary=True)
    check_fields(result.pgresult)
    assert [field.type_code for field in result.description] == declared
    assert [result.pgresult.fmod(i) for i in range(6)] == [-1, -1, -1, 12, 8, -1]
    assert result.fetchone() == (1, 2, 3, "value", "test", "text")
    result = client.execute("SELECT 1, true, j+1, j<k, v AS renamed FROM type_probe", binary=True)
    assert [f.type_code for f in result.description] == [23, 16, 23, 16, 1043]
    assert result.pgresult.fmod(4) == 12
    assert result.fetchone() == (1, True, 3, True, "value")

    pg = client.pgconn
    query = b"SELECT ROW(j, NULL::numeric(9,2)) AS item FROM type_probe"
    result = pg.exec_params(query, [], result_format=0)
    assert result.status == ExecStatus.TUPLES_OK, result.error_message
    assert (result.ftype(0), result.fmod(0), result.fformat(0)) == (2249, -1, 0)
    assert result.get_value(0, 0) == b"(2,)"
    # A binary record requires a type OID and length for each field.
    result = pg.exec_params(query, [], result_format=1)
    assert result.status == ExecStatus.FATAL_ERROR, result.error_message
    assert result.error_field(DiagnosticField.SQLSTATE) == b"0A000"
    assert client.execute("SELECT typname,typtype FROM pg_type WHERE oid=2249").fetchone() == ("record", "p")

    prepared = pg.prepare(b"type_probe", b"SELECT v FROM type_probe WHERE v=$1")
    assert prepared.status == psycopg.pq.ExecStatus.COMMAND_OK, prepared.error_message
    result = pg.describe_prepared(b"type_probe")
    assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
    check_fields(result)
    # varchar equality selects the text operator. The projection keeps its declared type.
    assert result.nparams == 1 and result.param_type(0) == 25
    assert (result.ftype(0), result.fmod(0)) == (1043, 12)
    for field, expected in (("oid", 26), ("relname", 19), ("relhasindex", 16)):
        name = f"probe_{field}".encode()
        query = f"SELECT {field} AS alias FROM pg_class WHERE {field}=$1".encode()
        status = pg.prepare(name, query)
        assert status.status == psycopg.pq.ExecStatus.COMMAND_OK, status.error_message
        result = pg.describe_prepared(name)
        assert result.param_type(0) == result.ftype(0) == expected
    for supplied, encoded in ((23, b"7"), (20, b"3000000000"), (16, b"t"), (25, b"text")):
        name = f"project_{supplied}".encode()
        status = pg.prepare(name, b"SELECT $1 AS value", [supplied])
        assert status.status == psycopg.pq.ExecStatus.COMMAND_OK, status.error_message
        result = pg.describe_prepared(name)
        assert result.param_type(0) == result.ftype(0) == supplied
        result = pg.exec_prepared(name, [encoded])
        assert result.status == psycopg.pq.ExecStatus.TUPLES_OK, result.error_message
        assert result.ftype(0) == supplied and result.get_value(0, 0) == encoded
    for query, param_oid, output_oids, expected in (
        (b"SELECT $1::int4, $1::int8", 23, [23, 20], [b"3", b"3"]),
        (b"SELECT $1::int2, $1", 21, [21, 21], [b"3", b"3"]),
        (b"SELECT $1 + 1, pg_typeof($1)", 23, [23, 2206], [b"4", b"integer"]),
        (b"SELECT abs($1)", 701, [701], [b"3"]),
        (b"SELECT length($1)", 25, [23], [b"1"]),
    ):
        status = pg.prepare(b"", query)
        assert status.status == psycopg.pq.ExecStatus.COMMAND_OK, (query, status.error_message)
        result = pg.describe_prepared(b"")
        assert result.param_type(0) == param_oid
        assert [result.ftype(i) for i in range(result.nfields)] == output_oids
        result = pg.exec_prepared(b"", [b"3"])
        assert result.status == psycopg.pq.ExecStatus.TUPLES_OK, result.error_message
        assert [result.get_value(0, i) for i in range(result.nfields)] == expected
    for query, state in (
        (b"SELECT $1, $1::int4", b"42P08"),
        (b"SELECT pg_typeof($1)", b"42P18"),
        (b"SELECT $1 + $2", b"42725"),
    ):
        result = pg.prepare(b"", query)
        assert result.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == state, (query, result.error_message)
    result = client.execute("SELECT pg_typeof(1::int2), 1::float4, 1::numeric(4,2)", binary=True)
    assert [field.type_code for field in result.description] == [2206, 700, 1700]
    assert result.pgresult.fmod(2) == (4 << 16) + 6
    assert result.pgresult.get_value(0, 0) == b"\x00\x00\x00\x15"
    assert result.fetchone()[1:] == (1.0, Decimal("1.00"))
    for supplied in (0, 700, 701, 1700):
        name = f"supplied_{supplied}".encode()
        status = pg.prepare(name, b"SELECT j FROM type_probe WHERE j=$1", [supplied])
        assert status.status == psycopg.pq.ExecStatus.COMMAND_OK, status.error_message
        result = pg.describe_prepared(name)
        assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
        assert result.param_type(0) == (supplied or 23)
        assert result.param_type(0) in types
    # Binary bind and result formats use the PostgreSQL epoch at the wire boundary.
    from datetime import date, datetime
    temporal = (date(2000, 2, 29), datetime(1969, 12, 31, 23, 59, 59, 125000))
    client.execute("CREATE TABLE temporal_probe(d date,t timestamp)")
    client.execute("INSERT INTO temporal_probe VALUES(%s,%s)", temporal)
    result = client.execute("SELECT d,t FROM temporal_probe", binary=True)
    assert [field.type_code for field in result.description] == [1082, 1114]
    assert result.fetchone() == temporal
    for oid, raw, state in ((1082, b"2024-02-30", b"22008"), (1082, b"bad", b"22007"),
                            (1114, b"2024-02-29 11:76:00", b"22008")):
        error = pg.exec_params(b"SELECT $1", [raw], [oid])
        assert error.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == state, error.error_message
    client.execute("DROP TABLE temporal_probe")
    # A client-provided OID must not leak into ParameterDescription without a type row.
    unknown = pg.prepare(b"unregistered", b"SELECT j FROM type_probe WHERE j=$1", [4000000000])
    assert unknown.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"0A000", unknown.error_message
    extra = pg.prepare(b"extra_type", b"SELECT 1", [0])
    assert extra.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"08P01", extra.error_message
    # A new relation can reuse a result signature, but a new typmod changes it.
    client.execute("DROP TABLE type_probe")
    client.execute("CREATE TABLE type_probe(v VARCHAR(8))")
    client.execute("INSERT INTO type_probe VALUES ('again')")
    same = pg.exec_prepared(b"type_probe", [b"again"])
    assert same.status == psycopg.pq.ExecStatus.TUPLES_OK, same.error_message
    assert same.get_value(0, 0) == b"again" and same.fmod(0) == 12
    client.execute("DROP TABLE type_probe")
    client.execute("CREATE TABLE type_probe(v VARCHAR(9))")
    changed = pg.exec_prepared(b"type_probe", [b"again"])
    assert changed.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"0A000", changed.error_message
    client.execute("DROP TABLE type_probe")


def run_catalog(binary, work):
    directory = work / "catalog"
    log = work / "catalog.log"
    lookup = "SELECT oid, relnamespace, relkind FROM pg_class WHERE relname = %s"
    query = "SELECT payload FROM public.renamed_events WHERE id = %s"
    update = b"UPDATE public.renamed_events SET payload = 'updated' WHERE id = $1"
    with server(binary, directory, None, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client:
            check_type_metadata(client)
            client.prepare_threshold = 5
            result = client.execute(
                "SELECT oid AS k, relname, relkind, relhasindex, relnatts "
                "FROM pg_class WHERE relname='pg_class'", binary=True)
            assert [f.type_code for f in result.description] == [26, 19, 18, 16, 21]
            assert result.fetchone()[:4] == (1259, "pg_class", "r", True)
            result = client.execute(
                "SELECT op.oprcode, p.proargtypes FROM pg_operator op JOIN pg_proc p "
                "ON op.oprcode=p.oid WHERE op.oid=96", binary=True)
            assert [f.type_code for f in result.description] == [24, 30]
            expected = (bytes.fromhex("00000041"), bytes.fromhex(
                "00000001 00000000 0000001a 00000002 00000000 00000004 00000017 00000004 00000017"))
            assert result.fetchone() == expected
            client.execute(
                "CREATE TABLE public.events (id BIGINT PRIMARY KEY, payload VARCHAR(30) DEFAULT 'kept')"
            )
            client.execute("INSERT INTO public.events (id) VALUES (1)")
            relation = client.execute(lookup, ("events",), prepare=True).fetchone()
            assert relation is not None and relation[1:] == (2200, "r")
            client.execute("CREATE TABLE public.taken (id BIGINT PRIMARY KEY)")
            with client.cursor() as cursor:
                expect_error(cursor, "ALTER TABLE public.events RENAME TO taken", "42P07")
            assert client.execute(lookup, ("events",), prepare=True).fetchone() == relation
            client.execute("ALTER TABLE public.events RENAME TO renamed_events")
            assert client.execute(lookup, ("events",), prepare=True).fetchone() is None
            assert client.execute(lookup, ("renamed_events",), prepare=True).fetchone() == relation

        with closing(connect(port, "")) as client, closing(connect(port, "")) as ddl:
            client.prepare_threshold = 5
            assert client.execute(query, (1,), prepare=True).fetchone() == ("kept",)
            pg = client.pgconn
            assert pg.prepare(b"old_update", update).status == ExecStatus.COMMAND_OK
            assert pg.exec_prepared(b"old_update", [b"99"]).command_tuples == 0
            ddl.execute("DROP TABLE public.renamed_events")
            ddl.execute(
                "CREATE TABLE public.renamed_events (id BIGINT PRIMARY KEY, payload VARCHAR(30))"
            )
            ddl.execute("INSERT INTO public.renamed_events VALUES (1, 'replacement')")
            assert client.execute(query, (1,), prepare=True).fetchone() == ("replacement",)
            # Reads may rebind, but a stale write must not reach a replacement table.
            for _ in range(2):
                result = pg.exec_prepared(b"old_update", [b"1"])
                assert result.error_field(DiagnosticField.SQLSTATE) == b"0A000", result.error_message
                assert ddl.execute(query, (1,)).fetchone() == ("replacement",)
            assert pg.prepare(b"new_update", update).status == ExecStatus.COMMAND_OK
            assert pg.exec_prepared(b"new_update", [b"1"]).command_tuples == 1
            assert ddl.execute(query, (1,)).fetchone() == ("updated",)
            ddl.execute("ALTER TABLE renamed_events RENAME TO archived")
            ddl.execute("CREATE TABLE renamed_events (id BIGINT PRIMARY KEY, payload INT)")
            try:
                client.execute(query, (1,), prepare=True)
            except psycopg.Error as error:
                assert error.sqlstate == "0A000" and "result type" in str(error), error
            else:
                raise AssertionError("accepted changed result type on empty replacement")


def run_catalog_format(binary, work):
    directory = work / "catalog-format"
    with server(binary, directory, None, work / "format.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client:
            client.execute("CREATE TABLE preserved(id BIGINT PRIMARY KEY)")
    marker = directory / "store" / "2" / "catalog.format"
    version = marker.read_bytes()
    assert version == b"pg-catalog-v37", version
    for old_version in (b"pg-catalog-v36", b"pg-catalog-v35", b"pg-catalog-v34", b"pg-catalog-v33", b"pg-catalog-v32", b"pg-catalog-v31", b"pg-catalog-v30", b"pg-catalog-v29", b"pg-catalog-v28"):
        marker.write_bytes(old_version)
        result = subprocess.run([binary], cwd=directory, capture_output=True, text=True, timeout=10)
        assert result.returncode != 0 and "incompatible catalog format" in result.stderr, result
        assert marker.read_bytes() == old_version
    marker.write_bytes(version)
    # An abrupt exit between block-file extension and header initialization
    # can leave a zero-filled staging file before the first catalog write.
    pending = work / "incomplete-block"
    row = pending / "store" / "2"
    row.mkdir(parents=True)
    (row / "catalog.format").write_bytes(version)
    blocks = row / "sstables"
    staging = blocks.with_suffix(".initializing")
    staging.write_bytes(bytes(131072))
    wal_staging = pending / "store" / "1" / "wal" / "manifest.initializing"
    wal_staging.parent.mkdir(parents=True)
    wal_staging.write_bytes(bytes(256))
    with server(binary, pending, None, work / "pending.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client:
            assert client.execute("SELECT oid FROM pg_class WHERE relname='pg_class'").fetchall() == [(1259,)]
            client.execute("CREATE TABLE recovered(id INT PRIMARY KEY)")
    assert not staging.exists() and not wal_staging.exists()
    with server(binary, pending, None, work / "pending.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client:
            assert client.execute("SELECT * FROM recovered").fetchall() == []
    # A damaged published file must fail closed, even with a leftover staging file.
    with blocks.open("r+b") as data:
        data.write(bytes(4096))
    damaged = blocks.read_bytes()
    staging.write_bytes(bytes(131072))
    result = subprocess.run([binary], cwd=pending, capture_output=True, text=True, timeout=10)
    assert result.returncode != 0 and "invalid physical block file header" in result.stderr, result
    assert blocks.read_bytes() == damaged
    marker.write_bytes(b"future")
    for error in ("incompatible catalog format", "missing catalog format"):
        result = subprocess.run([binary], cwd=directory, capture_output=True, text=True, timeout=10)
        assert result.returncode != 0 and error in result.stderr, result
        marker.unlink(missing_ok=True)
    marker.write_bytes(version)
    with server(binary, directory, None, work / "format.log") as port:
        with closing(connect(port, "")) as client:
            assert client.execute("SELECT * FROM preserved").fetchall() == []


def run_prepared_path(binary, work):
    with server(binary, work / "prepared-path", "", work / "prepared-path.log") as port, closing(connect(port, "")) as db:
        db.execute("CREATE SCHEMA other")
        db.execute("CREATE TABLE items(k INT)")
        db.execute("CREATE TABLE other.items(k INT)")
        db.execute("INSERT INTO items VALUES (1)")
        db.execute("INSERT INTO other.items VALUES (2)")
        pg = db.pgconn
        for name, source in [(b"local", b"items"), (b"fixed", b"public.items")]:
            result = pg.prepare(name, b"SELECT k FROM " + source)
            assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
            assert pg.exec_prepared(name, []).get_value(0, 0) == b"1"
        db.execute("BEGIN")
        db.execute("SET LOCAL search_path TO other, public")
        assert pg.exec_prepared(b"local", []).get_value(0, 0) == b"2"
        assert pg.exec_prepared(b"fixed", []).get_value(0, 0) == b"1"
        db.execute("ROLLBACK")
        assert pg.exec_prepared(b"local", []).get_value(0, 0) == b"1"

        # catalog.prepared_rebind covers SQL EXECUTE. Exercise repeated Bind with parameters here.
        db.execute("CREATE VIEW visible AS SELECT k, current_schema() AS ns FROM items")
        statement = "SELECT k, ns FROM visible WHERE k = %s"
        assert db.execute(statement, (1,), prepare=True).fetchall() == [(1, "public")]
        db.execute("SET search_path TO other, public")
        # Stored references keep the original object. Session calls see the current path.
        assert db.execute(statement, (1,), prepare=True).fetchall() == [(1, "other")]
        db.execute("RESET search_path")
        db.execute("DROP VIEW visible")
        db.execute("CREATE VIEW visible AS SELECT k, current_schema() AS ns FROM other.items")
        assert db.execute(statement, (2,), prepare=True).fetchall() == [(2, "public")]
        db.execute("DROP VIEW visible")

        setting = "SELECT setting FROM pg_settings WHERE name = %s"
        db.execute("SET application_name='first'")
        assert db.execute(setting, ("application_name",), prepare=True).fetchone() == ("first",)
        db.execute("SET application_name='second'")
        assert db.execute(setting, ("application_name",), prepare=True).fetchone() == ("second",)

        # Another session can shadow a prepared target without a SET in this session.
        db.execute("SET search_path TO shadow, public")
        insert = b"INSERT INTO items VALUES ($1)"
        for name, source in [
            (b"where_am_i", b"SELECT current_schema"),
            (b"add_item", insert),
        ]:
            result = pg.prepare(name, source)
            assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
        assert pg.exec_prepared(b"where_am_i", []).get_value(0, 0) == b"public"
        with closing(connect(port, "")) as writer:
            writer.execute("CREATE SCHEMA shadow")
            assert pg.exec_prepared(b"where_am_i", []).get_value(0, 0) == b"shadow"
            writer.execute("CREATE TABLE shadow.items(k INT)")
            stale = pg.exec_prepared(b"add_item", [b"3"])
            assert stale.error_field(DiagnosticField.SQLSTATE) == b"0A000", stale.error_message
            assert writer.execute("SELECT k FROM public.items").fetchall() == [(1,)]
            assert writer.execute("SELECT k FROM shadow.items").fetchall() == []
            assert pg.prepare(b"add_shadow", insert).status == ExecStatus.COMMAND_OK
            result = pg.exec_prepared(b"add_shadow", [b"3"])
            assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
            assert pg.exec_prepared(b"local", []).get_value(0, 0) == b"3"
            assert pg.exec_prepared(b"fixed", []).get_value(0, 0) == b"1"
            writer.execute("ALTER TABLE shadow.items ALTER COLUMN k TYPE bigint")
            changed = pg.exec_prepared(b"local", [])
            assert changed.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"0A000", changed.error_message
            writer.execute("DROP TABLE shadow.items")
            assert pg.exec_prepared(b"local", []).get_value(0, 0) == b"1"
            writer.execute("DROP SCHEMA shadow")
            assert pg.exec_prepared(b"where_am_i", []).get_value(0, 0) == b"public"


def check_predicate_analysis(pg):
    # Prepare alone must report the error, with a character offset even after UTF-8.
    for sql, operand, clause, typ in (
        ("select relname from pg_class where relname", "relname", "WHERE", "name"),
        ("select '字' where 1 limit 0", "1", "WHERE", "integer"),
        ("select 1 where false and 12", "12", "AND", "integer"),
        ("select 1 where true or 23", "23", "OR", "integer"),
        ("select not 42", "42", "NOT", "integer"),
        ("select 1 is unknown", "1", "IS UNKNOWN", "integer"),
        ("select 't'::text is not true", "'t'", "IS NOT TRUE", "text"),
        ("select case when 123 then 0 end", "123", "CASE/WHEN", "integer"),
        ("select count(*) filter (where 123)", "123", "FILTER", "integer"),
        ("select count(*) having 42", "42", "HAVING", "integer"),
        ("select 1 from pg_class c join pg_type t on 42", "42", "JOIN/ON", "integer"),
    ):
        result = pg.prepare(b"", sql.encode())
        assert result.status == ExecStatus.FATAL_ERROR, sql
        assert result.error_field(DiagnosticField.SQLSTATE) == b"42804", result.error_message
        message = f"argument of {clause} must be type boolean, not type {typ}"
        assert result.error_field(DiagnosticField.MESSAGE_PRIMARY) == message.encode(), result.error_message
        position = str(sql.rindex(operand) + 1).encode()
        assert result.error_field(DiagnosticField.STATEMENT_POSITION) == position, (sql, result.error_message)

    # The comparison determines $1 before its use in the result arm.
    result = pg.prepare(b"choose", b"SELECT CASE 1 WHEN $1 THEN $1::text ELSE 'other' END")
    assert result.status == ExecStatus.COMMAND_OK, result.error_message
    desc = pg.describe_prepared(b"choose")
    assert desc.nparams == 1 and desc.param_type(0) == 23, desc.error_message
    for sql in (b"SELECT CASE 1 WHEN 'bad' THEN 0 WHEN false THEN 1 END",
                b"SELECT NULLIF('invalid', 1)", b"SELECT NULLIF(true, '3')"):
        result = pg.prepare(b"", sql)
        assert result.error_field(DiagnosticField.SQLSTATE) == b"22P02", (sql, result.error_message)

    result = pg.prepare(b"flag", b"select 1 where $1")
    assert result.status == ExecStatus.COMMAND_OK, result.error_message
    desc = pg.describe_prepared(b"flag")
    assert desc.nparams == 1 and desc.param_type(0) == 16, desc.error_message
    for value in (b"true", b"false", b"yes", b"no"):
        result = pg.exec_prepared(b"flag", [value])
        assert result.status == ExecStatus.TUPLES_OK, result.error_message
        assert result.ntuples == int(value in (b"true", b"yes")), value
        if result.ntuples:
            assert result.get_value(0, 0) == b"1"


def check_issue_metadata(pg):
    result = pg.exec_(b"""
        CREATE TEMP TABLE issue (id uuid PRIMARY KEY, workspace_id uuid, metadata jsonb, revision bigint);
        INSERT INTO issue VALUES ('00000000-0000-0000-0000-000000000001',
                                  '00000000-0000-0000-0000-000000000002', '{}', 7)
    """)
    assert result.status == ExecStatus.COMMAND_OK, result.error_message
    result = pg.prepare(b"set_key", b"""
        UPDATE issue
        SET metadata = jsonb_set(metadata, ARRAY[$3::text], $4::jsonb), revision = revision + 1
        WHERE id = $1 AND workspace_id = $2 AND metadata -> $3::text IS DISTINCT FROM $4::jsonb
        RETURNING metadata, revision
    """)
    assert result.status == ExecStatus.COMMAND_OK, result.error_message
    desc = pg.describe_prepared(b"set_key")
    assert [desc.param_type(i) for i in range(desc.nparams)] == [2950, 2950, 25, 3802]
    assert [desc.ftype(i) for i in range(desc.nfields)] == [3802, 20]

    # Rebind the same UPDATE across format changes, no-ops and workspace boundaries.
    for fmt, workspace, value, revision in (
        (0, 2, b'"open"', b"8"),
        (1, 2, b'"open"', None),
        (1, 3, b'"hidden"', None),
        (1, 2, b'"done"', b"9"),
        (0, 2, b'"done"', None),
        (0, 3, b'"hidden"', None),
        (0, 2, b'null', b"10"),
        (1, 2, b'null', None),
    ):
        ids = [UUID(int=1), UUID(int=workspace)]
        args = [u.bytes if fmt else str(u).encode() for u in ids]
        args.extend([b"state", b"\x01" + value if fmt else value])
        result = pg.exec_prepared(b"set_key", args, param_formats=[fmt] * 4)
        assert result.status == ExecStatus.TUPLES_OK, result.error_message
        assert result.nfields == 2
        if revision is None:
            assert result.ntuples == 0 and result.command_status == b"UPDATE 0"
        else:
            assert result.ntuples == 1 and result.command_status == b"UPDATE 1"
            assert result.get_value(0, 0) == b'{"state": ' + value + b'}'
            assert result.get_value(0, 1) == revision


# libpq handles login, but doesn't expose per-column output formats or a
# standalone Bind. Use the unencrypted connection exclusively for frames below.
def frame(tag, body=b""):
    return tag + struct.pack("!I", len(body) + 4) + body


def parse_frame(name, sql, types=()):
    params = struct.pack(f"!H{len(types)}I", len(types), *types)
    return frame(b"P", name + b"\0" + sql + b"\0" + params)


def wire_values(values):
    return struct.pack("!H", len(values)) + b"".join(
        struct.pack("!i", -1) if value is None else struct.pack("!i", len(value)) + value
        for value in values
    )


def bind_frame(statement, portal=b"", values=(), inputs=(), outputs=()):
    def formats(codes):
        return struct.pack(f"!H{len(codes)}H", len(codes), *codes)

    return frame(b"B", portal + b"\0" + statement + b"\0" + formats(inputs)
                 + wire_values(values) + formats(outputs))


def execute_frame(portal=b"", max_rows=0):
    return frame(b"E", portal + b"\0" + struct.pack("!I", max_rows))


def exchange(sock, reader, *messages, copy_data=()):
    inputs = iter(copy_data)
    sock.sendall(b"".join(messages))
    responses = []
    while True:
        tag, length = struct.unpack("!cI", reader.read(5))
        body = reader.read(length - 4)
        assert len(body) == length - 4, tag
        if tag == b"G":
            data = next(inputs)
            sock.sendall(frame(b"f", b"cancel\0") if data is None else frame(b"d", data) + frame(b"c"))
        elif tag == b"E":
            body = next(field[1:] for field in body.split(b"\0") if field.startswith(b"C"))
        elif tag == b"N":
            fields = {field[:1]: field[1:] for field in body.split(b"\0") if field}
            body = fields[b"S"], fields[b"C"]
        responses.append((tag, body))
        if tag == b"Z":
            assert not list(inputs), "missing CopyInResponse"
            return responses


def check_portal_lifetime(sock, reader):
    def expect(want, *messages):
        got = exchange(sock, reader, *messages)
        assert got == want, (want, got)

    sync = frame(b"S")
    begin = frame(b"Q", b"BEGIN\0")
    rollback = frame(b"Q", b"ROLLBACK\0")
    bind = bind_frame(b"s")
    named = bind_frame(b"s", b"cursor1")
    run = execute_frame()
    run_named = execute_frame(b"cursor1")
    parsed, bound = (b"1", b""), (b"2", b"")
    idle, active, failed = (b"Z", b"I"), (b"Z", b"T"), (b"Z", b"E")
    row = [(b"D", wire_values([b"7"])), (b"C", b"SELECT 1\0")]
    missing = (b"E", b"34000")

    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([parsed, bound, active], parse_frame(b"s", b"SELECT 7"), bind, sync)
    expect([*row, active], run, sync)
    expect([bound, active], named, sync)
    expect([(b"C", b"COMMIT\0"), idle], frame(b"Q", b"COMMIT\0"))
    expect([missing, idle], run_named, sync)

    expect([bound, idle], named, sync)
    expect([missing, idle], run_named, sync)
    expect([bound, (b"E", b"42P03"), idle], named, named, sync)
    expect([missing, idle], frame(b"D", b"Pcursor1\0"), sync)
    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([bound, active], named, sync)
    expect([*row, active], run_named, sync)
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)
    expect([missing, idle], run_named, sync)

    # Invalid Bind must fail before Execute and must not install a portal.
    expect([(b"E", b"42P02"), idle], frame(b"Q", b"SELECT $1, $2\0"))
    expect([(b"E", b"08P01"), idle], bind_frame(b"s", b"bad", values=[b"1"]), sync)
    expect([missing, idle], execute_frame(b"bad"), sync)
    expect([(b"E", b"08P01"), idle], bind_frame(b"s", inputs=[0, 1]), sync)
    expect([(b"E", b"26000"), idle], bind_frame(b"missing"), sync)
    expect([(b"E", b"42601"), idle], parse_frame(b"", b"SELECT 1; SELECT 2"), sync)
    expect([bound, *row, idle], bind, run, sync)

    # Force division by zero at Execute. Later messages are discarded until Sync.
    fail = parse_frame(b"", b"SELECT 1/(i-1) FROM generate_series(1,2) AS g(i)")
    unnamed = bind_frame(b"")
    expect([parsed, bound, (b"E", b"22012"), idle], fail, unnamed, run, bind, run, sync)
    expect([bound, *row, idle], bind, run, sync)
    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([(b"C", b"SAVEPOINT\0"), active], frame(b"Q", b"SAVEPOINT a\0"))
    expect([parsed, bound, (b"E", b"22012"), failed], fail, unnamed, run, sync)
    expect([(b"E", b"25P02"), failed], bind, run, sync)
    expect([(b"E", b"25P02"), failed], parse_frame(b"", b"SELECT 1"), sync)
    expect([parsed, bound, (b"C", b"ROLLBACK\0"), active],
           parse_frame(b"", b"ROLLBACK TO SAVEPOINT a"), unnamed, run, sync)
    expect([bound, *row, active], bind, run, sync)
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)

    # AND CHAIN starts a fresh transaction, even when COMMIT has to roll back.
    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([bound, active], named, sync)
    expect([(b"C", b"COMMIT\0"), active], frame(b"Q", b"COMMIT AND CHAIN\0"))
    expect([missing, failed], run_named, sync)
    expect([parsed, bound, (b"C", b"ROLLBACK\0"), active],
           parse_frame(b"", b"COMMIT AND CHAIN"), unnamed, run, sync)
    expect([bound, *row, active], bind, run, sync)
    expect([(b"C", b"SAVEPOINT\0"), active], frame(b"Q", b"SAVEPOINT s1\0"))
    expect([parsed, bound, (b"E", b"22012"), failed], fail, unnamed, run, sync)
    expect([(b"C", b"ROLLBACK\0"), active], frame(b"Q", b"ROLLBACK AND CHAIN\0"))
    expect([(b"C", b"COMMIT\0"), idle], frame(b"Q", b"COMMIT AND NO CHAIN\0"))
    expect([(b"E", b"25P01"), idle], frame(b"Q", b"ROLLBACK AND CHAIN\0"))

    # A simple Query has an implicit transaction until BEGIN promotes it.
    local = b"SET LOCAL work_mem = '1MB'; "
    for command, invalid in ((b"COMMIT", b"SAVEPOINT x"), (b"ROLLBACK", b"RELEASE x")):
        expect([(b"C", b"SET\0"), (b"N", (b"WARNING", b"25P01")), (b"C", command + b"\0"),
                (b"E", b"25P01"), idle], frame(b"Q", local + command + b"; " + invalid + b"\0"))
    expect([(b"C", b"SET\0"), (b"C", b"BEGIN\0"), (b"C", b"SAVEPOINT\0"),
            (b"C", b"ROLLBACK\0"), (b"C", b"COMMIT\0"), idle],
           frame(b"Q", local + b"BEGIN; SAVEPOINT x; ROLLBACK TO x; COMMIT\0"))
    expect([(b"C", b"BEGIN\0"), (b"E", b"3B001"), failed], frame(b"Q", b"BEGIN; ROLLBACK TO x\0"))
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)

    # pg_cursors includes the executing portal as well as the idle named portal.
    count = parse_frame(b"live", b"SELECT count(*) FROM pg_cursors")
    count_bind = bind_frame(b"live")
    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([parsed, bound, active], count, named, sync)
    expect([bound, (b"D", wire_values([b"2"])), (b"C", b"SELECT 1\0"), active], count_bind, run, sync)
    expect([(b"C", b"CLOSE CURSOR ALL\0"), active], frame(b"Q", b"CLOSE ALL\0"))
    one = [bound, (b"D", wire_values([b"1"])), (b"C", b"SELECT 1\0")]
    expect([*one, active], count_bind, run, sync)
    expect([missing, failed], run_named, sync)
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)
    expect([*one, idle], count_bind, run, sync)

    # SQL DECLARE cursors and PL/pgSQL refcursors share the wire Portal namespace
    # for Bind duplicate checks, Describe('P'), suspended Execute(max_rows), and Close('P').
    suspended = (b"s", b"")
    closed = (b"3", b"")
    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([(b"C", b"DECLARE CURSOR\0"), active],
           frame(b"Q", b"DECLARE sql_cur CURSOR FOR SELECT generate_series(1, 3) AS n\0"))
    expect([(b"E", b"42P03"), failed], bind_frame(b"s", b"sql_cur"), sync)
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)

    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([(b"C", b"DECLARE CURSOR\0"), active],
           frame(b"Q", b"DECLARE sql_cur CURSOR FOR SELECT generate_series(1, 3) AS n\0"))
    expect([(b"D", wire_values([b"1"])), (b"D", wire_values([b"2"])), suspended, active],
           execute_frame(b"sql_cur", 2), sync)
    expect([(b"D", wire_values([b"3"])), (b"C", b"SELECT 1\0"), active],
           execute_frame(b"sql_cur", 2), sync)
    expect([closed, active], frame(b"C", b"Pno_such_portal\0"), sync)
    expect([closed, active], frame(b"C", b"Psql_cur\0"), sync)
    expect([missing, failed], execute_frame(b"sql_cur", 1), sync)
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)

    open_proc = (
        b"DO $$ DECLARE rc refcursor := 'proc_cur'; "
        b"BEGIN OPEN rc FOR SELECT generate_series(10, 12) AS n; END $$\0"
    )
    expect([(b"C", b"BEGIN\0"), active], begin)
    expect([(b"C", b"DO\0"), active], frame(b"Q", open_proc))
    expect([(b"C", b"SAVEPOINT\0"), active], frame(b"Q", b"SAVEPOINT sp_dup\0"))
    expect([(b"E", b"42P03"), failed], bind_frame(b"s", b"proc_cur"), sync)
    expect([(b"C", b"ROLLBACK\0"), active], frame(b"Q", b"ROLLBACK TO SAVEPOINT sp_dup\0"))
    expect([(b"D", wire_values([b"10"])), (b"D", wire_values([b"11"])), suspended, active],
           execute_frame(b"proc_cur", 2), sync)
    expect([(b"D", wire_values([b"12"])), (b"C", b"SELECT 1\0"), active],
           execute_frame(b"proc_cur", 2), sync)
    expect([closed, active], frame(b"C", b"Pproc_cur\0"), sync)
    expect([missing, failed], frame(b"D", b"Pproc_cur\0"), sync)
    expect([(b"C", b"ROLLBACK\0"), idle], rollback)


def check_copy_batch(sock, reader):
    # Keep each batch in a single Query, including CopyFail and subsequent results.
    def check(sql, expected, *inputs):
        messages = exchange(sock, reader, frame(b"Q", sql + b"\0"), copy_data=inputs)
        actual = [(tag, body) for tag, body in messages if tag != b"T"]
        assert actual == expected, (sql, actual)

    copy_in = (b"G", b"\0\0\1\0\0")
    copy_out = (b"H", b"\0\0\1\0\0")
    done = (b"c", b"")
    copied = (b"C", b"COPY 1\0")
    idle, active = (b"Z", b"I"), (b"Z", b"T")
    select = (b"C", b"SELECT 1\0")
    rows = [(b"d", b"1\n"), (b"d", b"2\n")]
    check(b"CREATE TEMP TABLE copy_batch(v int)", [(b"C", b"CREATE TABLE\0"), idle])
    check(b"COPY copy_batch FROM STDIN; COPY copy_batch FROM STDIN; "
          b"COPY (SELECT v FROM copy_batch ORDER BY v) TO STDOUT; SELECT 9",
          [copy_in, copied, copy_in, copied, copy_out, *rows, done, (b"C", b"COPY 2\0"),
           (b"D", wire_values([b"9"])), select, idle], b"2\n", b"1\n")
    check(b"COPY copy_batch FROM STDIN; SELECT 1/0", [copy_in, copied, (b"E", b"22012"), idle], b"3\n")
    check(b"INSERT INTO copy_batch VALUES(4); COPY copy_batch FROM STDIN",
          [(b"C", b"INSERT 0 1\0"), copy_in, (b"E", b"22P02"), idle], b"bad\n")
    check(b"INSERT INTO copy_batch VALUES(5); COPY copy_batch FROM STDIN",
          [(b"C", b"INSERT 0 1\0"), copy_in, (b"E", b"57014"), idle], None)
    check(b"SELECT count(*) FROM copy_batch", [(b"D", wire_values([b"2"])), select, idle])
    check(b"BEGIN; COPY copy_batch FROM STDIN; SELECT count(*) FROM copy_batch",
          [(b"C", b"BEGIN\0"), copy_in, copied, (b"D", wire_values([b"3"])), select, active], b"6\n")
    check(b"ROLLBACK", [(b"C", b"ROLLBACK\0"), idle])
    check(b"COPY copy_batch FROM STDOUT; COPY (SELECT v FROM copy_batch ORDER BY v) TO STDIN",
          [copy_in, copied, copy_out, *rows, (b"d", b"7\n"), done, (b"C", b"COPY 3\0"), idle], b"7\n")


def column_formats(description):
    count, = struct.unpack_from("!H", description)
    offset = 2
    fields = []
    for _ in range(count):
        offset = description.index(b"\0", offset) + 1
        _, _, oid, _, _, fmt = struct.unpack_from("!IhIhih", description, offset)
        offset += 18
        fields.append((oid, fmt))
    assert offset == len(description)
    return fields


def check_mixed_formats(sock, reader):
    sql = b"SELECT i, $1::int4[], $2::text, repeat('z', 40960) FROM generate_series(1,3) s(i)"
    sync = frame(b"S")
    ready = (b"Z", b"I")
    result = exchange(sock, reader, parse_frame(b"arrays", sql), sync)
    assert result == [(b"1", b""), ready], result
    arrays = [b"[0:2]={5,NULL,6}", struct.pack("!10i", 1, 1, 23, 3, 0, 4, 5, -1, 4, 6)]
    for input_fmt, array in enumerate(arrays):
        for output_fmt, expected in enumerate(arrays):
            outputs = [0, output_fmt, 1 - output_fmt, 0]
            bind = bind_frame(b"arrays", values=[array, None], inputs=[input_fmt, 1 - input_fmt], outputs=outputs)
            result = exchange(sock, reader, bind, frame(b"D", b"P\0"), execute_frame(), sync)
            assert b"".join(tag for tag, _ in result) == b"2TDDDCZ"
            assert column_formats(result[1][1]) == list(zip([23, 1007, 25, 25], outputs))
            for i, (_, data) in enumerate(result[2:5], 1):
                assert data == wire_values([str(i).encode(), expected, None, b"z" * 40960]), (input_fmt, output_fmt, i)
            assert result[-2:] == [(b"C", b"SELECT 3\0"), ready]


def check_clock_parameters(pg):
    for oid, text, binary in (
        (1083, b"12:34:56", struct.pack("!q", 45_296_000_000)),
        (1266, b"12:34:56+02", struct.pack("!qi", 45_296_000_000, -7200)),
    ):
        name = f"clock_{oid}".encode()
        result = pg.prepare(name, b"SELECT $1", [oid])
        assert result.status == ExecStatus.COMMAND_OK, result.error_message
        result = pg.describe_prepared(name)
        assert result.status == ExecStatus.COMMAND_OK, result.error_message
        assert result.param_type(0) == result.ftype(0) == oid
        for fmt, value in enumerate((text, binary)):
            result = pg.exec_prepared(name, [None], param_formats=[fmt])
            assert result.status == ExecStatus.TUPLES_OK, result.error_message
            assert result.ntuples == 1 and result.ftype(0) == oid and result.get_value(0, 0) is None
        check_payload(pg, oid, text, binary)


def check_array_inference(pg):
    for expr, hints, expected in (
        ("'/pricing'::varchar(500) = ANY($1)", [], [1009]),
        ("coalesce('/pricing'::varchar(500),'') != ALL($1)", [0], [1009]),
        ("'A'::char(2) = ANY($1)", [], [1014]),
        ("'a'::varchar LIKE ANY($1)", [], [1009]),
        ("'a'::varchar = SOME($1)", [1015], [1015]),
        ("'a'::text = ANY($1) OR 'b'::text = ANY($1)", [], [1009]),
        ("1 = ANY($1)", [], [1007]),
        ("$1 = ANY(ARRAY[1])", [], [23]),
        ("1::int4 < ALL($1::int8[])", [], [1016]),
        ("$1 = ANY($2)", [], [25, 1009]),
    ):
        result = pg.prepare(b"", ("SELECT " + expr).encode(), hints)
        assert result.status == ExecStatus.COMMAND_OK, (expr, result.error_message)
        desc = pg.describe_prepared(b"")
        assert [desc.param_type(i) for i in range(desc.nparams)] == expected, expr
        assert desc.ftype(0) == 16
    for typ, oid, modifier in (("varchar[]", 1015, -1), ("char(2)[]", 1014, 6), ("bit(3)[]", 1561, 3)):
        result = pg.prepare(b"", f"SELECT $1::{typ}".encode())
        assert result.status == ExecStatus.COMMAND_OK, result.error_message
        desc = pg.describe_prepared(b"")
        assert desc.param_type(0) == desc.ftype(0) == oid and desc.fmod(0) == modifier, typ
    for expr, state in (
        (b"1 = ANY(1)", b"42809"), (b"1 + ANY(ARRAY[1])", b"42809"),
        (b"$1::int = ANY($1)", b"42809"), (b"$1 = ANY($1)", b"42P08"),
        (b"1 = ANY($1) OR 'a'::text = ANY($1)", b"42883"),
    ):
        result = pg.prepare(b"", b"SELECT " + expr)
        assert result.error_field(DiagnosticField.SQLSTATE) == state, (expr, result.error_message)


def array_binary(element, *values, dims=None):
    if dims is None:
        dims = [(len(values), 1)] if values else []
    header = struct.pack("!iii", len(dims), int(None in values), element)
    return header + b"".join(struct.pack("!ii", *dim) for dim in dims) + wire_values(values)[2:]


def check_payload(pg, oid, text, binary):
    for fmt, data in enumerate((text, binary)):
        for output, expected in enumerate((text, binary)):
            result = pg.exec_params(b"SELECT $1", [data], param_types=[oid],
                                    param_formats=[fmt], result_format=output)
            assert result.status == ExecStatus.TUPLES_OK, (oid, fmt, output, result.error_message)
            assert result.ftype(0) == oid and result.fformat(0) == output and result.fmod(0) == -1
            actual = result.get_value(0, 0)
            assert actual == expected, (oid, fmt, output, actual, expected)


def check_array_item(pg, array, oid, text, binary):
    check_payload(pg, oid, text, binary)
    if any(c in text for c in b',{}"\\ '):
        text = b'"' + text.replace(b'\\', b'\\\\').replace(b'"', b'\\"') + b'"'
    check_payload(pg, array, b"{" + text + b",NULL}", array_binary(oid, binary, None))


def check_array_codecs(client):
    pg = client.pgconn
    client.execute("SET TIME ZONE 'UTC'; SET IntervalStyle TO postgres")
    for array, oid, text, binary in (
        (1015, 1043, b'a,{"b\\c}', b'a,{"b\\c}'),
        (1014, 1042, "中 ".encode(), "中 ".encode()),
        (199, 114, b'{ "k":1,"k":2 }', b'{ "k":1,"k":2 }'),
        (3807, 3802, b'{"k": 2}', b'\x01{"k": 2}'),
        (1187, 1186, b"1 mon -2 days +03:00:00", struct.pack("!qii", 10800000000, -2, 1)),
        (1185, 1184, b"2000-01-01 00:00:00+00", struct.pack("!q", 0)),
        (1183, 1083, b"24:00:00", struct.pack("!q", 86400000000)),
        (1270, 1266, b"12:34:56+05:45", struct.pack("!qi", 45296000000, -20700)),
        (1270, 1266, b"23:59:59-03:30:15", struct.pack("!qi", 86399000000, 12615)),
        (1041, 869, b"2001:db8::1/64", bytes.fromhex("0340001020010db8000000000000000000000001")),
        (651, 650, b"192.0.2.0/24", bytes.fromhex("02180104c0000200")),
        (1561, 1560, b"10101", bytes.fromhex("00000005a8")),
        (1563, 1562, b"100000001", bytes.fromhex("000000098080")),
        (3905, 3904, b"[2,5)", struct.pack("!Biiii", 2, 4, 2, 4, 5)),
    ):
        check_array_item(pg, array, oid, text, binary)
    for array, oid in (
        (1008, 24), (2207, 2202), (2208, 2203), (2209, 2204), (2210, 2205), (2211, 2206),
        (3735, 3734), (3770, 3769), (4090, 4089), (4097, 4096), (4192, 4191), (6491, 6490),
    ):
        check_array_item(pg, array, oid, b"4294967294", struct.pack("!I", 4294967294))
    for array, oid, name, ident in (
        (1008, 24, b"now", 1299), (2207, 2202, b"abs(integer)", 1397),
        (2209, 2204, b"=(integer,integer)", 96), (4192, 4191, b'"C"', 950),
        (3770, 3769, b"simple", 3765), (2210, 2205, b"pg_type", 1247), (2211, 2206, b"integer", 23),
        (4090, 4089, b"pg_catalog", 11), (3735, 3734, b"simple", 3748),
    ):
        check_array_item(pg, array, oid, name, struct.pack("!I", ident))
    client.execute("SET IntervalStyle TO iso_8601")
    result = pg.exec_params(b"SELECT '{1 day}'::interval[], $1", [b'{"1 day"}'], param_types=[1187])
    assert result.status == ExecStatus.TUPLES_OK, result.error_message
    assert result.get_value(0, 0) == result.get_value(0, 1) == b"{P1D}"
    client.execute("SET IntervalStyle TO postgres")
    check_payload(pg, 1015, b"{}", array_binary(1043))
    check_payload(pg, 1015, b"{NULL}", array_binary(1043, None))
    check_payload(pg, 1015, b'[-2:-1][0:1]={{"","NULL"},{a,NULL}}',
                  array_binary(1043, b"", b"NULL", b"a", None, dims=[(2, -2), (2, 0)]))
    check_payload(pg, 3905, b'{empty,"(,4)","[7,)"}',
                  array_binary(3904, b"\1", struct.pack("!Bii", 8, 4, 4), struct.pack("!Bii", 18, 4, 7)))
    box_bin = struct.pack("!dddd", 1.0, 1.0, 0.0, 0.0)
    check_payload(pg, 603, b"(1,1),(0,0)", box_bin)
    check_payload(pg, 1020, b"{(1,1),(0,0);NULL}", array_binary(603, box_bin, None))
    nan_box = pg.exec_params(
        b"SELECT $1::text, $2::text",
        [
            struct.pack("!dddd", 1.0, float("nan"), float("nan"), 0.0),
            struct.pack("!dddd", float("nan"), 0.0, 1.0, float("nan")),
        ],
        param_types=[603, 603],
        param_formats=[1, 1],
    )
    assert nan_box.status == ExecStatus.TUPLES_OK, nan_box.error_message
    assert nan_box.get_value(0, 0) == nan_box.get_value(0, 1) == b"(NaN,NaN),(1,0)"
    client.execute("SET TIME ZONE 'America/New_York'")
    check_payload(pg, 1185, b'{"2024-11-03 01:30:00-04","2024-11-03 01:30:00-05"}',
                  array_binary(1184, *(struct.pack("!q", n) for n in (783927000000000, 783930600000000))))
    client.execute("SET TIME ZONE 'UTC'")


def check_bad_arrays(pg):
    def words(*ints):
        return struct.pack(f"!{len(ints)}i", *ints)

    def binary(oid, data):
        return pg.exec_params(b"SELECT $1", [data], param_types=[oid], param_formats=[1], result_format=1)

    head = words(1, 0, 23, 1, 1)
    for oid, data, state in (
        (1007, words(-1), b"22P03"), (1007, words(7), b"54000"),
        (1007, words(1, 2), b"22P03"), (1007, words(0, 0, 25), b"42804"),
        (1007, words(1, 0, 23, -1, 1), b"54000"),
        (1007, words(1, 0, 23, 1, 2147483647), b"54000"),
        (1007, words(2, 0, 23, 65536, 1, 65536, 1), b"54000"),
        (1007, head[:-1], b"08P01"), (1007, head + b"\0", b"08P01"),
        (1007, head + words(-2), b"22P03"), (1007, head + words(5, 1), b"22P03"),
        (1007, head + words(4, 1, 0), b"22P03"), (1007, array_binary(23, b"1"), b"08P01"),
        (3807, array_binary(3802, b"\2{}"), b"XX000"),
        (3807, array_binary(3802, b""), b"08P01"),
        (651, array_binary(650, bytes.fromhex("02180104c0000201")), b"22P03"),
        (1270, array_binary(1266, struct.pack("!qi", 0, 57600)), b"22009"),
        (1183, array_binary(1083, struct.pack("!q", -1)), b"22008"),
    ):
        result = binary(oid, data)
        assert result.error_field(DiagnosticField.SQLSTATE) == state, (data, result.error_message)
    for oid, data, state in (
        (1007, b"[1:0]={}", b"2202E"), (1007, b"{{1},{2,3}}", b"22P02"),
        (1007, b"[2147483647:2147483647]={1}", b"54000"), (3807, b"{bad}", b"22P02"),
        (3905, b'{"(7,3)"}', b"22000"), (3905, b'{"[7,2147483647]"}', b"22003"),
    ):
        result = pg.exec_params(b"SELECT $1", [data], param_types=[oid])
        assert result.error_field(DiagnosticField.SQLSTATE) == state, (data, result.error_message)
    for data in (head + words(-1), words(1, 0, 10000, 1, 1, -1)):
        result = binary(1007, data)
        assert result.get_value(0, 0) == array_binary(23, None), result.error_message


def check_object_portal(client):
    client.execute("BEGIN")
    client.execute("CREATE SCHEMA wire_a; CREATE SCHEMA wire_b")
    client.execute("CREATE TABLE wire_a.ref(i int); CREATE TABLE wire_b.ref(i int)")
    client.execute("SET LOCAL search_path = wire_a, public")
    ident = struct.pack("!I", client.execute("SELECT 'ref'::regclass::oid").fetchone()[0])
    with socket.socket(fileno=os.dup(client.pgconn.socket)) as sock, sock.makefile("rb") as reader:
        sock.settimeout(10)
        bound = exchange(sock, reader, parse_frame(b"", b"SELECT $1,$2", [2205, 2210]),
                         bind_frame(b"", b"objects", [b"ref", b"{ref}"], outputs=[1]), frame(b"S"))
        assert bound == [(b"1", b""), (b"2", b""), (b"Z", b"T")], bound
        for sql in (b"ALTER TABLE wire_a.ref RENAME TO renamed", b"SET LOCAL search_path = wire_b, public"):
            result = exchange(sock, reader, frame(b"Q", sql + b"\0"))
            assert result[-1] == (b"Z", b"T") and any(tag == b"C" for tag, _ in result), result
        result = exchange(sock, reader, execute_frame(b"objects"), frame(b"S"))
        expected = wire_values([ident, array_binary(2205, ident)])
        assert result == [(b"D", expected), (b"C", b"SELECT 1\0"), (b"Z", b"T")], result
    client.execute("ROLLBACK")


def check_array_formats(sock, reader):
    params = [b"{1,\v2}", array_binary(1043, b"a,b"), None]
    result = exchange(sock, reader,
                      parse_frame(b"", b"SELECT $1,$2,$3", [1007, 1015, 3807]),
                      bind_frame(b"", values=params, inputs=[0, 1, 0], outputs=[1, 0, 1]),
                      execute_frame(), frame(b"S"))
    expected = wire_values([array_binary(23, struct.pack("!i", 1), struct.pack("!i", 2)), b'{"a,b"}', None])
    assert result == [(b"1", b""), (b"2", b""), (b"D", expected), (b"C", b"SELECT 1\0"), (b"Z", b"I")], result


def check_array_parameters(client):
    matrix = [[1, None, 3], [4, 5, 6]]
    for binary in (False, True):
        row = client.execute("SELECT %s::int2[]", (matrix,), binary=binary).fetchone()
        assert row == (matrix,)
        rows = client.execute("SELECT generate_subscripts(%s::int2[], 2, true)", (matrix,), binary=binary)
        assert rows.fetchall() == [(3,), (2,), (1,)]
        for sql, values in (
            ("SELECT %s::numeric[]", [Decimal("1.25"), None, Decimal("-2.50")]),
            ("SELECT %s::boolean[]", [True, False, None]),
        ):
            assert client.execute(sql, (values,), binary=binary).fetchone() == (values,)

        # regtype[] is an array of OIDs on the wire and type names in text.
        data = struct.pack("!9i", 1, 0, 2206, 2, 1, 4, 23, 4, 25) if binary else b"{integer,text}"
        result = client.pgconn.exec_params(b"SELECT $1::regtype[]", [data], param_types=[2211],
                                           param_formats=[int(binary)], result_format=int(binary))
        assert result.status == ExecStatus.TUPLES_OK, result.error_message
        assert result.ftype(0) == 2211 and result.get_value(0, 0) == data


def check_temporal_arrays(client):
    client.execute("SET TIME ZONE 'Asia/Shanghai'")
    for oid, element, local_time, offset in (
        (1115, 1114, b"00:00:00", b""),
        (1185, 1184, b"08:00:00", b"+08"),
    ):
        # PostgreSQL epoch followed by NULL, with the array starting at zero.
        binary = struct.pack("!6iqi", 1, 1, element, 2, 0, 8, 0, -1)
        prefix = b'[0:1]={"2000-01-01 ' + local_time
        for fmt, value in enumerate((prefix + b'",NULL}', binary)):
            for output, expected in enumerate((prefix + offset + b'",NULL}', binary)):
                result = client.pgconn.exec_params(b"SELECT $1", [value], param_types=[oid],
                                                   param_formats=[fmt], result_format=output)
                assert result.status == ExecStatus.TUPLES_OK, result.error_message
                assert result.ftype(0) == oid and result.get_value(0, 0) == expected
        # Valid wire length and array header, but outside the finite timestamp range.
        for micros in (-(2**63) + 1, 2**63 - 2):
            scalar = struct.pack("!q", micros)
            array = struct.pack("!6i", 1, 0, element, 1, -3, 8) + scalar
            for type_id, data in ((element, scalar), (oid, array)):
                result = client.pgconn.exec_params(b"SELECT $1", [data], param_types=[type_id],
                                                   param_formats=[1], result_format=1)
                assert result.status == ExecStatus.FATAL_ERROR, result.error_message
                assert result.error_field(DiagnosticField.SQLSTATE) == b"22008", result.error_message
    client.execute("SET TIME ZONE 'UTC'")


def check_temporal_portal(sock, reader):
    # Typed input is decoded at Bind. The cast from text runs at Execute.
    sync = frame(b"S")
    exchange(sock, reader, frame(b"Q", b"BEGIN\0"))
    exchange(sock, reader, frame(b"Q", b"SET TIME ZONE 'Asia/Shanghai'\0"))
    sql = b"SELECT $1::timestamptz[], $2::text::timestamptz[]"
    args = [b"{2024-02-01}", b"{2024-02-01}"]
    bound = exchange(sock, reader, parse_frame(b"dates", sql),
                     bind_frame(b"dates", b"held", args), sync)
    assert bound == [(b"1", b""), (b"2", b""), (b"Z", b"T")], bound
    exchange(sock, reader, frame(b"Q", b"SET TIME ZONE 'UTC'\0"))
    got = exchange(sock, reader, execute_frame(b"held"), sync)
    row = wire_values([b'{"2024-01-31 16:00:00+00"}', b'{"2024-02-01 00:00:00+00"}'])
    assert got == [(b"D", row), (b"C", b"SELECT 1\0"), (b"Z", b"T")], got
    exchange(sock, reader, frame(b"Q", b"ROLLBACK\0"))


def check_binary_parameters(client):
    pg = client.pgconn
    for label, days in (
        (b"0001-01-01 BC", -730485), (b"0044-12-31 BC", -745826),
        (b"1970-01-01 AD", -10957), (b"2000-01-01 AD", 0),
        (b"2000-02-29 AD", 59), (b"12000-03-01 AD", 3652485),
    ):
        raw = struct.pack("!i", days)
        row = pg.exec_params(b"SELECT to_date($1,'YYYY-MM-DD BC'),$2", [label, raw],
                             param_types=[25, 1082], param_formats=[0, 1], result_format=1)
        assert (row.ntuples, row.nfields) == (1, 2), row.error_message
        for i in range(2):
            assert (row.ftype(i), row.get_value(0, i)) == (1082, raw), label

    short = bytes([0, 1, 2, 253, 254, 255])
    long = bytes([0, 1, 2, 255, 254, 253, 254, 255])
    line = struct.pack("!3d", 2.5, -3.25, 100)
    blob = struct.pack("!6i2s3iB", 1, 1, 17, 4, 1, 2, b"\x00\xff", -1, 0, 1, 92)
    for name, oid, data, expected in (
        (b"line", 628, line, line), (b"macaddr", 829, short, short),
        (b"macaddr8", 774, long, long), (b"macaddr8", 774, short, long),
        (b"bytea[]", 1001, blob, blob),
    ):
        row = pg.exec_params(b"SELECT $1::" + name, [data], param_types=[oid],
                             param_formats=[1], result_format=1)
        assert (row.ntuples, row.nfields) == (1, 1), row.error_message
        assert (row.ftype(0), row.get_value(0, 0)) == (oid, expected), name
    bad = pg.exec_params(b"SELECT $1::line", [bytes(24)], param_types=[628], param_formats=[1], result_format=1)
    assert bad.error_field(DiagnosticField.SQLSTATE) == b"22P03", bad.error_message

    for oid in (5069, 6437):
        for n in (0, 1, 1 << 63, (1 << 64) - 1):
            value = struct.pack("!Q", n)
            row = pg.exec_params(b"SELECT $1", [value], param_types=[oid], param_formats=[1], result_format=1)
            assert row.ntuples == 1 and row.ftype(0) == oid, row.error_message
            assert row.get_value(0, 0) == value, (oid, n)
        row = pg.exec_params(b"SELECT $1", [b"0xffffffffffffffff"], param_types=[oid])
        assert row.ntuples == 1 and row.get_value(0, 0) == b"18446744073709551615", row.error_message

    row = pg.exec_params(b"""SELECT array_agg(v ORDER BY n) FROM (VALUES
        (1,decode('00ff','hex')), (2,NULL), (3,decode('','hex')), (4,decode('5c','hex'))) s(n,v)""",
                         [], result_format=1)
    assert (row.ntuples, row.nfields) == (1, 1), row.error_message
    assert (row.ftype(0), row.get_value(0, 0)) == (1001, blob)
    with client.transaction(force_rollback=True):
        client.execute("CREATE TYPE activity AS ENUM ('idle','in,use')")
        meta = pg.exec_params(b"SELECT oid,typarray FROM pg_type WHERE typname='activity'", [], result_format=1)
        assert (meta.ntuples, meta.nfields) == (1, 2), meta.error_message
        elem, array = (struct.unpack("!I", meta.get_value(0, i))[0] for i in range(2))
        row = pg.exec_params(b"""SELECT '[0:2]={idle,NULL,"in,use"}'::activity[]""", [], result_format=1)
        expected = struct.pack("!6I4sii6s", 1, 1, elem, 3, 0, 4, b"idle", -1, 6, b"in,use")
        assert row.ntuples == 1 and row.ftype(0) == array, row.error_message
        assert row.get_value(0, 0) == expected


def check_mixed_scalars(sock, reader):
    def check(sql, types, values, inputs, outputs, fields, expected):
        result = exchange(sock, reader, parse_frame(b"", sql, types),
                          bind_frame(b"", values=values, inputs=inputs, outputs=outputs),
                          frame(b"D", b"P\0"), execute_frame(), frame(b"S"))
        assert [tag for tag, _ in result] == [b"1", b"2", b"T", b"D", b"C", b"Z"], result
        assert column_formats(result[2][1]) == list(zip(fields, outputs))
        assert result[3:] == [(b"D", wire_values(expected)), (b"C", b"SELECT 1\0"), (b"Z", b"I")], result

    for micros, wall, zoned in (
        (-211813488000000000, b"4714-11-24 00:00:00 BC", b"4714-11-24 00:00:00+00 BC"),
        (-946684800000000, b"1970-01-01 00:00:00", b"1970-01-01 00:00:00+00"),
        (-1, b"1999-12-31 23:59:59.999999", b"1999-12-31 23:59:59.999999+00"),
        (0, b"2000-01-01 00:00:00", b"2000-01-01 00:00:00+00"),
        (9223371331199999999, b"294276-12-31 23:59:59.999999", b"294276-12-31 23:59:59.999999+00"),
        ((1 << 63) - 1, b"infinity", b"infinity"),
        (-(1 << 63), b"-infinity", b"-infinity"),
    ):
        raw = struct.pack("!q", micros)
        check(b"SELECT $1, $2, $1, $2", [1114, 1184], [raw, raw], [1], [1, 1, 0, 0],
              [1114, 1184, 1114, 1184], [raw, raw, wall, zoned])

    for text, sign, scale in ((b"NaN", 0xc000, 0), (b"Infinity", 0xd000, 32), (b"-Infinity", 0xf000, 32)):
        raw = struct.pack("!4H", 0, 0, sign, scale)
        check(b"SELECT $1::numeric, $2::text", [1700, 1700], [text, raw], [0, 1], [1, 0],
              [1700, 25], [raw, text])
    for oid in (1560, 1562):
        for bits, packed in ((b"", b""), (b"1", b"\x80"), (b"0101011", b"\x56"),
                             (b"00001111", b"\x0f"), (b"101100001", b"\xb0\x80")):
            raw = struct.pack("!I", len(bits)) + packed
            check(b"SELECT $1, $2", [oid, oid], [bits, raw], [0, 1], [1, 0], [oid, oid], [raw, bits])


def check_statement_lifecycle(client):
    pg = client.pgconn
    client.execute("CREATE TEMP TABLE events(k int)")
    client.execute("PREPARE add_event(int) AS INSERT INTO events VALUES ($1) RETURNING k AS event_id")
    for query, name, oid in (
        (b"EXECUTE add_event(42)", b"event_id", 23),
        (b"EXPLAIN EXECUTE add_event(42)", b"QUERY PLAN", 25),
        (b"EXPLAIN (FORMAT JSON) EXECUTE add_event(42)", b"QUERY PLAN", 114),
    ):
        assert pg.prepare(b"", query).status == ExecStatus.COMMAND_OK
        desc = pg.describe_prepared(b"")
        assert desc.nfields == 1 and (desc.fname(0), desc.ftype(0)) == (name, oid), desc.error_message
    assert client.execute("SELECT count(*) FROM events").fetchone() == (0,)

    assert pg.prepare(b"before_reset", b"SELECT 1").status == ExecStatus.COMMAND_OK
    assert client.execute("DISCARD TEMP").statusmessage == "DISCARD TEMP"
    assert pg.exec_prepared(b"before_reset", []).status == ExecStatus.TUPLES_OK
    assert client.execute("DISCARD ALL").statusmessage == "DISCARD ALL"
    missing = pg.exec_prepared(b"before_reset", [])
    assert missing.error_field(DiagnosticField.SQLSTATE) == b"26000", missing.error_message
    assert pg.prepare(b"before_reset", b"SELECT 2").status == ExecStatus.COMMAND_OK

    client.execute("BEGIN")
    expect_error(client, "SELECT 1/0", "22012")
    assert pg.transaction_status == TransactionStatus.INERROR
    assert pg.prepare(b"blank", b"/* empty */ ;").status == ExecStatus.COMMAND_OK
    desc = pg.describe_prepared(b"blank")
    assert desc.status == ExecStatus.COMMAND_OK and desc.nfields == 0, desc.error_message
    assert pg.transaction_status == TransactionStatus.INERROR
    failed = pg.exec_prepared(b"blank", [])
    assert failed.error_field(DiagnosticField.SQLSTATE) == b"25P02", failed.error_message
    assert pg.transaction_status == TransactionStatus.INERROR
    client.execute("ROLLBACK")
    assert pg.transaction_status == TransactionStatus.IDLE

    client.execute("BEGIN")
    client.execute("DECLARE bc BINARY SCROLL CURSOR WITH HOLD FOR SELECT 42::int4 AS n")
    client.execute("COMMIT")
    flags = client.execute("SELECT is_binary, is_holdable, is_scrollable FROM pg_cursors WHERE name='bc'")
    assert flags.fetchall() == [(True, True, True)]
    row = pg.exec_(b"FETCH NEXT FROM bc")
    assert row.command_status == b"FETCH 1" and (row.ntuples, row.nfields) == (1, 1)
    assert row.fformat(0) == 1 and row.get_value(0, 0) == struct.pack("!i", 42)
    end = pg.exec_(b"FETCH NEXT FROM bc")
    assert end.command_status == b"FETCH 0" and end.ntuples == 0
    # Bind result formats override DECLARE BINARY.
    text = pg.exec_params(b"FETCH FIRST FROM bc", [], result_format=0)
    assert text.ntuples == 1 and text.fformat(0) == 0 and text.get_value(0, 0) == b"42"
    client.execute("CLOSE bc")


def check_extended_protocol(client):
    check_named_time_zones(client)
    check_object_portal(client)
    check_array_inference(client.pgconn)
    check_clock_parameters(client.pgconn)
    check_array_codecs(client)
    check_bad_arrays(client.pgconn)
    check_array_parameters(client)
    check_temporal_arrays(client)
    check_predicate_analysis(client.pgconn)
    check_issue_metadata(client.pgconn)
    check_binary_parameters(client)
    client.execute("SET TIME ZONE 'UTC'; SET DateStyle TO ISO")
    with socket.socket(fileno=os.dup(client.pgconn.socket)) as sock:
        sock.settimeout(10)
        with sock.makefile("rb") as reader:
            check_portal_lifetime(sock, reader)
            check_array_formats(sock, reader)
            check_mixed_formats(sock, reader)
            check_mixed_scalars(sock, reader)
            check_temporal_portal(sock, reader)
            check_copy_batch(sock, reader)


def check_describe_declared_cursor_portal(client):
    client.execute("BEGIN")
    client.execute("DECLARE cur_text CURSOR FOR SELECT 1::int4 AS id, 'abc'::text AS label")
    res = client.pgconn.describe_portal(b"cur_text")
    assert res.status == ExecStatus.COMMAND_OK, res.error_message
    assert res.nfields == 2
    assert [(res.fname(i), res.ftype(i), res.fformat(i)) for i in range(2)] == [
        (b"id", 23, 0),
        (b"label", 25, 0),
    ]
    # Describe must not materialize away or advance cursor rows.
    assert client.execute("FETCH 1 FROM cur_text").fetchall() == [(1, "abc")]

    client.execute("DECLARE cur_bin BINARY CURSOR FOR SELECT 1::int4 AS id, 'abc'::text AS label")
    res = client.pgconn.describe_portal(b"cur_bin")
    assert res.status == ExecStatus.COMMAND_OK, res.error_message
    assert res.nfields == 2
    assert [(res.fname(i), res.ftype(i), res.fformat(i)) for i in range(2)] == [
        (b"id", 23, 1),
        (b"label", 25, 1),
    ]

    with client.cursor(name="srv_cur") as cur:
        cur.execute("SELECT generate_series(1, 5) AS n")
        collected = []
        while batch := cur.fetchmany(2):
            collected.extend(row[0] for row in batch)
        assert collected == [1, 2, 3, 4, 5]

    client.execute("CLOSE cur_text")
    res = client.pgconn.describe_portal(b"cur_text")
    assert res.status == ExecStatus.FATAL_ERROR
    assert res.error_field(DiagnosticField.SQLSTATE) == b"34000"
    assert client.pgconn.transaction_status == TransactionStatus.INERROR

    client.execute("ROLLBACK")
    res = client.pgconn.describe_portal(b"cur_bin")
    assert res.status == ExecStatus.FATAL_ERROR
    assert res.error_field(DiagnosticField.SQLSTATE) == b"34000"
    assert client.pgconn.transaction_status == TransactionStatus.IDLE


def run_extended_protocol(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "extended", password, work / "extended.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client:
            check_extended_protocol(client)
        with closing(connect(port, password)) as client:
            check_statement_lifecycle(client)
        with closing(connect(port, password)) as client:
            check_describe_declared_cursor_portal(client)
        with closing(connect(port, password)) as client:
            check_copy_protocol(client)
        check_idle_in_transaction_timeout(port, password)


def check_prepared_cte_targets(client):
    # A sequence detects work performed before checking the last write target,
    # even when the statement itself rolls back.
    client.execute("CREATE SEQUENCE attempts")
    client.execute("CREATE TABLE src(i int)")
    client.execute("CREATE TABLE dst(i int)")
    client.execute("""
        PREPARE copy_rows(int) AS WITH RECURSIVE
            r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<$1),
            w AS (INSERT INTO src SELECT nextval('attempts') FROM r RETURNING i),
            d AS (INSERT INTO dst(i) SELECT i FROM w RETURNING i)
        SELECT * FROM d
    """)
    execute = "EXECUTE copy_rows(2)"
    analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) " + execute
    client.execute("EXPLAIN " + execute)
    assert client.execute("SELECT i FROM src").fetchall() == []
    client.execute(analyze)
    client.execute("ALTER TABLE dst ADD COLUMN extra int")
    with client.cursor() as cursor:
        for statement in (analyze, execute):
            expect_error(cursor, statement, "0A000")
    assert client.execute("SELECT i FROM src ORDER BY i").fetchall() == [(1,), (2,)]
    assert client.execute("SELECT i FROM dst ORDER BY i").fetchall() == [(1,), (2,)]
    assert client.execute("SELECT nextval('attempts')").fetchone() == (3,)


def run_prepared_statements(binary, work):
    password = secrets.token_hex(16)
    with server(binary, work / "prepared", password, work / "prepared.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as connection, closing(connect(port, password)) as observer:
            check_prepared_cte_targets(connection)
            # Quoted semicolons stay in the first result. The second statement
            # joins the two UTF-8 octets before decoding the string.
            batch = connection.execute(
                r"SELECT $$$$, $_2$$$_2$, $外层$inside $x; $1$外层$, E'quote \'a; $1 -- text\''; "
                "SELECT E'\\303'\n'\\251', E'abc\\041' --comment\r\n  '\\101\\102', "
                r"E'\b\f\n\r\t\v\\\%\_\Z\xq\'ab''cd', e'\1\11\1111\141\78\101\501\x42f\x2b\q'"
            )
            assert batch.fetchall() == [("", "$", "inside $x; $1", "quote 'a; $1 -- text'")]
            assert batch.nextset()
            assert batch.fetchall() == [("é", "abc!AB", "\b\f\n\r\t\v\\%_Zxq'ab'cd", "\x01\tI1a\x078AABf+q")]
            assert not batch.nextset()

            # The quoted $4 must not add a bind parameter.
            result = connection.pgconn.exec_params(
                b"SELECT $tag$one $TAG$ ' $4; $$ /*$tag$ AS col$x$, $2::int, $1::int", [b"2", b"3"]
            )
            assert result.status == ExecStatus.TUPLES_OK, result.error_message
            assert result.fname(0) == b"col$x$"
            assert [result.get_value(0, i) for i in range(3)] == [b"one $TAG$ ' $4; $$ /*", b"3", b"2"]

            connection.prepare_threshold = 5
            # Use libpq names directly so driver-side caching cannot mask a
            # server that acknowledges DEALLOCATE without releasing anything.
            for client in (connection, observer):
                result = client.pgconn.prepare(b"named", b"SELECT 1")
                assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
            assert connection.execute("EXECUTE named").fetchone() == (1,)
            connection.execute("CREATE TABLE from_wire AS EXECUTE named")
            assert observer.execute("SELECT * FROM from_wire").fetchone() == (1,)
            connection.execute("DROP TABLE from_wire")
            connection.execute("PREPARE from_sql AS SELECT 7 AS payload")
            pg = connection.pgconn
            duplicate = pg.prepare(b"from_sql", b"SELECT 8")
            assert duplicate.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"42P05"
            description = pg.describe_prepared(b"from_sql")
            assert description.fname(0) == b"payload" and description.ftype(0) == 23
            assert pg.exec_prepared(b"from_sql", []).get_value(0, 0) == b"7"
            connection.execute("DEALLOCATE from_sql")
            missing = pg.exec_prepared(b"from_sql", [])
            assert missing.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"26000"
            connection.execute("DEALLOCATE ALL")
            missing = connection.pgconn.exec_prepared(b"named", [])
            assert missing.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"26000", missing.error_message
            retained = observer.pgconn.exec_prepared(b"named", [])
            assert retained.get_value(0, 0) == b"1"
            with connection.cursor(binary=True) as prepared, observer.cursor() as read:
                connection.execute("CREATE TABLE prepared_rows(id BIGINT PRIMARY KEY, payload BYTEA)")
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
            connection.prepare_threshold = 5
            connection.execute(
                "CREATE TABLE fixed_defaults (id INT NOT NULL, k INT DEFAULT '0' NOT NULL, "
                "c CHAR(8) DEFAULT 'default' NOT NULL, PRIMARY KEY (id))"
            )
            connection.execute("CREATE INDEX k_1 ON fixed_defaults (k)")
            connection.execute("INSERT INTO fixed_defaults (id) VALUES (1)")
            cursor.execute("INSERT INTO fixed_defaults VALUES (2, DEFAULT, DEFAULT)", prepare=True)
            cursor.execute("INSERT INTO fixed_defaults VALUES (3, 7, 'abc  ')", prepare=True)
            # PostgreSQL transmits the padded CHAR value even in binary mode.
            # Its text cast and length omit the trailing spaces.
            cursor.execute(
                "SELECT id, k, c, LENGTH(c), octet_length(c), c::text FROM fixed_defaults ORDER BY id",
                prepare=True,
            )
            assert cursor.fetchall() == [
                (1, 0, "default ", 7, 8, "default"),
                (2, 0, "default ", 7, 8, "default"),
                (3, 7, "abc     ", 3, 8, "abc"),
            ]
            cursor.execute("UPDATE fixed_defaults SET c = 'z  ' WHERE id = 2", prepare=True)
            cursor.execute(
                "SELECT id, c, LENGTH(c), octet_length(c), c::text FROM fixed_defaults WHERE id = 2",
                prepare=True,
            )
            assert cursor.fetchall() == [(2, "z       ", 1, 8, "z")]
            connection.execute("DROP TABLE fixed_defaults")


def run_text_restart(binary, work, reader=None):
    password = secrets.token_hex(16)
    directory = work / "text-restart"
    log = work / "text-restart.log"
    query = "SELECT id, s, c::text, b, c, length(c), octet_length(c) FROM texts ORDER BY id"
    first = (1, "中😀", "好", b"\xff\x00", "好  ", 1, 5)
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client:
            client.execute("CREATE TABLE texts(id BIGINT PRIMARY KEY, s VARCHAR(2), b BYTEA)")
            client.execute("INSERT INTO texts VALUES (1, '中😀', '\\xFF00'::bytea)")
            client.execute("ALTER TABLE texts ADD COLUMN c CHAR(3) DEFAULT '好 '")
            expect_error(client, "INSERT INTO texts(id,s) VALUES (2,'x'), (3,'中😀é')", "22001")
    # Verify the pre-ALTER row, then write a new row and force crash recovery.
    with server(reader or binary, directory, password, log) as port:
        with closing(connect(port, password)) as client:
            assert client.execute(query, binary=True).fetchall() == [first]
            client.execute("INSERT INTO texts(id,s) VALUES (2,'é ')")
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as client:
            assert client.execute(query, binary=True).fetchall() == [
                first, (2, "é ", "好", None, "好  ", 1, 5),
            ]


def run_utf8_collations(binary, work):
    password = secrets.token_hex(16)
    directory = work / "collations"
    log = work / "collations.log"
    with server(binary, directory, password, log) as port:
        with closing(connect(port, password)) as first, closing(connect(port, password)) as second:
            first.execute("SET NAMES 'LATIN1'")
            assert first.execute("SHOW client_encoding").fetchone() == ("LATIN1",)
            assert second.execute("SHOW client_encoding").fetchone() == ("UTF8",)
            for name in ("character_set_client", "character_set_results", "collation_connection",
                         "collation_server", "default_collation_for_utf8mb4"):
                expect_error(first, f"SHOW {name}", "42704")
                expect_error(first, f"SELECT @@{name}", "42601")
                expect_error(first, f"SET {name} = DEFAULT", "42704")
            for name in ("utf8mb4_general_ci", "utf8mb4_bin", "utf8mb4_unicode_ci", "utf8mb4_name_case",
                         "utf8_general_ci", "utf8_bin", "utf8_unicode_ci", "utf8mb3_bin",
                         "utf8mb3_general_ci", "utf8mb3_unicode_ci", "binary"):
                expect_error(first, f"SET NAMES utf8 COLLATE {name}", "42601")
                expect_error(first, f"SELECT 'a' COLLATE {name}", "42704")
                expect_error(first, f"CREATE DATABASE bad COLLATE {name}", "42601")
                expect_error(first, f"CREATE TABLE bad(id INT PRIMARY KEY, s VARCHAR(4) COLLATE {name})", "42704")
            expect_error(first, "SET NAMES binary", "22023")
            assert first.execute("SHOW client_encoding").fetchone() == ("LATIN1",)
            first.execute("SET NAMES 'UTF8'")
            assert first.execute("SHOW client_encoding").fetchone() == ("UTF8",)
            expect_error(first, "SELECT _binary'x'", "42704")
            for statement in [
                "SELECT _binary X'FF'",
                "SELECT CONVERT('a' USING binary)",
                "CREATE DATABASE bad CHARACTER SET binary",
                "CREATE TABLE bad(id INT PRIMARY KEY) CHARACTER SET binary",
                "CREATE TABLE bad(id INT PRIMARY KEY, s VARCHAR(4) CHARACTER SET binary)",
            ]:
                expect_error(first, statement, "42601")
            assert first.execute("SELECT COLLATION FOR ('a'::text), 'straße' = 'STRASSE'").fetchone() == (
                '"default"', False,
            )
            first.execute("CREATE DATABASE words")
            # The qualifier in a two-part name is now a schema. Open the
            # target database explicitly to exercise its own catalog.
            with closing(connect(port, password, "words")) as words:
                words.execute("CREATE TABLE raw_bytes(id INT PRIMARY KEY, b BYTEA)")
                words.execute(r"INSERT INTO raw_bytes VALUES (1, '\xff00'::bytea), (2, '\xff0020'::bytea)")
                words.execute("CREATE TABLE items(id BIGINT PRIMARY KEY, "
                              'name VARCHAR(12), code VARCHAR(4) COLLATE "C")')
                words.execute("INSERT INTO items VALUES (1, 'straße', 'A'), (2, 'STRASSE', 'a')")
                words.execute("CREATE TABLE labels(id INT PRIMARY KEY)")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password, "words")) as client:
            raw = client.execute(r"SELECT b, pg_typeof(b)::text, COLLATION FOR (b) "
                                 r"FROM raw_bytes WHERE b = '\xff00'::bytea")
            assert raw.fetchall() == [(b"\xff\x00", "bytea", None)]
            rows = client.execute("SELECT id FROM items WHERE name = 'strasse' ORDER BY id")
            assert rows.fetchall() == []
            assert client.execute("SELECT id FROM items WHERE name = 'straße'").fetchall() == [(1,)]
            assert client.execute("SELECT COLLATION FOR ('a'::text)").fetchone() == ('"default"',)
            assert client.execute("SELECT id FROM items WHERE code = 'a'").fetchall() == [(2,)]
            expect_error(client, "ALTER TABLE labels ADD COLUMN invalid VARCHAR(4) CHARACTER SET binary", "42601")
            expect_error(client, "ALTER TABLE labels ADD COLUMN invalid VARCHAR(4) COLLATE utf8_bin", "42704")
            client.execute("ALTER TABLE labels ADD COLUMN code VARCHAR(4)")
            client.execute('ALTER TABLE labels ADD COLUMN name VARCHAR(12) COLLATE "C"')
            client.execute("INSERT INTO labels VALUES (1, 'A', 'straße'), (2, 'a', 'STRASSE')")

    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password, "words")) as client:
            assert client.execute("SELECT id FROM labels WHERE code = 'a'").fetchall() == [(2,)]
            assert client.execute("SELECT id * 2 FROM labels WHERE name = 'strasse' ORDER BY id").fetchall() == []
            assert client.execute("SELECT id * 2 FROM labels WHERE name = 'STRASSE'").fetchall() == [(4,)]
            assert client.execute("SHOW server_encoding").fetchone() == ("UTF8",)
            assert client.execute("SELECT COLLATION FOR (code), COLLATION FOR (name) "
                                  "FROM labels WHERE id=1").fetchone() == ('"default"', '"C"')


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
            client.execute("CREATE INDEX samples_s_idx ON samples(s)")
            expected = [(s,) for s in ordered for _ in range(2)] + [(None,)]
            for suffix in ("", " COLLATE C", ' COLLATE "C"'):
                assert client.execute("SELECT s FROM samples ORDER BY s" + suffix).fetchall() == expected
            assert client.execute("SELECT DISTINCT s FROM samples ORDER BY s").fetchall() == expected[::2]
            assert client.execute("SELECT s, count(*) FROM samples GROUP BY s ORDER BY s").fetchall() == (
                [(s, 2) for s in ordered] + [(None, 1)]
            )
            assert client.execute("SELECT s, ROW_NUMBER() OVER (PARTITION BY s ORDER BY id) "
                                  "FROM samples ORDER BY s,id").fetchall() == (
                [(s, n) for s in ordered for n in (1, 2)] + [(None, 1)]
            )
            assert client.execute("SELECT s FROM samples WHERE s IN ('a', 'A') ORDER BY s").fetchall() == [
                ("A",), ("A",), ("a",), ("a",)
            ]
            assert client.execute("SELECT CHAR_LENGTH(s) FROM samples WHERE s = '猫'").fetchall() == []
            assert client.execute("SELECT CHAR_LENGTH(%s)", ("中😀",), prepare=True).fetchone() == (2,)
            expect_error(client, r"SELECT convert_from('\x410042'::bytea, 'UTF8')", "22021")
            for s in ordered + [None]:
                result = client.execute("SELECT s FROM samples WHERE s=%s", (s,), prepare=True)
                assert result.fetchall() == ([] if s is None else [(s,), (s,)])
            client.execute('CREATE TABLE letters(id INT PRIMARY KEY, a CHAR(2), b CHAR(6), t VARCHAR(10) COLLATE "C")')
            client.execute("INSERT INTO letters VALUES (1,'a','a   ','a '),(2,'a','a\t ','a'),(3,'a','a\u00a0','a')")
            assert client.execute("SELECT a=b,a=t,COLLATION FOR (t) FROM letters ORDER BY id").fetchall() == [
                (True, True, '"C"'), (False, True, '"C"'), (False, True, '"C"'),
            ]


def run_prepared_rewrite(binary, work):
    directory, log = work / "rewrite", work / "rewrite.log"
    change = "ALTER TABLE metrics ALTER COLUMN v TYPE bigint"
    with server(binary, directory, "", log) as port, closing(connect(port, "")) as db, closing(connect(port, "")) as observer:
        db.execute("CREATE TABLE metrics (k INT, v INT DEFAULT 7)")
        db.execute("INSERT INTO metrics VALUES (1, 8), (2, NULL)")
        db.execute("CREATE UNIQUE INDEX metrics_v ON metrics(v)")
        pg = observer.pgconn
        for name, query in [(b"typed", b"SELECT v FROM metrics WHERE k=1"),
                            (b"stable", b"SELECT k FROM metrics WHERE v=8")]:
            result = pg.prepare(name, query)
            assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message
            assert pg.exec_prepared(name, []).ntuples == 1
        db.execute(change)
        changed = pg.exec_prepared(b"typed", [])
        assert changed.error_field(psycopg.pq.DiagnosticField.SQLSTATE) == b"0A000", changed.error_message
        assert pg.exec_prepared(b"stable", []).get_value(0, 0) == b"1"
        db.execute("DROP INDEX metrics_v")
        assert pg.exec_prepared(b"stable", []).get_value(0, 0) == b"1"
        db.execute("CREATE UNIQUE INDEX metrics_v ON metrics(v)")
        assert pg.exec_prepared(b"stable", []).get_value(0, 0) == b"1"


def wait_for_blocker(observer, holder, waiter, pending):
    """Observe the actual lock edge before cancellation or a scheduling decision."""
    holder_pid = holder.info.backend_pid
    waiter_pid = waiter.info.backend_pid

    def blocked_by(pid):
        query = f"SELECT pg_catalog.pg_isolation_test_session_is_blocked({waiter_pid}, '{{{pid}}}')"
        return observer.execute(query).fetchone()[0]

    deadline = time.monotonic() + 5
    try:
        while not blocked_by(holder_pid):
            if pending.done():
                raise AssertionError(("expected a lock wait", pending.result()))
            if time.monotonic() > deadline:
                raise AssertionError(f"no lock wait from {waiter_pid} to {holder_pid}")
            time.sleep(0.005)
        assert not blocked_by(observer.info.backend_pid)
    except BaseException:
        waiter.cancel()
        holder.execute("ROLLBACK")
        raise


def run_catalog_contention(binary, work):
    # SQL-only lock schedules and restart checks live in pgtest/concurrency.
    # Keep the diagnostic and protocol CancelRequest here.
    with server(binary, work / "catalog-locks", None, work / "catalog-locks.log") as port:
        with ThreadPoolExecutor(max_workers=1) as pool, ExitStack() as stack:
            a, b, observer = [stack.enter_context(closing(connect(port, ""))) for _ in range(3)]
            a.execute("CREATE TABLE contested(id bigint PRIMARY KEY)")
            a.execute("BEGIN")
            a.execute("SELECT * FROM contested")
            with b.cursor() as cursor:
                cursor.execute("SET statement_timeout='150ms'")
                expect_error(cursor, "DROP TABLE contested", "57014", "canceling statement due to statement timeout")
                cursor.execute("RESET statement_timeout")
            with b.cursor() as cursor:
                pending = pool.submit(expect_error, cursor, "DROP TABLE contested", "57014")
                wait_for_blocker(observer, a, b, pending)
                b.cancel()
                pending.result(timeout=5)
                assert cursor.execute("SELECT * FROM contested").fetchall() == []
            a.execute("ROLLBACK")


def expect_idle_timeout(client, request=b"", responses=b"", code=b"25P04"):
    # No further frontend message should be necessary to trigger the
    # timeout, and ReadyForQuery must not follow a fatal error.
    with socket.socket(fileno=os.dup(client.pgconn.socket)) as sock:
        sock.settimeout(5)
        with sock.makefile("rb") as reader:
            if request:
                sock.sendall(request + frame(b"H"))
                assert reader.read(len(responses)) == responses
            tag, length = struct.unpack("!cI", reader.read(5))
            assert tag == b"E", tag
            fields = reader.read(length - 4).split(b"\0")
            assert b"SFATAL" in fields and b"C" + code in fields, fields
            assert reader.read(1) == b""


def check_extended_commit(port, password, observer):
    # Two Executes share a transaction even with transaction_timeout disabled.
    request = (parse_frame(b"", b"INSERT INTO locked_rows VALUES (3,30)")
               + bind_frame(b"") + execute_frame())
    with closing(connect(port, password)) as client, socket.socket(fileno=os.dup(client.pgconn.socket)) as sock:
        sock.settimeout(5)
        with sock.makefile("rb") as reader:
            sock.sendall(request + frame(b"H"))
            done = frame(b"1") + frame(b"2") + frame(b"C", b"INSERT 0 1\0")
            assert reader.read(len(done)) == done
            assert observer.execute("SELECT value FROM locked_rows WHERE id=3").fetchall() == []
            failed = exchange(sock, reader, request, frame(b"S"))
            assert failed[-2:] == [(b"E", b"23505"), (b"Z", b"I")], failed
            assert observer.execute("SELECT value FROM locked_rows WHERE id=3").fetchall() == []
            committed = exchange(sock, reader, request, frame(b"S"))
            assert committed[-2:] == [(b"C", b"INSERT 0 1\0"), (b"Z", b"I")], committed
            assert observer.execute("SELECT value FROM locked_rows WHERE id=3").fetchone() == (30,)


def check_idle_in_transaction_timeout(port, password):
    setup = "SET idle_in_transaction_session_timeout = '300ms'"
    for failed in (False, True):
        with closing(connect(port, password)) as db:
            db.execute(setup)
            db.execute("BEGIN")
            if failed:
                expect_error(db, "SELECT 1/0", "22012")
                assert db.pgconn.transaction_status == TransactionStatus.INERROR
            expect_idle_timeout(db, code=b"25P03")

    # Waiting for CopyData is part of the active statement.
    with closing(connect(port, password)) as db:
        db.execute("CREATE TEMP TABLE slow_copy(id int)")
        db.execute(setup)
        db.execute("BEGIN")
        with db.cursor() as cursor:
            with cursor.copy("COPY slow_copy FROM STDIN") as stream:
                time.sleep(0.6)
                stream.write(b"1\n")
            assert cursor.statusmessage == "COPY 1"
        db.execute("ROLLBACK")


def check_transaction_timeout(port, password):
    with closing(connect(port, password)) as client:
        assert client.execute("SHOW transaction_timeout").fetchone() == ("0",)
        client.execute("SET transaction_timeout='300ms'")
        client.execute("BEGIN")
        client.execute("SAVEPOINT before_disable")
        client.execute("SET LOCAL transaction_timeout=0")
        client.execute("SELECT pg_sleep(0.4)")
        client.execute("ROLLBACK TO before_disable")
        assert client.execute("SHOW transaction_timeout").fetchone() == ("300ms",)
        # Restoring the value on subtransaction abort does not start a timer.
        client.execute("SELECT pg_sleep(0.4)")
        client.execute("SET LOCAL transaction_timeout='300ms'")
        client.execute("UPDATE locked_rows SET value=99 WHERE id=2")
        expect_idle_timeout(client)

    # An extended-protocol transaction starts at Parse. Even a successful
    # Execute must remain rollbackable until Sync.
    parse = parse_frame(b"", b"UPDATE locked_rows SET value=88 WHERE id=2")
    for request, responses in (
        (parse, frame(b"1")),
        (parse + bind_frame(b"") + execute_frame(),
         frame(b"1") + frame(b"2") + frame(b"C", b"UPDATE 1\0")),
    ):
        with closing(connect(port, password)) as client:
            client.execute("SET transaction_timeout='300ms'")
            expect_idle_timeout(client, request, responses)

    with closing(connect(port, password)) as client:
        check_extended_commit(port, password, client)
        row = client.execute("SELECT value FROM locked_rows WHERE id=2 FOR UPDATE NOWAIT")
        assert row.fetchone() == (20,)
        client.execute("BEGIN")
        client.execute("SET LOCAL transaction_timeout='200ms'")
        client.execute("COMMIT")
        assert client.execute("SHOW transaction_timeout").fetchone() == ("0",)
        client.execute("SELECT pg_sleep(0.3)")
        client.execute("SET transaction_timeout='200ms'")
        client.execute("BEGIN")
        client.execute("SAVEPOINT before_error")
        expect_error(client, "SELECT 1/0", "22012")
        client.execute("ROLLBACK TO before_error")
        client.execute("SELECT pg_sleep(0.3)")
        client.execute("COMMIT")
        client.execute("SET statement_timeout='200ms'")
        diag = expect_error(client, "SELECT pg_sleep(1)", "25P04",
                            "terminating connection due to transaction timeout")
        assert diag.severity == "FATAL" and client.closed


def run_row_lock_waits(binary, work):
    password = secrets.token_hex(16)

    with server(binary, work / "row-locks", password, work / "row-locks.log", stop=signal.SIGTERM) as port:
        with ExitStack() as resources:
            connections = [resources.enter_context(closing(connect(port, password))) for _ in range(3)]
            pids = [c.info.backend_pid for c in connections]
            assert len(set(pids)) == len(connections), pids
            assert [c.execute("SELECT pg_backend_pid()").fetchone()[0] for c in connections] == pids
            holder, waiter, observer = [resources.enter_context(c.cursor()) for c in connections]
            connections[1].prepare_threshold = 5
            pool = resources.enter_context(ThreadPoolExecutor(max_workers=1))
            holder.execute("CREATE TABLE locked_rows(id BIGINT PRIMARY KEY, value BIGINT)")
            holder.execute("INSERT INTO locked_rows VALUES (1,10),(2,20)")
            check_transaction_timeout(port, password)
            waiter.execute("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED")
            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=15 WHERE id=1")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=25 WHERE id=2")

            def update_waiting_row():
                waiter.execute("UPDATE locked_rows SET value=value+1 WHERE id=%s", (1,), prepare=True)
                return waiter.rowcount

            update = pool.submit(update_waiting_row)
            wait_for_blocker(connections[2], connections[0], connections[1], update)
            holder.execute("COMMIT")
            assert update.result(timeout=5) == 1
            assert connections[1].info.transaction_status == TransactionStatus.INTRANS
            waiter.execute("COMMIT")

            holder.execute("BEGIN")
            holder.execute("UPDATE locked_rows SET value=19 WHERE id=1")
            waiter.execute("SET lock_timeout='160ms'")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=26 WHERE id=2")
            waiter.execute("SAVEPOINT before_wait")
            started = time.monotonic()
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", '55P03')
            assert time.monotonic() - started >= 0.12
            # ReadyForQuery must keep the savepoint transaction open even
            # though the command tag matches a full ROLLBACK.
            assert connections[1].info.transaction_status == TransactionStatus.INERROR
            waiter.execute("ROLLBACK TO SAVEPOINT before_wait")
            assert waiter.statusmessage == "ROLLBACK"
            assert connections[1].info.transaction_status == TransactionStatus.INTRANS
            waiter.execute("COMMIT")
            assert connections[1].info.transaction_status == TransactionStatus.IDLE
            observer.execute("SELECT value FROM locked_rows WHERE id=2")
            assert observer.fetchall() == [(26,),]

            waiter.execute("RESET lock_timeout")
            waiter.execute("SET statement_timeout='160ms'")
            expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", "57014",
                         "canceling statement due to statement timeout")
            waiter.execute("RESET statement_timeout")
            waiter.execute("SET transaction_timeout='500ms'")
            waiter.execute("BEGIN")
            waiter.execute("UPDATE locked_rows SET value=29 WHERE id=2")
            diag = expect_error(waiter, "UPDATE locked_rows SET value=30 WHERE id=1", "25P04",
                                "terminating connection due to transaction timeout")
            assert diag.severity == "FATAL" and connections[1].closed
            observer.execute("SELECT value FROM locked_rows WHERE id=2 FOR UPDATE NOWAIT")
            assert observer.fetchall() == [(26,),]
            holder.execute("ROLLBACK")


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


def check_serializable_commits(port, password):
    # Both transactions have read both rows and changed disjoint rows before racing to commit.
    ready = Barrier(2, timeout=5)

    def commit(client):
        ready.wait()
        try:
            client.execute("COMMIT")
            return True
        except psycopg.errors.SerializationFailure:
            return False

    with closing(connect(port, password)) as a, closing(connect(port, password)) as b:
        a.execute("CREATE TABLE counters(k int PRIMARY KEY, n int); INSERT INTO counters VALUES (1,0),(2,0)")
        b.execute("SET synchronous_commit=off")
        with ThreadPoolExecutor(max_workers=2) as pool:
            for n in range(8):
                for k, client in enumerate((a, b), 1):
                    client.execute("BEGIN ISOLATION LEVEL SERIALIZABLE")
                    assert client.execute("SELECT sum(n) FROM counters").fetchone() == (n,)
                    client.execute("UPDATE counters SET n=n+1 WHERE k=%s", (k,))
                assert sum(pool.map(commit, (a, b))) == 1
        assert a.execute("SELECT sum(n) FROM counters").fetchone() == (8,)


def check_index_backfill_writes(port, password):
    # Start the builder at a known writer, then commit changes while it
    # scans. The old keys need durable tombstones in the published index.
    with ThreadPoolExecutor(max_workers=1) as pool, ExitStack() as clients:
        holder, builder, writer = [
            clients.enter_context(closing(connect(port, password))) for _ in range(3)
        ]
        holder.execute("CREATE TABLE moving(id int PRIMARY KEY, v int)")
        with holder.cursor() as cursor, cursor.copy("COPY moving FROM STDIN") as copy:
            copy.write("".join(f"{i}\t{i}\n" for i in range(4096)))
        prepared = writer.pgconn.prepare(b"move_row", b"UPDATE moving SET v=v+5000 WHERE id=$1")
        assert prepared.status == ExecStatus.COMMAND_OK, prepared.error_message
        holder.execute("BEGIN")
        holder.execute("UPDATE moving SET v=5000 WHERE id=0")
        pending = pool.submit(builder.execute, "CREATE INDEX CONCURRENTLY moving_v ON moving(v)")
        wait_for_blocker(writer, holder, builder, pending)
        writer.execute("DELETE FROM moving WHERE id=1")
        holder.execute("COMMIT")
        for i in range(2, 10):
            writer.execute("UPDATE moving SET v=v+5000 WHERE id=%s", (i,))
        pending.result(timeout=30)
        # Force a Parse before publication and a Bind/Execute after it.
        moved = writer.pgconn.exec_prepared(b"move_row", [b"10"])
        assert moved.status == ExecStatus.COMMAND_OK, moved.error_message
        writer.execute("SET enable_seqscan=off")
        assert writer.execute("SELECT id FROM moving WHERE v<=10").fetchall() == []
        assert writer.execute("SELECT id FROM moving WHERE v>=5000 ORDER BY v").fetchall() == [
            (0,), *[(i,) for i in range(2, 11)]
        ]


def check_unique_backfill_writes(port, password):
    with ThreadPoolExecutor(max_workers=2) as pool, ExitStack() as clients:
        holder, builder, writer, contender = [
            clients.enter_context(closing(connect(port, password))) for _ in range(4)
        ]
        holder.execute("CREATE TABLE claims(id int PRIMARY KEY, v int)")
        holder.execute("INSERT INTO claims VALUES (1,10),(2,20),(3,30)")
        holder.execute("BEGIN")
        holder.execute("UPDATE claims SET v=11 WHERE id=1")
        builder.execute("SET lock_timeout='15s'")
        build = pool.submit(builder.execute, "CREATE UNIQUE INDEX CONCURRENTLY claims_v ON claims(v)")
        wait_for_blocker(writer, holder, builder, build)

        # Distinct base rows contend on one write-only key. After the winning
        # commit the retry must identify the building index.
        writer.execute("BEGIN")
        writer.execute("INSERT INTO claims VALUES (4,40)")
        duplicate = pool.submit(expect_error, contender, "INSERT INTO claims VALUES (5,40)", "23505")
        wait_for_blocker(holder, writer, contender, duplicate)
        writer.execute("COMMIT")
        assert duplicate.result(timeout=5).constraint_name == "claims_v"

        # One committed projection belongs to the baseline. These changes
        # start before the snapshot, but their commit belongs to the delta.
        contender.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
        assert contender.execute("SELECT v FROM claims WHERE id=1").fetchone() == (10,)
        writer.execute("BEGIN")
        writer.execute("UPDATE claims SET v=22 WHERE id=2")
        writer.execute("DELETE FROM claims WHERE id=3")
        writer.execute("SAVEPOINT discard")
        writer.execute("UPDATE claims SET v=99 WHERE id=4")
        # Spill redo before the baseline. The savepoint undo happens
        # after it, while the builder is waiting for this writer.
        with writer.cursor() as cursor, cursor.copy("COPY claims FROM STDIN") as copy:
            copy.write("".join(f"{i}\t{i}\n" for i in range(1000, 2300)))
        holder.execute("COMMIT")
        wait_for_blocker(holder, writer, builder, build)
        writer.execute("ROLLBACK TO discard")
        contender.execute("SAVEPOINT check_key")
        diag = expect_error(contender, "INSERT INTO claims VALUES (5,11)", "23505")
        assert diag.constraint_name == "claims_v"
        contender.execute("ROLLBACK TO check_key")
        contender.execute("INSERT INTO claims VALUES (5,50)")
        writer.execute("COMMIT")
        build.result(timeout=15)
        assert contender.execute("SELECT v FROM claims WHERE id=1").fetchone() == (10,)
        contender.execute("COMMIT")
        check_claims(holder)


def check_claims(client):
    client.execute("SET enable_seqscan=off")
    query = "SELECT id,v FROM claims WHERE v>=0 ORDER BY v"
    assert "claims_v" in str(client.execute("EXPLAIN (COSTS OFF) " + query).fetchall())
    assert client.execute(query).fetchall() == [(1, 11), (2, 22), (4, 40), (5, 50)]
    expect_error(client, "INSERT INTO claims VALUES (6,50)", "23505")


def run_concurrent_clients(binary, work):
    primary = work / "concurrent-clients"
    password = secrets.token_hex(16)
    log = work / "concurrent-clients.log"
    # Stop the server with the builder waiting on a pre-registration writer.
    # Closing the clients first would let the DDL complete or abort cleanly.
    with ThreadPoolExecutor(max_workers=1) as pool, ExitStack() as clients:
        with server(binary, primary, password, log) as port:
            holder, builder, observer = [
                clients.enter_context(closing(connect(port, password))) for _ in range(3)
            ]
            holder.execute("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)")
            holder.execute("INSERT INTO events VALUES (1, 11), (2, 200)")
            holder.execute("CREATE UNIQUE INDEX by_amount ON events(amount)")
            holder.execute("BEGIN")
            holder.execute("UPDATE events SET amount=12 WHERE id=1")
            sql = "CREATE INDEX CONCURRENTLY by_pair ON events(amount,id)"
            pending = pool.submit(builder.execute, sql)
            wait_for_blocker(observer, holder, builder, pending)
            state = """SELECT c.oid, c.relfilenode, i.indisready, i.indisvalid
                       FROM pg_class c JOIN pg_index i ON c.oid=i.indexrelid
                       WHERE c.relname='by_pair'"""
            registered = observer.execute(state).fetchone()
            assert registered and registered[2:] == (True, False)
            observer.execute("INSERT INTO events VALUES (3, 300)")
        try:
            pending.result(timeout=5)
        except psycopg.OperationalError:
            pass
        else:
            raise AssertionError("index builder completed before its blocker")

    with server(binary, primary, password, log, options=("--maintenance-interval-ms=25",)) as port:
        with closing(connect(port, password)) as client:
            assert client.execute("SELECT * FROM events ORDER BY id").fetchall() == [
                (1, 11), (2, 200), (3, 300)
            ]
            assert client.execute(state).fetchone() == registered
            expect_error(client, sql, "42P07")
            client.execute("DROP INDEX by_pair")
            client.execute(sql)
            assert client.execute(state).fetchone()[2:] == (True, True)
            client.execute("DELETE FROM events WHERE id=3")
        check_index_backfill_writes(port, password)
        check_unique_backfill_writes(port, password)
        check_serializable_commits(port, password)

        def increment(_):
            with closing(connect(port, password)) as client, client.cursor() as cursor:
                for _ in range(20):
                    increment_with_retry(cursor)

        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(increment, range(8)))
    with server(binary, primary, password, log) as port:
        with closing(connect(port, password)) as client, client.cursor() as cursor:
            check_claims(client)
            cursor.execute("SELECT id, amount FROM events ORDER BY id")
            assert cursor.fetchall() == [(1, 171), (2, 200)]
            cursor.execute("SELECT id FROM events WHERE amount=200")
            assert cursor.fetchall() == [(2,),]
            expect_error(cursor, "INSERT INTO events VALUES (7, 200)", '23505')
            cursor.execute("SET enable_seqscan=off")
            assert cursor.execute("SELECT count(*) FROM moving WHERE v>=5000").fetchone() == (10,)
            assert cursor.execute("SELECT id FROM moving WHERE v<=10").fetchall() == []


def run_terminate_backend(binary, work):
    def role_connect(port, user, password, database="terminate_isolated"):
        return psycopg.connect(
            host="127.0.0.1", port=port, user=user, password=password,
            dbname=database, sslmode="disable", autocommit=True,
            connect_timeout=3, prepare_threshold=None,
        )

    def wait_until(predicate, message):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(0.02)
        raise AssertionError(message)

    # Passwordless bootstrap login must also register idle backends before ReadyForQuery,
    # and filling all 128 listener slots must immediately free a slot once timeout returns true.
    with server(binary, work / "terminate-local", None, work / "terminate-local.log", stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as admin, closing(connect(port, "")) as idle_fresh:
            pid = idle_fresh.info.backend_pid
            assert pid > 0
            assert admin.execute("SELECT state FROM pg_stat_activity WHERE pid=%s", (pid,)).fetchone() == ("idle",)
            assert admin.execute("SELECT pg_terminate_backend(%s, 5000)", (pid,)).fetchone() == (True,)
            expect_idle_timeout(idle_fresh, code=b"57P01")
            assert admin.execute("SELECT count(*) FROM pg_stat_activity WHERE pid=%s", (pid,)).fetchone() == (0,)
        with ExitStack() as full_slots:
            admin, victim, *_ = [full_slots.enter_context(closing(connect(port, ""))) for _ in range(128)]
            assert admin.execute("SELECT pg_terminate_backend(%s, 5000)", (victim.info.backend_pid,)).fetchone() == (True,)
            with closing(connect(port, "")) as replacement:
                assert replacement.execute("SELECT 42").fetchone() == (42,)
            expect_idle_timeout(victim, code=b"57P01")

    password = secrets.token_hex(16)
    directory = work / "terminate-backend"
    log = work / "terminate-backend.log"
    with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
        with closing(connect(port, password)) as admin, closing(connect(port, password)) as root_survivor:
            admin.execute("CREATE DATABASE terminate_isolated")
            admin.execute("CREATE DATABASE terminate_drop_me")
            admin.execute("CREATE ROLE alice LOGIN PASSWORD 'alicepw'")
            admin.execute("CREATE ROLE bob LOGIN PASSWORD 'bobpw'")
            admin.execute("CREATE ROLE carol LOGIN PASSWORD 'carolpw'")
            admin.execute("CREATE ROLE ephemeral LOGIN PASSWORD 'ephempw'")
            admin.execute("CREATE ROLE manager LOGIN PASSWORD 'mgrpw'")
            admin.execute("CREATE ROLE noinherit_mgr NOINHERIT LOGIN PASSWORD 'noinhpw'")
            admin.execute("CREATE ROLE signaler LOGIN PASSWORD 'sigpw'")
            admin.execute("GRANT alice TO manager")
            admin.execute("GRANT alice TO noinherit_mgr")
            admin.execute("GRANT pg_signal_backend TO signaler")

            with (
                closing(role_connect(port, "root", password)) as iso,
                closing(role_connect(port, "root", password)) as iso_survivor,
            ):
                # 1. Freshly authenticated idle connection (0 queries executed)
                with closing(role_connect(port, "alice", "alicepw")) as idle_fresh:
                    pid = idle_fresh.info.backend_pid
                    assert iso.execute(
                        "SELECT usename, datname, state FROM pg_stat_activity WHERE pid=%s", (pid,)
                    ).fetchone() == ("alice", "terminate_isolated", "idle")
                    assert iso.execute("SELECT pg_terminate_backend(%s, 5000)", (pid,)).fetchone() == (True,)
                    expect_idle_timeout(idle_fresh, code=b"57P01")
                    assert iso.execute("SELECT count(*) FROM pg_stat_activity WHERE pid=%s", (pid,)).fetchone() == (0,)

                # 2. Missing targets, NULL strictness, negative timeout
                warnings = []

                def record_warning(diag):
                    warnings.append((diag.severity, diag.sqlstate, diag.message_primary))

                iso.add_notice_handler(record_warning)
                assert iso.execute("SELECT pg_terminate_backend(999999999)").fetchone() == (False,)
                assert any(
                    sev == "WARNING" and "PID 999999999 is not a PostgreSQL backend process" in msg
                    for sev, _, msg in warnings
                ), warnings
                warnings.clear()
                assert iso.execute("SELECT pg_terminate_backend(0)").fetchone() == (False,)
                assert warnings
                iso.remove_notice_handler(record_warning)
                assert iso.execute(
                    "SELECT pg_terminate_backend(NULL) IS NULL, pg_terminate_backend(1, NULL) IS NULL"
                ).fetchone() == (True, True)
                expect_error(
                    iso, "SELECT pg_terminate_backend(999999999, -1)",
                    "22003", '"timeout" must not be negative',
                )

                # 3. Active pg_sleep termination, including when row 2 sits in the 32 KiB row buffer
                #    while row 3 sleeps (must flush complete row 2 and still deliver FATAL 57P01!)
                with ThreadPoolExecutor(max_workers=1) as pool:
                    for sql in (
                        "SELECT pg_sleep(30)",
                        "SELECT i, pg_sleep(CASE WHEN i=2 THEN 30 ELSE 0 END) FROM generate_series(1,3) AS g(i)",
                        "SELECT i, pg_sleep(CASE WHEN i=3 THEN 30 ELSE 0 END) FROM generate_series(1,3) AS g(i)",
                        "SELECT i, pg_sleep(CASE WHEN i=3 THEN 30 ELSE 0 END) FROM (VALUES (1),(2),(3)) AS g(i)",
                    ):
                        with closing(role_connect(port, "alice", "alicepw")) as sleeper:
                            pid = sleeper.info.backend_pid
                            pending = pool.submit(sleeper.execute, sql)
                            wait_until(
                                lambda: iso.execute(
                                    "SELECT state, wait_event FROM pg_stat_activity WHERE pid=%s", (pid,)
                                ).fetchone() == ("active", "PgSleep"),
                                f"sleeper did not enter PgSleep for {sql}",
                            )
                            assert iso.execute("SELECT pg_terminate_backend(%s, 5000)", (pid,)).fetchone() == (True,)
                            try:
                                pending.result(timeout=5)
                            except psycopg.Error as error:
                                assert error.sqlstate == "57P01", (sql, type(error), error.sqlstate, error)
                                assert error.diag.severity == "FATAL", (sql, error.diag.severity)
                            else:
                                raise AssertionError(f"active pg_sleep was not terminated: {sql}")

                # 3b. Oversized (>64 KiB) CopyData frames in COPY TO STDOUT preserve frame boundaries,
                #     and termination mid-COPY TO STDOUT (both active export and stalled >64 KiB frame) works cleanly
                with closing(role_connect(port, "root", password)) as copier, socket.socket(
                    fileno=os.dup(copier.pgconn.socket)
                ) as sock:
                    sock.settimeout(5)
                    sock.sendall(
                        frame(b"Q", b"COPY (SELECT repeat('x', 70000) FROM generate_series(1, 3)) TO STDOUT\0")
                    )
                    seen_tags = []
                    with sock.makefile("rb") as source:
                        while True:
                            tag, length = struct.unpack("!cI", source.read(5))
                            payload = source.read(length - 4)
                            assert len(payload) == length - 4
                            seen_tags.append((tag, length + 1))
                            if tag == b"Z":
                                break
                    assert [t for t, _ in seen_tags] == [b"H", b"d", b"d", b"d", b"c", b"C", b"Z"], seen_tags
                    assert [n for t, n in seen_tags if t == b"d"] == [70006, 70006, 70006], seen_tags

                with ThreadPoolExecutor(max_workers=1) as pool, closing(
                    role_connect(port, "root", password)
                ) as copy_sleeper:
                    pid = copy_sleeper.info.backend_pid
                    copy_sql = (
                        "COPY (SELECT repeat('x', 70000), pg_sleep(CASE WHEN i=2 THEN 30 ELSE 0 END) "
                        "FROM generate_series(1, 3) AS g(i)) TO STDOUT"
                    )

                    def drain_copy():
                        with copy_sleeper.cursor() as cur, cur.copy(copy_sql) as stream:
                            for _ in stream:
                                pass

                    pending = pool.submit(drain_copy)
                    wait_until(
                        lambda: iso.execute(
                            "SELECT tuples_processed FROM pg_stat_progress_copy WHERE pid=%s AND command='COPY TO'",
                            (pid,),
                        ).fetchone() == (1,),
                        "COPY TO STDOUT sleeper did not export row 1 before sleeping on row 2",
                    )
                    assert iso.execute("SELECT pg_terminate_backend(%s, 5000)", (pid,)).fetchone() == (True,)
                    try:
                        pending.result(timeout=5)
                    except psycopg.Error as error:
                        assert error.sqlstate == "57P01" and error.diag.severity == "FATAL", error
                    else:
                        raise AssertionError("active COPY TO STDOUT was not terminated")

                with closing(role_connect(port, "root", password)) as stalled_copy:
                    with socket.socket(fileno=os.dup(stalled_copy.pgconn.socket)) as sock:
                        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                    stalled_copy.pgconn.send_query(
                        b"COPY (SELECT repeat('x', 70000) FROM generate_series(1, 200)) TO STDOUT"
                    )
                    time.sleep(0.15)
                    t0 = time.monotonic()
                    assert iso.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (stalled_copy.info.backend_pid,)
                    ).fetchone() == (True,)
                    assert time.monotonic() - t0 < 5.0

                # 3c. Large-frame (512 KiB > 64 KiB replay buffer) slow-reader streaming & termination:
                #     bounded chunk replay keeps oversized frames intact under backpressure, honors
                #     termination cleanly at frame boundaries, and closes without mid-frame ErrorResponse
                #     when blocked mid-frame.
                #     Keep SO_RCVBUF >= 128 KiB (> 2 * Linux loopback 64 KiB MSS) so Linux TCP never
                #     clamps rcv_wnd to 0 and stalls in 200 ms zero-window probes.
                large_row_size = 512 * 1024
                slow_rcvbuf = 128 * 1024
                expected_large_payload = b"x" * large_row_size + b"\n"
                expected_large_header = struct.pack("!cI", b"d", len(expected_large_payload) + 4)

                def measure_copy_pipe_capacity(rcvbuf):
                    listener = socket.create_server(("127.0.0.1", 0))
                    client = socket.create_connection(("127.0.0.1", listener.getsockname()[1]))
                    client.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
                    accepted, _ = listener.accept()
                    accepted.setblocking(False)
                    total = 0
                    try:
                        while total < 16 * 1024 * 1024:
                            total += accepted.send(b"x" * 16384)
                    except BlockingIOError:
                        pass
                    finally:
                        accepted.close()
                        client.close()
                        listener.close()
                    return max(rcvbuf, total)

                pipe_cap = measure_copy_pipe_capacity(slow_rcvbuf)
                blocked_rows = max(16, (pipe_cap // large_row_size) + 6)
                active_rows = max(24, (pipe_cap // large_row_size) + 12)

                def read_exact_bytes(sock, count):
                    chunks = []
                    remaining = count
                    while remaining > 0:
                        part = sock.recv(min(remaining, 8192))
                        if not part:
                            break
                        chunks.append(part)
                        remaining -= len(part)
                    return b"".join(chunks)

                def verify_large_copy_stream(raw):
                    offset = 0
                    complete_frames = 0
                    while offset < len(raw):
                        remaining = raw[offset:]
                        if len(remaining) < 5:
                            assert remaining == expected_large_header[:len(remaining)], (
                                f"unexpected trailing bytes at frame {complete_frames}: {remaining!r}"
                            )
                            return complete_frames, "closed_mid_frame"
                        tag, length = struct.unpack("!cI", remaining[:5])
                        body_len = length - 4
                        if tag == b"d":
                            assert body_len == len(expected_large_payload), (body_len, len(expected_large_payload))
                            body = remaining[5:5 + body_len]
                            if len(body) < body_len:
                                assert body == expected_large_payload[:len(body)], (
                                    f"corrupted partial CopyData frame after {complete_frames} frames"
                                )
                                return complete_frames, "closed_mid_frame"
                            assert body == expected_large_payload
                            complete_frames += 1
                            offset += 5 + body_len
                        elif tag == b"E":
                            assert len(remaining) == 5 + body_len, (
                                f"unexpected bytes after FATAL ErrorResponse: {len(remaining) - (5 + body_len)}"
                            )
                            fields = remaining[5:5 + body_len].split(b"\0")
                            assert b"SFATAL" in fields and b"C57P01" in fields, fields
                            return complete_frames, "fatal_57p01"
                        elif tag == b"c":
                            assert body_len == 0
                            offset += 5
                            c_tag, c_len = struct.unpack("!cI", raw[offset:offset + 5])
                            assert c_tag == b"C", c_tag
                            offset += 1 + c_len
                            z_tag, z_len = struct.unpack("!cI", raw[offset:offset + 5])
                            assert z_tag == b"Z" and z_len == 5, (z_tag, z_len)
                            assert offset + 1 + z_len == len(raw)
                            return complete_frames, "completed"
                        else:
                            raise AssertionError(
                                f"unexpected protocol tag {tag!r} after {complete_frames} complete frames"
                            )
                    return complete_frames, "eof_at_boundary"

                # Slow reader draining 4 x 512 KiB frames in 8 KiB chunks completes cleanly
                with closing(role_connect(port, "root", password)) as slow_complete, socket.socket(
                    fileno=os.dup(slow_complete.pgconn.socket)
                ) as sock:
                    sock.settimeout(10)
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, slow_rcvbuf)
                    sock.sendall(
                        frame(b"Q", f"COPY (SELECT repeat('x', {large_row_size}) FROM generate_series(1, 4)) TO STDOUT\0".encode())
                    )
                    h_hdr = read_exact_bytes(sock, 5)
                    h_tag, h_len = struct.unpack("!cI", h_hdr)
                    assert h_tag == b"H", h_tag
                    assert len(read_exact_bytes(sock, h_len - 4)) == h_len - 4
                    received = bytearray()
                    while True:
                        chunk = sock.recv(8192)
                        assert chunk, "unexpected EOF before ReadyForQuery"
                        received.extend(chunk)
                        if len(received) >= 4 * (5 + len(expected_large_payload)) + 5 and received[-6:-5] == b"Z":
                            break
                        time.sleep(0.0005)
                    assert verify_large_copy_stream(bytes(received)) == (4, "completed")

                # Slow reader pausing mid-frame on oversized frames terminates promptly without frame corruption
                with closing(role_connect(port, "root", password)) as slow_blocked, socket.socket(
                    fileno=os.dup(slow_blocked.pgconn.socket)
                ) as sock:
                    sock.settimeout(10)
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, slow_rcvbuf)
                    sock.sendall(
                        frame(
                            b"Q",
                            f"COPY (SELECT repeat('x', {large_row_size}) FROM generate_series(1, {blocked_rows})) TO STDOUT\0".encode(),
                        )
                    )
                    h_hdr = read_exact_bytes(sock, 5)
                    h_tag, h_len = struct.unpack("!cI", h_hdr)
                    assert h_tag == b"H", h_tag
                    assert len(read_exact_bytes(sock, h_len - 4)) == h_len - 4
                    # Read header + 16 KiB of frame 1 so the connection is deterministically mid-frame, then stall
                    first_hdr = read_exact_bytes(sock, 5)
                    assert first_hdr == expected_large_header, first_hdr
                    first_part = read_exact_bytes(sock, 16 * 1024)
                    assert first_part == expected_large_payload[:16 * 1024]
                    time.sleep(0.15)
                    t0 = time.monotonic()
                    assert iso.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (slow_blocked.info.backend_pid,)
                    ).fetchone() == (True,)
                    assert time.monotonic() - t0 < 5.0
                    rest = bytearray(first_hdr + first_part)
                    while True:
                        try:
                            chunk = sock.recv(65536)
                        except ConnectionResetError:
                            break
                        if not chunk:
                            break
                        rest.extend(chunk)
                    frames_done, outcome = verify_large_copy_stream(bytes(rest))
                    assert outcome in ("closed_mid_frame", "fatal_57p01"), (frames_done, outcome)
                    assert frames_done < blocked_rows, (frames_done, blocked_rows, outcome)

                # Actively-draining slow reader on oversized frames honors termination without splitting frames
                with ThreadPoolExecutor(max_workers=1) as pool, closing(
                    role_connect(port, "root", password)
                ) as slow_active, socket.socket(fileno=os.dup(slow_active.pgconn.socket)) as sock:
                    sock.settimeout(10)
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, slow_rcvbuf)
                    started = Event()
                    stop_pacing = Event()

                    def slow_drain():
                        sock.sendall(
                            frame(
                                b"Q",
                                f"COPY (SELECT repeat('x', {large_row_size}) FROM generate_series(1, {active_rows})) TO STDOUT\0".encode(),
                            )
                        )
                        h_hdr = read_exact_bytes(sock, 5)
                        h_tag, h_len = struct.unpack("!cI", h_hdr)
                        assert h_tag == b"H", h_tag
                        assert len(read_exact_bytes(sock, h_len - 4)) == h_len - 4
                        buf = bytearray()
                        while True:
                            try:
                                chunk = sock.recv(32 * 1024)
                            except ConnectionResetError:
                                break
                            if not chunk:
                                break
                            buf.extend(chunk)
                            if len(buf) >= 32 * 1024:
                                started.set()
                            if not stop_pacing.is_set():
                                time.sleep(0.005)
                        return bytes(buf)

                    pending = pool.submit(slow_drain)
                    assert started.wait(timeout=5), "slow reader never received first CopyData chunk"
                    t0 = time.monotonic()
                    try:
                        assert iso.execute(
                            "SELECT pg_terminate_backend(%s, 5000)", (slow_active.info.backend_pid,)
                        ).fetchone() == (True,)
                    finally:
                        stop_pacing.set()
                    assert time.monotonic() - t0 < 5.0
                    raw = pending.result(timeout=10)
                    frames_done, outcome = verify_large_copy_stream(raw)
                    assert outcome in ("closed_mid_frame", "fatal_57p01"), (frames_done, outcome)
                    assert frames_done < active_rows, (frames_done, active_rows, outcome)

                # 4. Rollback, row lock release, advisory lock release, temp table cleanup
                iso.execute("CREATE TABLE term_accounts(id INT PRIMARY KEY, bal INT)")
                iso.execute("INSERT INTO term_accounts VALUES (1, 100)")
                with ThreadPoolExecutor(max_workers=1) as pool:
                    with (
                        closing(role_connect(port, "root", password)) as holder,
                        closing(role_connect(port, "root", password)) as waiter,
                    ):
                        holder.execute("CREATE TEMP TABLE term_scratch(x INT)")
                        holder.execute("INSERT INTO term_scratch VALUES (1)")
                        holder.execute("SELECT pg_advisory_lock(77777)")
                        holder.execute("BEGIN")
                        holder.execute("UPDATE term_accounts SET bal = 999 WHERE id = 1")
                        holder.execute("INSERT INTO term_accounts VALUES (2, 200)")
                        pending = pool.submit(waiter.execute, "UPDATE term_accounts SET bal = bal + 5 WHERE id = 1")
                        wait_for_blocker(iso, holder, waiter, pending)
                        assert iso.execute(
                            "SELECT pg_terminate_backend(%s, 5000)", (holder.info.backend_pid,)
                        ).fetchone() == (True,)
                        expect_idle_timeout(holder, code=b"57P01")
                        pending.result(timeout=5)
                        assert waiter.execute("SELECT id, bal FROM term_accounts ORDER BY id").fetchall() == [(1, 105)]
                        assert iso.execute("SELECT pg_try_advisory_lock(77777)").fetchone() == (True,)
                        iso.execute("SELECT pg_advisory_unlock(77777)")
                        assert iso.execute("SELECT count(*) FROM pg_class WHERE relname='term_scratch'").fetchone() == (0,)

                # 5. Idle-in-aborted-transaction & uncommitted extended-protocol Execute (before Sync)
                with closing(role_connect(port, "root", password)) as aborted:
                    aborted.execute("BEGIN")
                    expect_error(aborted, "SELECT 1/0", "22012")
                    assert iso.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (aborted.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(aborted, code=b"57P01")
                with (
                    closing(role_connect(port, "root", password)) as ext_client,
                    socket.socket(fileno=os.dup(ext_client.pgconn.socket)) as sock,
                ):
                    sock.settimeout(5)
                    with sock.makefile("rb") as reader:
                        sock.sendall(
                            parse_frame(b"", b"INSERT INTO term_accounts VALUES (9, 900)")
                            + bind_frame(b"") + execute_frame() + frame(b"H")
                        )
                        done = frame(b"1") + frame(b"2") + frame(b"C", b"INSERT 0 1\0")
                        assert reader.read(len(done)) == done
                        assert iso.execute(
                            "SELECT pg_terminate_backend(%s, 5000)", (ext_client.info.backend_pid,)
                        ).fetchone() == (True,)
                    expect_idle_timeout(ext_client, code=b"57P01")
                assert iso.execute("SELECT count(*) FROM term_accounts WHERE id = 9").fetchone() == (0,)

                # 6. PL/pgSQL: user-raised SQLSTATE '57P01' remains catchable by WHEN OTHERS /
                #    WHEN admin_shutdown and leaves the session usable, whereas a real terminated
                #    session (external or self-termination) cannot be swallowed by any handler;
                #    CREATE TABLE AS is also interruptible.
                with closing(role_connect(port, "root", password)) as pl_user:
                    caught = []
                    pl_user.add_notice_handler(lambda d: caught.append(d.message_primary))
                    pl_user.execute(
                        "DO $$ BEGIN RAISE SQLSTATE '57P01'; "
                        "EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'caught_others'; END $$"
                    )
                    assert caught == ["caught_others"], caught
                    assert pl_user.execute("SELECT 1").fetchone() == (1,)

                    caught.clear()
                    pl_user.execute(
                        "DO $$ BEGIN RAISE SQLSTATE '57P01'; "
                        "EXCEPTION WHEN admin_shutdown THEN RAISE NOTICE 'caught_admin_shutdown'; END $$"
                    )
                    assert caught == ["caught_admin_shutdown"], caught
                    assert pl_user.execute("SELECT 2").fetchone() == (2,)

                    diag = expect_error(pl_user, "DO $$ BEGIN RAISE SQLSTATE '57P01'; END $$", "57P01")
                    assert diag.severity == "ERROR" and not pl_user.closed, diag.severity
                    assert pl_user.execute("SELECT 3").fetchone() == (3,)

                    # Function-scoped SET client_min_messages = error suppresses pg_terminate_backend
                    # missing-PID warnings (matching pg_regress privileges.sql terminate_nothrow).
                    caught.clear()
                    pl_user.execute("BEGIN")
                    pl_user.execute(
                        "CREATE OR REPLACE FUNCTION terminate_nothrow(pid int) RETURNS bool "
                        "LANGUAGE plpgsql SECURITY DEFINER SET client_min_messages = error AS $$ "
                        "BEGIN RETURN pg_terminate_backend($1); "
                        "EXCEPTION WHEN OTHERS THEN RETURN false; END $$"
                    )
                    pl_user.execute("ALTER FUNCTION terminate_nothrow(int) OWNER TO pg_signal_backend")
                    assert pl_user.execute("SELECT terminate_nothrow(999999999)").fetchone() == (False,)
                    assert pl_user.execute(
                        "SELECT backend_type FROM pg_stat_activity "
                        "WHERE CASE WHEN COALESCE(usesysid, 10) = 10 THEN terminate_nothrow(pid) END"
                    ).fetchall() == []
                    assert caught == [], caught
                    pl_user.execute("ROLLBACK")

                with closing(role_connect(port, "root", password)) as pl_self_term:
                    swallowed = []
                    pl_self_term.add_notice_handler(lambda d: swallowed.append(d.message_primary))
                    diag = expect_error(
                        pl_self_term,
                        "DO $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); "
                        "RAISE EXCEPTION 'after_self_term'; "
                        "EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'SWALLOWED'; END $$",
                        "57P01",
                        "terminating connection due to administrator command",
                    )
                    assert diag.severity == "FATAL" and pl_self_term.closed, diag.severity
                    assert not swallowed, swallowed

                iso.execute("""
                    CREATE FUNCTION term_persistent_loop() RETURNS void LANGUAGE plpgsql AS $$
                    BEGIN
                      INSERT INTO term_accounts VALUES (8, 800);
                      LOOP
                        BEGIN
                          PERFORM pg_sleep(60);
                        EXCEPTION WHEN query_canceled OR admin_shutdown OR others THEN
                          NULL;
                        END;
                      END LOOP;
                    END;
                    $$
                """)
                with ThreadPoolExecutor(max_workers=1) as pool:
                    for sql in (
                        "SELECT term_persistent_loop()",
                        "CREATE TABLE term_unpublished_ctas AS SELECT 1 AS id FROM pg_sleep(60)",
                    ):
                        with closing(role_connect(port, "root", password)) as runner:
                            pid = runner.info.backend_pid
                            pending = pool.submit(runner.execute, sql)
                            wait_until(
                                lambda: iso.execute(
                                    "SELECT wait_event FROM pg_stat_activity WHERE pid=%s", (pid,)
                                ).fetchone() == ("PgSleep",),
                                f"runner never entered PgSleep for {sql}",
                            )
                            assert iso.execute("SELECT pg_terminate_backend(%s, 5000)", (pid,)).fetchone() == (True,)
                            try:
                                pending.result(timeout=5)
                            except psycopg.OperationalError as error:
                                assert "57P01" in str(error) or "administrator command" in str(error), error
                            else:
                                raise AssertionError(f"query survived termination: {sql}")
                    assert iso.execute("SELECT count(*) FROM term_accounts WHERE id = 8").fetchone() == (0,)
                    assert iso.execute("SELECT to_regclass('term_unpublished_ctas') IS NULL").fetchone() == (True,)
                    iso.execute("DROP FUNCTION term_persistent_loop()")

                    with (
                        closing(role_connect(port, "root", password)) as holder,
                        closing(role_connect(port, "root", password)) as blocked_pl,
                    ):
                        swallowed = []
                        blocked_pl.add_notice_handler(lambda d: swallowed.append(d.message_primary))
                        holder.execute("BEGIN")
                        holder.execute("SELECT * FROM term_accounts WHERE id = 1 FOR UPDATE")
                        pending = pool.submit(
                            blocked_pl.execute,
                            "DO $$ BEGIN UPDATE term_accounts SET bal = 555 WHERE id = 1; "
                            "EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'SWALLOWED'; END $$",
                        )
                        wait_for_blocker(iso, holder, blocked_pl, pending)
                        assert iso.execute(
                            "SELECT pg_terminate_backend(%s, 5000)", (blocked_pl.info.backend_pid,)
                        ).fetchone() == (True,)
                        try:
                            pending.result(timeout=5)
                        except psycopg.OperationalError as error:
                            assert "57P01" in str(error) or "administrator command" in str(error), error
                        else:
                            raise AssertionError("lock-waiting PL/pgSQL was not terminated")
                        assert not swallowed, swallowed
                        holder.execute("ROLLBACK")

                # 6b. Timeout warning singular/plural ("1 millisecond") & shared statement_timeout budget
                with (
                    ThreadPoolExecutor(max_workers=1) as pool,
                    closing(role_connect(port, "root", password)) as delayed,
                    closing(role_connect(port, "root", password)) as schema_blocker,
                ):
                    delayed.execute("CREATE TEMP TABLE term_delayed_cleanup(i int)")
                    temp_schema, = delayed.execute("SELECT pg_my_temp_schema()::regnamespace::text").fetchone()
                    delayed_pid = delayed.info.backend_pid
                    schema_blocker.execute("BEGIN")
                    schema_blocker.execute(
                        psycopg.sql.SQL("COMMENT ON SCHEMA {} IS 'held'").format(psycopg.sql.Identifier(temp_schema))
                    )
                    timeout_warnings = []

                    def record_timeout_warning(diag):
                        timeout_warnings.append((diag.severity, diag.sqlstate, diag.message_primary))

                    iso.add_notice_handler(record_timeout_warning)
                    try:
                        sent = pool.submit(iso.execute, "SELECT pg_terminate_backend(%s, 0)", (delayed_pid,))
                        assert sent.result(timeout=5).fetchone() == (True,)
                        expect_idle_timeout(delayed, code=b"57P01")
                        assert iso.execute("SELECT pg_terminate_backend(%s, 1)", (delayed_pid,)).fetchone() == (False,)
                        assert timeout_warnings == [
                            ("WARNING", "01000", f"backend with PID {delayed_pid} did not terminate within 1 millisecond")
                        ], timeout_warnings
                        timeout_warnings.clear()
                        iso.execute("SET statement_timeout='500ms'")
                        expect_error(
                            iso, f"SELECT pg_sleep(0.3), pg_terminate_backend({delayed_pid}, 350)",
                            "57014", "canceling statement due to statement timeout",
                        )
                        assert timeout_warnings == [], timeout_warnings
                        iso.execute("RESET statement_timeout")
                    finally:
                        iso.remove_notice_handler(record_timeout_warning)
                        schema_blocker.execute("ROLLBACK")
                    assert iso.execute("SELECT pg_terminate_backend(%s, 5000)", (delayed_pid,)).fetchone() in ((True,), (False,))
                    assert iso.execute("SELECT count(*) FROM pg_stat_activity WHERE pid=%s", (delayed_pid,)).fetchone() == (0,)

                # 7. COPY FROM STDIN waiting for client input
                iso.execute("CREATE TABLE term_copy(a INT)")
                with closing(role_connect(port, "root", password)) as copier:
                    copier.execute("BEGIN")
                    copier.execute("INSERT INTO term_copy VALUES (1)")
                    copier.pgconn.send_query(b"COPY term_copy FROM STDIN")
                    wait_until(
                        lambda: iso.execute(
                            "SELECT state FROM pg_stat_activity WHERE pid=%s", (copier.info.backend_pid,)
                        ).fetchone() is not None,
                        "copier disappeared",
                    )
                    # Wait until server sends CopyInResponse ('G')
                    with socket.socket(fileno=os.dup(copier.pgconn.socket)) as sock:
                        sock.settimeout(5)
                        hdr = sock.recv(5)
                        assert hdr[:1] == b"G", hdr
                        body_len = struct.unpack("!I", hdr[1:5])[0] - 4
                        if body_len > 0:
                            sock.recv(body_len)
                    assert iso.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (copier.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(copier, code=b"57P01")
                    assert iso.execute("SELECT count(*) FROM term_copy").fetchone() == (0,)

                # 8. Cross-database termination releases database guard before returning
                with closing(role_connect(port, "root", password, database="terminate_drop_me")) as db_holder:
                    expect_error(iso, "DROP DATABASE terminate_drop_me", "55006")
                    assert iso.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (db_holder.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(db_holder, code=b"57P01")
                iso.execute("DROP DATABASE terminate_drop_me")

                # 9. Stalled client streaming large output terminates promptly
                with closing(role_connect(port, "root", password)) as stalled:
                    with socket.socket(fileno=os.dup(stalled.pgconn.socket)) as sock:
                        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                    stalled.pgconn.send_query(b"SELECT repeat('x', 8000) FROM generate_series(1, 50000)")
                    time.sleep(0.15)
                    t0 = time.monotonic()
                    assert iso.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (stalled.info.backend_pid,)
                    ).fetchone() == (True,)
                    assert time.monotonic() - t0 < 5.0

                # 10. Permissions: same role, NOINHERIT vs SET ROLE, INHERIT + ALTER ROLE RENAME,
                #     pg_signal_backend, superuser protection, SET LOCAL SESSION AUTHORIZATION, dropped role
                with (
                    closing(role_connect(port, "alice", "alicepw")) as alice1,
                    closing(role_connect(port, "alice", "alicepw")) as alice2,
                    closing(role_connect(port, "bob", "bobpw")) as bob,
                    closing(role_connect(port, "carol", "carolpw")) as carol,
                    closing(role_connect(port, "manager", "mgrpw")) as mgr,
                    closing(role_connect(port, "noinherit_mgr", "noinhpw")) as noinh,
                    closing(role_connect(port, "signaler", "sigpw")) as sig,
                    closing(role_connect(port, "ephemeral", "ephempw")) as ephem,
                ):
                    expect_error(bob, f"SELECT pg_terminate_backend({alice1.info.backend_pid})", "42501")
                    expect_error(noinh, f"SELECT pg_terminate_backend({alice1.info.backend_pid})", "42501")
                    expect_error(sig, f"SELECT pg_terminate_backend({iso.info.backend_pid})", "42501")

                    iso.execute("SET ROLE pg_signal_backend")
                    expect_error(iso, "SELECT pg_terminate_backend(pg_backend_pid())", "42501")
                    iso.execute("RESET ROLE")

                    # PostgreSQL checks the authenticated login role (MyProc->roleId): a superuser
                    # session using SET SESSION AUTHORIZATION remains protected against non-superusers.
                    with closing(role_connect(port, "root", password)) as super_switched:
                        super_switched.execute("SET SESSION AUTHORIZATION carol")
                        expect_error(carol, f"SELECT pg_terminate_backend({super_switched.info.backend_pid})", "42501")
                        expect_error(sig, f"SELECT pg_terminate_backend({super_switched.info.backend_pid})", "42501")

                    # Saved REPEATABLE READ snapshot must not preserve revoked pg_signal_backend
                    iso.execute("GRANT pg_signal_backend TO bob")
                    bob.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
                    assert bob.execute("SELECT pg_has_role('pg_signal_backend', 'USAGE')").fetchone() == (True,)
                    iso.execute("REVOKE pg_signal_backend FROM bob")
                    expect_error(bob, f"SELECT pg_terminate_backend({alice1.info.backend_pid})", "42501")
                    bob.execute("ROLLBACK")

                    # Same role terminates own other session
                    assert alice1.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (alice2.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(alice2, code=b"57P01")

                    # NOINHERIT member succeeds after SET ROLE alice
                    with closing(role_connect(port, "alice", "alicepw")) as alice3:
                        noinh.execute("SET ROLE alice")
                        assert noinh.execute(
                            "SELECT pg_terminate_backend(%s, 5000)", (alice3.info.backend_pid,)
                        ).fetchone() == (True,)
                        expect_idle_timeout(alice3, code=b"57P01")
                        noinh.execute("RESET ROLE")

                    # ALTER ROLE RENAME updates pg_stat_activity.usename live, and recreating the old
                    # name as SUPERUSER never escalates the existing session's privileges!
                    iso.execute("ALTER ROLE alice RENAME TO alice_renamed")
                    assert iso.execute(
                        "SELECT usename FROM pg_stat_activity WHERE pid=%s", (alice1.info.backend_pid,)
                    ).fetchone() == ("alice_renamed",)
                    iso.execute("CREATE ROLE alice SUPERUSER LOGIN PASSWORD 'newalicepw'")
                    expect_error(alice1, f"SELECT pg_terminate_backend({iso.info.backend_pid})", "42501")
                    iso.execute("DROP ROLE alice")
                    assert mgr.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (alice1.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(alice1, code=b"57P01")

                    # pg_signal_backend terminates ordinary role
                    assert sig.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (bob.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(bob, code=b"57P01")

                    # Dropped target role shows unknown (OID=...) in pg_stat_activity, denies ordinary
                    # users (42501), and allows pg_signal_backend / superuser without RoleNotFound!
                    iso.execute("DROP ROLE ephemeral")
                    ephem_user, = iso.execute(
                        "SELECT usename FROM pg_stat_activity WHERE pid=%s", (ephem.info.backend_pid,)
                    ).fetchone()
                    assert ephem_user.startswith("unknown (OID="), ephem_user
                    expect_error(carol, f"SELECT pg_terminate_backend({ephem.info.backend_pid})", "42501")
                    assert sig.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (ephem.info.backend_pid,)
                    ).fetchone() == (True,)
                    expect_idle_timeout(ephem, code=b"57P01")

                    # Self-termination with timeout > 0 returns FATAL 57P01 without deadlock
                    diag = expect_error(
                        carol, "SELECT pg_terminate_backend(pg_backend_pid(), 5000)",
                        "57P01", "terminating connection due to administrator command",
                    )
                    assert diag.severity == "FATAL" and carol.closed

                # 11. Batch termination over pg_stat_activity & simultaneous mutual-termination duel
                with ExitStack() as batch_stack:
                    batch_targets = [batch_stack.enter_context(closing(role_connect(port, "root", password))) for _ in range(3)]
                    pids = sorted(c.info.backend_pid for c in batch_targets)
                    rows = iso.execute(
                        "SELECT pid, pg_terminate_backend(pid, 5000) FROM pg_stat_activity "
                        "WHERE pid = ANY(%s) ORDER BY pid",
                        (pids,),
                    ).fetchall()
                    assert rows == [(p, True) for p in pids], rows
                    for c in batch_targets:
                        expect_idle_timeout(c, code=b"57P01")

                with ThreadPoolExecutor(max_workers=2) as pool, ExitStack() as duel_stack:
                    pair = [duel_stack.enter_context(closing(role_connect(port, "root", password))) for _ in range(2)]
                    barrier = Barrier(2)

                    def duel(idx):
                        barrier.wait(timeout=5)
                        try:
                            return pair[idx].execute(
                                "SELECT pg_terminate_backend(%s, 5000)", (pair[1 - idx].info.backend_pid,)
                            ).fetchone()[0]
                        except psycopg.OperationalError:
                            return None

                    t0 = time.monotonic()
                    list(pool.map(duel, range(2)))
                    assert time.monotonic() - t0 < 5.0
                    assert any(c.closed for c in pair)

                # Unrelated connections stayed healthy throughout
                assert iso_survivor.execute("SELECT 42").fetchone() == (42,)
                assert root_survivor.execute("SELECT 99").fetchone() == (99,)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="seekdb-native-") as directory:
        binary = options.binary.resolve(strict=True)
        run_local_login(binary, Path(directory))
        run_password_login(binary, Path(directory))
        run_role_login(binary, Path(directory))
        run_streamed_lobs(binary, Path(directory))
        run_extended_protocol(binary, Path(directory))
        run_error_fields(binary, Path(directory))
        run_database_login(binary, Path(directory))
        run_catalog(binary, Path(directory))
        run_catalog_format(binary, Path(directory))
        run_prepared_rewrite(binary, Path(directory))
        run_catalog_contention(binary, Path(directory))
        run_row_lock_waits(binary, Path(directory))
        run_prepared_path(binary, Path(directory))
        run_prepared_statements(binary, Path(directory))
        run_char_defaults(binary, Path(directory))
        run_text_restart(binary, Path(directory))
        run_utf8_collations(binary, Path(directory))
        run_c_ordering(binary, Path(directory))
        run_concurrent_clients(binary, Path(directory))
        run_terminate_backend(binary, Path(directory))
    print("Native PostgreSQL login, streamed LOBs, catalog identity, "
          "row lock waits, prepared statements and concurrent writes passed")


if __name__ == "__main__":
    main()
