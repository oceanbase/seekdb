#!/usr/bin/env python3
# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Check and time JSONB GIN on an isolated database using psql.

Run load, scan, build, read, concurrent, write and maintain in order.
Use a dedicated empty database for each operator class.
The write trial always rolls back. Load and build persist their objects.
The maintain phase commits three changes on a dedicated fixture.
The concurrent phase checks indexed lookups across persistent sessions.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
import re
import statistics
import subprocess
import tempfile
import threading
import time

PREDICATES = {
    "ids": """doc @@ '$.id == 8 || $.id == 17'""",
    "nested": """doc @> '{"meta":{"n":7},"status":3}'""",
    "filter": """doc @? '$.meta.n ? (@ == 7)'""",
    "common": """doc @@ '$.status == 3'""",
    "miss": """doc @> '{"id":-1}'""",
}
SETUP = "SET work_mem='128MB';\n"


def expected(rows):
    # The two middle queries select the same IDs because 1000 is divisible by four.
    return {
        "ids": [8, 17],
        "nested": range(7, rows + 1, 1000),
        "filter": range(7, rows + 1, 1000),
        "common": range(3, rows + 1, 4),
        "miss": [],
    }


def execute(args, sql):
    command = [args.psql, "-XwqAt", "-v", "ON_ERROR_STOP=1", "-d", args.database, "-f", "-"]
    # Spool the COPY input so client-side generation and pipe stalls
    # do not contribute to statement timings.
    with tempfile.TemporaryFile(mode="w+") as script:
        script.write(SETUP)
        script.writelines([sql] if isinstance(sql, str) else sql)
        script.seek(0)
        result = subprocess.run(command, stdin=script, stdout=subprocess.PIPE, check=True,
                                text=True, env=dict(os.environ, LC_ALL="C"))
    return iter(result.stdout.splitlines())


def timing(lines):
    line = next(lines, "")
    match = re.fullmatch(r"Time: ([0-9.]+) ms(?: \(.*\))?", line)
    if not match:
        raise ValueError(f"Expected a psql timing, got {line!r}")
    return float(match[1])


def check(lines, result):
    value = next(lines, None)
    if value != str(result):
        raise ValueError(f"Expected {result!r}, got {value!r}")


def finish(lines, result):
    if next(lines, None) is not None:
        raise ValueError("Unexpected extra results")
    return result


def documents(rows):
    yield "CREATE TABLE gin_docs(id int PRIMARY KEY, doc jsonb NOT NULL);\n\\timing on\n"
    for start in range(1, rows + 1, 10000):
        yield "COPY gin_docs FROM STDIN;\n"
        for i in range(start, min(rows + 1, start + 10000)):
            yield '%d\t{"id":%d,"status":%d,"tags":["abc",%d],"meta":{"n":%d}}\n' % (
                i, i, i % 4, i % 100, i % 1000)
        yield "\\.\n"
    yield "\\timing off\nSELECT count(*),sum(id) FROM gin_docs;\n"


def load(args):
    lines = execute(args, documents(args.rows))
    copies = [timing(lines) for _ in range(0, args.rows, 10000)]
    check(lines, f"{args.rows}|{args.rows * (args.rows + 1) // 2}")
    return finish(lines, {"copy_ms": copies})


def build(args):
    lines = execute(args, f"""SELECT pg_current_wal_lsn();
\\timing on
CREATE INDEX ix ON gin_docs USING gin(doc {args.opclass});
\\timing off
SELECT pg_current_wal_lsn();
SELECT pg_relation_size('ix');
""")
    before = lsn(lines)
    elapsed = timing(lines)
    written = lsn(lines) - before
    if written <= 0:
        raise ValueError("Expected WAL progress after build")
    return finish(lines, {"class": args.opclass, "build_ms": elapsed, "wal_bytes": written,
                          "reported_bytes": int(next(lines))})


