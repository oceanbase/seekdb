"""Compare PL/pgSQL calls in disposable databases with PL/pgSQL installed.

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


# A scalar loop has no trailing UPDATE. Compare it with the procedure at
# the same input size to separate interpreter work from statement overhead.
LOOPS = {
    "scalar": ("s := s+i;", lambda n: n * (n + 1) // 2),
    "multiply": ("s := s+i*2;", lambda n: n * (n + 1)),
    "mixed": ("s := s+(i%7)*2; s := s-1;", lambda n: sum(2 * (i % 7) - 1 for i in range(1, n + 1))),
    "branch": ("IF i%2=0 THEN s := s+i; ELSE s := s-1; END IF;", lambda n: (n // 2)**2 - n % 2),
    "choose": ("s := s + CASE WHEN i%2=0 THEN 1 ELSE 2 END;", lambda n: (3 * n + 1) // 2),
    "simplecase": ("s := s + CASE i%2 WHEN 0 THEN 1 ELSE 2 END;", lambda n: 2 * n - n // 2),
    "shared": ("s := s + (i%3) + (i%3);", lambda n: 2 * sum(i % 3 for i in range(1, n + 1))),
    "logical": ("IF (i%2=0 OR i%3=0) AND i<=n THEN s := s+1; END IF;", lambda n: n // 2 + n // 3 - n // 6),
    "member": ("IF i%4 IN (1, 3) THEN s := s+1; END IF;", lambda n: (n + 1) // 2),
    "bounds": ("IF i BETWEEN 10 AND n THEN s := s+1; END IF;", lambda n: max(0, n - 9)),
    "distinct": ("IF i%2 IS DISTINCT FROM 1 THEN s := s+1; END IF;", lambda n: n // 2),
    # The third argument would divide by zero on the last iteration.
    "nonnull": ("s := s + coalesce(nullif(i%2, 0), 2, 1/(n-i));", lambda n: n + n // 2),
    "least": ("s := s + least(i, 2);", lambda n: max(0, 2 * n - 1)),
    "widen": ("s := i;", lambda n: n),
}

# Each function computes v+1 through a different sequence of assignments.
ROW_FUNCTIONS = {
    "rowlocal": ("int", "DECLARE x int; BEGIN x := v+1; RETURN x; END"),
    "rowsteps": ("int", "DECLARE x int; y int; BEGIN x := v+1; y := x-1; RETURN y+1; END"),
    "rowwide": ("bigint", "DECLARE x bigint := 1; y bigint; BEGIN y := v+x; RETURN y; END"),
    "rowcast": ("bigint", "BEGIN RETURN v+1; END"),
    "rowif": ("int", "BEGIN IF v>0 THEN RETURN v+1; END IF; RETURN 0; END"),
}

# Keep the total identical while varying entry, binding and repeated execution.
# The identity functions receive i+1 from the caller.
LOCAL_FUNCTIONS = {
    "bare": ("i+1", "BEGIN RETURN v; END"),
    "passarg": ("i+1", "DECLARE x int; BEGIN RETURN v; END"),
    "unused": ("i", "DECLARE x int; BEGIN RETURN v+1; END"),
    "ops10": ("i", """DECLARE x int; BEGIN
        x := v+11; x := x-8; x := x+3; x := x-6; x := x+7;
        x := x-4; x := x+2; x := x-5; x := x+4; RETURN x-3; END"""),
    "repeated": ("i", "DECLARE x int := v-4; BEGIN " + "x := x+1; " * 5 + "RETURN x; END"),
    "innerloop": ("i", "DECLARE x int := v-4; BEGIN FOR i IN 1..5 LOOP x := x+1; END LOOP; RETURN x; END"),
}

# Vary one part of a typed local at a time. The last column is the change
# per non-NULL result, in hundredths for numeric and characters for text.
DECLARED_FUNCTIONS = {
    "numarg": ("numeric", 1000, "BEGIN RETURN v; END", 0),
    "numdecl": ("numeric", 1000, "DECLARE x numeric(8,2); BEGIN RETURN v; END", 0),
    "numplain": ("numeric", 1000, "DECLARE x numeric; BEGIN x := v; RETURN x; END", 0),
    "numcopy": ("numeric", 1000, "DECLARE x numeric(8,2); BEGIN x := v; RETURN x; END", 0),
    "numadd": ("numeric", 1000, "DECLARE x numeric; BEGIN x := v+0.25; RETURN x; END", 25),
    "numtyped": ("numeric", 1000, "DECLARE x numeric(8,2); BEGIN x := v+0.25; RETURN x; END", 25),
    "textarg": ("text", 4000, "BEGIN RETURN v; END", 0),
    "transfer": ("text", 4000, "DECLARE x text; BEGIN x := v; RETURN x; END", 0),
    "concat": ("text", 4000, "DECLARE x text; BEGIN x := v||'!'; RETURN x; END", 1),
    "arrdecl": ("text", 120, "DECLARE a text[]; BEGIN RETURN v; END", 0),
    "arrinit": ("text", 120, "DECLARE a text[] := ARRAY['pre']; BEGIN RETURN v; END", 0),
    "arrset": ("text", 120, "DECLARE a text[] := ARRAY['pre']; BEGIN a[1] := v; RETURN v; END", 0),
    "element": ("text", 120, "DECLARE a text[] := ARRAY['pre']; BEGIN a[1] := v; RETURN a[1]; END", 0),
}

# Separate the number of distinct scalar bindings from the size of the
# routine body. Every inner function still returns v+1 for every input.
CAPACITY_FUNCTIONS = {
    f"distinct{n}": (
        "i",
        f"DECLARE x int := v-{sum(range(1, n + 1)) - 1}; BEGIN\n"
        + "".join(f"    x := x + {i};\n" for i in range(1, n + 1))
        + "    RETURN x; END",
    )
    for n in (16, 32, 40, 80)
}
CAPACITY_FUNCTIONS["longbody"] = (
    "i", "DECLARE x int := v-299; BEGIN\n" + "    x := x + 1;\n" * 300 + "    RETURN x; END"
)

# Hold the number of increments constant while varying the number of calls.
# The initial value compensates for the loop length so every call returns v+1.
LOOP_LENGTHS = (1, 5, 10, 50, 100, 250, 1000, 10000, 100000)
LOOP_FUNCTIONS = {
    f"for{k}": ("i", f"""DECLARE x int := v-{k-1}; BEGIN
        FOR j IN 1..{k} LOOP x := x+1; END LOOP; RETURN x; END""")
    for k in LOOP_LENGTHS
}
INNER_FUNCTIONS = {**LOCAL_FUNCTIONS, **CAPACITY_FUNCTIONS, **LOOP_FUNCTIONS}

# Vary the call site separately from the pure-expression sweep. Direct
# assignment converts the integer result to bigint without an addition.
NESTED_STEPS = {
    "plain": "s := s + (i+1);",
    "nested": "s := s + {prefix}_inc(i);",
    "assign": "s := {prefix}_inc(i);",
    "local": "s := s + {prefix}_rowlocal(i);",
    "double": "s := s + {prefix}_inc(i) + {prefix}_inc(i);",
    "sqlfn": "s := s + {prefix}_sql_inc(i);",
    "separate": "s := s + {prefix}_inc(i); s := s + {prefix}_inc(i);",
    "steps": "s := s + {prefix}_rowsteps(i);",
    **{name: f"s := s + {{prefix}}_{name}_inner({arg});" for name, (arg, _) in INNER_FUNCTIONS.items()},
}

# Keep the six primary cases at the same scale as the executor baseline.
CORE_CASES = [
    ("sum", 100000), ("scalar", 1000000), ("multiply", 100000), ("branch", 40000),
    ("sql", 12000), ("row", 4000),
]

EXECUTOR_CASES = [
    *CORE_CASES,
    ("scan", 4096), ("point", 100), ("nonkey", 10), ("nested", 100), ("recover", 10),
]


def prepare_executor(run, prefix):
    run(f"""
