"""Compare recovered SQL state after startup and DDL interruptions.

Use --pg-trgm-upgrade-from BASE_BINARY to upgrade a native-gin-1 directory.
Use --timed-only with a normal binary. For deterministic crash points build
with cargo build --release --locked --bin seekdb --features server/catalog-test.
Use --primary-keys-only --all-ddl to interrupt every step of changing a key.
Use --databases-only to exercise WAL replay, bootstrap and database lifecycle.
Use --sequence-decisions-only for serial, identity and sequence DDL commit points.
"""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import os
from pathlib import Path
import random
import re
import shutil
import signal
import subprocess
import sys
import time
from tempfile import TemporaryDirectory

import psycopg
from native_server import connect, server, server_command, wait_for_log


def check_trigram_upgrade(base, binary, root):
    directory, log = root / "trigram", root / "trigram.log"
    version = "SELECT oid, extversion FROM pg_extension WHERE extname='pg_trgm'"
    update = "ALTER EXTENSION pg_trgm UPDATE"

    # A database without pg_trgm must also open without a new pg_proc seed.
    plain = root / "without-trigram"
    with server(base, plain, "", log, stop=signal.SIGTERM) as port, closing(connect(port, "")) as db:
        db.execute("CREATE TABLE sentinel AS SELECT 42 AS id")
    with server(binary, plain, "", log) as port, closing(connect(port, "")) as db:
        assert db.execute("SELECT id FROM sentinel").fetchall() == [(42,)]
        assert db.execute(version).fetchone() is None
        assert db.execute("SELECT oid FROM pg_proc WHERE proname='pg_trgm_similarity'").fetchone() is None
        db.execute("CREATE EXTENSION pg_trgm")
        assert db.execute("SELECT similarity('ocean','Ocean')").fetchone() == (1,)

    original = [(1, "ocean cafe"), (2, "River"), (3, "blue ocean"), (4, None)]
    added = (5, "Ocean View")

    def check_index(db, *, inserted=False):
        db.execute("SET enable_seqscan=off")
        for op in ("LIKE", "ILIKE"):
            query = f"SELECT id FROM shops WHERE title {op} '%ocean%'"
            plan = db.execute("EXPLAIN (COSTS OFF) " + query).fetchall()
            assert any("Bitmap Index Scan on shops_gin" in line for line, in plan), plan
            expected = [(1,), (3,), (5,)] if inserted and op == "ILIKE" else [(1,), (3,)]
            assert db.execute(query + " ORDER BY id").fetchall() == expected
        assert db.execute("SELECT * FROM shops ORDER BY id").fetchall() == original + ([added] if inserted else [])
        return db.execute("SELECT oid, relfilenode FROM pg_class WHERE relname='shops_gin'").fetchone()

    with server(base, directory, "", log, stop=signal.SIGTERM) as port, closing(connect(port, "")) as db:
        db.execute("CREATE SCHEMA pkg")
        db.execute("CREATE EXTENSION pg_trgm WITH SCHEMA pkg")
        db.execute("CREATE TABLE shops(id int PRIMARY KEY, title text)")
        db.execute("INSERT INTO shops VALUES (1,'ocean cafe'),(2,'River'),(3,'blue ocean'),(4,NULL)")
        db.execute("CREATE INDEX shops_gin ON shops USING gin (title pkg.gin_trgm_ops)")
        oid, old = db.execute(version).fetchone()
        assert old == "native-gin-1"
        index = check_index(db)
        assert index is not None

    with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
        assert db.execute(version).fetchone() == (oid, old)
        assert check_index(db) == index
        db.execute("CREATE FUNCTION pkg.similarity(text,text) RETURNS real LANGUAGE SQL AS 'SELECT 42::real'")
        try:
            db.execute(update)
        except psycopg.errors.DuplicateFunction:
            pass
        else:
            raise AssertionError("update replaced an existing function")
        assert db.execute(version).fetchone() == (oid, old)
        assert db.execute("SELECT pkg.similarity('abc','abc')").fetchone() == (42,)
        db.execute("DROP FUNCTION pkg.similarity(text,text)")
        db.execute("BEGIN")
        db.execute(update)
        assert db.execute("SELECT pkg.similarity('ABC','abc')").fetchone() == (1,)
        db.execute("ROLLBACK")
        assert db.execute(version).fetchone() == (oid, old)
        assert db.execute("SELECT to_regprocedure('pkg.similarity(text,text)')").fetchone() == (None,)
        db.execute(update)
        db.execute(update)
        assert check_index(db) == index
        db.execute("INSERT INTO shops VALUES (%s, %s)", added)
        assert check_index(db, inserted=True) == index

    # The committed update and original GIN index must survive WAL replay together.
    with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
        assert db.execute(version).fetchone() == (oid, "native-gin-2")
        assert check_index(db, inserted=True) == index
        assert db.execute("SELECT pkg.similarity(title,'river') FROM shops WHERE id=2").fetchone() == (1,)
    print("pg_trgm upgrade and recovery passed", flush=True)


