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

"""Time first-row and full scans of the same stored JSONB array with psql."""

import argparse
import base64
import json
import os
import random
import re
import statistics
import subprocess


def default_items(workload):
    if workload == "storage":
        return 8
    if workload in ("wide", "batch"):
        return 256
    if workload in ("projection", "controls", "chained", "typed"):
        return 4096
    return 100000


def storage_workload(items, *, large_only=False, entropy=False, many_only=False):
    def padding(label, length):
        if not entropy or not length:
            return f"repeat('{label}', {length})"
        # A seeded 1 MiB base64 string exceeds the overflow frame budget.
        # Generate it once in the client, outside the timed queries.
        size = 3 * length // 4
        raw = random.Random(190012 + ord(label)).getrandbits(8 * size).to_bytes(size, "little")
        return f"'{base64.b64encode(raw).decode('ascii')}'::text"

    # Keep a fourth column outside every projection. Compare a large
    # selected field with the same padding in an unselected field.
    setup = "BEGIN;\n"
    queries = {}
    tables = []
    for label, size, spare, rows in (
        ("small", 0, 0, items),
        ("large", 1048576, 0, items),
        ("unused", 0, 1048576, items),
        ("many", 0, 0, items * 256),
    ):
        if (large_only and label != "large") or (many_only and label != "many"):
            continue
        name = f"json_storage_{label}"
        tables.append(name)
        setup += f"""CREATE TABLE {name}(id int, doc jsonb, path jsonpath, spare jsonb);
INSERT INTO {name}
SELECT i, jsonb_build_object('n', i, 'pad', {padding('x', size)}),
       '$.n'::jsonpath, to_jsonb({padding('y', spare)}) FROM generate_series(1,{rows}) s(i);
"""
        total = rows * (rows + 1) // 2
        for key, expr in (
            ("id", "id"),
            ("member", "(doc->>'n')::int"),
            ("stored", "jsonb_path_query_first(doc, path)::int"),
            ("constant", "jsonb_path_query_first(doc, '$.n')::int"),
        ):
            queries[f"{label}_{key}"] = (f"SELECT sum({expr}) FROM {name}", total)
        queries[f"{label}_table"] = (
            f"SELECT sum(n) FROM {name} s, LATERAL JSON_TABLE(s.doc, '$' COLUMNS(n int)) jt", total
        )
    return setup, queries, "DROP TABLE " + ", ".join(tables) + ";"