CREATE TABLE {prefix}_input(k int PRIMARY KEY, a int, b int);
INSERT INTO {prefix}_input
SELECT i, i, CASE WHEN i%11=0 THEN NULL ELSE i+3 END FROM generate_series(1,4096) t(i);
PREPARE {prefix}_scan(int) AS
    SELECT sum(a+b) FROM {prefix}_input WHERE a > $1;
""")
    for name, column in (("point", "k"), ("nonkey", "a")):
        run(f"""CREATE FUNCTION {prefix}_{name}(n int) RETURNS bigint LANGUAGE plpgsql AS $$
        DECLARE v int; s bigint := 0;
        BEGIN
          FOR i IN 1..n LOOP
            SELECT a+b INTO v FROM {prefix}_input WHERE {column}=i;
            s := s + coalesce(v, 0);
          END LOOP;
          RETURN s;
        END $$;""")
    run(f"""
CREATE FUNCTION {prefix}_recover(n int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE s bigint := 0;
BEGIN
    FOR i IN 1..n LOOP
      BEGIN
        s := s + 1/(i-i);
      EXCEPTION WHEN division_by_zero THEN
        s := s + i;
      END;
    END LOOP;
    RETURN s;
END $$;
""")


def cleanup_executor(run, prefix):
    run(f"DEALLOCATE {prefix}_scan;")
    for name in ("point", "nonkey", "recover"):
        run(f"DROP FUNCTION {prefix}_{name}(int);")
    run(f"DROP TABLE {prefix}_input;")


def input_sum(first, last):
    return sum(2 * i + 3 for i in range(first, last + 1) if i % 11)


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


def prepare(run, prefix, functions):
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
    # A fully inlined SQL function should cost about the same as plain arithmetic.
    if "sqlfn" in functions:
        run(f"CREATE FUNCTION {prefix}_sql_inc(int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1+1 $$;")
    for name in functions:
        if name in DECLARED_FUNCTIONS:
            ty, _, body, _ = DECLARED_FUNCTIONS[name]
            run(f"CREATE FUNCTION {prefix}_{name}(v {ty}) RETURNS {ty} LANGUAGE plpgsql AS $$ {body} $$;")
            continue
        if name in INNER_FUNCTIONS:
            body = INNER_FUNCTIONS[name][1]
            run(f"CREATE FUNCTION {prefix}_{name}_inner(v int) RETURNS int LANGUAGE plpgsql AS $$ {body} $$;")
        if name in LOOPS or name in NESTED_STEPS:
            step = LOOPS[name][0] if name in LOOPS else NESTED_STEPS[name].format(prefix=prefix)
            run(f"""CREATE FUNCTION {prefix}_{name}(n int) RETURNS bigint LANGUAGE plpgsql AS $$
                DECLARE s bigint := 0;
                BEGIN FOR i IN 1..n LOOP {step} END LOOP; RETURN s; END $$;""")
        else:
            result, body = ROW_FUNCTIONS[name]
            run(f"CREATE FUNCTION {prefix}_{name}(v int) RETURNS {result} LANGUAGE plpgsql AS $$ {body} $$;")


def cleanup(run, prefix, functions):
    for name in functions:
        ty = DECLARED_FUNCTIONS[name][0] if name in DECLARED_FUNCTIONS else "int"
        run(f"DROP FUNCTION {prefix}_{name}({ty});")
        if name in INNER_FUNCTIONS:
            run(f"DROP FUNCTION {prefix}_{name}_inner(int);")
    if "sqlfn" in functions:
        run(f"DROP FUNCTION {prefix}_sql_inc(int);")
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
    elif kind in LOOPS:
        sql = f"SELECT {prefix}_{kind}({n});"
        expected = LOOPS[kind][1](n)
    elif kind == "scan":
        sql = f"EXECUTE {prefix}_scan({n // 2});"
        expected = input_sum(n // 2 + 1, n)
    elif kind in DECLARED_FUNCTIONS:
        ty, _, _, delta = DECLARED_FUNCTIONS[kind]
        rows = range(1, n + 1)
        if ty == "numeric":
            arg = "(i%997)::numeric"
            values = ((i % 997) * 100 + delta if i % 7 else -1 for i in rows)
        else:
            arg = "repeat('x', 16 + i%64) || i::text"
            values = (16 + i % 64 + len(str(i)) + delta if i % 7 else -1 for i in rows)
        expr = f"{prefix}_{kind}(CASE WHEN i%7=0 THEN NULL ELSE {arg} END)"
        term = f"({expr}*100)::int" if ty == "numeric" else f"length({expr})"
        sql = f"SELECT sum(coalesce({term},-1)) FROM generate_series(1,{n}) AS g(i);"
        expected = sum(values)
    elif kind in NESTED_STEPS:
        sql = f"SELECT {prefix}_{kind}({n});"
        expected = n * (n + 3) // 2
        if kind in ("double", "separate"):
            expected *= 2
        elif kind == "assign":
            expected = n + 1 if n else 0
    elif kind in ("point", "nonkey", "recover"):
        sql = f"SELECT {prefix}_{kind}({n});"
        if kind in ("point", "nonkey"):
            expected = input_sum(1, n)
        else:
            expected = n * (n + 1) // 2
    else:
        name = "inc" if kind == "row" else kind
        expr = "i+1" if kind == "sql" else f"{prefix}_{name}(i)"
        sql = f"SELECT sum({expr}) FROM generate_series(1,{n}) t(i);"
        # An empty aggregate returns one SQL NULL, printed as an empty field by psql.
        expected = n * (n + 3) // 2 if n else ""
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


@contextmanager
def fixtures(clients, cases):
    prefix = "plbench_" + secrets.token_hex(5)
    names = {name for name, _ in cases}
    if "local" in names:
        names.add("rowlocal")
    if "steps" in names:
        names.add("rowsteps")
    functions = sorted(names & (LOOPS.keys() | ROW_FUNCTIONS.keys() | NESTED_STEPS.keys() | DECLARED_FUNCTIONS.keys()))
    with ExitStack() as stack:
        for run in clients.values():
            prepare(run, prefix, functions)
            stack.callback(cleanup, run, prefix, functions)
            if any(name == "scan" for name, _ in cases):
                prepare_executor(run, prefix)
                stack.callback(cleanup_executor, run, prefix)
        yield prefix


def compare(clients, cases, rounds, seed):
    rng = random.Random(seed)
    samples = {(key, case): [] for key in clients for case in cases}
    with fixtures(clients, cases) as prefix:
        for trial in range(-1, rounds):
            for case in rng.sample(cases, len(cases)):
                order = rng.sample(list(clients), len(clients))
                # Reverse the second pass to balance order within each round.
                for key in order + order[::-1]:
                    elapsed = measure(clients[key], prefix, case)
                    if trial >= 0:
                        samples[key, case].append(elapsed)
                        print("sample", trial, key, *case, elapsed, flush=True)
    report(samples, next(iter(clients)), rounds)


def compare_first_use(clients, rounds, seed):
    """Use a fresh routine OID for each pass. DDL is outside the timed SQL."""
    rng = random.Random(seed)
    cases = [(name, 1) for name, _ in CORE_CASES]
    samples = {}
    for trial in range(-1, rounds):
        order = [(case, rng.sample(list(clients), len(clients)))
                 for case in rng.sample(cases, len(cases))]
        for direction in (1, -1):
            with fixtures(clients, cases) as prefix:
                for case, keys in order:
                    for key in keys[::direction]:
                        for phase in ("first", "repeat"):
                            elapsed = measure(clients[key], prefix, case)
                            if trial >= 0:
                                label = (f"{phase}_{case[0]}", case[1])
                                samples.setdefault((key, label), []).append(elapsed)
                                print("sample", trial, key, *label, elapsed, flush=True)
    report(samples, next(iter(clients)), rounds)


def report(samples, reference, rounds):
    paired = {
        key: [statistics.mean(times[i:i + 2]) for i in range(0, len(times), 2)]
        for key, times in samples.items()
    }
    for (key, case), times in paired.items():
        wins = sum(t < ref for t, ref in zip(times, paired[reference, case]))
        print("median_ms", key, *case, statistics.median(times),
              "wins", f"{wins}/{rounds}" if key != reference else "reference")


def hot_cases(args, parser):
    if args.profile == "core":
        return [("sum", 0), *CORE_CASES]
    if args.profile == "nested":
        kinds = ("row", "plain", "nested", "assign", "local", "double", "sqlfn")
        return [(kind, size) for kind in kinds for size in (0, 1, 10, 100, 1000)]
    if args.profile == "frames":
        # Compare two calls in one expression with two distinct statements.
        # The row cases run the same inner functions without a PL loop.
        kinds = ("plain", "nested", "local", "steps", "double", "separate", "row", "rowlocal")
        return [(kind, size) for kind in kinds for size in (1000, 10000, 30000)]
    if args.profile == "locals":
        kinds = ("nested", "local", "steps", "rowlocal", *LOCAL_FUNCTIONS)
        return [(kind, 10000) for kind in kinds]
    if args.profile == "declarations":
        return [(name, n) for name, (_, n, _, _) in DECLARED_FUNCTIONS.items()]
    if args.profile == "capacity":
        return [(kind, 150) for kind in CAPACITY_FUNCTIONS]
    if args.profile == "loopwork":
        return [(f"for{k}", 100000 // k) for k in LOOP_LENGTHS]
    if args.profile == "scale":
        # Run complete statements at several sizes. Zero rows do not
        # invoke the scalar function, so include one row separately.
        return [
            (kind, size)
            for kind, sizes in [
                ("sql", (0, 1, 100, 1000, 12000, 100000)),
                ("row", (0, 1, 100, 1000, 4000)),
                ("scalar", (0, 1, 10000, 100000)),
                ("sum", (0, 100000)),
            ]
            for size in sizes
        ]
    loops = args.loops or [0, 1000, 10000, 100000]
    if len(set(loops)) != len(loops) or not all(0 <= n <= 2147483647 for n in loops):
        parser.error("loop counts must be distinct nonnegative int4 values")
    cases = [("sum", n) for n in loops]
    if args.controls:
        cases.extend([("copy", 100000), ("row", 1000), ("sql", 1000)])
    if args.expressions:
        cases.extend(("scalar", n) for n in loops)
        cases.extend((name, 100000 if name == "multiply" else 10000)
                     for name in LOOPS if name != "scalar")
        cases.extend((name, 1000) for name in ROW_FUNCTIONS)
    if args.executor:
        cases.extend(case for case in EXECUTOR_CASES if case not in cases)
    return cases


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("services", nargs="+")
    parser.add_argument("--rounds", type=int, default=11)
    parser.add_argument("--seed", type=int, default=703)
    parser.add_argument("--profile",
                        choices=("core", "first", "scale", "nested", "frames", "locals", "declarations", "capacity", "loopwork"),
                        help="compare hot execution, first use, scaling, nested calls, frames, locals, typed declarations, "
                             "plan capacity or the same loop work split across different numbers of calls")
    parser.add_argument("--loops", type=int, nargs="+")
    parser.add_argument("--controls", action="store_true", help="include copy, row calls and plain SQL")
    parser.add_argument("--executor", action="store_true", help="include common SQL and PL cases, table reads and recovery")
    parser.add_argument("--expressions", action="store_true", help="include pure loops, conditions, casts and row calls with locals")
    args = parser.parse_args()
    if args.rounds < 1 or len(set(args.services)) != len(args.services):
        parser.error("specify positive rounds and distinct services")
    if args.profile and (args.loops or args.controls or args.executor or args.expressions):
        parser.error("--profile selects a fixed set of cases")
    cases = hot_cases(args, parser) if args.profile != "first" else None
    with ExitStack() as stack:
        clients = {key: stack.enter_context(connect(key)) for key in args.services}
        if cases is None:
            compare_first_use(clients, args.rounds, args.seed)
        else:
            compare(clients, cases, args.rounds, args.seed)
