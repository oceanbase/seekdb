"""Compare hot PL/pgSQL calls in disposable databases with PL/pgSQL installed.

Each argument names a libpq service. The first service is the reference.
Use .pgpass for credentials. Requires psql and permission to create routines.
"""

import argparse
import os
import random
import secrets
import statistics
import subprocess
from contextlib import ExitStack, contextmanager


@contextmanager
def connect(service):
    env = dict(os.environ, PGSERVICE=service, LC_ALL="C")
    with subprocess.Popen(
        ["psql", "-XAtqw", "-v", "ON_ERROR_STOP=1"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env,
    ) as proc:
        def run(sql):
            proc.stdin.write(sql + "\n\\echo end_of_result\n")
            proc.stdin.flush()
            rows = []
            for line in proc.stdout:
                if line == "end_of_result\n":
                    return rows
                rows.append(line.rstrip("\n"))
            raise RuntimeError(f"{service} failed executing {sql}")

        try:
            yield run
        finally:
            proc.stdin.close()


def prepare(run, prefix):
    run(f"""
CREATE TABLE {prefix}_sink(total bigint);
INSERT INTO {prefix}_sink VALUES(-1);
CREATE PROCEDURE {prefix}_sum(n int) LANGUAGE plpgsql AS $$
DECLARE s bigint := 0;
BEGIN
    FOR i IN 1..n LOOP s := s+i; END LOOP;
    UPDATE {prefix}_sink SET total=s;
END $$;
CREATE PROCEDURE {prefix}_copy(n int) LANGUAGE plpgsql AS $$
DECLARE s int := 0;
BEGIN
    FOR i IN 1..n LOOP s := i; END LOOP;
    UPDATE {prefix}_sink SET total=s;
END $$;
CREATE FUNCTION {prefix}_inc(v int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN v+1; END $$;
""")


def cleanup(run, prefix):
    run(f"""
DROP FUNCTION {prefix}_inc(int);
DROP PROCEDURE {prefix}_copy(int);
DROP PROCEDURE {prefix}_sum(int);
DROP TABLE {prefix}_sink;
""")


def measure(run, prefix, case):
    kind, n = case
    call = kind in ("sum", "copy")
    if call:
        # Discard the previous result so a missing write cannot pass verification.
        run(f"UPDATE {prefix}_sink SET total=-1;")
        sql = f"CALL {prefix}_{kind}({n});"
        expected = n * (n + 1) // 2 if kind == "sum" else n
    else:
        expr = f"{prefix}_inc(i)" if kind == "row" else "i+1"
        sql = f"SELECT sum({expr}) FROM generate_series(1,{n}) t(i);"
        expected = n * (n + 3) // 2
    rows = run(f"\\timing on\n{sql}\n\\timing off")
    if not rows or not rows[-1].startswith("Time: "):
        raise RuntimeError((sql, rows))
    elapsed = float(rows.pop().split()[1])
    if call:
        if rows:
            raise AssertionError((sql, rows))
        rows = run(f"SELECT total FROM {prefix}_sink;")
    if rows != [str(expected)]:
        raise AssertionError((sql, expected, rows))
    return elapsed


def compare(clients, cases, rounds, seed):
    rng = random.Random(seed)
    reference = next(iter(clients))
    prefix = "plbench_" + secrets.token_hex(5)
    samples = {(key, case): [] for key in clients for case in cases}
    with ExitStack() as fixtures:
        for key, run in clients.items():
            prepare(run, prefix)
            fixtures.callback(cleanup, run, prefix)
        for trial in range(-1, rounds):
            for case in rng.sample(cases, len(cases)):
                order = rng.sample(list(clients), len(clients))
                # Reverse the second pass to balance order within each round.
                for key in order + order[::-1]:
                    elapsed = measure(clients[key], prefix, case)
                    if trial >= 0:
                        samples[key, case].append(elapsed)
                        print("sample", trial, key, *case, elapsed, flush=True)
    paired = {
        key: [statistics.mean(times[i:i + 2]) for i in range(0, len(times), 2)]
        for key, times in samples.items()
    }
    for (key, case), times in paired.items():
        wins = sum(t < ref for t, ref in zip(times, paired[reference, case]))
        print("median_ms", key, *case, statistics.median(times),
              "wins", f"{wins}/{rounds}" if key != reference else "reference")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("services", nargs="+")
    parser.add_argument("--rounds", type=int, default=11)
    parser.add_argument("--seed", type=int, default=703)
    parser.add_argument("--loops", type=int, nargs="+", default=[0, 1000, 10000, 100000])
    parser.add_argument("--controls", action="store_true", help="include copy, row calls and plain SQL")
    args = parser.parse_args()
    if args.rounds < 1 or len(set(args.services)) != len(args.services):
        parser.error("specify positive rounds and distinct services")
    if len(set(args.loops)) != len(args.loops) or not all(0 <= n <= 2147483647 for n in args.loops):
        parser.error("loop counts must be distinct nonnegative int4 values")
    cases = [("sum", n) for n in args.loops]
    if args.controls:
        cases.extend([("copy", 100000), ("row", 1000), ("sql", 1000)])
    with ExitStack() as stack:
        compare({key: stack.enter_context(connect(key)) for key in args.services},
                cases, args.rounds, args.seed)
