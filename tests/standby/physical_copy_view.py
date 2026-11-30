#!/usr/bin/env python3
"""Exercise physical standby bootstrap with an SSTable replaced between RPCs.

Run with Python 3 and PyMySQL. The output directory retains the two instance
logs, including the source error if a listed SSTable cannot be opened.
"""

import argparse
from contextlib import ExitStack, closing
from pathlib import Path
import re
import resource
import socket
import subprocess
import time

import pymysql


def free_ports(count):
    with ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(count)]
        for listener in listeners:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in listeners]


def start(stack, binary, base, sql_port, rpc_port, extra):
    base.mkdir()
    output = stack.enter_context((base / "console.log").open("w"))
    parameters = [
        "enable_rpc_service=true",
        f"rpc_port={rpc_port}",
        "cpu_count=4",
        "memory_budget=2G",
        "datafile_size=2G",
        "datafile_maxsize=4G",
        "log_disk_size=2G",
        "enable_async_syslog=false",
    ]
    command = [str(binary), "--nodaemon", f"--base-dir={base}", f"-P{sql_port}"]
    for parameter in parameters:
        command.extend(["--parameter", parameter])
    process = subprocess.Popen(command + extra, stdout=output, stderr=subprocess.STDOUT)
    stack.callback(stop, process)
    return process


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def query(port, sql):
    with closing(pymysql.connect(host="127.0.0.1", port=port, user="root@sys",
                                 autocommit=True, connect_timeout=2, read_timeout=55)) as conn:
        with conn.cursor() as cursor:
            cursor.execute(sql)
            return cursor.fetchall()


def wait_for(description, process, probe, timeout=40):
    deadline = time.monotonic() + timeout
    last_result = None
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(f"{description}: server exited with {process.returncode}")
        try:
            last_result = probe()
            if last_result:
                return last_result
        except pymysql.err.OperationalError as error:
            if error.args[0] not in (2003, 2013):
                raise
            last_result = error
        time.sleep(0.2)
    raise AssertionError(f"{description}: timed out (last result {last_result!r})")


def log_match(path, expression):
    if path.exists():
        with path.open(errors="replace") as log:
            for line in log:
                match = expression.search(line)
                if match:
                    return match
    return None


def verify_view_release(primary, log_path):
    capture = log_match(log_path, re.compile(
        r'physical copy view captured\(id="([^"]+)", total_tablet_count=([1-9]\d*)'
    ))
    if not capture:
        raise AssertionError("missing source view capture")
    view_id, count = capture.groups()
    release = re.compile(
        rf'physical copy view released\(id="{re.escape(view_id)}", tablet_count={count}\)'
    )
    wait_for("source released the captured tablet handles", primary,
             lambda: log_match(log_path, release), timeout=10)
    print(f"Source released view {view_id} with {count} tablet handles", flush=True)


def run(binary, base, disconnect):
    primary_port, primary_rpc, standby_port, standby_rpc = free_ports(4)
    with ExitStack() as stack:
        primary = start(stack, binary, base / "primary", primary_port, primary_rpc, [
            "--parameter", "ob_compaction_schedule_interval=3s",
            "--parameter", "minor_compact_trigger=16",
        ])
        wait_for("primary SQL ready", primary, lambda: query(primary_port, "SELECT 1"))

        def sql(statement):
            return query(primary_port, statement)

        sql("ALTER SYSTEM SET debug_sync_timeout = '50s'")
        sql("CREATE TABLE test.copy_view (id INT PRIMARY KEY, v INT)")
        sql("INSERT INTO test.copy_view VALUES (1, 7), (2, 11)")
        tablet_id, = sql(
            "SELECT tablet_id FROM oceanbase.__all_table "
            "WHERE table_name = 'copy_view'"
        )[0]

        def freeze_tablet():
            sql(f"ALTER SYSTEM MINOR FREEZE TABLET_ID = {tablet_id}")

        def mini_merges():
            return {row[0] for row in sql(
                "SELECT compaction_scn FROM oceanbase.__all_virtual_tablet_compaction_history "
                f"WHERE tablet_id = {tablet_id} AND type = 'MINI_MERGE'"
            )}

        # Flush the table's creation state and data before taking the baseline.
        sql("ALTER SYSTEM MINOR FREEZE")
        freeze_tablet()
        old_ends = wait_for("initial SSTable materialized", primary, mini_merges)
        sql("SET ob_global_debug_sync = 'BEFORE_STANDBY_MACRO_RANGE "
            "SIGNAL copy_paused WAIT_FOR resume_copy TIMEOUT 50000000 EXECUTE 1'")
        standby = start(stack, binary, base / "standby", standby_port, standby_rpc, [
            "--role=STANDBY", "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}",
        ])
        sql("SET ob_global_debug_sync = 'now WAIT_FOR copy_paused TIMEOUT 40000000'")
        primary_log = base / "primary" / "log" / "seekdb.log"
        paused = re.compile(r"name=resume_copy, signal_cnt=0")
        wait_for("source waiting at the macro range sync point", standby,
                 lambda: log_match(primary_log, paused), timeout=3)
        print(f"Copy paused after listing SSTables. Tablet {tablet_id}, original SCNs {old_ends}",
              flush=True)
        if disconnect:
            standby.kill()
            standby.wait(timeout=10)
            try:
                verify_view_release(primary, primary_log)
            finally:
                sql("SET ob_global_debug_sync = 'now SIGNAL resume_copy'")
            assert sql("SELECT id, v FROM test.copy_view ORDER BY id") == ((1, 7), (2, 11))
            print("Primary remained readable after the standby disconnected", flush=True)
            return

        for row in (3, 4):
            previous_ends = mini_merges()
            sql(f"INSERT INTO test.copy_view VALUES ({row}, {row * 7})")
            freeze_tablet()
            wait_for("new SSTable materialized", primary,
                     lambda: mini_merges() - previous_ends)
        sql("ALTER SYSTEM SET minor_compact_trigger = 1")
        def replacement_scn():
            return sql(
                "SELECT compaction_scn FROM oceanbase.__all_virtual_tablet_compaction_history "
                f"WHERE tablet_id = {tablet_id} AND type = 'MINOR_MERGE' "
                f"AND compaction_scn > {max(old_ends)}"
            )

        replacement = wait_for("compaction replaced the listed SSTable", primary, replacement_scn)
        print(f"Source minor compaction installed replacement SCNs {replacement}", flush=True)
        sql("SET ob_global_debug_sync = 'now SIGNAL resume_copy'")

        expected = ((1, 7), (2, 11), (3, 21), (4, 28))

        def copied_rows():
            try:
                return query(standby_port, "SELECT id, v FROM test.copy_view ORDER BY id") == expected
            except pymysql.MySQLError as error:
                if error.args[0] == 1146:
                    return False
                raise

        wait_for("standby served the expected rows", standby, copied_rows, timeout=90)
        print(f"Standby served {expected}", flush=True)
        verify_view_release(primary, primary_log)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output_dir", type=Path)
    parser.add_argument("--disconnect", action="store_true", help="kill the standby at the pause")
    args = parser.parse_args()
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    args.output_dir.mkdir(parents=True)
    run(args.binary.resolve(), args.output_dir.resolve(), args.disconnect)
