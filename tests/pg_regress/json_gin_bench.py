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

Run load, scan, build, read and write in order. Use a fresh database
or drop the benchmark index before building the other operator class.
The write trial always rolls back. Load and build persist their objects.
"""

import argparse
import json
import os
import re
import statistics
import subprocess
import tempfile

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
    lines = execute(args, f"""\\timing on
CREATE INDEX ix ON gin_docs USING gin(doc {args.opclass});
\\timing off
SELECT pg_relation_size('ix');
""")
    return finish(lines, {"class": args.opclass, "build_ms": timing(lines),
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    phases = {"load": load, "scan": read, "build": build, "read": read, "write": write}
    parser.add_argument("phase", choices=phases)
    parser.add_argument("--database", required=True)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--rows", type=int, default=1_000_000)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--opclass", choices=("jsonb_ops", "jsonb_path_ops"))
    args = parser.parse_args()
    if args.rows < 17 or args.samples < 1:
        parser.error("expected at least 17 rows and one measured sample")
    if (args.phase == "build") != bool(args.opclass):
        parser.error("supply --opclass for the build phase only")
    result = phases[args.phase](args)
    print(json.dumps({"rows": args.rows, args.phase: result}, indent=2))


if __name__ == "__main__":
    main()
