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
import subprocess

from json_gin_compare import PostgresSession, Session
from json_stream_bench import default_items, workload


def compare(sessions, workloads, rounds):
    order = list(sessions)
    results = {}
    for group in workloads:
        items = default_items(group)
        setup, queries = workload(argparse.Namespace(workload=group, items=items))
        for session in sessions.values():
            session.send("SET enable_seqscan=on;\n" + setup)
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
            session.send("ROLLBACK;")
            if session.thread != session.client_thread():
                raise ValueError("SQL client changed during the run")
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--server", nargs=3, action="append", required=True, metavar=("LABEL", "PID", "DSN"))
    parser.add_argument("--rounds", type=int, default=20)
    groups = ("controls", "chained", "projection", "batch")
    parser.add_argument("--workloads", nargs="+", choices=groups + ("filters", "ranges", "typed"), default=groups)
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
            sessions[label] = cls(process, int(pid))
        print(json.dumps(compare(sessions, args.workloads, args.rounds)))


if __name__ == "__main__":
    main()
