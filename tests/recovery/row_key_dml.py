"""Compare DML WAL and latency, then verify every table after SIGKILL.

Run with the same two build profiles on a quiet host. Output is JSON Lines.
Each server owns a private temporary cluster. Time excludes setup, LSN reads
and checks. WAL is the difference between two main-log positions.
"""

import argparse
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import sys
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


def populate(db, table, kind, rows):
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

    insertion = measure(db, inserts)
    check_initial(db, table, rows)
    return insertion


def check_initial(db, table, rows):
    if db.execute(f"SELECT count(*),sum(payload) FROM {table}").fetchone() != (rows, rows * (rows - 1) // 2):
        raise AssertionError(f"bad insert into {table}")


def exercise(db, table, kind, rows):
    stats = {"insert": populate(db, table, kind, rows)}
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


@contextmanager
def timed_server(binary, directory, log):
    """Expose the server's process CPU clock (all threads) on Linux."""
    if sys.platform != "linux":
        with server(binary, directory, "", log) as port:
            yield port, None
        return

    import ctypes
    from time import clock_gettime_ns

    def children():
        return set(map(int, Path("/proc/thread-self/children").read_text().split()))

    clock_id = ctypes.CDLL(None).clock_getcpuclockid
    clock_id.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
    clock_id.restype = ctypes.c_int
    before = children()
    with server(binary, directory, "", log) as port:
        pid, = children() - before
        clock = ctypes.c_int()
        error = clock_id(pid, ctypes.byref(clock))
        if error:
            raise OSError(error, "cannot access server CPU clock")
        yield port, lambda: clock_gettime_ns(clock.value)


def delete_cpu(servers, root, rows, trials):
    """Time only DELETE using the Linux process clock, including all server threads."""
    from statistics import median

    with ExitStack() as stack:
        clients = []
        for label, binary in servers:
            port, clock = stack.enter_context(timed_server(binary, root / label, root / f"{label}.log"))
            if clock is None:
                raise RuntimeError("--delete-cpu requires Linux")
            clients.append((label, stack.enter_context(connect(port, "")), clock))
        for kind in ("bigint", "text", "hidden"):
            table = f"delete_{kind}"
            samples = {}
            for label, db, _ in clients:
                populate(db, table, kind, rows)
                samples[label] = []
            for trial in range(trials + 2):
                for label, db, clock in clients:
                    db.execute("BEGIN")
                    start = clock()
                    deleted = db.execute(f"DELETE FROM {table} WHERE bucket < 16")
                    elapsed = clock() - start
                    db.execute("ROLLBACK")
                    if deleted.rowcount != rows // 2:
                        raise AssertionError((table, deleted.rowcount))
                    if trial >= 2:
                        samples[label].append(elapsed / 1_000_000)
                clients.reverse()
            for label, db, _ in clients:
                check_initial(db, table, rows)
                times = samples[label]
                print(json.dumps(dict(build=label, key=kind, rows=rows, cpu_ms=times, median=median(times))), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--rows", type=int, default=1024)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--delete-cpu", action="store_true",
                        help="Linux only. Measure repeated DELETE with rollback instead of committed DML and recovery.")
    args = parser.parse_args()
    if args.rows <= 0 or args.rows % 32 or args.trials <= 0:
        parser.error("rows must be a positive multiple of 32 and trials must be positive")
    builds = [("current", args.binary.resolve(strict=True))]
    if args.baseline:
        builds.insert(0, ("baseline", args.baseline.resolve(strict=True)))
    with TemporaryDirectory() as directory:
        benchmark = delete_cpu if args.delete_cpu else run
        benchmark(builds, Path(directory), args.rows, args.trials)
