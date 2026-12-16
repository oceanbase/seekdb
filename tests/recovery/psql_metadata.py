#!/usr/bin/env python3
"""Exercise unmodified psql and psycopg against a fresh server and after recovery."""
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
    return oid


def main(binary, psql):
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        with server(binary, work, None, work / "initial.log") as port:
            with connect(port, None) as client:
                client.execute("CREATE TABLE events (gone int, id int) PARTITION BY RANGE (id)")
                client.execute("ALTER TABLE events DROP COLUMN gone")
                client.execute("CREATE TABLE events_first PARTITION OF events FOR VALUES FROM (1) TO (10)")
                client.execute("CREATE TABLE demo (id int PRIMARY KEY, n int DEFAULT 42)")
                client.execute("CREATE INDEX demo_by_n ON demo(n)")
                client.execute("CREATE VIEW demo_view AS SELECT id FROM demo")
            oid = verify(psql, port)
        with server(binary, work, None, work / "restart.log", signal.SIGTERM) as port:
            assert verify(psql, port) == oid
    print("psql and psycopg metadata passed before and after crash recovery")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(), sys.argv[2] if len(sys.argv) > 2 else "psql")
