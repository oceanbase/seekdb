#!/usr/bin/env python3
"""Build and try the math extension on a disposable Linux server."""

import argparse
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
SQL = """
CREATE EXTENSION math;
SELECT add(2, 3), sub(5, 2), in_range(2, 1, 3), add(NULL, 3) AS strict_null;

CREATE TABLE samples (id int PRIMARY KEY, a float8, b float8);
INSERT INTO samples VALUES (1, 12, 5), (2, 3, 9), (3, NULL, 2), (4, 8, 2);
SELECT id, add(a, b) AS total FROM samples;
SELECT id, sub(a, b) AS difference FROM samples;
SELECT id, in_range(a, 3, 8) AS within_bounds FROM samples;
SELECT p.proname, l.lanname, p.probin, p.prosrc
FROM pg_proc p JOIN pg_language l ON p.prolang = l.oid
WHERE p.proname IN ('add', 'sub', 'in_range') ORDER BY p.proname;
"""


def build():
    env = os.environ.copy()
    env.setdefault("CARGO_PROFILE_DEV_DEBUG", "0")
    for manifest, package, profile in [
        ("Cargo.toml", "server", "debug"),
        ("extensions/Cargo.toml", "math", "release"),
    ]:
        target = ROOT / manifest
        command = ["cargo", "build", "--locked", "--manifest-path", manifest,
                   "--target-dir", str(target.parent / "target"), "-p", package]
        if profile == "release":
            command.append("--release")
        subprocess.run(command, cwd=ROOT, env=env, check=True)


def demo(work, interactive):
    package = work / "plugins" / "math"
    package.mkdir(parents=True)
    for name in ("math.control", "math--1.0.sql"):
        shutil.copy(ROOT / "extensions" / "math" / name, package)
    shutil.copy(ROOT / "extensions/target/release/libmath.so", package)
    with socket.socket() as sock:
        sock.bind(("0.0.0.0", 0))
        port = sock.getsockname()[1]

    password = secrets.token_hex(24)
    env = dict(os.environ, SEEKDB_PLUGIN_DIR=str(package.parent), SEEKDB_ROOT_PASSWORD=password)
    log = work / "server.log"
    with log.open("w") as output:
        server = subprocess.Popen([ROOT / "target/debug/seekdb", f"--port={port}"],
                                  cwd=work, env=env, stdout=output, stderr=output)
    try:
        deadline = time.monotonic() + 60
        while server.poll() is None and time.monotonic() < deadline:
            if f"listening on 0.0.0.0:{port}" in log.read_text():
                break
            time.sleep(0.1)
        else:
            raise SystemExit(f"Server did not start.\n{log.read_text()}")

        # Ignore inherited libpq settings so the demo cannot target another database.
        client_env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
        client_env.update(PGPASSWORD=password, PGSSLMODE="disable", PGCONNECT_TIMEOUT="5")
        psql = ["psql", "-X", "-w", "-h", "127.0.0.1", "-p", str(port), "-U", "root",
                "-d", "test", "-P", "pager=off", "-P", "null=NULL"]
        subprocess.run(psql + ["-a", "-v", "ON_ERROR_STOP=1"], input=SQL, text=True,
                       env=client_env, check=True)
        if interactive:
            print(r"Try SELECT add(10, 20); or query samples. Type \q to exit.", flush=True)
            subprocess.run(psql, env=client_env, check=True)
    finally:
        if server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-i", "--interactive", action="store_true",
                        help="open psql after the examples, then remove the temporary instance on exit")
    args = parser.parse_args()
    for tool in ("cargo", "psql"):
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    build()
    with tempfile.TemporaryDirectory(prefix="math-demo-") as directory:
        demo(Path(directory).resolve(), args.interactive)
