"""Linux smoke benchmark for a release binary and its adjacent plugins (psql required)."""
import argparse
import os
from pathlib import Path
import shutil
import socket
import statistics
import subprocess
import tempfile
import time
from contextlib import ExitStack, contextmanager


@contextmanager
def server(binary, data):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = str(listener.getsockname()[1])
    env = dict(os.environ, SEEKDB_ROOT_PASSWORD="", SEEKDB_PLUGIN_DIR=str(data / "plugins"))
    proc = subprocess.Popen([binary, "--port=" + port], cwd=data, env=env)
    try:
        for _ in range(1200):
            if proc.poll() is not None:
                raise RuntimeError("server exited")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except OSError:
                time.sleep(0.05)
        def run(sql):
            result = subprocess.run(
                ["psql", "-XAtqw", "-v", "ON_ERROR_STOP=1", "-h", "127.0.0.1",
                 "-p", port, "-U", "root", "-d", "test"],
                env=dict(os.environ, LC_ALL="C"), text=True, input=sql, capture_output=True, timeout=180)
            if result.returncode:
                raise RuntimeError(result.stderr)
            return result.stdout.splitlines()
        yield run
        print(next(x for x in Path(f"/proc/{proc.pid}/status").read_text().splitlines()
                   if x.startswith("VmHWM")))
    finally:
        proc.terminate()
        proc.wait(timeout=20)


def measure(run, name, sql, expected, repeats=5):
    output = run("\\timing on\n" + (sql + ";\n") * repeats)
    times = [float(line.split()[1]) for line in output if line.startswith("Time:")]
    rows = [line for line in output if not line.startswith("Time:")]
    if len(times) != repeats or rows != ([expected] * repeats if expected else []):
        raise AssertionError((name, output[:12]))
    print(name, statistics.median(times), "ms", times, flush=True)


def bench(binary, data):
    with server(binary, data) as run:
        shutil.copytree(binary.parent / "plugins/plpgsql", data / "plugins/plpgsql")
        measure(run, "install", "CREATE EXTENSION plpgsql", "", 1)
        run("""
CREATE FUNCTION plus1(v int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN v+1; END $$;
CREATE FUNCTION spin() RETURNS int LANGUAGE plpgsql AS $$
BEGIN FOR i IN 1..100 LOOP NULL; END LOOP; RETURN 100; END $$;
CREATE FUNCTION lookup1(v int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN (SELECT v+1); END $$;
CREATE FUNCTION seq1() RETURNS SETOF int LANGUAGE plpgsql AS $$
BEGIN RETURN QUERY SELECT i FROM generate_series(1,4096) t(i); END $$;
CREATE FUNCTION recursive_sum(v int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN CASE WHEN v=0 THEN 0 ELSE v+recursive_sum(v-1) END; END $$;
CREATE FUNCTION recover1() RETURNS int LANGUAGE plpgsql AS $$
BEGIN PERFORM recursive_sum(2); RAISE EXCEPTION 'rollback';
EXCEPTION WHEN raise_exception THEN RETURN 7; END $$;
""")
        measure(run, "scalar100", "SELECT sum(plus1(i)) FROM generate_series(1,100) t(i)", "5150")
        measure(run, "loop100", "SELECT spin()", "100")
        measure(run, "spi", "SELECT lookup1(41)", "42")
        measure(run, "set4096", "SELECT sum(v) FROM seq1() t(v)", "8390656")
        measure(run, "nested", "SELECT recursive_sum(4)", "10")
        measure(run, "recover", "SELECT recover1()", "7")
    with server(binary, data) as run:
        measure(run, "restart", "SELECT plus1(41)", "42", 1)
        measure(run, "warm", "SELECT plus1(41)", "42")
    files = [p for cache in data.rglob("wasmtime") for p in cache.rglob("*") if p.is_file()]
    print("cache files", len(files), "cache bytes", sum(p.stat().st_size for p in files))


def set_samples(run):
    # Alternate SQL and function order, excluding three warm-up cycles.
    queries = (
        "SELECT sum(i) FROM generate_series(1,4096) t(i);",
        "SELECT sum(v) FROM seq1() t(v);",
    )
    order = (0, 1, 1, 0) * 8
    output = run("\\timing on\n" + "\n".join(queries[i] for i in order))
    times = [float(line.split()[1]) for line in output if line.startswith("Time:")]
    rows = [line for line in output if not line.startswith("Time:")]
    if len(times) != len(order) or rows != ["8390656"] * len(order):
        raise AssertionError(output[:12])
    return [[t for i, t in zip(order, times) if i == index][6:] for index in (0, 1)]


def compare_set(native, wasm, previous=None):
    """Time the same function and its SQL control on isolated servers."""
    with ExitStack() as stack:
        servers = {}
        binaries = {"native": native, "wasm": wasm}
        if previous:
            binaries["previous"] = previous
        for label, binary in binaries.items():
            data = Path(stack.enter_context(tempfile.TemporaryDirectory()))
            run = stack.enter_context(server(binary, data))
            if label != "native":
                shutil.copytree(binary.parent / "plugins/plpgsql", data / "plugins/plpgsql")
                run("CREATE EXTENSION plpgsql;")
            run("""
CREATE FUNCTION seq1() RETURNS SETOF int LANGUAGE plpgsql AS $$
BEGIN RETURN QUERY SELECT i FROM generate_series(1,4096) t(i); END $$;
""")
            servers[label] = run

        # Balance time drift across binaries. Only one session runs queries at a time.
        samples = {(label, name): [] for label in servers for name in ("direct", "seq1")}
        order = list(servers)
        for label in (order + order[::-1]) * 2:
            direct, function = set_samples(servers[label])
            samples[label, "direct"].extend(direct)
            samples[label, "seq1"].extend(function)
        medians = {key: statistics.median(times) for key, times in samples.items()}
        for key, times in samples.items():
            print(*key, "median ms", medians[key], "samples", times, flush=True)
        if previous:
            print("Previous / Wasm", medians["previous", "seq1"] / medians["wasm", "seq1"])
        print("Wasm / native", medians["wasm", "seq1"] / medians["native", "seq1"])
        print("Wasm / direct", medians["wasm", "seq1"] / medians["wasm", "direct"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--native", type=Path, help="compare seq1 with a pre-migration release server")
    parser.add_argument("--previous", type=Path, help="include an earlier Wasm server and its plugin")
    args = parser.parse_args()
    if args.previous and not args.native:
        parser.error("--previous requires --native")
    if args.native:
        compare_set(args.native.resolve(), args.binary.resolve(), args.previous and args.previous.resolve())
    else:
        with tempfile.TemporaryDirectory() as directory:
            bench(args.binary.resolve(), Path(directory))
