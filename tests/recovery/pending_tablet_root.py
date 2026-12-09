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
            if process.poll() is not None:
                raise RuntimeError(
                    f"instance exited with status {process.returncode}; see {directory}/console.log")
            raise RuntimeError(f"instance startup timed out; see {directory}/console.log")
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


def reserve_port():
    with closing(socket.socket()) as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def minor_sstable_end(conn, tablet):
    return int(query(conn, "SELECT COALESCE(MAX(end_log_scn),0) "
                           "FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type=12")[0][0])


def sstable_counts(conn, tablet):
    counts = {table_type: 0 for table_type in range(10, 23)}
    rows = query(conn, "SELECT table_type,COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                       f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22 "
                       "GROUP BY table_type ORDER BY table_type")
    counts.update({int(table_type): int(count) for table_type, count in rows})
    return counts


def expect_no_sstables(conn, tablet):
    counts = sstable_counts(conn, tablet)
    print("SSTABLE_COUNTS", int(tablet), counts, flush=True)
    nonzero = {table_type: count for table_type, count in counts.items() if count}
    expect(nonzero, {})


def expect_no_non_mds_sstables(conn, tablet):
    counts = sstable_counts(conn, tablet)
    print("SSTABLE_COUNTS", int(tablet), counts, flush=True)
    non_mds = {table_type: count for table_type, count in counts.items()
               if count and table_type not in (17, 18)}
    expect(non_mds, {})


def expect_sstable_counts(conn, tablet, expected):
    counts = sstable_counts(conn, tablet)
    print("SSTABLE_COUNTS", int(tablet), counts, flush=True)
    nonzero = {table_type: count for table_type, count in counts.items() if count}
    expect(nonzero, expected)


def user_sstable_handles(conn):
    return query(conn, "SELECT tablet_id,table_type,COUNT(*) "
                       "FROM oceanbase.__all_virtual_table_mgr "
                       "WHERE tablet_id>=200000 AND table_type BETWEEN 10 AND 22 "
                       "GROUP BY tablet_id,table_type ORDER BY tablet_id,table_type")


def active_mds_dags(conn):
    return query(conn, "SELECT task_type FROM oceanbase.__all_virtual_sys_task_status "
                       "WHERE task_type='MDS_MINI_MERGE'")


def expect_only_mds_sstables(conn, between_reads=None):
    handles = user_sstable_handles(conn)
    non_mds = tuple(row for row in handles if int(row[1]) not in (17, 18))
    expect(non_mds, ())
    if between_reads is not None:
        between_reads()
    deadline = time.monotonic() + 45
    macros = ()
    while True:
        active = active_mds_dags(conn)
        if not active:
            handles = user_sstable_handles(conn)
            non_mds = tuple(row for row in handles if int(row[1]) not in (17, 18))
            expect(non_mds, ())
            macros = query(conn, "SELECT DISTINCT tablet_id "
                                 "FROM oceanbase.__all_virtual_tablet_sstable_macro_info "
                                 "WHERE tablet_id>=200000 ORDER BY tablet_id")
            active = active_mds_dags(conn)
            mds = tuple(row for row in handles if int(row[1]) in (17, 18))
            mds_macro_tablets = tuple(row for row in macros
                                      if any(int(mds_row[0]) == int(row[0]) for mds_row in mds))
            if not active and macros == mds_macro_tablets:
                break
        if time.monotonic() >= deadline:
            raise AssertionError(f"MDS DAG did not reach a stable observation point: {active!r}, "
                                 f"handles={handles!r}, macros={macros!r}")
        time.sleep(0.05)
    print("USER_MDS_HANDLES", mds, flush=True)
    print("USER_NON_MDS_HANDLES", non_mds, flush=True)
    print("USER_MDS_MACRO_TABLETS", mds_macro_tablets, flush=True)
    expect(macros, mds_macro_tablets)


def run(binary, directory, scenario):
    port = reserve_port()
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
            # Install this mixed SSTable and publish the LS checkpoint that
            # references it. The next freeze replaces that tablet's root.
            query(writer, "SAVEPOINT first_root")
            query(writer, "INSERT INTO root_probe VALUES(98,98)")
            query(writer, "ROLLBACK TO SAVEPOINT first_root")
            query(freezer, "ALTER SYSTEM MINOR FREEZE")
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
        previous_end = minor_sstable_end(freezer, tablet)
        point = ("BEFORE_PENDING_SSTABLE_ROOT_INSTALL" if scenario == "before_install"
                 else "AFTER_PENDING_SSTABLE_ROOT_INSTALL")
        crash_at_install(process, freezer, freeze, point, directory / "log/seekdb.log")
    with instance(binary, directory, port) as (_, conn):
        query(conn, "USE test")
        recovered_end = minor_sstable_end(conn, tablet)
        if scenario == "before_install":
            expect(recovered_end, previous_end)
        elif recovered_end <= previous_end:
            raise AssertionError(f"expected installed SSTable end SCN above {previous_end}, found {recovered_end}")
        expect(query(conn, "SELECT id,v FROM root_probe ORDER BY id"), ((1, 10), (2, 21)))
        expect(query(conn, f"SELECT id,v FROM root_probe AS OF SNAPSHOT {old_scn} ORDER BY id"),
               ((1, 10), (2, 20)))
        query(conn, "INSERT INTO root_probe VALUES(3,33)")
        expect(query(conn, "SELECT v FROM root_probe WHERE id=3"), ((33,),))