def check_sequence_redo(binary, root):
    # pgtest can restart an intact database, but cannot isolate the case
    # where the reservation reached WAL before its metadata page was installed.
    source = root / "sequence-source"
    recovered = root / "sequence-redo"
    log = root / "sequence.log"
    with server(binary, source, "", log) as port, closing(connect(port, "")) as db:
        db.execute("CREATE SEQUENCE asc_seq CACHE 4")
        db.execute("CREATE SEQUENCE desc_seq INCREMENT -3 MINVALUE -20 START -1")
    # Store 1 backs the KV metadata and has its own WAL. Preserve that
    # entire store at its original point, including its log.
    row_store = source / "store" / "2"
    shutil.copytree(source, recovered, ignore=lambda path, _: ["wal"] if Path(path) == row_store else [])
    with server(binary, source, "", log) as port, closing(connect(port, "")) as db:
        assert db.execute("SELECT nextval('asc_seq') FROM generate_series(1,5)").fetchall() == [
            (1,), (2,), (3,), (4,), (5,)
        ]
        assert db.execute("SELECT nextval('desc_seq')").fetchone() == (-1,)
        assert db.execute("SELECT * FROM asc_seq").fetchone() == (8, 28, True)
        assert db.execute("SELECT * FROM desc_seq").fetchone() == (-1, 6, True)
    shutil.copytree(row_store / "wal", recovered / "store" / "2" / "wal")
    with server(binary, recovered, "", log) as port, closing(connect(port, "")) as db:
        assert db.execute("SELECT * FROM asc_seq").fetchone() == (36, 0, True)
        assert db.execute("SELECT nextval('asc_seq')").fetchone() == (37,)
        assert db.execute("SELECT * FROM desc_seq").fetchone() == (-19, 0, True)
        try:
            db.execute("SELECT nextval('desc_seq')")
        except psycopg.Error as exc:
            assert exc.sqlstate == "2200H"
        else:
            raise AssertionError("recovery reused a reserved descending value")
    print("sequence WAL replay passed", flush=True)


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
                  "pg_rewrite", "pg_trigger", "pg_inherits", "pg_partitioned_table", "pg_sequence",
                  "pg_authid", "pg_auth_members", "pg_proc", "pg_aggregate", "pg_operator", "pg_cast",
                  "pg_opclass", "pg_opfamily", "pg_amop", "pg_amproc", "pg_description"):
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
        # DROP retires the metadata tablet and its layouts as one unit.
        # Interrupt both shared catalog removals before the WAL decision.
        ("DROP", ["retire:1", "record:1", "record:2", "durable:1", "published:1"]),
    ]:
        sql = f"{op} DATABASE extra"

        def setup(directory, log):
            with server(binary, directory, "", log) as port, closing(connect(port, "")) as admin:
                if op == "DROP":
                    admin.execute("CREATE DATABASE extra")
                    with closing(connect(port, "", "extra")) as db:
                        db.execute("CREATE TABLE marks(id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY)")
                        db.execute("INSERT INTO marks VALUES (17)")
                        db.execute("ALTER SEQUENCE marks_id_seq RESTART WITH 73")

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
                    assert db.execute("SELECT last_value, is_called FROM marks_id_seq").fetchone() == (73, False)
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
                        if op == "DROP" and exists:
                            assert db.execute("INSERT INTO marks DEFAULT VALUES RETURNING id").fetchone() == (73,)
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
    batch = ("ALTER TABLE events ALTER id TYPE BIGINT, ALTER v TYPE SMALLINT, "
             "ADD payload INT DEFAULT 8, ALTER payload SET DEFAULT 9, ALTER v SET NOT NULL, "
             "ADD CONSTRAINT bounded CHECK(payload < v)")
    defaults = ("ALTER TABLE events ADD payload text DEFAULT upper('old'), "
                "ALTER payload SET DEFAULT lower('NEW'), ALTER v SET DEFAULT (5+7)")
    # Keep the snapshots deterministic while exercising volatile assignments.
    volatile = ("ALTER TABLE events ADD a float8 DEFAULT (random()*0), "
                "ADD b int DEFAULT (3+4) NOT NULL")
    generated = ("ALTER TABLE events ADD offset_val int DEFAULT 3, "
                 "ADD score int GENERATED ALWAYS AS (v+offset_val) STORED UNIQUE")
    generated_key = "ALTER TABLE events ADD score int GENERATED ALWAYS AS (v+id) STORED PRIMARY KEY"
    retype = "ALTER TABLE events ALTER score TYPE bigint"
    virtual = "ALTER TABLE events ADD score int GENERATED ALWAYS AS (v+id) VIRTUAL"
    identity = "ALTER TABLE events ADD ticket int GENERATED ALWAYS AS IDENTITY (START 10 INCREMENT 5)"
    promote = "ALTER TABLE events ALTER id ADD GENERATED BY DEFAULT AS IDENTITY"
    demote = "ALTER TABLE events ALTER ticket DROP IDENTITY"
    restart = "ALTER TABLE events ALTER ticket RESTART WITH 100"
    switch = "ALTER TABLE counters SET UNLOGGED"
    switch_sequence = "ALTER SEQUENCE counters_n_seq SET UNLOGGED"
    switch_partition = "ALTER TABLE part_a SET UNLOGGED"
    counters = (*base, "CREATE TABLE counters(id serial, n int GENERATED ALWAYS AS IDENTITY)",
                "INSERT INTO counters DEFAULT VALUES")
    serial = "ALTER TABLE events ADD auto_ticket serial"
    sequenced = "ALTER TABLE events ADD ticket bigint DEFAULT nextval('issuer_id_seq')"
    regenerate = "ALTER TABLE events ALTER score SET EXPRESSION AS (v+id)"
    materialized = "ALTER TABLE events ALTER score DROP EXPRESSION"
    inline = "ALTER TABLE events ADD score int UNIQUE, ADD n int DEFAULT 2 CHECK (n>0)"
    indexed_cast = "ALTER TABLE events ALTER v TYPE text"
    using_batch = "ALTER TABLE events ALTER id TYPE BIGINT USING v+id, ALTER v TYPE SMALLINT USING v-id"
    backfill_batch = ("ALTER TABLE events ADD UNIQUE(id), ADD UNIQUE(v), "
                      "ALTER v SET NOT NULL, ADD CONSTRAINT bounded CHECK(v<100)")
    validate_batch = ("ALTER TABLE events VALIDATE CONSTRAINT positive, ALTER v SET NOT NULL, "
                      "ADD CONSTRAINT bounded CHECK(v<100)")
    view_fields = "current_schema() AS visible_schema, pg_typeof(v) AS value_type"
    view = f"CREATE VIEW readings AS SELECT id, v+1 AS amount, {view_fields} FROM events WHERE v>0"
    sequence_cases = [
        (base, serial),
        (counters, switch),
        (counters, switch_sequence),
        (base, "CREATE TABLE auto_ids(id serial PRIMARY KEY)"),
        (base, "CREATE SEQUENCE counter AS int START WITH 8 INCREMENT BY 2"),
        ((*base, "CREATE SEQUENCE counter", "ALTER TABLE events ALTER v SET DEFAULT nextval('counter')"),
         "DROP SEQUENCE counter CASCADE"),
    ]
    identity_cases = [
        ((*base, "CREATE TABLE issuer(id bigint GENERATED ALWAYS AS IDENTITY)"), sequenced),
        (base, identity),
        (base, promote),
        ((*base, identity), demote),
        ((*base, identity), restart),
    ]
    view_cases = [
        (base, view),
        *sequence_cases,
        ((*base, "CREATE TABLE parts(k int) PARTITION BY RANGE(k)",
          "CREATE TABLE part_a PARTITION OF parts FOR VALUES FROM(0) TO(10)",
          "INSERT INTO parts VALUES(1)"), switch_partition),
        ((*base, "CREATE TABLE source_obj(k int)"),
         "ALTER TABLE events ADD ref regclass DEFAULT 'source_obj'"),
        ((*base, "CREATE TABLE source_obj(k int)",
          "ALTER TABLE events ADD ref regclass DEFAULT 'source_obj'",
          "CREATE VIEW refview AS SELECT 'source_obj'::regclass AS target"),
         "DROP TABLE source_obj CASCADE"),
        ((*base, view), f"CREATE OR REPLACE VIEW readings AS SELECT id, v+2 AS amount, {view_fields} FROM events"),
        ((*base, view), "DROP VIEW readings"),
        ((*base, view), "ALTER TABLE events DROP COLUMN v CASCADE"),
        ((*base, view), "DROP TABLE events CASCADE"),
    ]
    parent = "CREATE TABLE events(id int, v int) PARTITION BY RANGE(id)"
    leaf = "CREATE TABLE early PARTITION OF events FOR VALUES FROM (0) TO (10)"
    recursive_batch = ("ALTER TABLE events ALTER v TYPE BIGINT, ADD payload INT DEFAULT 9, "
                       "ALTER v SET NOT NULL, ADD CONSTRAINT bounded CHECK(v > payload)")
    checks = "ALTER TABLE events ADD CONSTRAINT positive CHECK(v>0) NOT VALID"
    record = ("CREATE TYPE pair AS (k int, v text)", "CREATE TABLE events(id int, value pair)",
              "INSERT INTO events VALUES(1, '(42,a)')")
    expr_parent = ("CREATE TABLE parts(k int, v int NOT NULL DEFAULT 2, CONSTRAINT positive CHECK(v>0)) "
              "PARTITION BY LIST(abs(k))")
    expr_leaf = ("CREATE TABLE part_a PARTITION OF parts (v NOT NULL DEFAULT 9, "
            "CONSTRAINT positive CHECK(v>0)) FOR VALUES IN (1+1)")
    attach = "ALTER TABLE parts ATTACH PARTITION part_a FOR VALUES IN (1+1)"
    branch = "CREATE TABLE branch PARTITION OF parts FOR VALUES IN (2) PARTITION BY RANGE(v)"
    subtree = (expr_parent, branch, "CREATE TABLE tip PARTITION OF branch DEFAULT",
               "INSERT INTO parts(k) VALUES(-2)")
    detach_branch = "ALTER TABLE parts DETACH PARTITION branch"
    attach_branch = "ALTER TABLE parts ATTACH PARTITION branch FOR VALUES IN (2)"
    domain = "CREATE DOMAIN key_number AS int"
    drop_function = "DROP FUNCTION step_key(int) CASCADE"
    comparator = ("CREATE FUNCTION backwards(int4,int4) RETURNS int LANGUAGE SQL IMMUTABLE "
                  "AS 'SELECT CASE WHEN $1 = $2 THEN 0 WHEN $1 > $2 THEN -1 ELSE 1 END'")
    opclass = ("CREATE OPERATOR CLASS reverse_order FOR TYPE int4 USING btree AS "
               "OPERATOR 1 > (int4,int4), OPERATOR 2 >= (int4,int4), OPERATOR 3 = (int4,int4), "
               "OPERATOR 4 <= (int4,int4), OPERATOR 5 < (int4,int4), FUNCTION 1 backwards(int4,int4)")
    drop_opclass = "DROP OPERATOR CLASS reverse_order USING btree CASCADE"
    indexed = ("CREATE TABLE events(id int PRIMARY KEY, v int)",
               "CREATE UNIQUE INDEX by_value ON events(v)",
               "INSERT INTO events VALUES(1,22)")
    populated = (parent, "CREATE TABLE early PARTITION OF events DEFAULT",
                 "INSERT INTO events VALUES(1,22)")
    tree_index = "CREATE UNIQUE INDEX live_ids ON events(id) WHERE v>0"
    row_parent = "CREATE TABLE events(id int, v int) PARTITION BY LIST ((events))"
    row_child = "CREATE TABLE early PARTITION OF events FOR VALUES IN ('(1,22)')"
    trigger_function = ("CREATE FUNCTION mark() RETURNS trigger LANGUAGE plpgsql AS "
                        "'BEGIN EXECUTE ''CREATE TABLE archived(k int)''; RETURN NULL; END'")
    trigger = "CREATE TRIGGER stamp AFTER INSERT ON events EXECUTE FUNCTION mark()"
    triggered = (parent, "CREATE TABLE early PARTITION OF events DEFAULT", trigger_function, trigger)
    partition_cases = [
        ((parent, leaf, "CREATE TABLE remaining PARTITION OF events DEFAULT",
          "CREATE INDEX by_v ON early(v)", "INSERT INTO events VALUES(2,33),(12,44)"),
         recursive_batch),
        ((), trigger_function),
        ((parent, trigger_function), trigger),
        (triggered, "DROP TRIGGER stamp ON events"),
        (triggered, "DROP FUNCTION mark() CASCADE"),
        (triggered, "INSERT INTO events VALUES (1,22)"),
        ((), row_parent),
        ((row_parent,), row_child),
        ((row_parent, row_child, "INSERT INTO events VALUES (1,22)"), "ALTER TABLE events ADD COLUMN z int"),
        (populated, tree_index),
        ((*populated, tree_index), "DROP INDEX live_ids"),
        ((parent, "CREATE INDEX by_expr ON events((v=22))"),
         "CREATE TABLE early PARTITION OF events DEFAULT"),
        (indexed, "REINDEX INDEX events_pkey"),
        (indexed, "REINDEX INDEX by_value"),
        ((comparator,), opclass),
        ((comparator, opclass,
          "CREATE TABLE events(id int, v int) PARTITION BY RANGE(id reverse_order)",
          "CREATE TABLE early PARTITION OF events FOR VALUES FROM(9) TO(0)",
          "INSERT INTO events VALUES(1,22)"), drop_opclass),
        (("CREATE TABLE events(id int) PARTITION BY LIST(id)",), "COMMENT ON COLUMN events.id IS 'key'"),
        ((), domain),
        (("CREATE FUNCTION step_key(a int) RETURNS int LANGUAGE SQL AS 'SELECT a+1'",
          "CREATE TABLE events(id int, v int) PARTITION BY LIST(step_key(id))",
          "CREATE TABLE early PARTITION OF events FOR VALUES IN (2, 3)",
          "INSERT INTO events VALUES(1,22)"), drop_function),
        ((domain, "CREATE TABLE events(id key_number, v int) PARTITION BY LIST((id+1))",
          "CREATE TABLE early PARTITION OF events DEFAULT",
          "INSERT INTO events VALUES(1,22)"), "DROP DOMAIN key_number CASCADE"),
        ((expr_parent,), branch),
        (subtree, detach_branch),
        ((*subtree, detach_branch), attach_branch),
        ((), expr_parent),
        ((expr_parent,), expr_leaf),
        ((expr_parent, "CREATE TABLE part_a(v int NOT NULL, k int, CONSTRAINT positive CHECK(v>0))",
          "INSERT INTO part_a VALUES(1,-2)"), attach),
        ((expr_parent, expr_leaf, "INSERT INTO parts(k) VALUES(-2)"), "ALTER TABLE parts DETACH PARTITION part_a"),
    ]
    # A secondary lookup must use the same locator layout as the recovered
    # primary root, including when a rewrite is interrupted before publication.
    composite = drop_key + ", ADD PRIMARY KEY(v,id)"
    primary_cases = [
        (base, drop_key),
        (base + (drop_key,), "ALTER TABLE events ADD PRIMARY KEY(v)"),
        (base, drop_key + ", ADD PRIMARY KEY(v)"),
        (base + ("CREATE INDEX lookup_v ON events(v)",), composite),
    ]
    cases = view_cases + partition_cases + primary_cases + identity_cases + [
        (base, checks),
        ((*base, add_unique), indexed_cast),
        (base, using_batch),
        (base, defaults),
        (base, volatile),
        (base, inline),
        (base, generated),
        (base, virtual),
        (base + (drop_key,), generated_key),
        (base + (virtual,), retype),
        (base + (generated,), retype),
        ((*base, generated), regenerate),
        ((*base, generated), materialized),
        (base, "ALTER TABLE events ADD loc tid DEFAULT '(1,2)', "
               "ADD tx xid DEFAULT '4000000001', ADD cmd cid DEFAULT '17'"),
        (base, backfill_batch),
        ((*base, "ALTER TABLE events ADD CHECK(v>0)"), "ALTER TABLE events ALTER v TYPE BIGINT"),
        ((*base, checks), validate_batch),
        ((*base, checks), "ALTER TABLE events VALIDATE CONSTRAINT positive"),
        (base, "CREATE UNIQUE INDEX sum_idx ON events ((id+v))"),
        (("CREATE TABLE src(k int)", "INSERT INTO src VALUES (1),(2)"),
         "CREATE TABLE events AS SELECT k FROM src"),
        (record, "ALTER TYPE pair DROP ATTRIBUTE k"),
        ((parent,), leaf),
        ((parent, checks), leaf),
        ((parent, leaf, "INSERT INTO events VALUES(2,3)", checks),
         "ALTER TABLE events VALIDATE CONSTRAINT positive"),
        ((parent, leaf, checks), "ALTER TABLE events DROP CONSTRAINT positive"),
        ((parent, "CREATE TABLE swapped(v int, id int)", "INSERT INTO swapped VALUES(31,2)"),
         "ALTER TABLE events ATTACH PARTITION swapped FOR VALUES FROM(0) TO(10)"),
        ((parent, leaf, "INSERT INTO events VALUES(2,3)", "ALTER TABLE events ALTER v SET NOT NULL"),
         "ALTER TABLE events DETACH PARTITION early"),
        ((parent, leaf, "INSERT INTO events VALUES(2,3)", "ALTER TABLE events ALTER v SET NOT NULL"),
         "ALTER TABLE events DROP CONSTRAINT events_v_not_null"),
        ((parent, leaf, "INSERT INTO events VALUES(2,3)"), "TRUNCATE TABLE events"),
        ((parent, leaf), "DROP TABLE events"),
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
        (base + (add_unique, "CREATE UNIQUE INDEX sum_idx ON events ((id+v))",
                 "CREATE UNIQUE INDEX pair_idx ON events (id,v)"), batch),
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
        (base, "TRUNCATE TABLE events"),
        (base, "DROP TABLE events"),
        (base + ("CREATE TABLE aux(k INT)",), "DROP TABLE events, aux"),
    ]

    sequence_decisions = "--sequence-decisions-only" in sys.argv

    def exercise(case):
        setup, sql = case

        def state(db):
            image = snapshot(db)
            if sql == restart:
                # RESTART changes a private generation. It has no public
                # relfilenode to distinguish the committed and aborted states.
                image["ticket_position"] = db.execute(
                    "SELECT last_value,is_called FROM events_ticket_seq"
                ).fetchall()
            return image

        points = Counter()
        # pgtest ddl.rollback_* covers savepoints and transaction rollback.
        # Here the clean commit is the oracle for each injected crash.
        visits_expected = {
            batch: (2, 0, 0), using_batch: (2, 0, 0), indexed_cast: (2, 0, 0),
            recursive_batch: (2, 0, 0), validate_batch: (0, 2, 0),
            backfill_batch: (0, 0, 2), inline: (0, 0, 2),
            switch: (0, 0, 0), switch_sequence: (0, 0, 0), switch_partition: (0, 0, 0),
            generated_key: (2, 0, 0),
            retype: (0 if virtual in setup else 2, 0, 0),
            serial: (2, 0, 0), sequenced: (2, 0, 0), identity: (2, 0, 0), promote: (0, 0, 0), demote: (0, 0, 0), restart: (0, 0, 0),
            virtual: (0, 0, 0), generated: (2, 0, 0), regenerate: (2, 0, 0), materialized: (0, 0, 0),
            defaults: (0, 0, 0), volatile: (2, 0, 0),
        }
        count_scans = sql in visits_expected and (not sequence_decisions or "--all-ddl" in sys.argv)
        phases = ["reference", "published"]
        for phase in phases:
            with TemporaryDirectory(dir=root) as tmp:
                log = Path(tmp) / "server.log"
                directory = Path(tmp) / "db"
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    for statement in setup:
                        db.execute(statement)
                    before = state(db)
                if phase == "reference":
                    with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                        db.execute(sql)
                        committed = state(db)
                        assert committed != before, sql
                    if sql in (switch, switch_sequence, switch_partition):
                        # The reference server was killed after commit. Recovery
                        # resets unlogged tables and owned sequence counters.
                        with server(binary, directory, "", log, stop=signal.SIGTERM) as port, closing(connect(port, "")) as db:
                            committed = state(db)
                else:
                    target = f"*:{phase}" if isinstance(phase, int) else phase + ":1"
                    point, ordinal = crash(binary, directory, log, target, sql)
                    points[point] += 1
                    if phase == "published":
                        # Replay every prior writer and storage boundary on a fresh
                        # setup. Reusing an aborted database can advance its IDs.
                        if count_scans or "--all-ddl" in sys.argv:
                            phases.extend(range(1, ordinal))
                        else:
                            phases.extend(["record", "durable"])
                    elif isinstance(phase, int):
                        assert phase == ordinal
                    else:
                        assert phase == point
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    expected = committed if phase == "reference" or point in ("durable", "published") else before
                    actual = state(db)
                    assert actual == expected, (sql, phase, [k for k in actual if actual[k] != expected.get(k)])
                    assert state(db) == expected
                    if "TO payload" not in sql and "events" in expected and expected["events"] == [(1,33),(2,44)]:
                        assert db.execute("SELECT id FROM events WHERE v=44").fetchall() == [(2,)]
                    if sql == composite:
                        db.execute("SET enable_seqscan=off")
                        assert db.execute("SELECT id FROM events WHERE v=33").fetchall() == [(1,)]
                        db.execute("UPDATE events SET v=55 WHERE v=33")
                        assert db.execute("SELECT id FROM events WHERE v=33").fetchall() == []
                        assert db.execute("SELECT id FROM events WHERE v=55").fetchall() == [(1,)]
                    if sql.startswith("REINDEX INDEX"):
                        assert db.execute("SELECT id FROM events WHERE v=22").fetchall() == [(1,)]
                        db.execute("INSERT INTO events VALUES(2,33)")
                        assert db.execute("SELECT id FROM events WHERE v=33").fetchall() == [(2,)]
                        assert db.execute("SELECT v FROM events WHERE id=2").fetchall() == [(33,)]
                    if sql == drop_opclass and expected is before:
                        db.execute("INSERT INTO events VALUES(2,33)")
                        assert db.execute("SELECT id FROM early ORDER BY id").fetchall() == [(1,), (2,)]
                    if sql == drop_function and expected is before:
                        db.execute("INSERT INTO events VALUES(2,33)")
                        assert db.execute("SELECT step_key(id) FROM early ORDER BY id").fetchall() == [(2,), (3,)]
                    if sql == switch_sequence:
                        assert db.execute("SELECT relpersistence FROM pg_class WHERE relname='counters_n_seq'").fetchone() == (
                            "u" if expected is committed else "p",
                        )
                        db.execute("INSERT INTO counters DEFAULT VALUES")
                        # The setup server reserved 32 extra values for both
                        # counters before it was killed. Recovery skips them.
                        assert db.execute("SELECT id,n FROM counters ORDER BY id").fetchall() == [(1, 1), (34, 34)]
                    if sql == switch_partition:
                        assert db.execute("SELECT k FROM parts").fetchall() == ([] if expected is committed else [(1,)])
                        db.execute("INSERT INTO parts VALUES(2)")
                        assert db.execute("SELECT k FROM part_a WHERE k=2").fetchone() == (2,)
                    if sql == switch:
                        published = expected is committed
                        assert db.execute("SELECT id,n FROM counters").fetchall() == ([] if published else [(1, 1)])
                        assert db.execute("SELECT relpersistence FROM pg_class WHERE relname IN "
                                          "('counters','counters_id_seq','counters_n_seq')").fetchall() == [
                            ("u" if published else "p",)
                        ] * 3
                        assert db.execute("SELECT nextval('counters_id_seq'),nextval('counters_n_seq')").fetchone() == (34, 34)
                    if sql == restart:
                        db.execute("INSERT INTO events(id) VALUES(3)")
                        value = 100 if expected is committed else 20
                        assert db.execute("SELECT ticket FROM events WHERE id=3").fetchall() == [(value,)]
                    if sql == identity and expected is committed:
                        assert expected["events"] == [(1, 33, 10), (2, 44, 15)]
                        db.execute("INSERT INTO events(id) VALUES(3)")
                        assert db.execute("SELECT ticket FROM events WHERE id=3").fetchall() == [(20,)]
                    if sql == generated_key and expected is committed:
                        assert expected["events"] == [(1, 33, 34), (2, 44, 46)]
                        db.execute("UPDATE events SET v=60 WHERE score=34")
                        assert db.execute("SELECT id FROM events WHERE score=61").fetchall() == [(1,)]
                    if sql == retype:
                        score = db.execute("SELECT score FROM events ORDER BY id")
                        assert score.description[0].type_code == (20 if expected is committed else 23)
                        assert score.fetchall() == ([(34,), (46,)] if virtual in setup else [(36,), (47,)])
                    if sql == virtual and expected is committed:
                        assert expected["events"] == [(1, 33, 34), (2, 44, 46)]
                    if sql == regenerate and expected is committed:
                        assert expected["events"] == [(1, 33, 3, 34), (2, 44, 3, 46)]
                    if sql in (generated, materialized) and expected is committed:
                        assert expected["events"] == [(1, 33, 3, 36), (2, 44, 3, 47)]
                    if sql == volatile and expected is committed:
                        assert expected["events"] == [(1, 33, 0.0, 7), (2, 44, 0.0, 7)]
                    if sql == defaults and expected is committed:
                        assert expected["events"] == [(1, 33, "OLD"), (2, 44, "OLD")]
                        db.execute("INSERT INTO events(id) VALUES(3)")
                        assert db.execute("SELECT v,payload FROM events WHERE id=3").fetchall() == [(12, "new")]
                    if sql == indexed_cast and expected is committed:
                        assert db.execute("SELECT id FROM events WHERE v='44'").fetchall() == [(2,)]
                    if sql in (attach_branch, detach_branch):
                        attached = (sql == attach_branch) == (expected is committed)
                        assert db.execute("SELECT k,v FROM parts").fetchall() == ([(-2, 2)] if attached else [])
                        assert db.execute("SELECT k,v FROM tip").fetchall() == [(-2, 2)]
                    if sql in (expr_leaf, attach) and expected is committed:
                        db.execute("INSERT INTO parts(k) VALUES(-2)")
                        assert db.execute("SELECT v FROM part_a ORDER BY v").fetchall() == (
                            [(2,)] if sql == expr_leaf else [(1,), (2,)]
                        )
                    probe_writes(db)
        assert points["record"] and points["durable"] == points["published"] == 1, (sql, points)
        if count_scans:
            # Two input rows. Multiple validations share one scan, including
            # when the same statement also replaces the base and index roots.
            visits = (points["rewrite"], points["validate"], points["backfill"])
            assert visits == visits_expected[sql], (sql, points)
        if "--all-ddl" in sys.argv and sql == drop_key + ", ADD PRIMARY KEY(v)":
            assert points["rewrite"] == 2, (sql, points)
        return sql, dict(points)

    with ThreadPoolExecutor(max_workers=3) as pool:
        selected = cases
        if sequence_decisions:
            selected = sequence_cases + identity_cases
        elif "--primary-keys-only" in sys.argv:
            selected = primary_cases
        elif "--views-only" in sys.argv:
            selected = view_cases
        elif "--partitions-only" in sys.argv:
            selected = partition_cases
        for sql, counts in pool.map(exercise, selected):
            print("DDL recovery passed", sql, counts, flush=True)


