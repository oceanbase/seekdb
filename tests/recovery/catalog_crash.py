"""Compare recovered SQL state after startup and DDL interruptions.

Use --timed-only with a normal binary. For deterministic crash points build
with cargo build --release --locked --bin seekdb --features server/catalog-test.
"""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import os
from pathlib import Path
import random
import re
import subprocess
import sys
import time
from tempfile import TemporaryDirectory

import psycopg
from native_server import connect, server, server_command, wait_for_log


def timed_startup(binary, root):
    # Cover file initialization before the first catalog transaction and
    # the gaps inside storage operations between deterministic fault points.
    delays = (0, 1, 2, 4, 7, 10, 14, 20, 25, 31, 40, 55, 75, 95, 125, 160)
    with server(binary, root / "reference", "", root / "reference.log") as port, closing(connect(port, "")) as db:
        initial = snapshot(db)
    for attempt in range(5):
        samples = (*delays, *(random.randrange(170) for _ in range(4)))
        for delay in samples:
            with TemporaryDirectory(dir=root) as tmp:
                directory = Path(tmp)
                log = directory / "server.log"
                with log.open("w") as stderr:
                    proc = subprocess.Popen(server_command(binary, directory), cwd=directory, stderr=stderr,
                                            env=dict(os.environ, SEEKDB_ROOT_PASSWORD=""))
                    try:
                        deadline = time.monotonic() + 10
                        while not (directory / "store" / "2" / "catalog.format").exists():
                            if proc.poll() is not None or time.monotonic() >= deadline:
                                raise AssertionError((attempt, delay, log.read_text()))
                            time.sleep(0.0005)
                        time.sleep(delay / 1000)
                        assert proc.poll() is None, (attempt, delay, log.read_text())
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                        proc.wait(timeout=10)
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    assert db.execute("SELECT oid FROM pg_class WHERE relname='pg_class'").fetchall() == [(1259,)]
                    assert snapshot(db) == initial, (attempt, delay)
                    db.execute("CREATE TABLE post_restart(id BIGINT PRIMARY KEY)")
                    db.execute("INSERT INTO post_restart VALUES(1)")
                    assert db.execute("SELECT * FROM post_restart").fetchall() == [(1,)]
        print(f"timed startup round {attempt + 1} passed {len(samples)} interruptions", flush=True)


def crash(binary, directory, log, target, sql=None):
    env = dict(os.environ, SEEKDB_TEST_CRASH=target, SEEKDB_ROOT_PASSWORD="")
    with log.open("w") as stderr:
        proc = subprocess.Popen(server_command(binary, directory), cwd=directory, env=env, stderr=stderr)
        try:
            if sql:
                port = wait_for_log(proc, log, r"listening on 0\.0\.0\.0:(\d+)")[1]
                with closing(connect(int(port), "")) as client:
                    try:
                        client.execute(sql)
                    except psycopg.OperationalError:
                        pass
                    else:
                        raise AssertionError(f"missed {target} in {sql}")
            status = proc.wait(timeout=12)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    match = re.search(r"catalog crash point (\w+) at step (\d+) total (\d+)", log.read_text())
    assert status == 86 and match, (target, status, log.read_text())
    return match[1], int(match[3])


def snapshot(client):
    result = {}
    for table in ("pg_database", "pg_shdepend", "pg_namespace", "pg_class", "pg_type",
                  "pg_attribute", "pg_index", "pg_constraint", "pg_depend", "pg_attrdef",
                  "pg_rewrite", "pg_authid", "pg_auth_members", "pg_proc", "pg_aggregate", "pg_operator", "pg_cast"):
        result[table] = sorted(client.execute(f"SELECT * FROM pg_catalog.{table}").fetchall(),
                               key=repr)
    if client.execute("SELECT oid FROM pg_class WHERE relname='events'").fetchone():
        result["events"] = client.execute("SELECT * FROM events ORDER BY 1").fetchall()
    if client.execute("SELECT oid FROM pg_class WHERE relname='archived'").fetchone():
        result["archived"] = client.execute("SELECT * FROM archived ORDER BY 1").fetchall()
    return result


def probe_writes(db):
    db.execute("CREATE TABLE probe(k INT PRIMARY KEY)")
    db.execute("INSERT INTO probe VALUES(7)")
    assert db.execute("SELECT k FROM probe WHERE k=7").fetchall() == [(7,)]
    db.execute("DROP TABLE probe")


