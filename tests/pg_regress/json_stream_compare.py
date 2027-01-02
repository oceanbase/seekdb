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

"""Interleave checked JSON scans across isolated local Linux servers.

Supply each --server as a label, server PID and libpq connection string.
Use the label pg for PostgreSQL and distinct labels for SeekDB builds.
Each SeekDB instance must have just one active SQL client during the run.
"""

import argparse
from contextlib import ExitStack
import json
import os
import subprocess
import time

from json_gin_compare import PostgresSession, Session
from json_stream_bench import default_items, storage_workload, workload


def selection_workload():
    """Read and filter a stored array of objects, then consume a selected member."""
    rows, items = 32, 256
    doc = json.dumps([{"n": i, "tag": "sale"} for i in range(items)])
    setup = f"""BEGIN;
CREATE TABLE json_selection(doc jsonb, path jsonpath);
INSERT INTO json_selection SELECT '{doc}'::jsonb, '$[*]?(@.n >= 128)'::jsonpath
FROM generate_series(1,{rows}) s(i);
"""
    queries = {
        "wildcard": ("SELECT sum((jsonb_path_query_array(doc,'$[*]')->127->>'n')::int) FROM json_selection", rows * 127),
        "stored": ("SELECT sum((jsonb_path_query_array(doc,path)->0->>'n')::int) FROM json_selection", rows * 128),
        "dense": ("SELECT sum((jsonb_path_query_array(doc,'$[*]?(@.n > 0)')->128->>'n')::int) FROM json_selection", rows * 129),
        "rare": ("SELECT sum((jsonb_path_query_array(doc,'$[*]?(@.n == 254)')->0->>'n')::int) FROM json_selection", rows * 254),
        "empty": ("SELECT sum(jsonb_array_length(jsonb_path_query_array(doc,'$[*]?(@.n < 0)'))) FROM json_selection", 0),
    }
    return setup, queries, "DROP TABLE json_selection;"


def subtree_workload():
    """Consume binary subtrees through a second path or field lookup."""
    n = 512
    total = n * (n + 1) // 2
    setup = f"""BEGIN;
CREATE TABLE json_subtrees(doc jsonb, path jsonpath);
INSERT INTO json_subtrees
SELECT jsonb_build_object('a', jsonb_build_array(
    jsonb_build_object('n', i, 'pad', repeat('x', 1024)))), '$.a[0]'::jsonpath
FROM generate_series(1,{n}) s(i);
"""
    queries = {
        "field": ("SELECT sum((doc->'a'->0->>'n')::int) FROM json_subtrees", total),
        "stored": ("SELECT sum((jsonb_path_query_first(doc,path)->>'n')::int) FROM json_subtrees", total),
        "wildcard": ("SELECT sum((jsonb_path_query_first(doc,'$.a[*]')->>'n')::int) FROM json_subtrees", total),
        "filter": ("SELECT sum((jsonb_path_query_first(doc,'$.a[*]?(@.n>0)')->>'n')::int) FROM json_subtrees", total),
        "nested": ("SELECT sum(jsonb_path_query_first(jsonb_path_query_first(doc,path),'$.n')::int) FROM json_subtrees", total),
    }
    return setup, queries, "DROP TABLE json_subtrees;"


