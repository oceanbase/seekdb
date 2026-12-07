"""Run with python3 pending_tablet_root.py /path/to/seekdb. Requires PyMySQL."""

import argparse
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager

import pymysql


@contextmanager
def instance(binary, directory, port, *, datafile_size="512M", extra_args=()):
    with (directory / "console.log").open("ab") as output:
        process = subprocess.Popen([
            str(binary), "--nodaemon", f"--port={port}", f"--base-dir={directory}",
            "--parameter", "memory_budget=2G", "--parameter", f"datafile_size={datafile_size}",
            "--parameter", "log_disk_size=2G", "--parameter", "cpu_count=4",
            *extra_args,
        ], cwd=directory, stdout=output, stderr=output)
        try:
            deadline = time.monotonic() + 90
            while process.poll() is None and time.monotonic() < deadline:
                try:
                    conn = connect(port)
                except pymysql.OperationalError:
                    time.sleep(0.2)
                else:
                    with closing(conn):
                        yield process, conn
                    return
            raise RuntimeError(f"instance failed to start; see {directory}/console.log")
        finally:
            if process.poll() is None:
                process.kill()
            process.wait()


def connect(port):
    return pymysql.connect(host="127.0.0.1", port=port, user="root@sys",
                           autocommit=True, connect_timeout=2, read_timeout=120)


def query(conn, statement):
    with conn.cursor() as cursor:
        cursor.execute(statement)
        return cursor.fetchall()


def expect(actual, expected):
    if actual != expected:
        raise AssertionError(f"expected {expected!r}, got {actual!r}")


def crash_at_install(process, freezer, freeze, point, logfile):
    # A debug-sync wait can time out successfully. Observe entry into the named
    # wait in the server log, rather than treating a SQL wait's return as proof.
    event = "pending_root_crash_test"
    query(freezer, f"SET ob_global_debug_sync='{point} WAIT_FOR {event}'")
    with logfile.open("rb") as log, ThreadPoolExecutor(1) as pool:
        log.seek(0, os.SEEK_END)
        freezing = pool.submit(query, freezer, freeze)
        try:
            deadline = time.monotonic() + 45
            while time.monotonic() < deadline:
                if freezing.done():
                    freezing.result()
                    raise AssertionError(f"freeze finished without stopping at {point}")
                if any(b"start wait" in line and event.encode() in line for line in log.readlines()):
                    process.kill()
                    expect(process.wait(timeout=15), -signal.SIGKILL)
                    return
                time.sleep(0.05)
            raise AssertionError(f"did not reach {point}; see {logfile}")
        finally:
            if process.poll() is None:
                process.kill()


def run(binary, directory, scenario):
    with closing(socket.socket()) as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    with instance(binary, directory, port) as (process, writer), closing(connect(port)) as freezer:
        query(writer, "CREATE DATABASE IF NOT EXISTS test")
        query(writer, "USE test")
        query(writer, "CREATE TABLE root_probe(id INT PRIMARY KEY, v INT)")
        query(writer, "INSERT INTO root_probe VALUES(1,10),(2,20)")
        old_scn = int(query(writer, "SELECT CURRENT_SCN()")[0][0])
        tablet = int(query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                                  "WHERE table_name='root_probe'")[0][0])
        freeze = f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}"
        query(freezer, "ALTER SYSTEM SET debug_sync_timeout='120s'")
        query(writer, "BEGIN")
        query(writer, "UPDATE root_probe SET v=21 WHERE id=2")
        if scenario == "replace_checkpoint_root":
            # A successful user freeze publishes and acknowledges the checkpoint
            # after installing this mixed SSTable. Replace that same tablet next.
            query(writer, "SAVEPOINT first_root")
            query(writer, "INSERT INTO root_probe VALUES(98,98)")
            query(writer, "ROLLBACK TO SAVEPOINT first_root")
            query(freezer, freeze)
            expect(query(freezer, "SELECT COUNT(*) > 0 FROM oceanbase.__all_virtual_table_mgr "
                         f"WHERE tablet_id={tablet} AND contain_uncommitted_row='YES'"), ((1,),))
        query(writer, "COMMIT")
        query(writer, "BEGIN")
        query(writer, "UPDATE root_probe SET v=11 WHERE id=1")
        query(writer, "INSERT INTO root_probe VALUES(3,30)")
        query(writer, "SAVEPOINT keep_rows")
        query(writer, "INSERT INTO root_probe VALUES(99,99)")
        query(writer, "ROLLBACK TO SAVEPOINT keep_rows")
        expect(query(writer, "SELECT id,v FROM root_probe ORDER BY id"), ((1, 11), (2, 21), (3, 30)))
        minor_end = ("SELECT COALESCE(MAX(end_log_scn),0) FROM oceanbase.__all_virtual_table_mgr "
                     f"WHERE tablet_id={tablet} AND table_type=12")
        previous_end = int(query(freezer, minor_end)[0][0])
        point = ("BEFORE_PENDING_SSTABLE_ROOT_INSTALL" if scenario == "before_install"
                 else "AFTER_PENDING_SSTABLE_ROOT_INSTALL")
        crash_at_install(process, freezer, freeze, point, directory / "log/seekdb.log")
    with instance(binary, directory, port) as (_, conn):
        query(conn, "USE test")
        recovered_end = int(query(conn, minor_end)[0][0])
        if scenario == "before_install":
            expect(recovered_end, previous_end)
        elif recovered_end <= previous_end:
            raise AssertionError(f"expected installed SSTable end SCN above {previous_end}, found {recovered_end}")
        expect(query(conn, "SELECT id,v FROM root_probe ORDER BY id"), ((1, 10), (2, 21)))
        expect(query(conn, f"SELECT id,v FROM root_probe AS OF SNAPSHOT {old_scn} ORDER BY id"),
               ((1, 10), (2, 20)))
        query(conn, "INSERT INTO root_probe VALUES(3,33)")
        expect(query(conn, "SELECT v FROM root_probe WHERE id=3"), ((33,),))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    args = parser.parse_args()
    for scenario in ("before_install", "after_install", "replace_checkpoint_root"):
        directory = Path(tempfile.mkdtemp(prefix=scenario + "-", dir=args.run_dir)).resolve()
        print(f"RUN {scenario} in {directory}", flush=True)
        run(args.seekdb.resolve(), directory, scenario)
        shutil.rmtree(directory)
        print(f"PASS {scenario}", flush=True)