def check_database(binary, root):
    for op, targets in [
        ("CREATE", ["record:1", "roots:1", "layout:1", "record:100", "durable:1", "published:1"]),
        ("DROP", ["retire:1", "layout:1", "record:1", "durable:1", "published:1"]),
    ]:
        sql = f"{op} DATABASE extra"

        def setup(directory, log):
            with server(binary, directory, "", log) as port, closing(connect(port, "")) as admin:
                if op == "DROP":
                    admin.execute("CREATE DATABASE extra")
                    with closing(connect(port, "", "extra")) as db:
                        db.execute("CREATE TABLE marks(id BIGINT PRIMARY KEY)")
                        db.execute("INSERT INTO marks VALUES (17)")

        def state(port, admin, exists):
            catalogs = snapshot(admin)
            assert bool(admin.execute("SELECT oid FROM pg_database WHERE datname='extra'").fetchall()) == exists
            if not exists:
                try:
                    connect(port, "", "extra").close()
                except psycopg.Error as error:
                    assert "does not exist" in str(error), error
                else:
                    raise AssertionError("unexpected login to extra")
                return catalogs, None
            with closing(connect(port, "", "extra")) as db:
                assert db.execute("SELECT oid FROM pg_class WHERE relname='pg_class'").fetchall() == [(1259,)]
                if op == "DROP":
                    assert db.execute("SELECT id FROM marks").fetchall() == [(17,)]
                return catalogs, snapshot(db)

        with TemporaryDirectory(dir=root) as tmp:
            directory, log = Path(tmp) / "db", Path(tmp) / "server.log"
            setup(directory, log)
            with server(binary, directory, "", log) as port, closing(connect(port, "")) as admin:
                before = state(port, admin, op == "DROP")
                admin.execute(sql)
                after = state(port, admin, op == "CREATE")
            with server(binary, directory, "", log) as port, closing(connect(port, "")) as admin:
                assert state(port, admin, op == "CREATE") == after

        def interrupt(target):
            with TemporaryDirectory(dir=root) as tmp:
                directory, log = Path(tmp) / "db", Path(tmp) / "server.log"
                setup(directory, log)
                point, ordinal = crash(binary, directory, log, target, sql)
                committed = point in ("durable", "published")
                exists = committed == (op == "CREATE")
                expected = after if committed else before
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as admin:
                    for _ in range(2):
                        assert state(port, admin, exists) == expected, (op, target, point)
                    if not exists:
                        admin.execute("CREATE DATABASE extra")
                    with closing(connect(port, "", "extra")) as db:
                        probe_writes(db)
                    admin.execute("DROP DATABASE extra")
                    assert not admin.execute("SELECT oid FROM pg_database WHERE datname='extra'").fetchall()
                return ordinal

        covered = {interrupt(target) for target in targets}
        assert len(covered) == len(targets)
        if "--all-ddl" in sys.argv:
            missing = sorted(set(range(1, max(covered) + 1)) - covered)
            with ThreadPoolExecutor(max_workers=5) as pool:
                for step, actual in zip(missing, pool.map(interrupt, (f"*:{n}" for n in missing))):
                    assert actual == step, (op, step, actual)
                    covered.add(actual)
                    if len(covered) % 100 == 0:
                        print(op, "DATABASE passed", len(covered), "crashes so far", flush=True)
        print(op, "DATABASE passed", len(covered), "crashes", flush=True)


