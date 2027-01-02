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

"""Compare generated JSON queries and transaction diagnostics on two PG endpoints."""

import argparse
import csv
import difflib
import json
import os
from pathlib import Path
import random
import re
import subprocess


def literal(text):
    return "'" + text.replace("'", "''") + "'"


def wide_rows(seed, statement):
    """Read the same JSON fields across changes to physical column positions."""
    rng = random.Random(seed)
    for width in (14, 15, 16, 17, 29, 31, 32, 33, 46, 63, 64, 65, 127, 256):
        columns = ", ".join(f"u{i} text" for i in range(width))
        values = ", ".join(
            f"CASE WHEN (i+{n})%7=0 THEN NULL ELSE repeat('q',(i+{n})%17) END"
            for n in range(width)
        )
        statement(f"CREATE TABLE json_wide_rows(id int PRIMARY KEY, {columns}, doc jsonb, p jsonpath)")
        statement(
            f"INSERT INTO json_wide_rows SELECT i,{values},jsonb_build_object('n',i), "
            "'$.n'::jsonpath FROM generate_series(1,129) s(i)"
        )
        statement("ALTER TABLE json_wide_rows DROP COLUMN u3")
        statement("""ALTER TABLE json_wide_rows ADD COLUMN extra jsonb DEFAULT '{"k":3}'""")
        statement("""ALTER TABLE json_wide_rows ALTER COLUMN extra SET DEFAULT '{"k":31}'""")
        statement("""INSERT INTO json_wide_rows(id,doc,p) VALUES(130,'{"n":130}','$.n')""")
        available = [i for i in range(width) if i != 3]

        def read():
            statement("SELECT id, doc, p, jsonb_path_query_first(doc,p), extra FROM json_wide_rows ORDER BY id")
            for n in (0, 1, 2, 3, 10, 16):
                expressions = ["count(*)", "sum(jsonb_path_query_first(doc,p)::int)", "sum((extra->>'k')::int)"]
                if n in (1, 3):
                    expressions.append("count(xmin)")
                expressions.extend(f"sum(length(u{i}))" for i in rng.choices(available, k=n))
                statement(f"SELECT {','.join(expressions)} FROM json_wide_rows")

        read()
        statement("BEGIN")
        statement("""UPDATE json_wide_rows SET u0=repeat('b',3000), doc='{"y":29}', p='$.y', extra=NULL WHERE id%11=0""")
        statement("SAVEPOINT s")
        statement("DELETE FROM json_wide_rows WHERE id BETWEEN 63 AND 66")
        statement("UPDATE json_wide_rows SET u2='', doc=NULL WHERE id%13=0")
        read()
        statement("ROLLBACK TO s")
        read()
        statement("COMMIT")
        read()
        statement("DROP TABLE json_wide_rows")


