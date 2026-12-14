"""Exercise the release server over the PostgreSQL protocol and across SIGKILL."""

import argparse
from concurrent.futures import ThreadPoolExecutor, TimeoutError
from contextlib import ExitStack, closing, contextmanager
from datetime import datetime
from decimal import Decimal
from ipaddress import ip_address
from pathlib import Path
import os
import re
import secrets
import signal
import socket
import subprocess
import tempfile
import time
from zoneinfo import ZoneInfo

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
def server(binary, directory, password, log, stop=signal.SIGKILL, options=(), tz=None, base_dir=None):
    directory.mkdir(parents=True, exist_ok=True)
    ipv6 = "--ipv6" in options
    with socket.socket(socket.AF_INET6 if ipv6 else socket.AF_INET) as listener:
        if ipv6:
            listener.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        listener.bind(("::" if ipv6 else "0.0.0.0", 0))
        port = listener.getsockname()[1]
    environment = os.environ.copy()
    if tz is not None:
        environment["TZ"] = tz
    if password is None:
        environment.pop("SEEKDB_ROOT_PASSWORD", None)
    else:
        environment["SEEKDB_ROOT_PASSWORD"] = password
    root = directory
    if base_dir is not None:
        root = directory / base_dir
        options = ("--base-dir", str(base_dir), *options)
    with log.open("w") as stderr:
        process = subprocess.Popen(
            [binary, f"--port={port}", *options], cwd=directory, stderr=stderr,
            env=environment,
        )
        try:
            address = "[::]" if ipv6 else "0.0.0.0"
            wait_for_log(process, log, re.escape(f"listening on {address}:{port}\n"))
            assert int((root / "run/instance.lock").read_text()) == process.pid
            yield port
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


def connect(port, password, database=None, *, host="127.0.0.1"):
    return psycopg.connect(host=host, port=port, user="root", password=password,
                           dbname=database or "test", sslmode="disable",
                           autocommit=True, connect_timeout=3, prepare_threshold=None)


def run_cli(binary, work):
    directory = work / "cli"
    directory.mkdir()

    def invoke(*args):
        result = subprocess.run([binary, *args], cwd=directory, capture_output=True,
                                text=True, timeout=10)
        assert result.returncode == 0 and not result.stdout, result
        return result.stderr

    version_file = Path(__file__).resolve().parents[2] / "VERSION"
    expected = os.environ.get("PACKAGE_VERSION") or version_file.read_text().strip()
    version = invoke("--version")
    assert version == invoke("-V") == invoke("--data-dir", "unused", "-V")
    assert version == invoke("--base-dir=unused", "-V")
    assert re.fullmatch(
        rf"Starting seekdb \(OceanBase seekdb ({re.escape(expected)})\) "
        r"source revision (1-(?:[a-f0-9]{40}|unknown))\.\n"
        + re.escape(binary.name) + r" \(OceanBase seekdb \1\)\n\n"
        r"REVISION: \2\nBUILD_BRANCH: [^\n]+\nBUILD_TIME: [^\n]+\n"
        r"BUILD_FLAGS: (?:Debug|Release|RelWithDebInfo|unknown)\nBUILD_INFO: [^\n]+\n\n"
        r"Copyright \(c\) 2011-present OceanBase Inc\.\n\n", version
    ), version
    help_text = invoke("--help")
    assert help_text == invoke("-h") == invoke("-Vh") == invoke("--version", "--help")
    for text in (f"Usage: {binary.name} [OPTIONS]", "--version, -V", "--help, -h",
                 "--port", "--ipv6", "--base-dir", "--data-dir"):
        assert text in help_text, help_text
    assert "--pg-port" not in help_text and "--listen-address" not in help_text
    assert invoke("--base-dir", "unused", "--help") == help_text
    for args in (("--version=1",), ("--version", "--bad-option"), ("-x",),
                 ("--listen-address=127.0.0.1", "--help"), ("--use-ipv6", "--help"),
                 ("--pg-port=5433", "--help"), ("--base-dir=",), ("--base-dir",),
                 ("--base-dir", "--help"), ("--base-dir=a", "--base-dir=b")):
        result = subprocess.run([binary, *args], cwd=directory, capture_output=True,
                                text=True, timeout=10)
        assert result.returncode and "usage:" in result.stderr, result
    assert not list(directory.iterdir())
    invalid_root = directory / "regular-file"
    invalid_root.touch()
    rejected = subprocess.run([binary, "--base-dir", str(invalid_root)], cwd=directory,
                              capture_output=True, text=True, timeout=10)
    assert rejected.returncode and "--base-dir" in rejected.stderr, rejected

    # Neither command should need an instance lock or even a readable configuration.
    (directory / "etc").mkdir()
    (directory / "etc/seekdb.conf").write_text("invalid configuration")
    assert invoke("-V") == version
    assert invoke("-h") == help_text
    assert not (directory / "run").exists()


