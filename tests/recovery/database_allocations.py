"""Measure SQL sequence, identity and idle database object costs on private clusters.

Run the same arguments with each release binary, or pass --baseline to interleave
two builds. Output is JSON Lines. SQL time includes network and result transfer.
On Linux cpu_ms counts CPU time across all server threads, including background work.
WAL bytes are main-log LSN deltas. Client statement counts exclude checks and
setup and do not measure internal commits. Every workload is checked after SIGKILL.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier
from time import perf_counter_ns

from native_server import connect, server
from row_key_dml import lsn, timed_server


def report(**fields):
    print(json.dumps(fields), flush=True)


def timed(db, clock, statements, rows, run):
    before = lsn(db)
    initial_cpu = clock() if clock else 0
    start = perf_counter_ns()
    result = run()
    elapsed = perf_counter_ns() - start
    cpu_ms = (clock() - initial_cpu) / 1e6 if clock else None
    return result, dict(rows=rows, statements=statements, ms=elapsed / 1e6, cpu_ms=cpu_ms,
                        rows_per_sec=round(rows * 1e9 / elapsed), wal_bytes=lsn(db) - before)


def sequence(db, port, name, cache, hot, args, clock):
    """Each worker issues the same number of nextval calls and statements."""
    per_worker = args.sequences // args.clients
    count = 1 if hot else args.sequences
    for i in range(count):
        db.execute(f"CREATE SEQUENCE {name}_{i} CACHE {cache}")
    barrier = Barrier(args.clients + 1)

    def worker(client, queries):
        barrier.wait(timeout=60)
        return [(i, client.execute(sql).fetchall()) for i, sql in queries]

    def release():
        barrier.wait(timeout=60)
        return [future.result() for future in futures]

    with ExitStack() as stack, ThreadPoolExecutor(max_workers=args.clients) as pool:
        futures = []
        for worker_id in range(args.clients):
            client = stack.enter_context(connect(port, ""))
            queries = []
            for j in range(per_worker):
                i = 0 if hot else worker_id * per_worker + j
                queries.append((i, f"SELECT nextval('{name}_{i}') FROM generate_series(1,{args.batch})"))
            futures.append(pool.submit(worker, client, queries))
        results, stats = timed(db, clock, args.sequences, args.sequences * args.batch, release)

    values = [[] for _ in range(count)]
    for worker_results in results:
        for i, rows in worker_results:
            if len(rows) != args.batch:
                raise AssertionError((i, len(rows), args.batch))
            values[i].extend(x for x, in rows)
    ends = {}
    for i, issued in enumerate(values):
        seq = f"{name}_{i}"
        if len(issued) != len(set(issued)) or min(issued) != 1:
            raise AssertionError((seq, len(issued), len(set(issued)), min(issued)))
        last, = db.execute(f"SELECT last_value FROM {seq}").fetchone()
        # One cache per session touching the sequence. Prelogging must not
        # appear in last_value, even when this session has never called nextval.
        sessions = args.clients if hot else 1
        expected = sessions * ((len(issued) // sessions + cache - 1) // cache) * cache
        if last != expected or max(issued) > last:
            raise AssertionError((seq, max(issued), last, expected))
        ends[seq] = last
    return ends, dict(cache=cache, clients=args.clients, sequences=count, **stats)


def verify_identity(db, table, rows, upsert):
    actual = db.execute(f"SELECT k,id,hits FROM {table} ORDER BY k").fetchall()
    if len(actual) != rows:
        raise AssertionError((table, rows, len(actual)))
    for k, row in enumerate(actual):
        if upsert and k % 2 == 0:
            expected = (k, k // 2 + 1, 2)
        else:
            expected = (k, k + 1 + (rows // 2 if upsert else 0), 1)
        if row != expected:
            raise AssertionError((table, expected, row))
    return actual[-1][1]


def identity(db, table, kind, cache, args, clock):
    db.execute(f"CREATE TABLE {table}(id bigint GENERATED ALWAYS AS IDENTITY (CACHE {cache}) "
               "PRIMARY KEY, k bigint UNIQUE, hits bigint DEFAULT 1)")
    upsert = kind == "upsert"
    prefix = f"INSERT INTO {table}(k) VALUES "
    values = [f"({i})" for i in range(args.rows)]
    if upsert:
        # Every other input conflicts. The implicit ID is still generated.
        db.execute(prefix + ",".join(values[::2]))
    if kind == "copy":
        payload = "".join(f"{i}\n" for i in range(args.rows)).encode()

        def copy():
            with db.cursor().copy(f"COPY {table}(k) FROM STDIN") as stream:
                stream.write(payload)

        _, stats = timed(db, clock, 1, args.rows, copy)
    else:
        suffix = f" ON CONFLICT(k) DO UPDATE SET hits={table}.hits+1" if upsert else ""
        width = 1 if kind == "insert" else args.batch
        statements = [prefix + ",".join(values[i:i+width]) + suffix
                      for i in range(0, args.rows, width)]

        def insert():
            for sql in statements:
                db.execute(sql)

        _, stats = timed(db, clock, len(statements), args.rows, insert)
    maximum = verify_identity(db, table, args.rows, upsert)
    last, = db.execute(f"SELECT last_value FROM {table}_id_seq").fetchone()
    if last != ((maximum + cache - 1) // cache) * cache:
        raise AssertionError((table, last, maximum, cache))
    return dict(cache=cache, **stats)


def throughput(builds, root, args):
    sequences = {label: {} for label, _ in builds}
    tables = {}
    with ExitStack() as stack:
        connections = []
        for label, binary in builds:
            port, clock = stack.enter_context(timed_server(binary, root / label, root / f"{label}.log"))
            connections.append((label, port, stack.enter_context(connect(port, "")), clock))
        for trial in range(args.trials):
            clients = connections[::-1] if trial % 2 else connections.copy()
            for cache in args.cache:
                if args.case in ("throughput", "sequence"):
                    for kind in ("hot", "independent"):
                        name = f"s_{trial}_{cache}_{kind}"
                        for label, port, db, clock in clients:
                            ends, stats = sequence(db, port, name, cache, kind == "hot", args, clock)
                            sequences[label].update(ends)
                            report(build=label, trial=trial, workload=kind, **stats)
                        clients.reverse()
                if args.case in ("throughput", "identity", "upsert"):
                    kinds = ("upsert",) if args.case == "upsert" else ("insert", "batch", "copy", "upsert")
                    for kind in kinds:
                        table = f"t_{trial}_{cache}_{kind}"
                        tables[table] = (kind == "upsert", cache)
                        for label, _, db, clock in clients:
                            stats = identity(db, table, kind, cache, args, clock)
                            report(build=label, trial=trial, workload=kind, **stats)
                        clients.reverse()

    for label, binary in builds:
        with server(binary, root / label, "", root / f"{label}.log") as port, connect(port, "") as db:
            for name, last in sequences[label].items():
                fresh, = db.execute(f"SELECT nextval('{name}')").fetchone()
                if fresh <= last:
                    raise AssertionError((name, fresh, last))
            for table, (upsert, cache) in tables.items():
                maximum = verify_identity(db, table, args.rows, upsert)
                last = ((maximum + cache - 1) // cache) * cache
                fresh, = db.execute(f"INSERT INTO {table}(k) VALUES (-1) RETURNING id").fetchone()
                if fresh <= last:
                    raise AssertionError((table, fresh, last))
            report(build=label, recovered_sequences=len(sequences[label]), recovered_tables=len(tables))


def footprint(pid, directory):
    # Linux process and disk totals include catalog caches, malloc retention
    # and WAL. They complement the engine tests of live allocator ownership.
    memory = {}
    for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
        field, *values = line.split()
        if field in ("Rss:", "Anonymous:"):
            memory[field[:-1].lower() + "_bytes"] = int(values[0]) * 1024
    files = {"wal": 0, "sstables": 0, "other": 0}
    for path in (directory / "store").rglob("*"):
        try:
            if path.is_file():
                # The tablet store is a single file, and WAL uses a directory.
                group = "sstables" if path.name == "sstables" else path.parent.name
                files[group if group in files else "other"] += path.stat().st_blocks * 512
        except FileNotFoundError:
            pass  # A background compaction reclaimed this file.
    return dict(**memory, disk_bytes=files)


def lifecycle(builds, root, args):
    """Use separate servers to avoid attributing allocator retention to later cases."""
    def children():
        return set(Path("/proc/thread-self/children").read_text().split())

    def check(db, kind, count):
        if kind == "database":
            sql = "SELECT count(*) FROM pg_database WHERE datname LIKE 'idbench%'"
        else:
            sql = "SELECT count(*) FROM pg_class WHERE relname LIKE 'idbench%'"
            if count:
                sql += " AND relkind='S'" if kind == "sequence" else " AND relkind='r'"
        found, = db.execute(sql).fetchone()
        if found != count:
            raise AssertionError((kind, count, found))

    for kind, ddl in (
        ("database", "DATABASE {}"),
        ("table", "TABLE {} (n bigint)"),
        ("sequence", "SEQUENCE {} CACHE 32"),
        ("identity", "TABLE {} (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY)"),
    ):
        count = args.databases if kind == "database" else args.objects
        names = [f"idbench_{i}" for i in range(count)]
        for label, binary in builds:
            directory = root / f"{label}_{kind}"
            log = root / f"{label}_{kind}.log"
            for restart in (False, True):
                original = children()
                with server(binary, directory, "", log) as port, connect(port, "") as db:
                    pid, = children() - original

                    def sample(stage, visible):
                        check(db, kind, visible)
                        report(build=label, workload=kind, stage=stage, objects=count,
                               lsn=lsn(db), **footprint(pid, directory))

                    sample("reopened" if restart else "empty", 0)
                    if restart:
                        continue
                    for name in names:
                        db.execute("CREATE " + ddl.format(name))
                    sample("idle", count)
                    for name in names:
                        if kind == "database":
                            with connect(port, "", name) as client:
                                client.execute("SELECT 1")
                        elif kind == "sequence":
                            db.execute(f"SELECT nextval('{name}')")
                        else:
                            db.execute(f"INSERT INTO {name} DEFAULT VALUES")
                    sample("used", count)
                    for name in names:
                        db.execute(f"DROP {ddl.split()[0]} {name}")
                    sample("dropped", 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--case", choices=("throughput", "sequence", "identity", "upsert", "lifecycle"),
                        default="throughput", help="throughput runs sequence and identity, lifecycle requires Linux")
    parser.add_argument("--databases", type=int, default=32, help="Linux lifecycle mode only")
    parser.add_argument("--objects", type=int, default=256, help="Linux lifecycle mode only")
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--rows", type=int, default=256)
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--sequences", type=int, default=32)
    parser.add_argument("--batch", type=int, default=128)
    parser.add_argument("--cache", type=int, nargs="+", default=[1, 32, 1024])
    args = parser.parse_args()
    if min(args.databases, args.objects, args.rows, args.clients, args.sequences, args.batch, args.trials, *args.cache) <= 0:
        parser.error("all counts must be positive")
    if args.case in ("throughput", "identity", "upsert") and args.rows % 2:
        parser.error("rows must be even for a 50% UPSERT conflict rate")
    if args.case in ("throughput", "sequence") and args.sequences % args.clients:
        parser.error("sequences must be a multiple of clients")
    if len(set(args.cache)) != len(args.cache):
        parser.error("cache sizes must be distinct")
    builds = [("current", args.binary.resolve(strict=True))]
    if args.baseline:
        builds.insert(0, ("baseline", args.baseline.resolve(strict=True)))
    with TemporaryDirectory() as directory:
        benchmark = lifecycle if args.case == "lifecycle" else throughput
        benchmark(builds, Path(directory), args)


if __name__ == "__main__":
    main()
