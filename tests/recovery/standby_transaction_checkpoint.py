"""Exercise standby bootstrap, Rust tablet image transfer and promotion."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
from pathlib import Path
import re
import shutil
import socket
import tempfile
import threading
import time

import pymysql

from native_tablet_storage import (FULLTEXT_AFTER_MAJOR, FULLTEXT_READ, HNSW_READ, HNSW_ROWS,
                                   IVF_FLAT_READ, IVF_FLAT_ROWS, MULTIVALUE_DDL, MULTIVALUE_READ,
                                   ONLINE_FULLTEXT_DDL, ONLINE_FULLTEXT_READ, SPATIAL_DDL, SPATIAL_READ,
                                   SUBPARTITIONED_INDEX_READ, SUBPARTITIONED_INDEX_ROWS,
                                   check_subpartitioned_index_rows, create_subpartitioned_index,
                                   create_fulltext_rows, create_hnsw_rows, create_ivf_flat_rows,
                                   seed_multivalue_rows, seed_online_fulltext_rows, seed_spatial_rows,
                                   subpartitioned_index_read, subpartitioned_index_tablets, wait_for_fork)
from pending_tablet_root import (connect, expect, expect_no_non_mds_sstables, expect_no_sstables,
                                 expect_only_mds_sstables, instance, query)
from wide_row_update import major_compact


def reserve_ports():
    with ExitStack() as sockets:
        ports = []
        for _ in range(4):
            listener = sockets.enter_context(socket.socket())
            listener.bind(("127.0.0.1", 0))
            ports.append(listener.getsockname()[1])
        return ports


def wait_for_rows(connection, statement, expected):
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


def table_tablet(connection, table_name):
    rows = query(connection, "SELECT tablet_id FROM oceanbase.__all_table "
                             "WHERE database_id=(SELECT database_id FROM oceanbase.__all_database "
                             "WHERE database_name='test') AND table_name='%s'" % table_name)
    expect(len(rows), 1)
    return int(rows[0][0])


def check_export_boundaries(log_path):
    selected = None
    exports = []
    with log_path.open("rt", errors="replace") as log:
        for line in log:
            published = re.search(
                r"published transaction checkpoint\(replay_scn=\{val:(\d+).*replay_lsn=(\d+)", line)
            if published:
                selected = tuple(map(int, published.groups()))
            exported = re.search(
                r"exported Rust tablet image.*replay_scn=(\d+), replay_lsn=(\d+)", line)
            if exported:
                boundary = tuple(map(int, exported.groups()))
                expect(boundary, selected)
                exports.append(boundary)
    expect(bool(exports), True)
    expect(len(set(exports)), 1)
    print("CHECKPOINT_IMAGE_BOUNDARY", exports[0], "tablets", len(exports), flush=True)


def logged_tablet_ids(lines, message):
    tablets = set()
    for line in lines:
        if message in line:
            matched = re.search(rb"tablet_info\.tablet_id_=\{id:(\d+)\}", line)
            if matched:
                tablets.add(int(matched.group(1)))
    return tablets


def run_apply_pending(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    directory = directory / "apply-pending"
    primary_dir, standby_dir = directory / "primary", directory / "standby"
    primary_dir.mkdir(parents=True)
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    event = f"apply_pending_{time.monotonic_ns():x}"
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (_, source):
        query(source, "ALTER SYSTEM SET debug_sync_timeout='90s'")
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.apply_pending(id INT PRIMARY KEY,v INT)")
        query(source, "INSERT INTO test.apply_pending VALUES(1,10)")
        query(source, "ALTER SYSTEM MINOR FREEZE")
        expect(query(source, "SELECT * FROM test.apply_pending"), ((1, 10),))
        primary_log = primary_dir / "log/seekdb.log"
        with primary_log.open("rb") as log:
            log.seek(0, 2)
            offset = log.tell()
        query(source, f"SET ob_global_debug_sync='BEFORE_RUST_WAL_MARK_APPLIED WAIT_FOR {event}'")
        with primary_log.open("rb") as log, ThreadPoolExecutor(2) as workers:
            log.seek(offset)

            def write():
                with closing(connect(primary)) as writer:
                    return query(writer, "INSERT INTO test.apply_pending VALUES(2,20)")

            def copy():
                with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
                    wait_for_rows(replica, "SELECT * FROM test.apply_pending", ((1, 10), (2, 20)))
                    return query(replica, "SELECT * FROM test.apply_pending")

            writer = workers.submit(write)
            copied = None
            try:
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and event.encode() in line for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("ordinary write did not pause before WAL application")
                print("WAL_APPLICATION_PAUSED before mark_applied", flush=True)
                copied = workers.submit(copy)
                while time.monotonic() < deadline:
                    if copied.done():
                        copied.result()
                        raise AssertionError("physical copy finished before ApplyPending retry was observed")
                    if any(b"waiting for WAL application before restore checkpoint" in line
                           for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("physical copy did not retry transient ApplyPending")
                expect(writer.done(), False)
                print("CHECKPOINT_RETRY_OBSERVED with WAL still paused", flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                writer.result(timeout=30)
                result = copied.result(timeout=60)
                expect(result, ((1, 10), (2, 20)))
                with (standby_dir / "log/seekdb.log").open("rb") as standby_log:
                    expect(b"RPC stream finished with error(ret=-4023" in standby_log.read(), False)
                check_export_boundaries(primary_log)
                print("FIRST_PHYSICAL_COPY_AFTER_APPLY_PENDING", result, flush=True)
            finally:
                query(source, "SET ob_global_debug_sync='BEFORE_RUST_WAL_MARK_APPLIED CLEAR'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {event}'")
                writer.result(timeout=30)
                if copied is not None and copied.done():
                    copied.result()


def run_online_index_after_checkpoint(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    directory = directory / "online-index-after-checkpoint"
    primary_dir, standby_dir = directory / "primary", directory / "standby"
    primary_dir.mkdir(parents=True)
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    event = f"copy_checkpoint_{time.monotonic_ns():x}"
    index_read = ("SELECT id,v FROM test.copy_snapshot FORCE INDEX(ix_copy_snapshot_v) "
                  "WHERE v>=10 ORDER BY v")
    expected = ((1, 10), (2, 20), (3, 30))
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (_, source):
        query(source, "ALTER SYSTEM SET debug_sync_timeout='90s'")
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.copy_snapshot(id INT PRIMARY KEY,v INT)")
        query(source, "CREATE TABLE test.copy_snapshot_replayed_drop(id INT PRIMARY KEY)")
        query(source, "INSERT INTO test.copy_snapshot VALUES(1,10),(2,20)")
        query(source, "INSERT INTO test.copy_snapshot_replayed_drop VALUES(1)")
        query(source, "ALTER SYSTEM MINOR FREEZE")
        dropped_tablet = table_tablet(source, "copy_snapshot_replayed_drop")
        primary_log = primary_dir / "log/seekdb.log"
        query(source, "SET ob_global_debug_sync="
                      f"'AFTER_PHYSICAL_COPY_CHECKPOINT WAIT_FOR {event}'")
        with primary_log.open("rb") as log, ThreadPoolExecutor(1) as workers:
            log.seek(0, 2)

            def copy():
                with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
                    wait_for_rows(replica, index_read, expected)
                    expect(query(replica, "SELECT id,v FROM test.copy_snapshot ORDER BY id"), expected)
                    wait_for_rows(replica, "SELECT table_name FROM information_schema.tables "
                                           "WHERE table_schema='test' "
                                           "AND table_name='copy_snapshot_replayed_drop'", ())
                    return query(replica, index_read)

            copied = workers.submit(copy)
            try:
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and event.encode() in line
                           for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("physical copy did not pause after checkpoint selection")
                print("PHYSICAL_COPY_CHECKPOINT_SELECTED", flush=True)
                query(source, "CREATE INDEX ix_copy_snapshot_v ON test.copy_snapshot(v)")
                query(source, "INSERT INTO test.copy_snapshot VALUES(3,30)")
                query(source, "DROP TABLE test.copy_snapshot_replayed_drop")
                expect(query(source, index_read), expected)
                index_rows = query(source,
                    "SELECT i.tablet_id FROM oceanbase.__all_table i "
                    "JOIN oceanbase.__all_table d ON i.data_table_id=d.table_id "
                    "WHERE d.database_id=(SELECT database_id FROM oceanbase.__all_database "
                    "WHERE database_name='test') AND d.table_name='copy_snapshot'")
                expect(len(index_rows), 1)
                index_tablet = int(index_rows[0][0])
                print("ONLINE_INDEX_COMPLETED_DURING_COPY_PAUSE", index_tablet, flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                result = copied.result(timeout=60)
                expect(result, expected)
                with primary_log.open("rt", errors="replace") as source_log:
                    exported = {int(match.group(1)) for line in source_log
                                if "exported Rust tablet image" in line
                                for match in [re.search(r"tablet_info\.tablet_id_=\{id:(\d+)\}", line)]
                                if match is not None}
                expect(index_tablet in exported, False)
                expect(dropped_tablet in exported, True)
                check_export_boundaries(primary_log)
                print("ONLINE_INDEX_OBTAINED_BY_REPLAY", index_tablet, result, flush=True)
                print("POST_CAPTURE_DROP_OBTAINED_BY_REPLAY", dropped_tablet, flush=True)
            finally:
                query(source, "SET ob_global_debug_sync='AFTER_PHYSICAL_COPY_CHECKPOINT CLEAR'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {event}'")
                if copied.done():
                    copied.result()


def run_catalog_change_during_capture(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    directory = directory / "catalog-change-during-capture"
    primary_dir, standby_dir = directory / "primary", directory / "standby"
    primary_dir.mkdir(parents=True)
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    event = f"ctc_{time.monotonic_ns():x}"
    index_read = ("SELECT id,v FROM test.copy_capture_gap FORCE INDEX(ix_copy_capture_gap_v) "
                  "WHERE v>=10 ORDER BY v")
    expected = ((1, 10), (2, 20), (3, 30))
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (_, source):
        query(source, "ALTER SYSTEM SET debug_sync_timeout='90s'")
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.copy_capture_gap(id INT PRIMARY KEY,v INT)")
        query(source, "CREATE TABLE test.copy_capture_gap_drop(id INT PRIMARY KEY)")
        query(source, "INSERT INTO test.copy_capture_gap VALUES(1,10),(2,20)")
        query(source, "INSERT INTO test.copy_capture_gap_drop VALUES(1)")
        query(source, "ALTER SYSTEM MINOR FREEZE")
        dropped_tablet = table_tablet(source, "copy_capture_gap_drop")
        primary_log = primary_dir / "log/seekdb.log"
        query(source, "SET ob_global_debug_sync="
                      f"'BEFORE_PHYSICAL_COPY_TABLET_CAPTURE WAIT_FOR {event}'")
        with primary_log.open("rb") as log, ThreadPoolExecutor(1) as workers:
            log.seek(0, 2)

            def copy():
                with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
                    wait_for_rows(replica, index_read, expected)
                    expect(query(replica, "SELECT id,v FROM test.copy_capture_gap ORDER BY id"), expected)
                    expect(query(replica, "SELECT table_name FROM information_schema.tables "
                                          "WHERE table_schema='test' "
                                          "AND table_name='copy_capture_gap_drop'"), ())
                    return query(replica, index_read)

            copied = workers.submit(copy)
            try:
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and event.encode() in line
                           for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("physical copy did not pause before tablet catalog capture")
                print("PHYSICAL_COPY_CHECKPOINT_SELECTED_BEFORE_CATALOG", flush=True)
                query(source, "CREATE INDEX ix_copy_capture_gap_v ON test.copy_capture_gap(v)")
                query(source, "INSERT INTO test.copy_capture_gap VALUES(3,30)")
                query(source, "DROP TABLE test.copy_capture_gap_drop")
                expect(query(source, index_read), expected)
                index_rows = query(source,
                    "SELECT i.tablet_id FROM oceanbase.__all_table i "
                    "JOIN oceanbase.__all_table d ON i.data_table_id=d.table_id "
                    "WHERE d.database_id=(SELECT database_id FROM oceanbase.__all_database "
                    "WHERE database_name='test') AND d.table_name='copy_capture_gap'")
                expect(len(index_rows), 1)
                index_tablet = int(index_rows[0][0])
                print("CATALOG_CHANGED_BETWEEN_CHECKPOINT_AND_CAPTURE", index_tablet,
                      dropped_tablet, flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                result = copied.result(timeout=60)
                expect(result, expected)
                with primary_log.open("rt", errors="replace") as source_log:
                    contents = source_log.read()
                expect("tablet catalog changed during physical copy capture" in contents, True)
                expect("physical copy view capture retry finished" in contents, True)
                expect(contents.index("fetch_ls_view batch sent") >
                       contents.index("tablet catalog changed during physical copy capture"), True)
                exported = {int(match.group(1)) for line in contents.splitlines()
                            if "exported Rust tablet image" in line
                            for match in [re.search(r"tablet_info\.tablet_id_=\{id:(\d+)\}", line)]
                            if match is not None}
                expect(index_tablet in exported, True)
                check_export_boundaries(primary_log)
                print("CATALOG_GAP_RETRIED_BEFORE_FIRST_FRAME", index_tablet, dropped_tablet,
                      "dropped_tablet_exported", dropped_tablet in exported, result, flush=True)
            finally:
                query(source, "SET ob_global_debug_sync='BEFORE_PHYSICAL_COPY_TABLET_CAPTURE CLEAR'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {event}'")
                if copied.done():
                    copied.result()


def run_overlapping_catalog_writers(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    directory = directory / "overlapping-catalog-writers"
    primary_dir, standby_dir = directory / "primary", directory / "standby"
    primary_dir.mkdir(parents=True)
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    capture_event = f"cc_{time.monotonic_ns():x}"
    writer_event = f"cw_{time.monotonic_ns():x}"
    gc_event = f"cg_{time.monotonic_ns():x}"
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (_, source):
        query(source, "ALTER SYSTEM SET debug_sync_timeout='90s'")
        query(source, "ALTER SYSTEM SET undo_retention=0")
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.copy_writer_anchor(id INT PRIMARY KEY)")
        query(source, "INSERT INTO test.copy_writer_anchor VALUES(1)")
        query(source, "ALTER SYSTEM MINOR FREEZE")
        query(source, "CREATE TABLE test.copy_writer_gc(id INT PRIMARY KEY)")
        gc_tablet = table_tablet(source, "copy_writer_gc")
        query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={gc_tablet}")
        primary_log = primary_dir / "log/seekdb.log"
        with primary_log.open("rb") as log, ThreadPoolExecutor(3) as workers:
            log.seek(0, 2)
            gc_reached = threading.Event()

            def copy():
                with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
                    wait_for_rows(replica, "SELECT table_name FROM information_schema.tables "
                                           "WHERE table_schema='test' "
                                           "AND table_name='copy_writer'",
                                  (("copy_writer",),))
                    expect(query(replica, "SELECT * FROM test.copy_writer"), ())
                    expect(query(replica, "SELECT table_name FROM information_schema.tables "
                                          "WHERE table_schema='test' "
                                          "AND table_name='copy_writer_gc'"), ())
                    return query(replica, "SELECT * FROM test.copy_writer_anchor")

            def create():
                with closing(connect(primary)) as connection:
                    query(connection, "CREATE TABLE test.copy_writer(id INT PRIMARY KEY)")

            def freeze_gc():
                with closing(connect(primary)) as connection:
                    while not gc_reached.is_set():
                        query(connection, "ALTER SYSTEM MINOR FREEZE")
                        time.sleep(1)

            copied = None
            frozen = None
            writers = []
            try:
                query(source, f"SET ob_global_debug_sync='BEFORE_TABLET_GC WAIT_FOR {gc_event}'")
                query(source, "DROP TABLE test.copy_writer_gc")
                frozen = workers.submit(freeze_gc)
                deadline = time.monotonic() + 80
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and gc_event.encode() in line
                           for line in log.readlines()):
                        gc_reached.set()
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("tablet GC did not reach its pre-write seam")
                query(source, "SET ob_global_debug_sync="
                              f"'BEFORE_PHYSICAL_COPY_TABLET_CAPTURE WAIT_FOR {capture_event}'")
                query(source, "SET ob_global_debug_sync="
                              f"'BEFORE_TABLET_CATALOG_PUBLISH WAIT_FOR {writer_event} EXECUTE 2'")
                copied = workers.submit(copy)
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and capture_event.encode() in line
                           for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("physical copy did not reach the catalog capture seam")
                writers.append(workers.submit(create))
                writer_waits = []
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    writer_waits.extend(line for line in log.readlines()
                                        if b"start wait" in line and writer_event.encode() in line)
                    if len(writer_waits) >= 1:
                        break
                    time.sleep(0.05)
                expect(len(writer_waits), 1)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {gc_event}'")
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    writer_waits.extend(line for line in log.readlines()
                                        if b"start wait" in line and writer_event.encode() in line)
                    if len(writer_waits) >= 2:
                        break
                    time.sleep(0.05)
                expect(len(writer_waits), 2)
                expect(writers[0].done(), False)
                print("CREATE_AND_GC_WRITERS_ACTIVE", gc_tablet, flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {capture_event}'")
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    lines = log.readlines()
                    if any(b"tablet catalog changed during physical copy capture" in line
                           for line in lines):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("capture did not reject two active catalog writers")
                with primary_log.open("rt", errors="replace") as source_log:
                    expect("fetch_ls_view meta sent" in source_log.read(), False)
                print("ACTIVE_WRITERS_REJECTED_BEFORE_LS_META", flush=True)
                query(source, f"SET ob_global_debug_sync='now BROADCAST {writer_event}'")
                for writer in writers:
                    writer.result(timeout=30)
                frozen.result(timeout=30)
                result = copied.result(timeout=60)
                expect(result, ((1,),))
                created_tablet = table_tablet(source, "copy_writer")
                with primary_log.open("rt", errors="replace") as source_log:
                    contents = source_log.read()
                exported = {int(match.group(1)) for line in contents.splitlines()
                            if "exported Rust tablet image" in line
                            for match in [re.search(r"tablet_info\.tablet_id_=\{id:(\d+)\}", line)]
                            if match is not None}
                expect(created_tablet in exported, True)
                expect(gc_tablet in exported, False)
                expect(any("gc tablet finish" in line and f"id:{gc_tablet}" in line
                           for line in contents.splitlines()), True)
                expect(contents.index("fetch_ls_view meta sent") >
                       contents.index("tablet catalog changed during physical copy capture"), True)
                check_export_boundaries(primary_log)
                print("OVERLAPPING_WRITERS_CAPTURED_AFTER_STABLE_RETRY",
                      created_tablet, gc_tablet, flush=True)
            finally:
                query(source, "SET ob_global_debug_sync='BEFORE_TABLET_GC CLEAR'")
                gc_reached.set()
                query(source, "SET ob_global_debug_sync='BEFORE_PHYSICAL_COPY_TABLET_CAPTURE CLEAR'")
                query(source, "SET ob_global_debug_sync='BEFORE_TABLET_CATALOG_PUBLISH CLEAR'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {gc_event}'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {capture_event}'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {writer_event}'")
                for writer in writers:
                    if writer.done():
                        writer.result()
                if frozen is not None and frozen.done():
                    frozen.result()
                if copied is not None and copied.done():
                    copied.result()


def run_root_gc_during_ownership(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    directory = directory / "root-gc-during-ownership"
    primary_dir, standby_dir = directory / "primary", directory / "standby"
    primary_dir.mkdir(parents=True)
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    shell_event = f"rs_{time.monotonic_ns():x}"
    ownership_event = f"ro_{time.monotonic_ns():x}"
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (_, source):
        query(source, "ALTER SYSTEM SET debug_sync_timeout='90s'")
        query(source, "ALTER SYSTEM SET undo_retention=0")
        query(source, "SET SESSION recyclebin=OFF")
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.copy_root_gc(id INT PRIMARY KEY)")
        gc_tablet = table_tablet(source, "copy_root_gc")
        query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={gc_tablet}")
        primary_log = primary_dir / "log/seekdb.log"
        query(source, f"SET ob_global_debug_sync='BEFORE_TABLET_EMPTY_SHELL WAIT_FOR {shell_event}'")
        with primary_log.open("rb") as log, ThreadPoolExecutor(2) as workers:
            log.seek(0, 2)
            shell_reached = threading.Event()
            frozen = None
            copied = None

            def freeze_until_shell():
                with closing(connect(primary)) as connection:
                    while not shell_reached.is_set():
                        query(connection, "ALTER SYSTEM MINOR FREEZE")
                        time.sleep(1)

            def copy():
                with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
                    wait_for_rows(replica, "SELECT * FROM test.copy_root_gc_replay", ((1, 10),))
                    expect(query(replica, "SELECT table_name FROM information_schema.tables "
                                          "WHERE table_schema='test' "
                                          "AND table_name='copy_root_gc'"), ())
                    return query(replica, "SELECT * FROM test.copy_root_gc_replay")

            try:
                query(source, "DROP TABLE test.copy_root_gc")
                frozen = workers.submit(freeze_until_shell)
                deadline = time.monotonic() + 80
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and shell_event.encode() in line
                           for line in log.readlines()):
                        shell_reached.set()
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("dropped tablet did not reach the pre-empty-shell seam")
                frozen.result(timeout=30)
                query(source, "SET ob_global_debug_sync="
                              f"'BEFORE_PHYSICAL_COPY_TABLET_OWNERSHIP WAIT_FOR {ownership_event}'")
                copied = workers.submit(copy)
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if any(b"start wait" in line and ownership_event.encode() in line
                           for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("physical copy did not pause on the target tablet ownership")
                with primary_log.open("rt", errors="replace") as source_log:
                    expect("fetch_ls_view meta sent" in source_log.read(), False)
                print("ROOT_GC_OWNERSHIP_PAUSED_BEFORE_LOOKUP", gc_tablet, flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {shell_event}'")
                gc_finished = False
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    lines = log.readlines()
                    if any(b"gc tablet finish" in line
                           and f"tablet_id={{id:{gc_tablet}}}".encode() in line for line in lines):
                        gc_finished = True
                        break
                    time.sleep(0.05)
                expect(gc_finished, True)
                with primary_log.open("rt", errors="replace") as source_log:
                    expect("fetch_ls_view meta sent" in source_log.read(), False)
                print("ROOT_GC_FINISHED_WHILE_COPY_HELD_NONEMPTY_HANDLE", gc_tablet, flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {ownership_event}'")
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if any(b"fetch_ls_view meta sent" in line for line in log.readlines()):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("physical copy did not emit LS_META after root-GC retry")
                query(source, "CREATE TABLE test.copy_root_gc_replay(id INT PRIMARY KEY,v INT)")
                query(source, "INSERT INTO test.copy_root_gc_replay VALUES(1,10)")
                result = copied.result(timeout=60)
                expect(result, ((1, 10),))
                with primary_log.open("rt", errors="replace") as source_log:
                    contents = source_log.read()
                expect("tablet catalog changed during physical copy capture" in contents, True)
                expect("physical copy view capture retry finished" in contents, True)
                expect(contents.index("fetch_ls_view meta sent") >
                       contents.index("tablet catalog changed during physical copy capture"), True)
                exported = {int(match.group(1)) for line in contents.splitlines()
                            if "exported Rust tablet image" in line
                            for match in [re.search(r"tablet_info\.tablet_id_=\{id:(\d+)\}", line)]
                            if match is not None}
                expect(gc_tablet in exported, False)
                check_export_boundaries(primary_log)
                print("ROOT_GC_RETRIED_BEFORE_FIRST_FRAME_AND_REPLAYED", gc_tablet, result, flush=True)
            finally:
                shell_reached.set()
                query(source, "SET ob_global_debug_sync='BEFORE_TABLET_EMPTY_SHELL CLEAR'")
                query(source, "SET ob_global_debug_sync='BEFORE_PHYSICAL_COPY_TABLET_OWNERSHIP CLEAR'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {shell_event}'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {ownership_event}'")
                if frozen is not None and frozen.done():
                    frozen.result()
                if copied is not None and copied.done():
                    copied.result()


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
            statement = "SELECT COUNT(*), SUM(v), SUM(LENGTH(pad)) FROM test.checkpoint_probe"
            wait_for_rows(replica, statement, ((row_count, row_count, row_count * 1024),))
            query(source, "COMMIT")
            wait_for_rows(replica, statement, ((row_count, row_count + 1, row_count * 1024),))


def check_mds_publication_between_reads(conn, port, log_path):
    query(conn, "CREATE TABLE test.native_mds_publication_source(id INT PRIMARY KEY,v INT)")
    query(conn, "INSERT INTO test.native_mds_publication_source VALUES(1,10),(2,20)")
    query(conn, "CREATE TABLE test.native_mds_publication AS "
                "SELECT id,v FROM test.native_mds_publication_source")
    tablet = int(query(conn, "SELECT tablet_id FROM oceanbase.__all_table "
                             "WHERE table_name='native_mds_publication'")[0][0])
    event = f"mds_publication_{time.monotonic_ns():x}"
    query(conn, "ALTER SYSTEM SET debug_sync_timeout='90s'")
    query(conn, f"SET ob_global_debug_sync='AFTER_EMPTY_SHELL_TABLET_CREATE WAIT_FOR {event}'")

    def freeze():
        with closing(connect(port)) as freezer:
            query(freezer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")

    with log_path.open("rb") as log, ThreadPoolExecutor(1) as workers:
        log.seek(0, 2)
        result = workers.submit(freeze)
        try:
            deadline = time.monotonic() + 40
            while time.monotonic() < deadline:
                if any(b"start wait" in line and event.encode() in line for line in log.readlines()):
                    break
                time.sleep(0.05)
            else:
                raise AssertionError("MDS freeze did not reach its debug sync")
            before_handles = query(conn, "SELECT table_type FROM oceanbase.__all_virtual_table_mgr "
                                         f"WHERE tablet_id={tablet} AND table_type=17")
            before_macros = query(conn, "SELECT DISTINCT tablet_id "
                                        "FROM oceanbase.__all_virtual_tablet_sstable_macro_info "
                                        f"WHERE tablet_id={tablet}")
            expect((before_handles, before_macros), ((), ()))

            def publish():
                query(conn, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                result.result(timeout=30)
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    published = query(conn, "SELECT table_type FROM oceanbase.__all_virtual_table_mgr "
                                            f"WHERE tablet_id={tablet} AND table_type=17")
                    macros = query(conn, "SELECT DISTINCT tablet_id "
                                         "FROM oceanbase.__all_virtual_tablet_sstable_macro_info "
                                         f"WHERE tablet_id={tablet}")
                    if published and macros:
                        print("CONTROLLED_MDS_PUBLISH_BETWEEN_READS", tablet,
                              before_handles, before_macros, published, macros, flush=True)
                        return
                    time.sleep(0.05)
                raise AssertionError(f"MDS publication did not complete for tablet {tablet}")

            expect_only_mds_sstables(conn, between_reads=publish)
        finally:
            if not result.done():
                query(conn, f"SET ob_global_debug_sync='now SIGNAL {event}'")
            result.result(timeout=30)
    expect(query(conn, "SELECT id,v FROM test.native_mds_publication ORDER BY id"),
           ((1, 10), (2, 20)))


def run_native_image_lifetime(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    primary_dir = directory / "image-lifetime-primary"
    standby_dir = directory / "image-lifetime-standby"
    primary_dir.mkdir()
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True",
                "--parameter", "enable_async_syslog=False")
    legacy_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                   "--parameter", "_enable_rust_tablet_storage=False")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    legacy_read = "SELECT id,v FROM test.legacy_copy FORCE INDEX(ix_legacy_v) ORDER BY id"
    native_read = "SELECT id,v FROM test.native_image FORCE INDEX(ix_native_v) ORDER BY id"
    with instance(binary, primary_dir, primary, extra_args=legacy_args) as (_, source):
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        query(source, "CREATE TABLE test.legacy_copy(id INT PRIMARY KEY,v INT,KEY ix_legacy_v(v))")
        query(source, "INSERT INTO test.legacy_copy VALUES(1,10),(2,20)")
        legacy_tablet = table_tablet(source, "legacy_copy")
        query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={legacy_tablet}")
        legacy_sstables = query(source, "SELECT table_type FROM oceanbase.__all_virtual_table_mgr "
                                       f"WHERE tablet_id={legacy_tablet} "
                                       "AND table_type BETWEEN 10 AND 22 AND table_type<>17")
        expect(bool(legacy_sstables), True)

    with instance(binary, primary_dir, primary, extra_args=primary_args) as (_, source):
        query(source, "CREATE TABLE test.native_image(id INT PRIMARY KEY,v INT,KEY ix_native_v(v))")
        query(source, "INSERT INTO test.native_image VALUES(1,10)")
        native_tablet = table_tablet(source, "native_image")
        query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={native_tablet}")
        expect_no_non_mds_sstables(source, native_tablet)
        query(source, "ALTER SYSTEM SET debug_sync_timeout='90s'")
        event = f"image_release_{time.monotonic_ns():x}"
        query(source, "SET ob_global_debug_sync="
                      f"'BEFORE_PHYSICAL_COPY_SSTABLE_INFO WAIT_FOR {event}'")

        def copy():
            with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
                wait_for_rows(replica, legacy_read, ((1, 10), (2, 20)))
                wait_for_rows(replica, native_read, ((1, 11), (2, 20)))
                copied_sstables = query(replica, "SELECT table_type FROM oceanbase.__all_virtual_table_mgr "
                                                f"WHERE tablet_id={legacy_tablet} "
                                                "AND table_type BETWEEN 10 AND 22 AND table_type<>17")
                expect(bool(copied_sstables), True)
                expect_no_non_mds_sstables(replica, native_tablet)
                return query(replica, native_read)

        primary_log = primary_dir / "log/seekdb.log"
        with primary_log.open("rb") as log, ThreadPoolExecutor(1) as workers:
            log.seek(0, 2)
            copied = workers.submit(copy)
            observed = []
            try:
                deadline = time.monotonic() + 60
                while time.monotonic() < deadline:
                    lines = log.readlines()
                    observed.extend(lines)
                    if any(b"start wait" in line and event.encode() in line for line in lines):
                        break
                    if copied.done():
                        copied.result()
                        raise AssertionError("standby copy finished without reaching the SSTable seam")
                    time.sleep(0.05)
                else:
                    raise AssertionError("standby copy did not pause before SSTable info transfer")

                exported = logged_tablet_ids(observed, b"exported Rust tablet image")
                released = logged_tablet_ids(observed, b"released Rust tablet image snapshot")
                expect(bool(exported), True)
                expect(released, exported)
                expect(native_tablet in released, True)
                expect(any(b"released all Rust tablet image snapshots" in line and b"remaining=0" in line
                           for line in observed), True)
                expect(copied.done(), False)
                print("NATIVE_IMAGES_RELEASED_BEFORE_SSTABLE_COPY", len(released),
                      "target", native_tablet, flush=True)

                query(source, "UPDATE test.native_image SET v=11 WHERE id=1")
                query(source, "INSERT INTO test.native_image VALUES(2,20)")
                query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={native_tablet}")
                expect(query(source, native_read), ((1, 11), (2, 20)))
                expect(copied.done(), False)
                print("NATIVE_WRITE_AND_FREEZE_DURING_SSTABLE_PAUSE", native_tablet, flush=True)
                query(source, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                expect(copied.result(timeout=120), ((1, 11), (2, 20)))
            finally:
                query(source, "SET ob_global_debug_sync='BEFORE_PHYSICAL_COPY_SSTABLE_INFO CLEAR'")
                query(source, f"SET ob_global_debug_sync='now BROADCAST {event}'")
                if copied.done():
                    copied.result()


def run_native(binary, directory):
    primary, primary_rpc, standby, standby_rpc = reserve_ports()
    primary_dir, standby_dir = directory / "native-primary", directory / "native-standby"
    primary_dir.mkdir()
    standby_dir.mkdir()
    rpc_args = ("--parameter", "enable_rpc_service=True")
    primary_args = (*rpc_args, "--parameter", f"rpc_port={primary_rpc}",
                    "--parameter", "_enable_rust_tablet_storage=True")
    standby_args = (*rpc_args, "--parameter", f"rpc_port={standby_rpc}", "--role", "STANDBY",
                    "--parameter", f"log_restore_source=127.0.0.1:{primary_rpc}")
    statement = "SELECT id,v FROM test.native_checkpoint_probe FORCE INDEX(PRIMARY) WHERE id BETWEEN 1 AND 3 ORDER BY id"
    index_statement = ("SELECT id,v,twice_v,label FROM test.native_checkpoint_probe FORCE INDEX(ux_checkpoint_v) "
                       "WHERE twice_v BETWEEN 20 AND 60 ORDER BY twice_v")
    partitioned_index = ("SELECT id,v FROM test.native_partitioned_index FORCE INDEX(ux_pv) "
                         "WHERE v BETWEEN 10 AND 30 ORDER BY v")
    global_index = partitioned_index.replace("ux_pv", "ix_global_v")
    heap_scan = "SELECT v FROM test.native_heap_baseline ORDER BY v"
    heap_replay = "SELECT v FROM test.native_heap_replay ORDER BY v"
    heap_sequence = "SELECT COUNT(*),COUNT(DISTINCT seq) FROM test.native_heap_replay"
    fork_read = "SELECT id,v FROM test.native_fork_target FORCE INDEX(ix_v) WHERE v>0 ORDER BY id"
    fork_lob_read = "SELECT b FROM test.native_fork_target WHERE id=1"
    fork_lob_rows = ((b"\x00f" * 65000,),)
    catalog_read = ("SELECT database_name FROM oceanbase.__all_database "
                    "WHERE database_name='native_catalog_replay'")
    catalog_rows = (("native_catalog_replay",),)
    baseline_subpartitioned = "baseline_subpartitioned_rows"
    baseline_subpartitioned_index = "ux_baseline_subpart_v"
    baseline_subpartitioned_read = subpartitioned_index_read(
        baseline_subpartitioned, baseline_subpartitioned_index)
    baseline_subpartitioned_promoted = ((2, 11, "two"), (12, 15, "new"), (11, 20, "two"),
                                        (12, 21, "four"), (5, 40, "promoted"), (21, 40, "changed"))
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (source_process, source):
        query(source, "CREATE DATABASE IF NOT EXISTS test")
        check_mds_publication_between_reads(source, primary, primary_dir / "log/seekdb.log")
        system_tablets = query(source, "SELECT tablet_id FROM oceanbase.__all_table "
                                       "WHERE table_name IN ('__all_database','__all_user')")
        expect(len(system_tablets), 2)
        for (tablet,) in system_tablets:
            query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
            expect(query(source, "SELECT table_type FROM oceanbase.__all_virtual_table_mgr "
                                 f"WHERE tablet_id={tablet}"), ())
        query(source, "CREATE TABLE test.native_baseline "
                      "(id INT PRIMARY KEY, v INT, pad VARBINARY(1024), KEY ix_v(v))")
        query(source, "CREATE TABLE test.native_lob_baseline (id INT PRIMARY KEY, b LONGBLOB, doc JSON, "
                      "shape POINT, samples ARRAY(INT), embedding VECTOR(3))")
        query(source, "CREATE TABLE test.native_heap_baseline (v INT)")
        query(source, "INSERT INTO test.native_heap_baseline VALUES (7),(7)")
        heap_tablet = query(source, "SELECT tablet_id FROM oceanbase.__all_table "
                                    "WHERE table_name='native_heap_baseline'")[0][0]
        query(source, "INSERT INTO test.native_lob_baseline VALUES "
                      "(1,REPEAT(X'0061',120000),JSON_OBJECT('rev',1,'body',REPEAT('ab',80000)),"
                      "ST_GeomFromText('POINT(2 3)'),'[1,2,3]','[1,2,3]')")
        lob = "SELECT b FROM test.native_lob_baseline WHERE id=1"
        document = ("SELECT CAST(JSON_EXTRACT(doc,'$.rev') AS SIGNED),"
                    "LENGTH(JSON_UNQUOTE(JSON_EXTRACT(doc,'$.body'))),"
                    "LEFT(JSON_UNQUOTE(JSON_EXTRACT(doc,'$.body')),2) FROM test.native_lob_baseline WHERE id=1")
        typed_values = ("SELECT ST_AsText(shape),ARRAY_SUM(samples),L2_DISTANCE(embedding,'[1,2,3]') "
                        "FROM test.native_lob_baseline WHERE id=1")
        rebuilt_column = "SELECT new_col FROM test.native_lob_baseline WHERE id=1"
        baseline = "SELECT COUNT(*),SUM(v),SUM(LENGTH(pad)) FROM test.native_baseline"
        base_sample = "SELECT v FROM test.native_baseline SAMPLE BASE (99.9999) SEED (23333) WHERE id=1"
        incr_sample = "SELECT v FROM test.native_baseline SAMPLE BLOCK INCR (99.9999) SEED (23333) WHERE id=1"
        row_count = 1400
        for start in range(1, row_count + 1, 200):
            values = ",".join(f"({key},1,REPEAT('x',1024))" for key in range(start, min(row_count + 1, start + 200)))
            query(source, "INSERT INTO test.native_baseline VALUES " + values)
        query(source, "ALTER SYSTEM MINOR FREEZE")
        expect_no_sstables(source, heap_tablet)
        query(source, "DELETE FROM test.native_baseline WHERE id=2")
        create_fulltext_rows(source)
        major_compact(source)
        expect(query(source, FULLTEXT_READ), FULLTEXT_AFTER_MAJOR)
        query(source, "ALTER SYSTEM MINOR FREEZE")
        query(source, "CREATE DATABASE native_partitioned")
        create_subpartitioned_index(source, primary, primary_dir / "log/seekdb.log",
                                    baseline_subpartitioned, baseline_subpartitioned_index)
        baseline_subpartitioned_tablets = subpartitioned_index_tablets(source, baseline_subpartitioned)
        expect(len(baseline_subpartitioned_tablets), 12)
        print("SUBPARTITIONED_BASELINE_BEFORE_STANDBY", baseline_subpartitioned_tablets, flush=True)
        expected = ((row_count - 1, row_count - 1, (row_count - 1) * 1024),)
        expect_only_mds_sstables(source)
        with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
            wait_for_rows(replica, baseline_subpartitioned_read, SUBPARTITIONED_INDEX_ROWS)
            expect(subpartitioned_index_tablets(replica, baseline_subpartitioned),
                   baseline_subpartitioned_tablets)
            check_subpartitioned_index_rows(replica, baseline_subpartitioned,
                                            baseline_subpartitioned_index)
            print("SUBPARTITIONED_BASELINE_PHYSICAL_COPY", baseline_subpartitioned_tablets, flush=True)
            wait_for_rows(replica, baseline, expected)
            wait_for_rows(replica, base_sample, ((1,),))
            expect(query(replica, incr_sample), ())
            expect_only_mds_sstables(replica)
            for (tablet,) in system_tablets:
                expect(query(replica, "SELECT table_type FROM oceanbase.__all_virtual_table_mgr "
                                      f"WHERE tablet_id={tablet}"), ())
            query(source, "CREATE DATABASE native_catalog_replay")
            wait_for_rows(replica, catalog_read, catalog_rows)
            wait_for_rows(replica, FULLTEXT_READ, FULLTEXT_AFTER_MAJOR)
            seed_online_fulltext_rows(source)
            query(source, ONLINE_FULLTEXT_DDL)
            wait_for_rows(replica, ONLINE_FULLTEXT_READ, ((1,), (2,), (5,)))
            query(source, "UPDATE native_fts.online_docs SET body='pear' WHERE id=2")
            wait_for_rows(replica, ONLINE_FULLTEXT_READ, ((1,), (5,)))
            seed_multivalue_rows(source)
            query(source, MULTIVALUE_DDL)
            wait_for_rows(replica, MULTIVALUE_READ, ((1,), (3,)))
            query(source, """UPDATE native_multivalue.docs SET j='{"v":[9]}' WHERE id=3""")
            wait_for_rows(replica, MULTIVALUE_READ, ((1,),))
            seed_spatial_rows(source)
            query(source, SPATIAL_DDL + " GLOBAL")
            wait_for_rows(replica, SPATIAL_READ, ((1,),))
            query(source, "UPDATE native_spatial.geo_rows SET g=ST_GeomFromText('POINT(8 8)') WHERE id=3")
            wait_for_rows(replica, SPATIAL_READ, ((1,), (3,)))
            create_ivf_flat_rows(source, online=True, port=primary,
                                 log_path=primary_dir / "log/seekdb.log")
            wait_for_rows(replica, IVF_FLAT_READ, IVF_FLAT_ROWS)
            create_hnsw_rows(source, primary, primary_dir / "log/seekdb.log")
            wait_for_rows(replica, HNSW_READ, HNSW_ROWS)
            wait_for_rows(replica, lob, ((b"\x00a" * 120000,),))
            wait_for_rows(replica, document, ((1, 160000, "ab"),))
            wait_for_rows(replica, typed_values, (("POINT(2 3)", 6, 0),))
            wait_for_rows(replica, heap_scan, ((7,), (7,)))
            assert (standby_dir / "store/tablet/data").stat().st_size > 1024 * 1024, (
                "standby did not persist the Rust physical baseline"
            )
            query(source, "CREATE TABLE test.native_checkpoint_probe(id INT PRIMARY KEY,v INT, "
                          "twice_v INT GENERATED ALWAYS AS (2 * v) STORED, "
                          "label INT GENERATED ALWAYS AS (v + 3) VIRTUAL) ORGANIZATION HEAP "
                          "MICRO_INDEX_CLUSTERED=TRUE")
            query(source, "CREATE TABLE test.native_heap_replay (v INT)")
            query(source, "INSERT INTO test.native_heap_replay VALUES (9),(9)")
            wait_for_rows(replica, heap_replay, ((9,), (9,)))
            query(source, "ALTER TABLE test.native_heap_replay ADD seq BIGINT AUTO_INCREMENT")
            wait_for_rows(replica, heap_sequence, ((2, 2),))
            sequence_tablet = query(source, "SELECT tablet_id FROM oceanbase.__all_table "
                                            "WHERE table_name='native_heap_replay'")[0][0]
            tablet = query(source, "SELECT tablet_id FROM oceanbase.__all_table "
                                   "WHERE table_name='native_checkpoint_probe'")[0][0]
            query(source, "INSERT INTO test.native_checkpoint_probe(id,v) VALUES (1,10),(2,20)")
            wait_for_rows(replica, statement, ((1, 10), (2, 20)))
            query(source, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
            expect_no_sstables(source, tablet)
            query(source, "CREATE UNIQUE INDEX ux_checkpoint_v ON test.native_checkpoint_probe(twice_v)")
            wait_for_rows(replica, index_statement, ((1, 10, 20, 13), (2, 20, 40, 23)))
            query(source, "CREATE TABLE test.native_partitioned_index "
                          "(id INT NOT NULL, v INT NOT NULL, PRIMARY KEY(id,v)) "
                          "PARTITION BY HASH(v) PARTITIONS 4")
            query(source, "INSERT INTO test.native_partitioned_index VALUES(1,10),(2,20),(3,13)")
            query(source, "CREATE UNIQUE INDEX ux_pv ON test.native_partitioned_index(v) PARALLEL 4")
            wait_for_rows(replica, partitioned_index, ((1, 10), (3, 13), (2, 20)))
            query(source, "CREATE INDEX ix_global_v ON test.native_partitioned_index(v) "
                          "GLOBAL PARTITION BY HASH(v) PARTITIONS 3")
            wait_for_rows(replica, global_index, ((1, 10), (3, 13), (2, 20)))
            query(source, "UPDATE test.native_partitioned_index SET v=23 WHERE id=2 AND v=20")
            wait_for_rows(replica, global_index, ((1, 10), (3, 13), (2, 23)))
            print("SUBPARTITIONED_ONLINE_REPLAY_BEGIN", flush=True)
            create_subpartitioned_index(source, primary, primary_dir / "log/seekdb.log")
            wait_for_rows(replica, SUBPARTITIONED_INDEX_READ, SUBPARTITIONED_INDEX_ROWS)
            check_subpartitioned_index_rows(replica)
            print("SUBPARTITIONED_ONLINE_REPLAY_CHECKED", subpartitioned_index_tablets(replica), flush=True)
            query(source, "CREATE TABLE test.native_fork_source(id INT PRIMARY KEY,v INT,b LONGBLOB,KEY ix_v(v))")
            query(source, "INSERT INTO test.native_fork_source VALUES(1,10,REPEAT(X'0066',65000)),(2,20,'inline')")
            query(source, "FORK TABLE test.native_fork_source TO test.native_fork_target")
            wait_for_fork(source, "native_fork_target")
            query(source, "DROP TABLE test.native_fork_source")
            wait_for_rows(replica, fork_read, ((1, 10), (2, 20)))
            wait_for_rows(replica, fork_lob_read, fork_lob_rows)
            query(source, "UPDATE test.native_checkpoint_probe SET v=11 WHERE id=1")
            query(source, "DELETE FROM test.native_checkpoint_probe WHERE id=2")
            query(source, "UPDATE test.native_lob_baseline SET b=REPEAT(X'0062',150000),"
                          "doc=JSON_SET(doc,'$.rev',2,'$.body',REPEAT('xy',110000)),"
                          "shape=ST_GeomFromText('POINT(4 5)'),samples='[3,4]',embedding='[4,6,3]' WHERE id=1")
            query(source, "ALTER TABLE test.native_lob_baseline ADD COLUMN old_col INT DEFAULT 1")
            query(source, "ALTER TABLE test.native_lob_baseline DROP COLUMN old_col, "
                          "ADD COLUMN new_col INT DEFAULT 2")
            wait_for_rows(replica, rebuilt_column, ((2,),))
            query(source, "INSERT INTO test.native_heap_baseline VALUES (8)")
            query(source, "UPDATE native_fts.search_docs SET body=REPEAT('brown ',61) WHERE id=3")
            wait_for_rows(replica, lob, ((b"\x00b" * 150000,),))
            wait_for_rows(replica, document, ((2, 220000, "xy"),))
            wait_for_rows(replica, typed_values, (("POINT(4 5)", 7, 5),))
            wait_for_rows(replica, heap_scan, ((7,), (7,), (8,)))
            wait_for_rows(replica, statement, ((1, 11),))
            wait_for_rows(replica, index_statement, ((1, 11, 22, 14),))
            expect_only_mds_sstables(replica)
        with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
            wait_for_rows(replica, statement, ((1, 11),))
            wait_for_rows(replica, catalog_read, catalog_rows)
            wait_for_rows(replica, baseline, expected)
            wait_for_rows(replica, partitioned_index, ((1, 10), (3, 13), (2, 23)))
            wait_for_rows(replica, global_index, ((1, 10), (3, 13), (2, 23)))
            wait_for_rows(replica, baseline_subpartitioned_read, SUBPARTITIONED_INDEX_ROWS)
            expect(subpartitioned_index_tablets(replica, baseline_subpartitioned),
                   baseline_subpartitioned_tablets)
            check_subpartitioned_index_rows(replica, baseline_subpartitioned,
                                            baseline_subpartitioned_index)
            wait_for_rows(replica, SUBPARTITIONED_INDEX_READ, SUBPARTITIONED_INDEX_ROWS)
            check_subpartitioned_index_rows(replica)
            wait_for_rows(replica, fork_read, ((1, 10), (2, 20)))
            wait_for_rows(replica, fork_lob_read, fork_lob_rows)
            wait_for_rows(replica, lob, ((b"\x00b" * 150000,),))
            wait_for_rows(replica, document, ((2, 220000, "xy"),))
            wait_for_rows(replica, typed_values, (("POINT(4 5)", 7, 5),))
            wait_for_rows(replica, heap_scan, ((7,), (7,), (8,)))
            wait_for_rows(replica, FULLTEXT_READ, FULLTEXT_AFTER_MAJOR)
            wait_for_rows(replica, rebuilt_column, ((2,),))
            wait_for_rows(replica, ONLINE_FULLTEXT_READ, ((1,), (5,)))
            wait_for_rows(replica, MULTIVALUE_READ, ((1,),))
            wait_for_rows(replica, SPATIAL_READ, ((1,), (3,)))
            wait_for_rows(replica, IVF_FLAT_READ, IVF_FLAT_ROWS)
            wait_for_rows(replica, HNSW_READ, HNSW_ROWS)
            expect_only_mds_sstables(replica)
            source_process.kill()
            source_process.wait(timeout=15)
            query(replica, "ALTER SYSTEM ACTIVATE STANDBY")
            query(replica, "DROP DATABASE native_catalog_replay")
            expect(query(replica, catalog_read), ())
            query(replica, "DELETE FROM native_vector.hnsw_items WHERE id=4")
            expect(query(replica, HNSW_READ), ((5,), (2,), (3,)))
            query(replica, "DELETE FROM native_vector.items WHERE id=4")
            expect(query(replica, IVF_FLAT_READ), ((5,), (2,), (3,)))
            query(replica, "DELETE FROM native_spatial.geo_rows WHERE id=1")
            expect(query(replica, SPATIAL_READ), ((3,),))
            query(replica, """INSERT INTO native_multivalue.docs VALUES (4,'{"v":[7,7]}')""")
            expect(query(replica, MULTIVALUE_READ), ((1,), (4,)))
            query(replica, "INSERT INTO native_fts.online_docs VALUES (6,'apple black')")
            expect(query(replica, ONLINE_FULLTEXT_READ), ((1,), (5,), (6,)))
            query(replica, "UPDATE native_fts.search_docs SET body='apple green' WHERE id=2")
            expect(query(replica, FULLTEXT_READ), (FULLTEXT_AFTER_MAJOR[0], (2, 0.406827881)))
            try:
                query(replica, "INSERT INTO test.native_checkpoint_probe(id,v) VALUES(1,100)")
            except pymysql.IntegrityError as error:
                expect(error.args[0], 1062)
            else:
                raise AssertionError("promoted heap accepted a duplicate primary key")
            query(replica, "INSERT INTO test.native_checkpoint_probe(id,v) VALUES (3,30)")
            query(replica, "INSERT INTO test.native_heap_baseline VALUES (7)")
            sequence_max = query(replica, "SELECT MAX(seq) FROM test.native_heap_replay")[0][0]
            query(replica, "INSERT INTO test.native_heap_replay(v) VALUES (9)")
            expect(query(replica, heap_sequence), ((3, 3),))
            expect(query(replica, f"SELECT COUNT(*) FROM test.native_heap_replay WHERE seq>{sequence_max}"),
                   ((1,),))
            query(replica, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={sequence_tablet}")
            expect_no_non_mds_sstables(replica, sequence_tablet)
            query(replica, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={heap_tablet}")
            expect_no_sstables(replica, heap_tablet)
            expect(query(replica, heap_scan), ((7,), (7,), (7,), (8,)))
            expect(query(replica, heap_replay), ((9,), (9,), (9,)))
            query(replica, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
            expect_no_sstables(replica, tablet)
            expect(query(replica, statement), ((1, 11), (3, 30)))
            expect(query(replica, index_statement), ((1, 11, 22, 14), (3, 30, 60, 33)))
            query(replica, "INSERT INTO test.native_partitioned_index VALUES(4,16)")
            expect(query(replica, partitioned_index), ((1, 10), (3, 13), (4, 16), (2, 23)))
            expect(query(replica, global_index), ((1, 10), (3, 13), (4, 16), (2, 23)))
            baseline_table = f"native_partitioned.{baseline_subpartitioned}"
            expect(query(replica, f"SELECT id,v,w FROM {baseline_table} PARTITION(p2sp1) "
                                  "WHERE id=22 AND v=31"), ((22, 31, "six"),))
            query(replica, f"UPDATE {baseline_table} SET id=5,v=40,w='promoted' WHERE id=22 AND v=31")
            expect(query(replica, f"SELECT id,v,w FROM {baseline_table} FORCE INDEX(PRIMARY) "
                                  "WHERE id=22 AND v=31"), ())
            expect(query(replica, f"SELECT id,v,w FROM {baseline_table} FORCE INDEX(PRIMARY) "
                                  "WHERE id=5 AND v=40"), ((5, 40, "promoted"),))
            expect(query(replica, f"SELECT id,v,w FROM {baseline_table} PARTITION(p2sp1) "
                                  "WHERE id=22 AND v=31"), ())
            moved_rows = query(replica, f"SELECT id,v,w FROM {baseline_table} PARTITION(p0sp0) "
                                        "WHERE id=5 AND v=40")
            moved_rows += query(replica, f"SELECT id,v,w FROM {baseline_table} PARTITION(p0sp1) "
                                         "WHERE id=5 AND v=40")
            expect(moved_rows, ((5, 40, "promoted"),))
            check_subpartitioned_index_rows(replica, baseline_subpartitioned,
                                            baseline_subpartitioned_index,
                                            baseline_subpartitioned_promoted)
            print("SUBPARTITIONED_PROMOTED_CROSS_SUBPARTITION_UPDATE", moved_rows, flush=True)
            check_subpartitioned_index_rows(replica)
            query(replica, "UPDATE test.native_fork_target SET v=11,b=REPEAT(X'0067',70000) WHERE id=1")
            expect(query(replica, fork_read), ((1, 11), (2, 20)))
            expect(query(replica, fork_lob_read), ((b"\x00g" * 70000,),))
            query(replica, "UPDATE test.native_baseline SET v=2 WHERE id=1")
            expect(query(replica, baseline), ((row_count - 1, row_count, (row_count - 1) * 1024),))
            expect(query(replica, base_sample), ((1,),))
            expect(query(replica, incr_sample), ((2,),))
            expect(query(replica, "SELECT id,LENGTH(pad) FROM test.native_baseline FORCE INDEX(ix_v) WHERE v=2"),
                   ((1, 1024),))
            query(replica, "UPDATE test.native_lob_baseline SET b=REPEAT(X'0063',160000),"
                           "doc=JSON_SET(doc,'$.rev',3),shape=ST_GeomFromText('POINT(6 7)'),"
                           "samples='[20]',embedding='[1,2,4]' WHERE id=1")
            query(replica, "ALTER SYSTEM MINOR FREEZE")
            check_subpartitioned_index_rows(replica, baseline_subpartitioned,
                                            baseline_subpartitioned_index,
                                            baseline_subpartitioned_promoted)
            expect(query(replica, lob), ((b"\x00c" * 160000,),))
            expect(query(replica, document), ((3, 220000, "xy"),))
            expect(query(replica, typed_values), (("POINT(6 7)", 20, 1),))
            major_compact(replica)
            expect(query(replica, base_sample), ((2,),))
            expect(query(replica, incr_sample), ())
            expect(query(replica, global_index), ((1, 10), (3, 13), (4, 16), (2, 23)))
            expect_only_mds_sstables(replica)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    parser.add_argument("--scenario", choices=("all", "apply-pending", "catalog-gap", "catalog-writers",
                                               "root-gc", "online-index", "native-image-lifetime",
                                               "checkpoint", "native"),
                        default="all")
    options = parser.parse_args()
    run_dir = Path(tempfile.mkdtemp(prefix="standby-checkpoint-", dir=options.run_dir)).resolve()
    if options.scenario in ("all", "apply-pending"):
        print(f"RUN standby ApplyPending checkpoint retry in {run_dir}", flush=True)
        run_apply_pending(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "online-index"):
        print(f"RUN online index after physical copy checkpoint in {run_dir}", flush=True)
        run_online_index_after_checkpoint(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "catalog-gap"):
        print(f"RUN catalog changes between checkpoint and tablet capture in {run_dir}", flush=True)
        run_catalog_change_during_capture(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "catalog-writers"):
        print(f"RUN overlapping tablet catalog writers in {run_dir}", flush=True)
        run_overlapping_catalog_writers(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "root-gc"):
        print(f"RUN tablet root GC during ownership capture in {run_dir}", flush=True)
        run_root_gc_during_ownership(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "native-image-lifetime"):
        print(f"RUN native image release before SSTable copy in {run_dir}", flush=True)
        run_native_image_lifetime(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "checkpoint"):
        print(f"RUN standby transaction checkpoint in {run_dir}", flush=True)
        run(options.seekdb.resolve(), run_dir)
    if options.scenario in ("all", "native"):
        print(f"RUN Rust tablet copy, replay and standby promotion in {run_dir}", flush=True)
        run_native(options.seekdb.resolve(), run_dir)
    shutil.rmtree(run_dir)
    print("PASS standby transaction checkpoint", flush=True)
