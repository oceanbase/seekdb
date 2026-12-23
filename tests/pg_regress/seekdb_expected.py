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

"""Compare selected Core transcripts, retaining pg_regress's strict verdict."""
import json


# First data line (one-based in Core expected), row count and echoed statement.
UNORDERED = {
    "transactions": [(n, 5, "select * from xacttest;") for n in (520, 536, 552, 567)],
    "update": [
        *((n, 4, "SELECT * FROM update_test;") for n in (89, 99, 115, 128, 143)),
        *((n, 4, "SELECT a, b, char_length(c) FROM update_test;") for n in (170, 201)),
        (419, 4, "UPDATE range_parted set b = b - 6 WHERE c > 116 returning a, b + c;"),
    ],
    "insert_conflict": [
        (656, 2, "select * from capitals;"),
        (664, 5, "select tableoid::regclass, * from cities;"),
        (676, 3, "select * from capitals;"),
        (686, 6, "select tableoid::regclass, * from cities;"),
        (699, 6, "select tableoid::regclass, * from cities;"),
    ],
}

WRITE_PLAN = """ Group
   Group Key: length(text(stringu1))
   ->  Sort
         Sort Key: length(text(stringu1))
         ->  Result
               ->  Seq Scan on tenk1"""

PLANS = {
    "write_parallel": [(n, 7, WRITE_PLAN) for n in (16, 32, 48)],
    "pg_lsn": [(145, 12, """ Sort
   Sort Key: ((((i.i)::text || '/'::text) || (j.j)::text))::pg_lsn
   ->  HashAggregate
         Group Key: ((((i.i)::text || '/'::text) || (j.j)::text))::pg_lsn
         ->  Result
               ->  Nested Loop
                     ->  Function Scan on generate_series k
                     ->  Materialize
                           ->  Nested Loop
                                 ->  Function Scan on generate_series j
                                       Filter: ((j > 0) AND (j <= 10))
                                 ->  Materialize
                                       ->  Function Scan on generate_series i
                                             Filter: (i <= 10)""")],
    "update": [(181, 10, """ Update on public.update_test t
   ->  Result
         Output: t._rowid, (SubPlan expr_1).col1
         One-Time Filter: (CURRENT_USER = SESSION_USER)
         ->  Result
               Output: t._rowid, (SubPlan expr_1).col1
               ->  Seq Scan on public.update_test t
                     Output: t.a, t.b, t.c
               SubPlan expr_1
                 ->  Result
                       Output: ROW(s.b, s.a)
                       ->  Seq Scan on public.update_test s
                             Output: s.a, s.b, s.c
                             Filter: (s.a = t.a)""")],
}


def unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON key")
    return obj


def canonical_plan(lines):
    end = lines.index("(1 row)\n", 251)
    if lines[249].strip() != "QUERY PLAN" or set(lines[250].strip()) != {"-"}:
        raise ValueError("unexpected EXPLAIN header")
    raw = "".join(line[:-2] if line.endswith("+\n") else line for line in lines[251:end])
    plan = json.loads(raw, object_pairs_hook=unique_object)
    lines[249:end] = [json.dumps(plan, sort_keys=True, allow_nan=False)]


def matches(name, expected, actual):
    if expected == actual:
        return True
    ref = expected.splitlines(keepends=True)
    got = actual.splitlines(keepends=True)
    # Map original Core line numbers to the current transcript. Only plans
    # can change the offsets of subsequent unordered result blocks.
    shifts = []
    try:
        if name == "temp" and ref[360] == "prepare transaction 'twophase_operator';\n":
            ref[361:361] = [
                "ERROR:  prepared transactions are disabled\n",
                'HINT:  Set "max_prepared_transactions" to a nonzero value.\n',
            ]
        if name == "update" and ref[413] == "DETAIL:  Failing row contains (2, 117, b, 7, 2).\n":
            alternative = "DETAIL:  Failing row contains (6, 125, b, 9, 6).\n"
            if alternative in got:
                ref[413] = alternative
        for line, count, body in PLANS.get(name, []):
            i = line - 1 + sum(delta for _, delta in shifts)
            end = i + count + 3
            if ref[i].strip() != "QUERY PLAN" or ref[end - 1] != f"({count} rows)\n":
                return False
            if ref[i:end] == got[i:end]:
                continue
            nodes = body.splitlines()
            width = max(map(len, nodes)) + 1
            block = ["QUERY PLAN".center(width), "-" * width, *nodes, f"({len(nodes)} rows)"]
            ref[i:end] = [s + "\n" for s in block]
            shifts.append((line, len(nodes) - count))
        if name == "insert_conflict":
            if not ref[248].startswith("explain (costs off, format json) "):
                return False
            old_length = len(ref)
            canonical_plan(ref)
            canonical_plan(got)
            shifts.append((250, len(ref) - old_length))
        for line, count, sql in UNORDERED.get(name, []):
            i = line - 1 + sum(delta for start, delta in shifts if start < line)
            if ref[i - 3] != sql + "\n" or ref[i + count] != f"({count} rows)\n":
                return False
            for lines in (ref, got):
                lines[i:i + count] = sorted(lines[i:i + count])
        return ref == got
    except (ValueError, IndexError):
        return False


def check_results(expected_dir, output_dir, schedule, passed, failed, returncode):
    names = [name for line in schedule.read_text().splitlines() if line.startswith("test:")
             for name in line.split()[1:]]
    if not names or sorted(names) != sorted(t["name"] for t in passed + failed):
        return 1
    if returncode != int(bool(failed)):
        return 1
    summary = {"strict": [t["name"] for t in passed], "adapted": [], "failed": []}
    for test in failed:
        name = test["name"]
        filename = name + ".out"
        expected = (expected_dir / filename).read_bytes().decode("utf-8")
        result = output_dir / "results" / filename
        if not result.is_file():
            summary["failed"].append(name)
            continue
        actual = result.read_bytes().decode("utf-8", errors="surrogateescape")
        summary["adapted" if matches(name, expected, actual) else "failed"].append(name)
    (output_dir / "seekdb-summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"[core-compat] {summary}")
    return int(bool(summary["failed"]))