def generate(seed, start, count, include_wide=False):
    script = [f"-- seed={seed} start={start} cases={count}"]
    required = []

    def statement(sql, state="00000"):
        script.extend([f"\\echo query {len(required)}", sql + ";", "\\echo state :SQLSTATE"])
        required.append(state)

    statement("BEGIN")
    statement("SET LOCAL standard_conforming_strings = on")
    statement("SET LOCAL TIME ZONE 'America/Los_Angeles'")
    statement("PREPARE paths(jsonb, jsonpath) AS SELECT jsonb_path_query_array($1,$2), jsonb_path_exists($1,$2)")
    labels = ["A", "A", "a'b", "雪", "", None, "a,b", 'x"y', "a\\b"]
    for case in range(start, start + count):
        script.append(f"\\echo case {case}")
        rng = random.Random(f"{seed}-{case}")
        rows = [
            {"price": rng.randint(-200, 200), "label": rng.choice(labels)}
            for _ in range(rng.randrange(12))
        ]
        threshold = rng.randrange(-200, 201)
        index = rng.randint(0, 13)
        raw = json.dumps({"items": rows}, ensure_ascii=False)
        doc = literal(raw)
        path = literal(f"$.items[*]?(@.price >= {threshold}).label")
        statement(f"EXECUTE paths({doc},{path})")
        statement(
            f"SELECT jsonb_path_query_first({doc}, '$.items[{index}].price'), "
            f"jsonb_path_match({doc}, 'exists($.items[*]?(@.price >= $p))', "
            f"jsonb_build_object('p', {threshold}))"
        )
        statement(
            f"SELECT n, label, price, pg_typeof(price), "
            f"jsonb_agg(label) FILTER (WHERE price >= {threshold}) "
            f"OVER (ORDER BY n ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) "
            f"FROM JSON_TABLE({doc}, '$.items[*]' COLUMNS "
            f"(n FOR ORDINALITY, label text, price numeric(7,2))) jt ORDER BY n"
        )
        statement(
            f"SELECT json_value({doc}, '$.items[{index}].price' "
            f"RETURNING integer DEFAULT -1 ON EMPTY ERROR ON ERROR)"
        )
        # Cross a type boundary after the first siblings, then revisit
        # index zero. Exercise the first pull and the resumed scan with
        # the same comparison, including empty ranges and lax unwrapping.
        rhs = rng.choice([threshold, True, None, rng.choice(labels)])
        op = rng.choice(["<", "<=", "==", "!=", ">=", ">"])
        values = [rhs, rhs, [threshold, None], {}, "32768", *[row["price"] for row in rows]]
        array = literal(json.dumps(values, ensure_ascii=False))
        test = literal(f"$[0 to 1, 2 to last, 0]?(@ {op} {json.dumps(rhs, ensure_ascii=False)})")
        statement(
            f"SELECT n, v FROM jsonb_path_query({array}, {test}) "
            f"WITH ORDINALITY AS p(v,n) ORDER BY n"
        )
        statement(
            f"SELECT n, v, i FROM JSON_TABLE({array}::jsonb, {test} COLUMNS "
            f"(n FOR ORDINALITY, v jsonb FORMAT JSON PATH '$', "
            f"i smallint PATH '$' DEFAULT -1 ON ERROR)) AS jt ORDER BY n"
        )
        # Split the same rows between siblings. Change the shape of the
        # parent lookup without changing the random sequence for this seed.
        parents = [
            {"meta": {"id": threshold}, "first": rows[:index], "second": rows[index:]},
            {"meta": [{"id": index}, {"id": threshold}], "first": []},
            {"meta": {"id": None}, "second": {"label": rhs}},
            {},
        ]
        nested = literal(json.dumps(parents, ensure_ascii=False))
        statement(
            f"SELECT p, id, i, price, j, label FROM JSON_TABLE({nested}::jsonb, '$[*]' COLUMNS ("
            "p FOR ORDINALITY, id int PATH '$.meta.id' DEFAULT -1 ON EMPTY DEFAULT -2 ON ERROR, "
            "NESTED '$.first[*]' COLUMNS (i FOR ORDINALITY, price int), "
            "NESTED '$.second[*]' COLUMNS (j FOR ORDINALITY, label text))) jt "
            "ORDER BY p, i NULLS LAST, j"
        )
        statement("SAVEPOINT invalid_input")
        if case % 3 == 0:
            statement(f"SELECT {literal(raw[:-1] + ',}')}::jsonb", "22P02")
        elif case % 3 == 1:
            statement(f"SELECT '$.items[{index}'::jsonpath", "42601")
        else:
            statement(f"SELECT json_query({doc}, ({index})::int)", "42804")
        statement("SELECT 1", "25P02")
        statement("ROLLBACK TO invalid_input")
        statement("RELEASE invalid_input")
    statement("DEALLOCATE paths")
    statement("ROLLBACK")
    if include_wide:
        # Stop before any writes if the fixture name is already in use.
        script.append("\\set ON_ERROR_STOP on")
        wide_rows(seed, statement)
    return ("\n".join(script) + "\n").encode(), required