def read(args):
    indexed = args.phase == "read"
    settings = "SET enable_seqscan=off;\n" if indexed else ""
    result = {}
    for name, ids in expected(args.rows).items():
        predicate = PREDICATES[name]
        query = f"SELECT id FROM gin_docs WHERE {predicate};\n"
        count = f"SELECT count(*) FROM gin_docs WHERE {predicate};\n"
        samples = args.samples if indexed else 0
        sql = settings + "EXPLAIN (COSTS OFF) " + query + "\\echo count_plan\n"
        sql += "EXPLAIN (COSTS OFF) " + count
        sql += "\\echo rows\n\\timing on\n" + query
        if samples:
            sql += count * (1 + samples)
        lines = execute(args, sql)
        marker = "Bitmap Index Scan on ix" if indexed else "Seq Scan on gin_docs"
        plans = []
        for end in ("count_plan", "rows"):
            plan = []
            for line in lines:
                if line == end:
                    break
                plan.append(line)
            if not any(marker in line for line in plan):
                raise ValueError(f"{name} did not use {marker}: {plan}")
            plans.extend(plan)
        # Check every ID including multiplicity, independent of physical order.
        actual = sorted(int(next(lines)) for _ in range(len(ids)))
        if actual != list(ids):
            raise ValueError(f"{name} returned different IDs")
        item = {"matches": len(ids), "ids_ms": timing(lines), "plans": plans}
        if samples:
            times = []
            for i in range(1 + samples):
                check(lines, len(ids))
                elapsed = timing(lines)
                if i:
                    times.append(elapsed)
            item.update(samples_ms=times, median_ms=statistics.median(times))
        result[name] = finish(lines, item)
    return result


def write(args):
    # Check marker visibility after each change and original IDs after rollback.
    size = min(1000, args.rows)
    states = {"insert": size, "update": 2 * size, "delete": size, "rollback": 0}
    statements = [
        f"""INSERT INTO gin_docs SELECT i, '{{"marker":"trial"}}'::jsonb
            FROM generate_series({args.rows + 1},{args.rows + size}) s(i)""",
        f"""UPDATE gin_docs SET doc='{{"marker":"trial"}}' WHERE id BETWEEN 1 AND {size}""",
        f"DELETE FROM gin_docs WHERE id > {args.rows}",
        "ROLLBACK",
    ]
    probe = """SELECT count(*) FROM gin_docs WHERE doc @> '{"marker":"trial"}';"""
    sql = "SET enable_seqscan=off;\nBEGIN;\n"
    for statement in statements:
        sql += f"\\timing on\n{statement};\n\\timing off\n{probe}\n"
    sql += """SELECT count(*) FROM gin_docs WHERE doc @@ '$.id == 8 || $.id == 17';\n"""
    lines = execute(args, sql)
    result = {"batch_rows": size, "times_ms": {}}
    for stage, matches in states.items():
        result["times_ms"][stage] = timing(lines)
        check(lines, matches)
    check(lines, 2)
    return finish(lines, result)


def lsn(lines):
    hi, lo = next(lines).split("/")
    return (int(hi, 16) << 32) + int(lo, 16)


def maintain(args):
    # Each statement commits. Never touch the original fixture rows.
    first, last = args.rows + 1, args.rows + 1000
    changes = [
        ("insert", f"""INSERT INTO gin_docs SELECT i, jsonb_build_object('batch',1,'id',i)
            FROM generate_series({first},{last}) s(i)""", 1000, 0),
        ("update", f"""UPDATE gin_docs SET doc=jsonb_set(doc,'{{batch}}','2')
            WHERE id BETWEEN {first} AND {last}""", 0, 1000),
        ("delete", f"DELETE FROM gin_docs WHERE id BETWEEN {first} AND {last}", 0, 0),
    ]
    result = {}
    for name, sql, old, new in changes:
        lines = execute(args, f"""SET enable_seqscan=off;
SELECT pg_current_wal_lsn();
\\timing on
{sql};
\\timing off
SELECT pg_current_wal_lsn();
""")
        before = lsn(lines)
        elapsed = timing(lines)
        written = lsn(lines) - before
        if written <= 0:
            raise ValueError(f"Expected WAL progress after {name}")
        result[name] = finish(lines, {"ms": elapsed, "wal_bytes": written})
        # Read committed changes through the index from a new session.
        for batch, count in [(1, old), (2, new)]:
            query = f"""SELECT id FROM gin_docs WHERE doc @> '{{"batch":{batch}}}';"""
            rows = execute(args, f"""SET enable_seqscan=off;
EXPLAIN (COSTS OFF) {query}
\\echo rows
{query}
""")
            plan = []
            for line in rows:
                if line == "rows":
                    break
                plan.append(line)
            if not any("Bitmap Index Scan on ix" in line for line in plan):
                raise ValueError(f"Expected GIN lookup after {name}, got {plan}")
            if sorted(map(int, rows)) != list(range(first, first + count)):
                raise ValueError(f"Wrong batch {batch} after {name}")
    return result