def check_index_publication(binary, root):
    # A regular build has one decision. A concurrent build first commits
    # write ownership, then commits completeness of the same physical root.
    for concurrent in (False, True):
        sql = "CREATE UNIQUE INDEX " + ("CONCURRENTLY " if concurrent else "") + "by_value ON items(v)"
        cases = {"revision:1": None, "backfill:1": None, "durable:1": True, "published:1": True}
        if concurrent:
            cases.update({"durable:1": False, "published:1": False, "backfill:1": False,
                          "revision:2": False, "durable:2": True, "published:2": True})
        for target, valid in cases.items():
            with TemporaryDirectory(dir=root) as tmp:
                directory = Path(tmp)
                log = directory / "server.log"
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    db.execute("CREATE TABLE items(id int PRIMARY KEY, v int)")
                    db.execute("INSERT INTO items VALUES (1,10),(2,20)")
                crash(binary, directory, log, target, sql)
                with server(binary, directory, "", log) as port, closing(connect(port, "")) as db:
                    flags = db.execute("""
                        SELECT indisready, indisvalid FROM pg_index i
                        JOIN pg_class c ON c.oid=i.indexrelid WHERE relname='by_value'
                    """).fetchall()
                    assert flags == ([] if valid is None else [(True, valid)]), (sql, target, flags)
                    db.execute("SET enable_seqscan=off")
                    query = "SELECT id FROM items WHERE v=20"
                    assert db.execute(query).fetchall() == [(2,)], (sql, target)
                    if valid is None:
                        db.execute(sql)
                    elif not valid:
                        assert "by_value" not in str(db.execute("EXPLAIN (COSTS OFF) " + query).fetchall())
                        db.execute("REINDEX INDEX by_value")
                    assert "by_value" in str(db.execute("EXPLAIN (COSTS OFF) " + query).fetchall())
                    assert db.execute(query).fetchall() == [(2,)], (sql, target)
                    try:
                        db.execute("INSERT INTO items VALUES (3,10)")
                    except psycopg.errors.UniqueViolation as error:
                        assert error.diag.constraint_name == "by_value"
                    else:
                        raise AssertionError((sql, target, "missing unique check"))
        print(sql, "passed", len(cases), "crash points", flush=True)


def check(binary, root):
    log = root / "server.log"
    with server(binary, root / "reference", "", log) as port, closing(connect(port, "")) as db:
        initial = snapshot(db)
    # Register the shared roots and both initial databases separately.
    for point in ("roots:1", "record:1", "shared:1", "roots:2", "roots:3",
                  "local:1", "marker:1", "durable:1", "published:1"):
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
    if "--databases-only" in sys.argv:
        return
    check_index_publication(binary, root)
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
        if sys.argv[2:3] == ["--pg-trgm-upgrade-from"]:
            check_trigram_upgrade(Path(sys.argv[3]).resolve(), Path(sys.argv[1]).resolve(), Path(tmp))
            sys.exit(0)
        if any(flag in sys.argv for flag in (
            "--views-only", "--partitions-only", "--primary-keys-only", "--sequence-decisions-only"
        )):
            run = check_actions
        else:
            run = timed_startup if "--timed-only" in sys.argv else check
        binary = Path(sys.argv[1]).resolve()
        if run in (timed_startup, check):
            check_sequence_redo(binary, Path(tmp))
        run(binary, Path(tmp))
