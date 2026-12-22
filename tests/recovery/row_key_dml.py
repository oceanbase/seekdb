"""Compare DML WAL and latency, then verify every table after SIGKILL.

Run with the same two build profiles on a quiet host. Output is JSON Lines.
Each server owns a private temporary cluster. Time excludes setup, LSN reads
and checks. WAL is the difference between two main-log positions.
"""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from time import perf_counter_ns

from native_server import connect, server


def lsn(db):
    position = db.execute("SELECT pg_current_wal_lsn()").fetchone()[0]
    high, low = position.split("/")
    return (int(high, 16) << 32) + int(low, 16)


def measure(db, commands):
    start = lsn(db)
    begin = perf_counter_ns()
    for command in commands:
        db.execute(command)
    elapsed = perf_counter_ns() - begin
    return {"ms": elapsed / 1_000_000, "wal_bytes": lsn(db) - start}


def verify(db, table, rows):
    count, checksum = db.execute(f"SELECT count(*),sum(payload) FROM {table}").fetchone()
    expected = sum(i + 1 for i in range(rows) if i % 32 >= 16)
    if (count, checksum) != (rows // 2, expected):
        raise AssertionError((table, count, checksum, expected))


def exercise(db, table, kind, rows):
    key = {"bigint": "bigint PRIMARY KEY", "text": "text PRIMARY KEY", "hidden": "bigint"}[kind]
    db.execute(f"CREATE TABLE {table}(id {key}, bucket bigint, payload bigint)")
    db.execute(f"CREATE INDEX {table}_bucket ON {table}(bucket)")

    inserts = []
    for start in range(0, rows, 256):
        values = []
        for i in range(start, min(start + 256, rows)):
            value = f"'key{i:013d}'" if kind == "text" else str(i)
            values.append(f"({value},{i % 32},{i})")
        inserts.append(f"INSERT INTO {table} VALUES " + ",".join(values))

    stats = {"insert": measure(db, inserts)}
    if db.execute(f"SELECT count(*),sum(payload) FROM {table}").fetchone() != (rows, rows * (rows - 1) // 2):
        raise AssertionError(f"bad insert into {table}")
    stats["update"] = measure(db, [f"UPDATE {table} SET payload=payload+1"])
    stats["index_update"] = measure(db, [f"UPDATE {table} SET bucket=bucket+1"])
    stats["delete"] = measure(db, [f"DELETE FROM {table} WHERE bucket<=16"])
    verify(db, table, rows)
    return stats


def run(servers, root, rows, trials):
    tables = []
    with ExitStack() as stack:
        clients = []
        for label, binary in servers:
            port = stack.enter_context(server(binary, root / label, "", root / f"{label}.log"))
            clients.append((label, stack.enter_context(connect(port, ""))))
        for trial in range(trials):
            for kind in ("bigint", "text", "hidden"):
                table = f"bench_{kind}_{trial}"
                tables.append(table)
                for label, db in clients:
                    stats = exercise(db, table, kind, rows)
                    print(json.dumps(dict(build=label, key=kind, trial=trial, rows=rows, **stats)), flush=True)
                clients.reverse()

    for label, binary in servers:
        with server(binary, root / label, "", root / f"{label}.log") as port, connect(port, "") as db:
            for table in tables:
                verify(db, table, rows)
            print(json.dumps(dict(build=label, recovered=len(tables))), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--rows", type=int, default=1024)
    parser.add_argument("--trials", type=int, default=3)
    args = parser.parse_args()
    if args.rows <= 0 or args.rows % 32 or args.trials <= 0:
        parser.error("rows must be a positive multiple of 32 and trials must be positive")
    builds = [("current", args.binary.resolve(strict=True))]
    if args.baseline:
        builds.insert(0, ("baseline", args.baseline.resolve(strict=True)))
    with TemporaryDirectory() as directory:
        run(builds, Path(directory), args.rows, args.trials)