def concurrent(args):
    # Each psql session issues one lookup at a time. Start the clock after
    # planning and warming up, and check every result before the next query.
    ready = threading.Barrier(args.clients, timeout=60)
    command = [args.psql, "-XwqAt", "-v", "ON_ERROR_STOP=1", "-d", args.database, "-f", "-"]

    def worker(client):
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True, env=dict(os.environ, LC_ALL="C")) as session:
            def send(sql):
                session.stdin.write(sql + "\n\\echo done\n")
                session.stdin.flush()
                rows = []
                for line in session.stdout:
                    if line.rstrip() == "done":
                        return rows
                    rows.append(line.rstrip())
                raise ValueError("psql stopped before completing a lookup")

            def query(i):
                return f"SELECT id FROM gin_docs WHERE doc @@ '$.id == {i}';"

            try:
                plan = send(SETUP + "SET enable_seqscan=off; EXPLAIN (COSTS OFF) " + query(1))
                if not any("Bitmap Index Scan on ix" in line for line in plan):
                    raise ValueError(f"Expected GIN lookup, got {plan}")
                if send(query(1)) != ["1"]:
                    raise ValueError("Incorrect warmup result")
                ready.wait()
                start = time.perf_counter()
                durations = []
                for i in range(args.requests):
                    key = 1 + ((i * args.clients + client) * 7919) % args.rows
                    t = time.perf_counter()
                    rows = send(query(key))
                    durations.append((time.perf_counter() - t) * 1000)
                    if rows != [str(key)]:
                        raise ValueError(f"Incorrect concurrent lookup of {key}: {rows}")
                return start, time.perf_counter(), durations
            except BaseException:
                ready.abort()
                raise

    with ThreadPoolExecutor(max_workers=args.clients) as pool:
        runs = list(pool.map(worker, range(args.clients)))
    wall = max(run[1] for run in runs) - min(run[0] for run in runs)
    times = sorted(elapsed for _, _, durations in runs for elapsed in durations)
    return {"clients": args.clients, "queries": len(times), "seconds": wall,
            "queries_per_second": len(times) / wall,
            "median_ms": statistics.median(times),
            "p95_ms": times[math.ceil(.95 * len(times)) - 1],
            "p99_ms": times[math.ceil(.99 * len(times)) - 1]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    phases = {"load": load, "scan": read, "build": build, "read": read, "write": write,
              "maintain": maintain, "concurrent": concurrent}
    parser.add_argument("phase", choices=phases)
    parser.add_argument("--database", required=True)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--rows", type=int, default=1_000_000)
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--requests", type=int, default=250)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--opclass", choices=("jsonb_ops", "jsonb_path_ops"))
    args = parser.parse_args()
    if args.clients < 1 or args.requests < 1:
        parser.error("clients and requests must be positive")
    if args.rows < 17 or args.samples < 1:
        parser.error("expected at least 17 rows and one measured sample")
    if (args.phase == "build") != bool(args.opclass):
        parser.error("supply --opclass for the build phase only")
    result = phases[args.phase](args)
    print(json.dumps({"rows": args.rows, args.phase: result}, indent=2))


if __name__ == "__main__":
    main()