def encoding_workload():
    """Parse stored, row-dependent text. Vary the number and depth of siblings."""
    rows = 1024
    setup = "BEGIN;\n"
    queries, tables = {}, []
    for name, suffix in (
        ("small", '{"n":1}'),
        ("duplicate", '{"n":false,"m":123,"n":2,"m":null}'),
        ("wide", ",".join(str(i) for i in range(256))),
        ("deep", "[" * 96 + "true" + "]" * 96),
    ):
        table = f"json_encode_{name}"
        tables.append(table)
        setup += f"""CREATE TABLE {table}(raw text);
INSERT INTO {table} SELECT '[' || i::text || ',{suffix}]' FROM generate_series(1,{rows}) s(i);
"""
        queries[name] = (f"SELECT sum((raw::jsonb->>0)::int) FROM {table}", rows * (rows + 1) // 2)
    return setup, queries, "DROP TABLE " + ", ".join(tables) + ";"


def construction_workload():
    """Build from stored typed values. Consume a selected result from every row."""
    n = 2048
    setup = f"""BEGIN;
CREATE TABLE json_inputs(i int, k text, v text, b boolean);
INSERT INTO json_inputs SELECT i, 'n', 'abc', i%2 = 0 FROM generate_series(1,{n}) s(i);
"""
    total = n * (n + 1) // 2
    queries = {
        "integer": ("SELECT sum(i) FROM json_inputs", total),
        "object": ("SELECT sum((jsonb_build_object(k,i)->>'n')::int) FROM json_inputs", total),
        "duplicate": ("SELECT sum((jsonb_build_object('n',-i,'v',v,k,i,'b',b)->>'n')::int) FROM json_inputs", total),
        "array": ("SELECT sum((jsonb_build_array(v,b,NULL,i)->>3)::int) FROM json_inputs", total),
    }
    return setup, queries, "DROP TABLE json_inputs;"


def ordering_workload():
    """Compare stored documents after a common prefix, including equal decimals."""
    rows = 1024
    groups = 128
    setup = f"""BEGIN;
CREATE TABLE json_order_sample(id int, a jsonb, b jsonb);
INSERT INTO json_order_sample
SELECT i,
       jsonb_build_object('a',jsonb_build_array(0,1,2,3,4,5),'b',jsonb_build_object('p',i%{groups})),
       jsonb_build_object('a',jsonb_build_array(0,1,2,3,4,5),'b',jsonb_build_object('p',(i%{groups}+i%2)::numeric(10,2)))
FROM generate_series(1,{rows}) s(i);
"""
    ordered = sorted(range(1, rows + 1), key=lambda i: (i % groups, i))
    queries = {
        "cmp": ("SELECT sum(jsonb_cmp(a,b)) FROM json_order_sample", -(rows // 2)),
        "equal": ("SELECT count(*) FROM json_order_sample WHERE a=b", rows // 2),
        "less": ("SELECT count(*) FROM json_order_sample WHERE a<b", rows // 2),
        "sort": ("SELECT sum(id) FROM (SELECT id FROM json_order_sample ORDER BY a,id LIMIT 128) s",
                 sum(ordered[:128])),
        "group": ("SELECT count(*) FROM (SELECT a FROM json_order_sample GROUP BY a) s", groups),
    }
    return setup, queries, "DROP TABLE json_order_sample;"


def sparse_tables(rows):
    for width in (0, 64, 256):
        name = f"json_scan_{width}"
        unused = "".join(f" spare{n} int," for n in range(width))
        create = f"CREATE TABLE {name}(id int PRIMARY KEY,{unused} doc jsonb, path jsonpath);"
        insert = f"""INSERT INTO {name} (id, doc, path)
SELECT i, jsonb_build_object('n', i), '$.n'::jsonpath FROM generate_series(1,{rows}) s(i);"""
        yield width, name, create, insert


def sparse_workload(*, prior_schema=False):
    """Separate pending row visibility from the cost of private catalog writes."""
    ddl = []
    writes = []
    queries = {}
    tables = []
    rows = 2048
    for width, name, create, insert in sparse_tables(rows):
        tables.append(name)
        ddl.append(create)
        writes.append(insert)
        for label, expr in (
            ("member", "(doc->>'n')::int"),
            ("stored", "jsonb_path_query_first(doc,path)::int"),
        ):
            queries[f"{width}_{label}"] = (f"SELECT sum({expr}) FROM {name}", rows * (rows + 1) // 2)
    if prior_schema:
        statements = [*ddl, "COMMIT;", "BEGIN;", *writes]
    else:
        statements = [sql for pair in zip(ddl, writes) for sql in pair]
    return "\n".join(["BEGIN;", *statements, ""]), queries, "DROP TABLE " + ", ".join(tables) + ";"


def sparse_writes(sessions, rounds):
    """Time the insert alone. Validate each result before rolling it back."""
    order = list(sessions)
    rows = 2048
    results = {}
    for width, name, create, insert in sparse_tables(rows):
        def measure(session):
            session.send("BEGIN; " + create)
            try:
                cpu = session.cpu()
                start = time.perf_counter_ns()
                session.send(insert)
                elapsed = time.perf_counter_ns() - start
                cpu = session.cpu() - cpu
                actual = session.send(
                    f"SELECT count(*), sum(jsonb_path_query_first(doc,path)::int) FROM {name};"
                )
                if actual != [f"{rows}|{rows * (rows + 1) // 2}"]:
                    raise ValueError(f"Unexpected insert result for {name}: {actual}")
                return {"cpu_ms": cpu / 1e6, "elapsed_ms": elapsed / 1e6}
            finally:
                session.send("ROLLBACK;")

        samples = {label: [] for label in order}
        for session in sessions.values():
            measure(session)
        for _ in range(rounds):
            for label in order + order[::-1]:
                samples[label].append(measure(sessions[label]))
        results[f"sparse_insert-{width}"] = samples
    return results


def compare(sessions, workloads, rounds):
    order = list(sessions)
    results = {}
    for group in workloads:
        cleanup = "ROLLBACK;"
        if group == "sparse_insert":
            results.update(sparse_writes(sessions, rounds))
            continue
        if group in ("sparse_tx", "sparse_dml"):
            setup, queries, drop = sparse_workload(prior_schema=group == "sparse_dml")
            setup += "SET LOCAL work_mem = '64kB';"
            if group == "sparse_dml":
                cleanup += drop
        elif group in ("committed", "isolated", "entropy", "sparse", "ordering", "construction", "encoding", "subtree", "selection", "scan"):
            if group == "scan":
                # 16384 stored rows, with the same SQL and schema as committed-many.
                setup, queries, drop = storage_workload(64, many_only=True)
            elif group == "selection":
                setup, queries, drop = selection_workload()
            elif group == "subtree":
                setup, queries, drop = subtree_workload()
            elif group == "encoding":
                setup, queries, drop = encoding_workload()
            elif group == "construction":
                setup, queries, drop = construction_workload()
            elif group == "ordering":
                setup, queries, drop = ordering_workload()
            elif group == "sparse":
                setup, queries, drop = sparse_workload()
            else:
                setup, queries, drop = storage_workload(
                    default_items("storage"), large_only=group == "isolated", entropy=group == "entropy",
                )
            setup += "COMMIT; BEGIN; SET LOCAL work_mem = '64kB';"
            cleanup += drop
        else:
            items = default_items(group)
            setup, queries = workload(argparse.Namespace(workload=group, items=items))
        with ExitStack() as fixtures:
            for session in sessions.values():
                session.send("SET enable_seqscan=on;\n" + setup)
                fixtures.callback(session.send, cleanup)
            for name, (query, answer) in queries.items():
                sql = query + ";"
                samples = {label: [] for label in order}
                for session in sessions.values():
                    session.measure(sql, answer)
                for _ in range(rounds):
                    for label in order + order[::-1]:
                        samples[label].append(sessions[label].measure(sql, answer))
                results[f"{group}-{name}"] = samples
        for session in sessions.values():
            if session.thread != session.client_thread():
                raise ValueError("SQL client changed during the run")
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--server", nargs=3, action="append", required=True, metavar=("LABEL", "PID", "DSN"))
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--sql-cpu", type=int, help="pin only each SQL serving thread to this Linux CPU")
    groups = ("controls", "chained", "projection", "batch")
    parser.add_argument(
        "--workloads", nargs="+", choices=groups + ("filters", "first", "ranges", "typed", "storage", "committed", "isolated", "entropy", "sparse", "sparse_tx", "sparse_dml", "sparse_insert", "ordering", "construction", "encoding", "subtree", "selection", "scan"),
        default=groups, help="committed, isolated, entropy, ordering, construction, encoding, subtree, selection, scan, sparse and sparse_dml create and drop persistent fixtures in test databases",
    )
    args = parser.parse_args()
    labels, pids, _ = zip(*args.server)
    if (args.rounds < 1 or len(labels) < 2 or len(set(labels)) != len(labels)
            or len(set(pids)) != len(pids) or len(set(args.workloads)) != len(args.workloads)):
        parser.error("use distinct labels, servers and workloads, and a positive round count")
    with ExitStack() as stack:
        sessions = {}
        for label, pid, dsn in args.server:
            command = [args.psql, "-XwqAt", "-v", "ON_ERROR_STOP=1", "-d", dsn, "-f", "-"]
            process = stack.enter_context(subprocess.Popen(
                command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True))
            cls = PostgresSession if label == "pg" else Session
            session = sessions[label] = cls(process, int(pid))
            if args.sql_cpu is not None:
                # These connection-specific threads exit with the psql sessions.
                os.sched_setaffinity(int(session.thread.name), {args.sql_cpu})
        print(json.dumps(compare(sessions, args.workloads, args.rounds)))


if __name__ == "__main__":
    main()
