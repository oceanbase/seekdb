"""Bootstrap a standby from a primary with a multi-frame transaction checkpoint."""

import argparse
from contextlib import ExitStack
from pathlib import Path
import shutil
import socket
import tempfile
import time

import pymysql

from pending_tablet_root import expect, instance, query


def reserve_ports():
    with ExitStack() as sockets:
        ports = []
        for _ in range(4):
            listener = sockets.enter_context(socket.socket())
            listener.bind(("127.0.0.1", 0))
            ports.append(listener.getsockname()[1])
        return ports


def wait_for_rows(connection, expected):
    statement = "SELECT COUNT(*), SUM(v), SUM(LENGTH(pad)) FROM test.checkpoint_probe"
    deadline = time.monotonic() + 30
    while True:
        try:
            actual = query(connection, statement)
        except pymysql.MySQLError as exc:
            actual = exc
        if actual == expected:
            return
        if time.monotonic() >= deadline:
            expect(actual, expected)
        time.sleep(0.2)


def run(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    primary_dir, standby_dir = directory / "primary", directory / "standby"
    primary_dir.mkdir()
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    with instance(binary, primary_dir, primary, datafile_size="1G",
                  extra_args=(*rpc_args, "--parameter", f"rpc_port={primary_rpc}")) as (_, source):
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.checkpoint_probe(id INT PRIMARY KEY, v INT, pad VARBINARY(1024))")
        row_count = 3072
        query(source, "BEGIN")
        for start in range(1, row_count + 1, 256):
            values = ",".join(f"({key},1,REPEAT('x',1024))" for key in range(start, start + 256))
            query(source, "INSERT INTO test.checkpoint_probe VALUES " + values)
        query(source, "COMMIT")
        query(source, "BEGIN")
        query(source, "UPDATE test.checkpoint_probe SET v=2 WHERE id=1")
        standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                        "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
        with instance(binary, standby_dir, standby, datafile_size="1G",
                      extra_args=standby_args) as (_, replica):
            wait_for_rows(replica, ((row_count, row_count, row_count * 1024),))
            query(source, "COMMIT")
            wait_for_rows(replica, ((row_count, row_count + 1, row_count * 1024),))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    options = parser.parse_args()
    run_dir = Path(tempfile.mkdtemp(prefix="standby-checkpoint-", dir=options.run_dir)).resolve()
    print(f"RUN standby transaction checkpoint in {run_dir}", flush=True)
    run(options.seekdb.resolve(), run_dir)
    shutil.rmtree(run_dir)
    print("PASS standby transaction checkpoint", flush=True)