def run(psql, database, sql, output):
    env = dict(os.environ, PGCLIENTENCODING="UTF8", LC_ALL="C")
    with output.open("wb") as log:
        result = subprocess.run(
            [psql, "-d", database, "-X", "-w", "-q", "-t", "--csv", "-v", "VERBOSITY=verbose", "-f", "-"],
            env=env, input=sql, stdout=log, stderr=subprocess.STDOUT,
        )
    if result.returncode:
        raise SystemExit(f"psql exited with {result.returncode}, see {output}")
    # Verbose diagnostics include database implementation source file names.
    return [line for line in output.read_text(encoding="utf8").splitlines(keepends=True)
            if not line.startswith("LOCATION:")]


def check_table_plan(psql, database, output):
    query = b"SELECT n FROM JSON_TABLE('[1,2,3]', '$[*]' COLUMNS (n int PATH '$')) AS jt WHERE n > 1"
    sql = b"EXPLAIN (ANALYZE, VERBOSE, COSTS OFF, TIMING OFF, SUMMARY OFF, FORMAT JSON) " + query
    lines = run(psql, database, sql + b";\n" + query + b" ORDER BY n;\n", output)
    rows = csv.reader(lines)
    try:
        document, = next(rows)
        root = json.loads(document)[0]["Plan"]
    except (StopIteration, ValueError, KeyError, IndexError, TypeError) as error:
        raise SystemExit(f"Invalid EXPLAIN result, see {output}") from error
    if list(rows) != [["2"], ["3"]] or root.get("Actual Rows") != 2 or root.get("Actual Loops") != 1:
        raise SystemExit(f"Unexpected JSON_TABLE result or execution counts, see {output}")
    # A filter or projection can sit above the scan. Each engine reports
    # the function identity using the fields of its own scan node.
    pending = [root]
    while pending:
        node = pending.pop()
        name = node.get("Function Name", node.get("Table Function Name"))
        if name == "json_table" and node.get("Alias") == "jt":
            return
        pending.extend(node.get("Plans", []))
    raise SystemExit(f"Missing JSON_TABLE function name or alias, see {output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--reference", required=True, help="PostgreSQL 19 libpq connection string")
    parser.add_argument("--candidate", required=True, help="SeekDB libpq connection string")
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--seed", type=int, default=190731)
    parser.add_argument("--start", type=int, default=0)
    parser.add_argument("--cases", type=int, default=32)
    parser.add_argument("--wide-rows", action="store_true",
                        help="also create, update and drop json_wide_rows in both test databases")
    args = parser.parse_args()
    if args.start < 0 or args.cases <= 0:
        parser.error("start must be nonnegative and cases must be positive")
    dest = args.output_dir
    dest.mkdir(parents=True, exist_ok=False)
    data, required = generate(args.seed, args.start, args.cases, args.wide_rows)
    (dest / "queries.sql").write_bytes(data)
    expected = run(args.psql, args.reference, data, dest / "reference.log")
    actual = run(args.psql, args.candidate, data, dest / "candidate.log")
    with (dest / "results.diff").open("w", encoding="utf8") as diff:
        diff.writelines(difflib.unified_diff(expected, actual, "reference", "candidate"))
    states = [line.strip().split()[-1] for line in expected if re.fullmatch(r"state [A-Z0-9]{5}\n", line)]
    if states != required:
        raise SystemExit(f"Unexpected reference execution, see {dest / 'reference.log'}")
    if actual != expected:
        raise SystemExit(f"JSON differences found in {dest / 'results.diff'}")
    check_table_plan(args.psql, args.reference, dest / "reference-plan.log")
    check_table_plan(args.psql, args.candidate, dest / "candidate-plan.log")
    print(f"Matched {len(states)} statements across {args.cases} cases with seed {args.seed}")
    print("Verified JSON_TABLE scan identity and execution counts on both endpoints")


if __name__ == "__main__":
    main()