def check_actions(binary, root):
    base = ("CREATE TABLE events(id INT PRIMARY KEY, v INT DEFAULT 42)",
            "INSERT INTO events VALUES (1,33),(2,44)")
    drop_key = "ALTER TABLE events DROP CONSTRAINT events_pkey"
    add_unique = "ALTER TABLE events ADD CONSTRAINT uv UNIQUE(v)"
    view = ("CREATE VIEW readings AS SELECT id, v+1 AS amount, current_schema() AS visible_schema, "
            "pg_typeof(v) AS value_type FROM events WHERE v>0")
    view_cases = [
        (base, view),
        ((*base, view), "DROP VIEW readings"),
        ((*base, view), "ALTER TABLE events DROP COLUMN v CASCADE"),
        ((*base, view), "DROP TABLE events CASCADE"),
    ]
    cases = view_cases + [
        ((), "CREATE SCHEMA app"),
        (("CREATE SCHEMA app",), "ALTER SCHEMA app RENAME TO next_app"),
        (("CREATE SCHEMA app",), "DROP SCHEMA app RESTRICT"),
        (("CREATE SCHEMA app", "CREATE TABLE app.t(k INT PRIMARY KEY, v INT DEFAULT 1)"),
         "DROP SCHEMA app CASCADE"),
        (("CREATE SCHEMA left_ns", "CREATE SCHEMA right_ns",
          "CREATE TABLE left_ns.t(k INT PRIMARY KEY, v INT DEFAULT 2 UNIQUE)",
          "CREATE TABLE right_ns.t(k INT PRIMARY KEY, v INT NOT NULL)",
          "CREATE INDEX by_v ON right_ns.t(v)"),
         "DROP SCHEMA left_ns, right_ns CASCADE"),
        ((), "CREATE TABLE blank()"),
        (("CREATE TABLE blank()",), "ALTER TABLE blank ADD COLUMN k INT"),
        ((), base[0]),
        ((), "CREATE TABLE events(id INT, v INT UNIQUE)"),
        (base, "ALTER TABLE events RENAME TO archived"),
        (base, "ALTER TABLE events ADD COLUMN tag INT DEFAULT 8"),
        (base, "ALTER TABLE events RENAME COLUMN v TO payload"),
        (base, "ALTER TABLE events ALTER COLUMN v SET DEFAULT 9"),
        (base, "ALTER TABLE events ALTER COLUMN v DROP DEFAULT"),
        (base, "ALTER TABLE events ALTER COLUMN v SET NOT NULL"),
        (base, "ALTER TABLE events ADD COLUMN n INT DEFAULT 7 CONSTRAINT req NOT NULL"),
        (base + ("ALTER TABLE events ADD COLUMN n INT DEFAULT 7 CONSTRAINT req NOT NULL",),
         "ALTER TABLE events DROP CONSTRAINT req"),
        (base, "ALTER TABLE events ALTER COLUMN v SET DEFAULT NULL"),
        (base + ("ALTER TABLE events ALTER COLUMN v SET NOT NULL",),
         "ALTER TABLE events ALTER COLUMN v DROP NOT NULL"),
        (base, "ALTER TABLE events ALTER COLUMN v TYPE BIGINT"),
        (base, "ALTER TABLE events ALTER COLUMN v TYPE SMALLINT"),
        (base + (add_unique,), "ALTER TABLE events DROP COLUMN v"),
        (base, "CREATE INDEX lookup_v ON events(v)"),
        (base, "CREATE UNIQUE INDEX lookup_v ON events(v)"),
        (base + ("CREATE INDEX lookup_v ON events(v)",), "DROP INDEX lookup_v"),
        (base + ("CREATE INDEX lookup_v ON events(v)", "CREATE INDEX lookup_id ON events(id)",
                 "CREATE TABLE aux(k INT)", "CREATE INDEX lookup_aux ON aux(k)"),
         "DROP INDEX lookup_v, lookup_aux, lookup_id CASCADE"),
        (base, add_unique),
        (base + (add_unique,), "ALTER TABLE events DROP CONSTRAINT uv"),
        (base + (add_unique, "CREATE INDEX lookup_id ON events(id)"),
         "ALTER TABLE events DROP COLUMN id"),
        ((base[0],), "ALTER TABLE events ADD COLUMN value INT NOT NULL"),
        (base, drop_key),
        (base + (drop_key,), "ALTER TABLE events ADD PRIMARY KEY(v)"),
        (base, drop_key + ", ADD PRIMARY KEY(v)"),
        (base, "TRUNCATE TABLE events"),
        (base, "DROP TABLE events"),
        (base + ("CREATE TABLE aux(k INT)",), "DROP TABLE events, aux"),
    ]

    def exercise(case):
        setup, sql = case
        points = Counter()
        # pgtest ddl.rollback_* covers savepoints and transaction rollback.
        # Here the clean commit is the oracle for each injected crash.
        phases = ["reference", "published"]
        for phase in phases:
            with TemporaryDirectory(dir=root) as tmp:
                log = Path(tmp) / "server.log"
                directory = Path(tmp) / "db"
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    for statement in setup:
                        db.execute(statement)
                    before = snapshot(db)
                if phase == "reference":
                    with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                        db.execute(sql)
                        committed = snapshot(db)
                        assert committed != before, sql
                else:
                    target = f"*:{phase}" if isinstance(phase, int) else phase + ":1"
                    point, ordinal = crash(binary, directory, log, target, sql)
                    points[point] += 1
                    if phase == "published":
                        # Replay every prior writer and storage boundary on a fresh
                        # setup. Reusing an aborted database can advance its IDs.
                        if "--all-ddl" in sys.argv:
                            phases.extend(range(1, ordinal))
                        else:
                            phases.extend(["record", "durable"])
                    elif isinstance(phase, int):
                        assert phase == ordinal
                    else:
                        assert phase == point
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    expected = committed if phase == "reference" or point in ("durable", "published") else before
                    actual = snapshot(db)
                    assert actual == expected, (sql, phase, [k for k in actual if actual[k] != expected.get(k)])
                    assert snapshot(db) == expected
                    if "TO payload" not in sql and "events" in expected and expected["events"] == [(1,33),(2,44)]:
                        assert db.execute("SELECT id FROM events WHERE v=44").fetchall() == [(2,)]
                    probe_writes(db)
        assert points["record"] and points["durable"] == points["published"] == 1, (sql, points)
        if "--all-ddl" in sys.argv and sql == drop_key + ", ADD PRIMARY KEY(v)":
            assert points["rewrite"] == 2, (sql, points)
        return sql, dict(points)

    with ThreadPoolExecutor(max_workers=3) as pool:
        selected = view_cases if "--views-only" in sys.argv else cases
        for sql, counts in pool.map(exercise, selected):
            print("DDL recovery passed", sql, counts, flush=True)