def run_log_time(binary, work):
    for tz in ("Asia/Shanghai", "UTC"):
        zone = ZoneInfo(tz)
        directory = work / "log-time" / tz
        start = datetime.now(zone)
        with server(binary, directory, None, work / "log-time.stderr", stop=signal.SIGTERM, tz=tz):
            ready = datetime.now(zone)
        first = (directory / "log/seekdb.log").read_text().splitlines()[0]
        match = re.match(r"(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{6}) +INFO ", first)
        assert match, first
        timestamp = datetime.fromisoformat(match[1]).replace(tzinfo=zone)
        assert start <= timestamp <= ready, (tz, start, first, ready)


def run_instance_lock(binary, work):
    directory = work / "instance-lock"
    log = work / "instance-lock.log"
    lock = directory / "run/instance.lock"
    with server(binary, directory, None, log):
        pid = lock.read_text()
        assert list(directory.rglob("*.lock")) == [lock]
        rejected = subprocess.run([binary], cwd=directory, capture_output=True, text=True, timeout=10)
        assert rejected.returncode and "run/instance.lock" in rejected.stderr, rejected
        assert lock.read_text() == pid
    # SIGKILL leaves a stale PID. The kernel releases ownership on exit.
    with server(binary, directory, None, log, stop=signal.SIGTERM):
        assert lock.read_text() != pid
    assert lock.read_bytes() == b""


def run_base_directory(binary, work):
    launcher = work / "launcher"
    root = launcher / "nested/instance files"
    log = work / "base-dir.log"
    with server(binary, launcher, None, log, base_dir=root.relative_to(launcher),
                options=("--data-dir=records",)) as port:
        with closing(connect(port, "")) as client:
            client.execute("CREATE TABLE saved (id INT PRIMARY KEY)")
            client.execute("INSERT INTO saved VALUES (42)")
        assert (root / "etc/seekdb.conf").is_file()
        assert (root / "log/seekdb.log").is_file()
        assert (root / "records/2/sstables").is_file()
        assert list(launcher.iterdir()) == [launcher / "nested"]
        rejected = subprocess.run([binary, f"--base-dir={root}"], cwd=work, capture_output=True,
                                  text=True, timeout=10)
        assert rejected.returncode and "run/instance.lock" in rejected.stderr, rejected
    with server(binary, work, None, log, base_dir=root, stop=signal.SIGTERM) as port:
        with closing(connect(port, "")) as client:
            assert client.execute("SELECT * FROM saved").fetchone() == (42,)
    assert (root / "run/instance.lock").read_bytes() == b""
    assert not (work / "run").exists()