def workload(args):
    """Return the transaction setup and checked queries for repeated or paired runs."""
    setup = f"""BEGIN;
CREATE TABLE json_stream_sample(doc jsonb, path jsonpath);
INSERT INTO json_stream_sample
SELECT jsonb_agg(i ORDER BY i), '$[*]?(@ > 3)'::jsonpath FROM generate_series(1,{args.items}) s(i);
"""
    table = "FROM json_stream_sample s, LATERAL JSON_TABLE(s.doc, '{}' COLUMNS (n int PATH '$')) jt"
    if args.workload == "storage":
        setup, queries, _ = storage_workload(args.items)
    elif args.workload == "first":
        # Hold document I/O fixed across a length control, terminal
        # wildcard and filters matching at different positions.
        setup += """CREATE TABLE json_stream_members(doc jsonb, path jsonpath);
INSERT INTO json_stream_members
SELECT jsonb_build_object('a', jsonb_build_object('n', i)), '$.a.n'::jsonpath
FROM generate_series(1,2048) s(i);
"""
        total = 2048 * 2049 // 2
        queries = {
            "length": ("SELECT jsonb_array_length(doc) FROM json_stream_sample", args.items),
            "wildcard": ("SELECT jsonb_path_query_first(doc, '$[*]') FROM json_stream_sample", 1),
            "exists": ("SELECT jsonb_path_exists(doc, 'strict $[*]') FROM json_stream_sample", "t"),
            "filtered": ("SELECT jsonb_path_query_first(doc, path) FROM json_stream_sample", 4),
            "late": (
                f"SELECT jsonb_path_query_first(doc, '$[*]?(@ == {args.items})') FROM json_stream_sample",
                args.items,
            ),
            "absent": ("SELECT jsonb_path_query_first(doc, '$[*]?(@ < 0)') IS NULL FROM json_stream_sample", "t"),
            "stored": ("SELECT sum(jsonb_path_query_first(doc, path)::int) FROM json_stream_members", total),
            "constant": ("SELECT sum(jsonb_path_query_first(doc, '$.a.n')::int) FROM json_stream_members", total),
        }
    elif args.workload in ("wide", "projection", "batch"):
        # Keep the output and number of visited nodes constant. Only the
        # unselected string grows, by 4 MiB at the default size.
        setup = "BEGIN;\n"
        queries = {}

        def nested_scan(source):
            return (
                f"FROM {source} s, LATERAL JSON_TABLE(s.doc, '$[*]' "
                "COLUMNS(id int, NESTED '$.children[*]' COLUMNS(n int))) jt"
            )

        widths = [("small", 0)]
        if args.workload == "wide":
            widths.append(("wide", 16384))
        # Disjoint id ranges make a wrong rescan visible in the sum.
        count = args.items * (16 if args.workload == "batch" else 1)
        grouping = f"GROUP BY (i - 1) / {args.items}" if args.workload == "batch" else ""
        for name, width in widths:
            source = f"json_stream_{name}"
            setup += f"""CREATE TABLE {source}(doc jsonb);
INSERT INTO {source}
SELECT jsonb_agg(jsonb_build_object('id', i, 'pad', repeat('x', {width}),
                                    'children', jsonb_build_array(jsonb_build_object('n', i))) ORDER BY i)
FROM generate_series(1,{count}) s(i) {grouping};
"""
            scan = nested_scan(source)
            if args.workload == "batch":
                queries["batch_sum"] = ("SELECT sum(id + n) " + scan, count * (count + 1))
                continue
            queries[name + "_length"] = (f"SELECT jsonb_array_length(doc) FROM {source}", args.items)
            queries[name + "_first"] = ("SELECT id, n " + scan + " LIMIT 1", "1|1")
            queries[name + "_sum"] = ("SELECT sum(id + n) " + scan, count * (count + 1))
        if args.workload == "projection":
            # Hold the output cardinality fixed and vary how often the
            # nested path opens. Never construct a padded document here.
            setup += f"""CREATE TABLE json_stream_children(doc jsonb);
INSERT INTO json_stream_children
SELECT jsonb_build_array(jsonb_build_object('id', 1, 'children',
       jsonb_agg(jsonb_build_object('n', i) ORDER BY i)))
FROM generate_series(1,{args.items}) s(i);
"""
            total = args.items * (args.items + 1) // 2
            queries["parent_sum"] = (
                "SELECT sum(id) FROM json_stream_small s, LATERAL JSON_TABLE(s.doc, '$[*]' COLUMNS(id int)) jt",
                total,
            )
            queries["children_sum"] = (
                "SELECT sum(id + n) " + nested_scan("json_stream_children"),
                total + args.items,
            )
    elif args.workload == "typed":
        # Exercise several result types and distinguish absence from JSON null.
        setup = f"""BEGIN;
CREATE TABLE json_stream_events(doc jsonb);
INSERT INTO json_stream_events
SELECT jsonb_agg(jsonb_build_object('id', i, 'ok', i % 2 = 0, 'label', 'event')
    || CASE WHEN i % 3 = 0 THEN '{{"extra":null}}'::jsonb ELSE '{{}}'::jsonb END ORDER BY i)
FROM generate_series(1,{args.items}) s(i);
"""
        scan = " FROM json_stream_events s, LATERAL JSON_TABLE(s.doc, '$[*]' COLUMNS("
        queries = {
            "attributes": (
                "SELECT sum(id), sum(length(label)), count(*) FILTER (WHERE ok)" + scan
                + "id bigint, label text, ok boolean)) jt",
                f"{args.items * (args.items + 1) // 2}|{args.items * 5}|{args.items // 2}",
            ),
            "optional": (
                "SELECT count(extra), count(*) FILTER (WHERE present)" + scan
                + "extra int, present boolean EXISTS PATH '$.extra')) jt",
                f"0|{args.items // 3}",
            ),
        }
    elif args.workload == "chained":
        setup = f"""BEGIN;
CREATE TABLE json_stream_orders(doc jsonb);
INSERT INTO json_stream_orders
SELECT jsonb_agg(jsonb_build_object('order', jsonb_build_object(
    'id', i, 'lines', jsonb_build_array(jsonb_build_object(
        'product', jsonb_build_object('price', i + 1))))) ORDER BY i)
FROM generate_series(1,{args.items}) s(i);
"""
        source = "FROM json_stream_orders s, LATERAL JSON_TABLE(s.doc, '$[*]' "
        queries = {
            "order_ids": (
                "SELECT sum(id) " + source + "COLUMNS(id bigint PATH '$.order.id')) jt",
                args.items * (args.items + 1) // 2,
            ),
            "order_lines": (
                "SELECT sum(id + price) " + source +
                "COLUMNS(id int PATH '$.order.id', NESTED '$.order.lines[*]' "
                "COLUMNS(price int PATH '$.product.price'))) jt",
                args.items * (args.items + 2),
            ),
        }
        for key, threshold in (("half", args.items // 2), ("none", args.items)):
            path = f"$[*]?(@.order.id > {threshold})"
            queries["orders_" + key] = (
                f"SELECT count(*) FROM json_stream_orders s, LATERAL jsonb_path_query(s.doc, '{path}') p(v)",
                args.items - threshold,
            )
            queries["order_sum_" + key] = (
                f"SELECT coalesce(sum(id), 0) FROM json_stream_orders s, LATERAL JSON_TABLE(s.doc, '{path}' "
                "COLUMNS(id int PATH '$.order.id')) jt",
                (args.items - threshold) * (args.items + threshold + 1) // 2,
            )
    elif args.workload == "controls":
        # Measure the text encoding tradeoff and the same arithmetic on
        # ordinary rows. The table scan has a different storage cost.
        setup = f"""BEGIN;
CREATE TABLE input_text(t text);
INSERT INTO input_text
SELECT jsonb_agg(jsonb_build_object('id', i, 'pad', '', 'children',
       jsonb_build_array(jsonb_build_object('n', i))) ORDER BY i)::text
FROM generate_series(1,{args.items}) s(i);
CREATE TABLE plain(id int, n int);
INSERT INTO plain SELECT i, i FROM generate_series(1,{args.items}) s(i);
"""
        queries = {
            "cast": ("SELECT jsonb_array_length(t::jsonb) FROM input_text", args.items),
            "sum": ("SELECT sum(id + n) FROM plain", args.items * (args.items + 1)),
        }
    elif args.workload == "selectivity":
        # Reverse the matching end to measure the cost of a long run
        # of rejected items before or after the first match.
        few = max(1, args.items // 100)
        half = args.items // 2
        queries = {}
        for name, condition, count, total in (
            ("early", f"@ <= {few}", few, few * (few + 1) // 2),
            ("late", f"@ > {args.items - few}", few, few * (2 * args.items - few + 1) // 2),
            ("half", f"@ <= {half}", half, half * (half + 1) // 2),
            ("none", "@ < 0", 0, 0),
        ):
            path = f"$[*]?({condition})"
            source = "FROM json_stream_sample s, LATERAL "
            queries["path_" + name] = (
                f"SELECT count(*) {source}jsonb_path_query(s.doc, '{path}') p(v)",
                count,
            )
            queries["table_" + name] = (
                "SELECT count(*), coalesce(sum(n), 0) " + table.format(path),
                f"{count}|{total}",
            )
    elif args.workload == "members":
        path = "$[last, 0 to last, 1, 1]"
        function = f"jsonb_path_query(s.doc, '{path}')"
        source = "FROM json_stream_sample s, LATERAL "
        single = source + function + " WITH ORDINALITY t(v, n)"
        paired = source + f"ROWS FROM ({function}, generate_series(1, 2)) WITH ORDINALITY t(v, g, n)"
        count = args.items + 3
        queries = {
            "ordinal_first": ("SELECT v, n " + single + " LIMIT 1", f"{args.items}|1"),
            "paired_first": ("SELECT v, g, n " + paired + " LIMIT 1", f"{args.items}|1|1"),
            "ordinal_all": ("SELECT count(*), max(n) " + single, f"{count}|{count}"),
            "paired_all": (
                "SELECT count(*), sum(n), count(g) " + paired,
                f"{count}|{count * (count + 1) // 2}|2",
            ),
        }
    elif args.workload in ("ranges", "nested"):
        setup += """CREATE TABLE json_stream_nested(doc jsonb);
INSERT INTO json_stream_nested
SELECT jsonb_agg(jsonb_build_object('id', i, 'pad', repeat('x', 16384),
                                    'children', jsonb_build_array(jsonb_build_object('n', i))))
FROM generate_series(1,256) s(i);
"""
        path = "$[last, 0 to last, 1, 1]"
        indexed = table.format(path)
        lateral = f"FROM json_stream_sample s, LATERAL jsonb_path_query(s.doc, '{path}') p(v)"
        queries = {
            "table_range_first": ("SELECT n " + indexed + " LIMIT 1", args.items),
            "path_range_first": ("SELECT v " + lateral + " LIMIT 1", args.items),
            "table_range_all": ("SELECT count(*) " + indexed, args.items + 3),
            "path_range_all": ("SELECT count(*) " + lateral, args.items + 3),
            "nested_sum": (
                "SELECT sum(id + n) FROM json_stream_nested s, LATERAL JSON_TABLE(s.doc, '$[*]' "
                "COLUMNS(id int, NESTED '$.children[*]' COLUMNS(n int))) jt",
                256 * 257,
            ),
        }
        if args.workload == "nested":
            queries = {"nested_sum": queries["nested_sum"]}
    else:
        filtered = table.format("$[*]?(@ > 3)")
        lateral = "FROM json_stream_sample s, LATERAL jsonb_path_query(s.doc, s.path) p(v)"
        queries = {
            "table_first": ("SELECT n " + table.format("$[*]") + " LIMIT 1", 1),
            "table_filter_first": ("SELECT n " + filtered + " LIMIT 1", 4),
            "path_target_first": ("SELECT jsonb_path_query(doc, path) FROM json_stream_sample LIMIT 1", 4),
            "path_lateral_first": ("SELECT v " + lateral + " LIMIT 1", 4),
            "table_filter_all": ("SELECT count(*) " + filtered, args.items - 3),
            "path_lateral_all": ("SELECT count(*) " + lateral, args.items - 3),
        }
    return setup + "SET LOCAL work_mem = '64kB';\n", queries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--database", required=True, help="libpq connection for an isolated test database")
    parser.add_argument(
        "--workload",
        choices=("filters", "first", "ranges", "members", "nested", "selectivity", "wide", "projection", "batch", "controls", "chained", "typed", "storage"),
        default="filters",
    )
    parser.add_argument(
        "--items", type=int, help="default 8 for storage, 256 for wide and batch, 4096 for projection, chained, typed and controls, 100000 otherwise"
    )
    parser.add_argument("--query", help="isolate one query by its key in the workload's samples_ms")
    parser.add_argument("--samples", type=int, default=7)
    args = parser.parse_args()
    if args.items is None:
        args.items = default_items(args.workload)
    if args.items < 4 or args.samples < 1:
        parser.error("expected at least four items and one measured sample")

    setup, queries = workload(args)
    if args.query is not None:
        if args.query not in queries:
            parser.error(f"choose a query from {', '.join(queries)} for {args.workload}")
        queries = {args.query: queries[args.query]}
    block = "".join(query + ";\n" for query, _ in queries.values())
    script = setup + "\\timing on\n" + block * (args.samples + 1) + "\\timing off\nROLLBACK;\n"
    result = subprocess.run(
        [args.psql, "-XwqAt", "-v", "ON_ERROR_STOP=1", "-d", args.database, "-f", "-"],
        input=script, env=dict(os.environ, LC_ALL="C"), text=True, stdout=subprocess.PIPE, check=True,
    )
    lines = iter(result.stdout.splitlines())
    samples = {name: [] for name in queries}
    for index in range(args.samples + 1):
        for name, (_, expected) in queries.items():
            row, elapsed = next(lines, None), next(lines, "")
            match = re.fullmatch(r"Time: ([0-9.]+) ms(?: \(.*\))?", elapsed)
            if row != str(expected) or not match:
                raise SystemExit(f"Unexpected {name} sample {index}: {row!r}, {elapsed!r}")
            if index:
                samples[name].append(float(match[1]))
    if next(lines, None) is not None:
        raise SystemExit("Unexpected extra results")
    print(json.dumps({
        "items": args.items,
        "samples_ms": samples,
        "median_ms": {key: statistics.median(values) for key, values in samples.items()},
    }, indent=2))


if __name__ == "__main__":
    main()