def check(binary, root):
    log = root / "server.log"
    with server(binary, root / "reference", "", log) as port, closing(connect(port, "")) as db:
        initial = snapshot(db)
    for point in ("roots:1", "record:1", "shared:1", "local:1", "marker:1", "durable:1", "published:1"):
        directory = root / point.replace(":", "-")
        _, total = crash(binary, directory, log, point)
        with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
            assert initial == snapshot(db), point
            probe_writes(db)
        print("bootstrap", point, "passed", flush=True)

    if "--all-bootstrap" in sys.argv:
        # The last named point was publication. Its ordinal is the exact
        # length of a fresh bootstrap, including every primary and index write.
        def interrupt(step):
            with TemporaryDirectory(dir=root) as tmp:
                path = Path(tmp)
                run_log = path / "server.log"
                crash(binary, path, run_log, f"*:{step}")
                with server(binary, path, "", run_log) as port, closing(connect(port, "")) as db:
                    for cache_pass in ("cold", "warm"):
                        assert snapshot(db) == initial, (step, cache_pass)
                    probe_writes(db)

        with ThreadPoolExecutor(max_workers=4) as pool:
            for index, _ in enumerate(pool.map(interrupt, range(1, total + 1)), 1):
                if index % 100 == 0 or index == total:
                    print(f"bootstrap {index}/{total} passed", flush=True)

    check_database(binary, root)
    check_actions(binary, root)
    directory = root / "ddl"
    statements = [
        "CREATE TABLE events(id BIGINT PRIMARY KEY, v INT DEFAULT 42)",
        "CREATE UNIQUE INDEX by_value ON events(v)",
        "ALTER TABLE events ALTER COLUMN v TYPE BIGINT",
        "TRUNCATE TABLE events",
        "DROP TABLE events",
    ]
    for sql in statements:
        with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
            if sql.startswith("CREATE UNIQUE"):
                db.execute("INSERT INTO events VALUES (1, 33), (2, 44)")
            before = snapshot(db)
        for step in range(1, 256):
            point, _ = crash(binary, directory, log, f"*:{step}", sql)
            with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                after = snapshot(db)
                if point in ("durable", "published"):
                    assert after != before, (sql, point)
                    if sql.startswith("CREATE TABLE"):
                        assert after["events"] == []
                        assert db.execute("SELECT oid FROM pg_class WHERE relname='events_pkey'").fetchone()
                    elif sql.startswith("CREATE UNIQUE"):
                        assert db.execute("SELECT id FROM events WHERE v=44").fetchall() == [(2,)]
                        assert db.execute("SELECT oid FROM pg_class WHERE relname='by_value'").fetchone()
                    elif sql.startswith("ALTER"):
                        assert db.execute("SELECT v FROM events").description[0].type_code == 20
                        assert db.execute("SELECT id FROM events WHERE v=44").fetchall() == [(2,)]
                        assert before["events"] == after["events"]
                    elif sql.startswith("TRUNCATE"):
                        assert after["events"] == []
                    else:
                        assert after == initial
                    break
                assert before == after, (sql, step, point, [k for k in before if before[k] != after.get(k)])
        else:
            raise AssertionError(f"no commit for {sql}")
        print(sql, "passed", step, "crashes through", point, flush=True)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        if "--views-only" in sys.argv:
            run = check_actions
        else:
            run = timed_startup if "--timed-only" in sys.argv else check
        run(Path(sys.argv[1]).resolve(), Path(tmp))