def run_data_directory(binary, work):
    invalid = work / "invalid"
    invalid.mkdir()
    (invalid / "regular-file").touch()
    for value in ("", "  ", "regular-file"):
        rejected = subprocess.run([binary, "--data-dir", value], cwd=invalid,
                                  capture_output=True, text=True, timeout=10)
        assert rejected.returncode and "data_dir" in rejected.stderr, rejected
    assert not (invalid / "etc/seekdb.conf").read_bytes()

    query = ("SELECT current_value, file_value, source, pending_restart "
             "FROM information_schema.instance_settings WHERE name='data_dir'")
    for source, value in [("DEFAULT", "store"), ("FILE", "db files"),
                          ("COMMAND_LINE", str(work.resolve() / "external #data"))]:
        directory = work / source
        log = work / f"{source}.log"
        options = []
        if source == "FILE":
            (directory / "etc").mkdir(parents=True)
            (directory / "etc/seekdb.conf").write_text(f'data_dir = "{value}"\n')
        elif source == "COMMAND_LINE":
            options = ["--data-dir", value]
        data = directory / value
        saved = None if source == "DEFAULT" else value
        with server(binary, directory, None, log, options=options) as port:
            with closing(connect(port, "")) as client:
                assert client.execute(query).fetchone() == (value, saved, source, 0)
                client.execute("CREATE TABLE restart_test (id BIGINT PRIMARY KEY)")
                client.execute("INSERT INTO restart_test VALUES (42)")
                for store in ("1", "2"):
                    assert (data / store / "sstables").is_file()
                    assert (data / store / "wal/manifest").is_file()
                assert (data / "1/meta/manifest").is_file()
                assert not (data / "2/meta").exists()
                assert not list(data.rglob("*.lock"))
                if source != "DEFAULT":
                    assert not (directory / "store").exists()
                other = directory / "another-server"
                other.mkdir()
                rejected = subprocess.run([binary, "--data-dir", str(data.resolve())], cwd=other,
                                          capture_output=True, text=True, timeout=10)
                assert rejected.returncode and "data_dir" in rejected.stderr, rejected
                assert client.execute("SELECT * FROM restart_test").fetchone() == (42,)
        rejected = subprocess.run([binary, "--data-dir=wrong"], cwd=directory,
                                  capture_output=True, text=True, timeout=10)
        assert rejected.returncode and "data_dir" in rejected.stderr, rejected
        assert not (directory / "wrong").exists()
        with server(binary, directory, None, log, stop=signal.SIGTERM) as port:
            with closing(connect(port, "")) as client:
                assert client.execute("SELECT * FROM restart_test").fetchone() == (42,)
                assert client.execute(query).fetchone() == (value, saved, "FILE" if saved else source, 0)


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


def run_ipv6(binary, work):
    with server(binary, work / "ipv6", None, work / "ipv6.log",
                stop=signal.SIGTERM, options=("--ipv6",)) as port:
        with closing(connect(port, "", host="::1")) as client:
            assert client.execute("SELECT 1").fetchone() == (1,)
        # An IPv6-only listener leaves the same IPv4 port available.
        with socket.socket() as ipv4:
            ipv4.bind(("127.0.0.1", port))


def run_non_loopback_login(binary, work):
    try:
        addresses = socket.gethostbyname_ex(socket.gethostname())[2]
    except socket.gaierror:
        addresses = []
    for host in addresses:
        if ip_address(host).is_loopback or ip_address(host).is_unspecified:
            continue
        try:
            with socket.socket() as probe:
                probe.bind((host, 0))
        except OSError:
            continue
        break
    else:
        print("Skipping non-loopback login because the hostname has no local non-loopback IPv4 address")
        return

    directory = work / "non-loopback"
    log = work / "non-loopback.log"
    for password in (None, "", secrets.token_hex(16)):
        with server(binary, directory, password, log, stop=signal.SIGTERM) as port:
            try:
                connect(port, "" if not password else "wrong", host=host).close()
            except psycopg.OperationalError as error:
                if password:
                    assert "authentication failed" in str(error), error
            else:
                raise AssertionError("unauthenticated non-loopback login succeeded")
            with closing(connect(port, password or "", host=host if password else "127.0.0.1")) as client:
                assert client.execute("SELECT 1").fetchone() == (1,)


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
        run_cli(binary, Path(directory))
        run_log_time(binary, Path(directory))
        run_instance_lock(binary, Path(directory))
        run_base_directory(binary, Path(directory))
        run_data_directory(binary, Path(directory))
        run_local_login(binary, Path(directory))
        run_ipv6(binary, Path(directory))
        run_non_loopback_login(binary, Path(directory))
        run_password_login(binary, Path(directory))
        run_streamed_lobs(binary, Path(directory))
        run_error_fields(binary, Path(directory))
        run_database_login(binary, Path(directory))
        run_catalog(binary, Path(directory))
        run_delete_tag(binary, Path(directory))
        run_row_lock_waits(binary, Path(directory))
        run_prepared_statements(binary, Path(directory))
        run_char_defaults(binary, Path(directory))
        run_unique_index_race(binary, Path(directory))
        run_concurrent_clients(binary, Path(directory))
    print("Native PostgreSQL login, streamed LOBs, catalog identity, command tags, "
          "row lock waits, prepared statements, unique index contention and concurrent writes passed")


if __name__ == "__main__":
    main()
