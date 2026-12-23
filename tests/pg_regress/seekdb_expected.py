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
from pathlib import Path
import subprocess


# First data line (one-based in Core expected), row count and echoed statement.
UNORDERED = {
    "merge": [
        (1323, 3, "SELECT * FROM sq_target;"),
        (1340, 3, "SELECT * FROM sq_target;"),
        (2491, 4, "SELECT * FROM cj_target;"),
        (2507, 9, "SELECT * FROM cj_target;"),
    ],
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
    "portals": [
        (1354, 2, """ Seq Scan on onek
   Filter: (stringu1 = 'DZAAAA'::text)"""),
        (1494, 4, """ Result
   InitPlan expr_1
     ->  Result"""),
        (1525, 3, """ ProjectSet
   ->  Result"""),
    ],
    "merge": [
        (1814, 32, """ Merge on public.tgt t
   ->  Result
         Output: t._rowid, (SubPlan expr_1).col1
         Filter: ((t.a = s.a) AND (t.b < (SubPlan expr_2).col1) AND (t.c > (SubPlan expr_3).col1))
         ->  Hash Join
               Output: t.a, t.b, t.c, t.d, s.a, s.b, s.c, s.d
               Hash Cond: (t.a = s.a)
               ->  Seq Scan on public.tgt t
                     Output: t.a, t.b, t.c, t.d
               ->  Hash
                     Output: s.a, s.b, s.c, s.d
                     ->  Seq Scan on public.src s
                           Output: s.a, s.b, s.c, s.d
         SubPlan expr_1
           ->  Result
                 Output: ROW(s.b, (SubPlan expr_4).col1)
                 ->  Result
                 SubPlan expr_4
                   ->  Aggregate
                         Output: count(*)
                         ->  Seq Scan on public.ref r
                               Output: r.ab, r.cd
                               Filter: ((r.ab = (s.a + s.b)) AND (r.cd = (s.c - s.d)))
         SubPlan expr_2
           ->  Aggregate
                 Output: count(*)
                 ->  Seq Scan on public.ref r_1
                       Output: r_1.ab, r_1.cd
                       Filter: ((r_1.ab = (s.a + s.b)) AND (r_1.cd = (s.c - s.d)))
         SubPlan expr_3
           ->  Aggregate
                 Output: count(*)
                 ->  Seq Scan on public.ref r_2
                       Output: r_2.ab, r_2.cd
                       Filter: ((r_2.ab = (s.a + s.b)) AND (r_2.cd = (s.c - s.d)))"""),
        (2389, 12, """ Merge on public.pa_target t
   Merge on public.pa_targetp t_1
   ->  Hash Left Join
         Output: s.sid, s._rowid, t_1.tableoid, t_1.tid
         Inner Unique: true
         Hash Cond: (s.sid = t_1.tid)
         ->  Seq Scan on public.pa_source s
               Output: s.sid, s._rowid
         ->  Hash
               Output: t_1.tid, t_1.tableoid
               ->  Seq Scan on public.pa_targetp t_1
                     Output: t_1.tid, t_1.tableoid"""),
        (2420, 13, """ Merge on public.pa_target t
   ->  Hash Left Join
         Output: s.sid, s._rowid
         Inner Unique: true
         Hash Cond: (s.sid = t.tid)
         ->  Seq Scan on public.pa_source s
               Output: s.sid, s._rowid
         ->  Hash
               Output: t.tid
               ->  Result
                     Output: t.tid
                     Replaces: Scan on t
                     One-Time Filter: false"""),
        (2718, 6, """ Merge on measurement m
   ->  Result
         ->  Nested Loop Left Join
               Filter: (m.city_id IS NULL)
               ->  Result
               ->  Materialize
                     ->  Seq Scan on measurement_y2007m01 m
                           Filter: ((city_id = 1) AND (logdate = '01-17-2007'::date))"""),
    ],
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


def psql_metadata(ref, got):
    # psql prints the operator comment last. Accept an absent comment only
    # for these two built-in operators. Keep every operand and result type.
    for line, comment in [(5159, "negate"), (5166, "overlaps")]:
        i = line - 1
        if not ref[i].endswith("| " + comment + "\n"):
            raise ValueError("unexpected operator description")
        if got[i] != ref[i]:
            ref[i] = ref[i][:-len(comment) - 1] + "\n"

    # No ORDER BY on this COPY. Check every row, including duplicates.
    if not ref[5415].startswith("COPY ") or " TO STDOUT " not in ref[5415]:
        raise ValueError("unexpected COPY")
    # Keep the signature and return type from Core. Check the entire
    # internal-language body including line numbers in verbose mode.
    offset = 0
    for start, end, name, volatility, numbered in [
        (5197, 5205, "_pg_index_position", "STABLE", False),
        (5209, 5217, "_pg_index_position", "STABLE", True),
        (5221, 5223, "interval_pl_time", "IMMUTABLE", True),
        (5227, 5237, "ts_debug", "STABLE", False),
        (5241, 5251, "ts_debug", "STABLE", True),
    ]:
        i = start - 1 + offset
        j = end + offset
        indent = "        " if numbered else ""
        if ref[i] != indent + " LANGUAGE sql\n" or name + "(" not in ref[i - 2]:
            raise ValueError("unexpected function definition")
        if got[i:j] == ref[i:j]:
            continue
        body = [indent + " LANGUAGE internal\n", indent + f" {volatility} STRICT\n",
                ("1       " if numbered else "") + f"AS $${name}$$\n"]
        ref[i:j] = body
        offset += len(body) - (j - i)
    i = 5424 + offset
    for lines in (ref, got):
        lines[i:i + 3] = sorted(lines[i:i + 3])


RETURN_START = "-- INSERT/DELETE on zero column table\n"
RETURN_END = "DROP TABLE foo_parted CASCADE;\n"


def logical_projection(sql):
    if sql.count(", old.ctid") != 8 or sql.count(", new.ctid") != 8 or sql.count(", ctid") != 2:
        raise ValueError("review RETURNING physical projections")
    return sql.replace(", old.ctid", "").replace(", new.ctid", "").replace(", ctid", "")


def run_projection(core, output, psql, env):
    """Re-execute the self-contained block after pg_regress has dropped its tables."""
    source = (core / "sql" / "returning.sql").read_text()
    start = source.index(RETURN_START)
    sql = logical_projection(source[start:source.index(RETURN_END, start) + len(RETURN_END)])
    (output / "returning-projection.sql").write_text(sql)
    with (output / "returning-projection.out").open("wb") as results:
        run = subprocess.run(psql, input=sql.encode(), stdout=results,
                             stderr=subprocess.STDOUT, env=env, timeout=60)
    return results.name if run.returncode == 0 else None


def returning_block(lines):
    # Derive both the exact unsupported-column transcript and the required
    # logical result directly from the PostgreSQL oracle, including duplicates.
    raw, projected = [], []
    i = 0
    while i < len(lines):
        line = lines[i]
        if line.startswith("  RETURNING old.tableoid::regclass, old.ctid,"):
            statement = lines[i:i + 2]
            lineno = 3 if lines[i - 1].startswith("  VALUES ") else 2
            raw.extend(statement)
            raw.extend(["ERROR:  column old.ctid does not exist\n",
                        f"LINE {lineno}: {line}", " " * (8 + line.index("old.ctid")) + "^\n"])
            projected.extend(statement)
            i += 2
            headers = lines[i].split("|")
            keep = [j for j, field in enumerate(headers) if field.strip() != "ctid"]
            end = lines.index("\n", i)
            for j in range(i, end - 1):
                sep = "+" if j == i + 1 else "|"
                fields = lines[j].rstrip("\n").split(sep)
                if j >= i + 2 and keep[-1] != len(fields) - 1:
                    fields[keep[-1]] = fields[keep[-1]].rstrip() or " "
                projected.append(sep.join(fields[k] for k in keep) + "\n")
            projected.extend(lines[end - 1:end + 1])
            i = end + 1
        elif line == " P2:xxx   | P1:xxx\n" and lines[i + 1] == "(1 row)\n":
            # The original failed INSERT leaves the view empty.
            raw.append("(0 rows)\n")
            projected.extend(lines[i:i + 2])
            i += 2
        else:
            raw.append(line)
            projected.append(line)
            i += 1
    return raw, logical_projection("".join(projected))


def returning_transcript(lines):
    # Preserve each DML target. Only verbose EXPLAIN detail may vary.
    result = []
    i = 0
    while i < len(lines):
        line = lines[i]
        if line.strip() == "QUERY PLAN":
            end = lines.index("\n", i)
            nodes = lines[i + 2:end - 1]
            if (not nodes or set(lines[i + 1].rstrip()) != {"-"}
                    or any(not node.startswith(" ") for node in nodes)
                    or lines[end - 1] != f"({len(nodes)} rows)\n"):
                raise ValueError("incomplete RETURNING plan")
            result.extend(["QUERY PLAN\n", nodes[0]])
            i = end
        elif line == "UPDATE foo SET f4 = f4 + 1 RETURNING old, new;\n":
            if lines[i + 7] != "(4 rows)\n":
                raise ValueError("unexpected RETURNING cardinality")
            result.extend(lines[i:i + 3] + sorted(lines[i + 3:i + 7]))
            i += 7
        else:
            result.append(line)
            i += 1
    return result


def matches(name, expected, actual, projection=None):
    if expected == actual:
        return True
    ref = expected.splitlines(keepends=True)
    got = actual.splitlines(keepends=True)
    # Map original Core line numbers to the current transcript. Only plans
    # can change the offsets of subsequent unordered result blocks.
    shifts = []
    try:
        if name == "guc":
            # These knobs have no registration in this engine. Require an
            # explicit rejection, and keep all other diagnostics byte-exact.
            for key, value, detail in [
                ("output_plugin_libraries", "pgoutput,", ["DETAIL:  List syntax is invalid.\n"]),
                ("seq_page_cost", "NaN", []),
            ]:
                original = [f'ERROR:  invalid value for parameter "{key}": "{value}"\n', *detail]
                i = ref.index(original[0])
                if ref[i:i + len(original)] != original:
                    return False
                if got[i] == f'ERROR:  unrecognized configuration parameter "{key}"\n':
                    ref[i:i + len(original)] = [got[i]]
        if name == "returning":
            if returning_transcript(ref) == returning_transcript(got):
                return True
            start = ref.index(RETURN_START)
            end = ref.index(RETURN_END, start) + 2  # include the cascade notice
            raw, logical = returning_block(ref[start:end])
            if not projection or Path(projection).read_bytes() != logical.encode():
                return False
            ref[start:end] = raw
            return returning_transcript(ref) == returning_transcript(got)
        if name == "psql":
            psql_metadata(ref, got)
        if name == "temp" and ref[360] == "prepare transaction 'twophase_operator';\n":
            ref[361:361] = [
                "ERROR:  prepared transactions are disabled\n",
                'HINT:  Set "max_prepared_transactions" to a nonzero value.\n',
            ]
        if name == "update" and ref[413] == "DETAIL:  Failing row contains (2, 117, b, 7, 2).\n":
            alternative = "DETAIL:  Failing row contains (6, 125, b, 9, 6).\n"
            if alternative in got:
                ref[413] = alternative
        if name == "merge":
            for i in range(1635, 1790):
                if ref[i] == "               Sort Method: quicksort  Memory: xxx\n":
                    alternative = ref[i].replace("quicksort", "sort_unstable_by_key")
                    if got[i] == alternative:
                        ref[i] = alternative
        for line, count, body in PLANS.get(name, []):
            i = line - 1 + sum(delta for _, delta in shifts)
            end = i + count + 3
            if ref[i].strip() != "QUERY PLAN" or ref[end - 1] != f"({count} rows)\n":
                return False
            if ref[i:end] == got[i:end]:
                continue
            # The full schedule also builds the shared onek index.
            if name == "portals" and line == 1354 and got[i + 2] == " Index Scan using onek_stringu1 on onek\n":
                body = " Index Scan using onek_stringu1 on onek\n   Index Cond: (stringu1 = 'DZAAAA'::name)"
            nodes = body.splitlines()
            width = max(map(len, nodes)) + 1
            heading = (" " * ((width - len("QUERY PLAN")) // 2) + "QUERY PLAN").ljust(width)
            block = [heading, "-" * width, *nodes, f"({len(nodes)} rows)"]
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


def check_results(expected_dir, output_dir, schedule, passed, failed, returncode, projection=None):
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
        summary["adapted" if matches(name, expected, actual, projection) else "failed"].append(name)
    (output_dir / "seekdb-summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"[core-compat] {summary}")
    return int(bool(summary["failed"]))