def run_scoped_freeze(binary, directory):
    port = reserve_port()
    logfile = directory / "log/seekdb.log"
    with instance(binary, directory, port,
                  extra_args=("--parameter", "enable_async_syslog=False")) as (process, writer):
        query(writer, "ALTER SYSTEM SET syslog_level='INFO'")
        query(writer, "CREATE DATABASE IF NOT EXISTS test")
        query(writer, "USE test")
        query(writer, "CREATE TABLE frozen(id INT PRIMARY KEY, v INT)")
        query(writer, "CREATE TABLE unfrozen(id INT PRIMARY KEY, v INT)")
        query(writer, "INSERT INTO frozen VALUES(1,10)")
        old_scn = int(query(writer, "SELECT CURRENT_SCN()")[0][0])
        query(writer, "ALTER SYSTEM MINOR FREEZE")
        marker = b"published transaction checkpoint"
        if marker not in logfile.read_bytes():
            raise AssertionError("global freeze did not publish a transaction checkpoint")
        tablets = dict(query(writer, "SELECT table_name, tablet_id FROM oceanbase.__all_table "
                                    "WHERE table_name IN ('frozen','unfrozen')"))
        previous_end = minor_sstable_end(writer, tablets["frozen"])

        query(writer, "BEGIN")
        query(writer, "UPDATE frozen SET v=11 WHERE id=1")
        query(writer, "INSERT INTO unfrozen VALUES(1,20)")
        query(writer, "COMMIT")
        query(writer, "BEGIN")
        query(writer, "INSERT INTO frozen VALUES(2,12)")
        query(writer, "SAVEPOINT pending")
        query(writer, "INSERT INTO frozen VALUES(3,13)")
        query(writer, "ROLLBACK TO SAVEPOINT pending")
        with closing(connect(port)) as freezer, logfile.open("rb") as log:
            log.seek(0, os.SEEK_END)
            query(freezer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablets['frozen']}")
            if marker in log.read():
                raise AssertionError("scoped freeze published a transaction checkpoint")
            installed_end = minor_sstable_end(freezer, tablets["frozen"])
            if installed_end <= previous_end:
                raise AssertionError("scoped freeze did not install a new minor SSTable")
            expect(minor_sstable_end(freezer, tablets["unfrozen"]), 0)
        process.kill()
        expect(process.wait(timeout=15), -signal.SIGKILL)

    with instance(binary, directory, port) as (_, conn):
        query(conn, "USE test")
        expect(minor_sstable_end(conn, tablets["frozen"]), installed_end)
        expect(query(conn, "SELECT id,v FROM frozen ORDER BY id"), ((1, 11),))
        expect(query(conn, f"SELECT id,v FROM frozen AS OF SNAPSHOT {old_scn} ORDER BY id"),
               ((1, 10),))
        expect(query(conn, "SELECT id,v FROM unfrozen ORDER BY id"), ((1, 20),))


def run_staged_checkpoint(binary, directory):
    port = reserve_port()
    options = ("--parameter", "_advance_checkpoint_interval=0")
    logfile = directory / "log" / "seekdb.log"
    freeze = "ALTER SYSTEM MINOR FREEZE"
    with instance(binary, directory, port, extra_args=options) as (process, writer), \
            closing(connect(port)) as freezer:
        query(writer, "CREATE DATABASE IF NOT EXISTS test")
        query(writer, "CREATE TABLE test.staged_checkpoint(id INT PRIMARY KEY, v INT)")
        query(writer, "INSERT INTO test.staged_checkpoint VALUES (1,10)")
        query(writer, freeze)
        old_scn = int(query(writer, "SELECT CURRENT_SCN()")[0][0])
        query(writer, "UPDATE test.staged_checkpoint SET v=11 WHERE id=1")
        query(writer, "INSERT INTO test.staged_checkpoint VALUES (2,20)")
        query(freezer, "ALTER SYSTEM SET debug_sync_timeout='120s'")
        crash_at_install(process, freezer, freeze, "AFTER_TRANSACTION_CHECKPOINT_CHUNK_BATCH", logfile)

    with instance(binary, directory, port, extra_args=options) as (_, reader):
        rows = "SELECT id,v FROM test.staged_checkpoint"
        expect(query(reader, rows + " ORDER BY id"), ((1, 11), (2, 20)))
        expect(query(reader, rows + f" AS OF SNAPSHOT {old_scn} ORDER BY id"), ((1, 10),))
        query(reader, freeze)

    with instance(binary, directory, port, extra_args=options) as (_, reader):
        expect(query(reader, rows + " ORDER BY id"), ((1, 11), (2, 20)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    args = parser.parse_args()
    for scenario in ("before_install", "after_install", "replace_checkpoint_root", "scoped_freeze", "staged_checkpoint"):
        directory = Path(tempfile.mkdtemp(prefix=scenario + "-", dir=args.run_dir)).resolve()
        print(f"RUN {scenario} in {directory}", flush=True)
        if scenario == "scoped_freeze":
            run_scoped_freeze(args.seekdb.resolve(), directory)
        elif scenario == "staged_checkpoint":
            run_staged_checkpoint(args.seekdb.resolve(), directory)
        else:
            run(args.seekdb.resolve(), directory, scenario)
        shutil.rmtree(directory)
        print(f"PASS {scenario}", flush=True)
