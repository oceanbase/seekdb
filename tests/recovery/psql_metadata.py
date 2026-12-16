#!/usr/bin/env python3
"""Exercise unmodified psql and psycopg against a fresh server and after recovery."""
from datetime import date
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile

from native_server import connect, server


def describe(psql, port, command, *expected):
    result = subprocess.run(
        [psql, "-X", "-w", "-h", "127.0.0.1", "-p", str(port), "-U", "root",
         "-d", "test", "-v", "ON_ERROR_STOP=1", "-c", command],
        env={**os.environ, "PGSSLMODE": "disable", "LC_ALL": "C"},
        capture_output=True, text=True, timeout=30,
    )
    if result.returncode or result.stderr or not all(s in result.stdout for s in expected):
        raise AssertionError((command, expected, result.stdout, result.stderr))


def verify(psql, port):
    describe(psql, port, r"\dt", "public", "demo", "table", "root")
    describe(psql, port, r"\di", "demo_pkey", "demo_by_n", "demo")
    describe(psql, port, r"\dn", "public", "root")
    describe(psql, port, r"\dv", "demo_view", "view")
    describe(psql, port, r"\d demo", "public.demo", "id", "integer", "not null",
             "42", "demo_pkey", "PRIMARY KEY", "demo_by_n", "btree (n)")
    describe(psql, port, r"\d+ demo", "public.demo", "Storage", "demo_pkey", "heap")
    describe(psql, port, r"\d demo_pkey", "public.demo_pkey", "id", "yes", "primary key", "btree")
    describe(psql, port, r"\d events", "Partition key: RANGE (id)", "Number of partitions: 1")
    describe(psql, port, r"\d+ events", "Partitions:", "events_first FOR VALUES FROM (1) TO (10)")
    describe(psql, port, r"\d events_first", "Partition of: events FOR VALUES FROM (1) TO (10)")
    describe(psql, port, r"\d+ events_first",
             "Partition constraint: ((id IS NOT NULL) AND (id >= 1) AND (id < 10))")
    describe(psql, port, r"\du", "root", "Superuser")
    describe(psql, port, r"\dT", "List of data types", "Schema", "Name")
    describe(psql, port, r"\df", "List of functions", "Argument data types")
    describe(psql, port, r"\dt+", "public", "demo", "heap", "Size")
    describe(psql, port, r"\l", "test", "UTF8", "root")
    describe(psql, port, r"\dp demo", "public", "demo", "Column privileges")
    describe(psql, port, r"\dx", "List of installed extensions", "(0 rows)")
    with connect(port, None) as client:
        for binary in (False, True):
            arrays = client.execute(
                """SELECT '{1,NULL,-2}'::int4[], '{1,42}'::oid[], '{}'::int2[],
                          '{"a,b",NULL,"NULL",""}'::text[]""",
                binary=binary, prepare=True,
            )
            assert [c.type_code for c in arrays.description] == [1007, 1028, 1005, 1009]
            assert arrays.fetchone() == ([1, None, -2], [1, 42], [], ["a,b", None, "NULL", ""])
            cursor = client.execute(
                "SELECT oid, relname FROM pg_class WHERE oid = to_regclass(%s)",
                ("public.demo",), binary=binary, prepare=True,
            )
            assert [c.type_code for c in cursor.description] == [26, 19]
            [(oid, name)] = cursor.fetchall()
            assert name == "demo" and oid > 0
            assert client.execute(
                "SELECT column_name FROM information_schema.columns "
                "WHERE table_name = %s ORDER BY ordinal_position",
                ("demo",), binary=binary, prepare=True,
            ).fetchall() == [("id",), ("n",)]
        # FULL JOIN USING binds but has no physical plan yet. Check export,
        # re-binding and the identity of the merged column independently.
        joined, = client.execute("SELECT pg_get_viewdef('joined_view'::regclass)").fetchone()
        assert 'FULL JOIN' in joined and '"moved"' in joined and '"source_data"' not in joined
        client.execute("CREATE VIEW restored AS " + joined)
        assert client.execute("SELECT pg_get_viewdef('restored'::regclass)").fetchone() == (joined,)
        client.execute("DROP VIEW restored")
        # Export after a rename and name reuse, then execute the definitions.
        for view, expected in (
            ("bound_view", [(1, 11)]),
            ("union_view", [(1,), (10,)]),
            ("exists_view", [(1,)]),
            ("ordered_view", [(10,)]),
            ("expression_view", [("ab", date(2021, 1, 1), 1)]),
        ):
            definition, = client.execute(
                "SELECT pg_get_viewdef(to_regclass(%s))", (view,)
            ).fetchone()
            for sql in (
                "SELECT definition FROM pg_views WHERE viewname=%s",
                "SELECT view_definition FROM information_schema.views WHERE table_name=%s",
            ):
                assert client.execute(sql, (view,)).fetchone() == (definition,)
            client.execute("CREATE VIEW restored AS " + definition)
            for target in (view, "restored"):
                rows = client.execute(f"SELECT * FROM {target} ORDER BY 1")
                assert rows.fetchall() == expected
                if view == "bound_view":
                    assert [c.name for c in rows.description] == ["k", "amount"]
            client.execute("DROP VIEW restored")
    return oid


def main(binary, psql):
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        with server(binary, work, None, work / "initial.log") as port:
            with connect(port, None) as client:
                client.execute("CREATE TABLE events (gone int, id int) PARTITION BY RANGE (id)")
                client.execute("ALTER TABLE events DROP COLUMN gone")
                client.execute("CREATE TABLE events_first PARTITION OF events FOR VALUES FROM (1) TO (10)")
                client.execute("CREATE TABLE source_data (id int PRIMARY KEY, n int)")
                client.execute("INSERT INTO source_data VALUES (1,10)")
                client.execute("CREATE VIEW bound_view(k,amount) AS SELECT id,n+1 FROM source_data WHERE id>0")
                client.execute(
                    "CREATE VIEW union_view AS SELECT id FROM source_data UNION ALL SELECT n FROM source_data"
                )
                client.execute(
                    "CREATE VIEW exists_view AS SELECT id FROM source_data a "
                    "WHERE EXISTS (SELECT 1 FROM source_data b WHERE a.id=b.id)"
                )
                client.execute("CREATE VIEW ordered_view AS SELECT n FROM source_data ORDER BY n DESC NULLS LAST LIMIT 1")
                client.execute(
                    "CREATE VIEW joined_view AS SELECT id FROM source_data a FULL JOIN source_data b USING (id)"
                )
                client.execute(
                    "CREATE VIEW expression_view AS SELECT concat('a','b') AS label, "
                    "DATE '2021-01-01' AS d, row_number() OVER (ORDER BY n DESC NULLS LAST) AS pos "
                    "FROM source_data"
                )
                client.execute("ALTER TABLE source_data RENAME TO moved")
                client.execute("CREATE TABLE source_data (id int PRIMARY KEY, n int)")
                client.execute("INSERT INTO source_data VALUES (2,20)")
                client.execute("CREATE TABLE demo (id int PRIMARY KEY, n int DEFAULT 42)")
                client.execute("CREATE INDEX demo_by_n ON demo(n)")
                client.execute("CREATE VIEW demo_view AS SELECT id FROM demo")
            oid = verify(psql, port)
        with server(binary, work, None, work / "restart.log", signal.SIGTERM) as port:
            assert verify(psql, port) == oid
    print("psql and psycopg metadata passed before and after crash recovery")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), sys.argv[2] if len(sys.argv) > 2 else "psql")
