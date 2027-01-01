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

"""Compare two local Linux servers with identical json_gin_bench fixtures.

Use dedicated instances with no other sessions. Supply database connection
strings in baseline and candidate order, followed by the two server PIDs.
The client checks both plans and results. Run the full read benchmark first
to verify ID lists and multiplicities. This timing pass measures counts
and optionally the first dense hit. With --postgres-baseline, pass the
PostgreSQL postmaster PID first and the SeekDB PID second.
"""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import statistics
import subprocess
import time

from json_gin_bench import PREDICATES, SETUP, expected


class Session:
    def __init__(self, process, pid):
        self.process = process
        self.tasks = Path(f"/proc/{pid}/task")
        if self.send(SETUP + "SET enable_seqscan=off; SELECT 1;") != ["1"]:
            raise ValueError("Failed to set up the benchmark connection")
        self.thread = self.client_thread()

    def client_thread(self):
        threads = [t for t in self.tasks.iterdir() if (t / "comm").read_text().strip() == "seekdb-client"]
        if len(threads) != 1:
            raise ValueError(f"Expected one SQL client under {self.tasks}, found {len(threads)}")
        return threads[0]

    def send(self, sql):
        self.process.stdin.write(sql + "\n\\echo done\n")
        self.process.stdin.flush()
        rows = []
        for line in self.process.stdout:
            if line.rstrip() == "done":
                return rows
            rows.append(line.rstrip())
        raise ValueError("psql stopped during the trial")

    def cpu(self):
        return int((self.thread / "schedstat").read_text().split()[0])

    def measure(self, sql, result):
        cpu = self.cpu()
        start = time.perf_counter_ns()
        rows = self.send(sql)
        wall = time.perf_counter_ns() - start
        cpu = self.cpu() - cpu
        if rows != [str(result)]:
            raise ValueError(f"Expected {result}, got {rows} for {sql}")
        return {"cpu_ms": cpu / 1e6, "elapsed_ms": wall / 1e6}


class PostgresSession(Session):
    def client_thread(self):
        # PostgreSQL serves the connection in a dedicated backend process.
        pid, = self.send("SELECT pg_backend_pid();")
        backend = Path("/proc") / str(int(pid))
        status = (backend / "status").read_text().splitlines()
        parent = next(line.split()[1] for line in status if line.startswith("PPid:"))
        if parent != self.tasks.parent.name:
            raise ValueError("The backend does not belong to the supplied postmaster")
        return backend


def trial(sessions, name, sql, answer, rounds):
    samples = [[], []]
    for session in sessions:
        plan = session.send("EXPLAIN (COSTS OFF) " + sql)
        if not any("Bitmap Index Scan on ix" in line for line in plan):
            raise ValueError(f"Expected an index scan for {name}, got {plan}")
        session.measure(sql, answer)
    for _ in range(rounds):
        for i in (0, 1, 1, 0):
            samples[i].append(sessions[i].measure(sql, answer))
    for session in sessions:
        if session.thread != session.client_thread():
            raise ValueError("The SQL client thread changed during measurement")
    result = {}
    for version, times in zip(("before", "after"), samples):
        result[version] = {
            "median": {field: statistics.median(t[field] for t in times) for field in times[0]},
            "samples": times,
        }
    return result


def compare(sessions, rows, rounds):
    results = {}
    for name, ids in expected(rows).items():
        sql = f"SELECT count(*) FROM gin_docs WHERE {PREDICATES[name]};"
        results[name] = trial(sessions, name, sql, len(ids), rounds)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--psql", default="psql")
    parser.add_argument("--database", nargs=2, required=True)
    parser.add_argument("--pid", nargs=2, type=int, required=True)
    parser.add_argument("--rows", type=int, default=1_000_000)
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--first", action="store_true",
                        help="also measure LIMIT 1 on the dense status predicate")
    parser.add_argument("--postgres-baseline", action="store_true",
                        help="measure the first connection using a PostgreSQL backend")
    args = parser.parse_args()
    if args.rows < 17 or args.rounds < 1 or args.pid[0] == args.pid[1]:
        parser.error("use distinct servers, at least 17 rows and a positive number of rounds")
    with ExitStack() as stack:
        sessions = []
        for dsn, pid in zip(args.database, args.pid):
            command = [args.psql, "-XwqAt", "-v", "ON_ERROR_STOP=1", "-d", dsn, "-f", "-"]
            process = stack.enter_context(subprocess.Popen(
                command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True))
            session = PostgresSession if args.postgres_baseline and not sessions else Session
            sessions.append(session(process, pid))
        result = {"rows": args.rows, "rounds": args.rounds,
                  "counts": compare(sessions, args.rows, args.rounds)}
        if args.first:
            # The fixture is loaded in signed key order. Verify the first
            # physical hit as well as checking all matching IDs in the read phase.
            sql = f"SELECT id FROM gin_docs WHERE {PREDICATES['common']} LIMIT 1;"
            result["first"] = trial(sessions, "first", sql, expected(args.rows)["common"][0], args.rounds)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
