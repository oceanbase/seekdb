#!/usr/bin/env python3
"""Crash/restart regression for HNSW checkpoints, using a private seekdb server.

Requires PyMySQL and a local seekdb executable. For example, run
python3 tests/vector_index/delta_checkpoint.py build/bin/src/observer/seekdb
"""

import argparse
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import threading

import pymysql


CHECKPOINTS = "oceanbase.__all_vector_delta_checkpoint"
QUERY = ("SELECT /*+ INDEX(items vi) */ id FROM items "
         "ORDER BY l2_distance(v,'[0,0,0]') APPROXIMATE LIMIT 4")


@contextmanager
def server(binary, directory, port):
    command = [
        str(binary), "--nodaemon", "--base-dir", directory, "--port", str(port),
        "--log-level", "INFO",
        "--parameter", "datafile_size=1G",
        "--parameter", "datafile_maxsize=2G",
        "--parameter", "log_disk_size=2G",
        "--parameter", "memory_budget=2G",
    ]
    with subprocess.Popen(command, cwd=directory) as process:
        try:
            deadline = time.monotonic() + 90
            while process.poll() is None and time.monotonic() < deadline:
                try:
                    connection = pymysql.connect(host="127.0.0.1", port=port, user="root",
                                                 database="test", autocommit=True,
                                                 connect_timeout=2, read_timeout=90)
                except pymysql.OperationalError:
                    time.sleep(0.2)
                    continue
                with connection, connection.cursor() as cursor:
                    cursor.execute("SET ob_query_timeout=90000000")
                    yield cursor
                return
            raise RuntimeError(f"seekdb failed to start, exit code {process.poll()}")
        finally:
            # Exercise crash recovery. No flush at shutdown should be required.
            if process.poll() is None:
                process.kill()


def wait_for_checkpoint(cursor, previous=0):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        cursor.execute(f"SELECT MAX(generation) FROM {CHECKPOINTS}")
        generation = cursor.fetchone()[0]
        if generation is not None and generation > previous:
            return generation
        time.sleep(0.25)
    raise AssertionError(f"no committed checkpoint newer than {previous}")


def verify_replay(directory, generation, missing, offset=0):
    # Correct SQL also results from a complete rebuild. Check the diagnostic
    # once per restart to prove the saved graph actually served this query.
    log = Path(directory, "log", "seekdb.log")
    deadline = time.monotonic() + 10
    with log.open("rb") as events:
        events.seek(offset)
        while time.monotonic() < deadline:
            for line in events:
                if (b"HNSW delta checkpoint replay" in line
                        and f"added_nodes={missing},".encode() in line
                        and f"generation={generation},".encode() in line
                        and f"missing_count={missing})".encode() in line):
                    return
            time.sleep(0.1)
    raise AssertionError(f"missing replay for generation {generation}, expected {missing} new nodes")


def insert_batch(cursor, first):
    # One statement crosses the scheduling threshold. Keep nearest neighbors unique.
    rows = ",".join(f"({i},'[{i},0,0]')" for i in range(first, first + 1024))
    cursor.execute(f"INSERT INTO items VALUES {rows}")


def check_query(cursor, expected):
    cursor.execute(QUERY)
    observed = tuple(row[0] for row in cursor.fetchall())
    cursor.execute("SELECT id FROM items ORDER BY l2_distance(v,'[0,0,0]') LIMIT 4")
    exact = tuple(row[0] for row in cursor.fetchall())
    if observed != exact or exact != expected:
        raise AssertionError(f"ANN={observed}, exact={exact}, expected={expected}")
    cursor.execute("EXPLAIN " + QUERY)
    if "VECTOR INDEX SCAN" not in str(cursor.fetchall()).upper():
        raise AssertionError("ANN query did not exercise the vector index")


def concurrent_first_reads(port, expected):
    barrier = threading.Barrier(4)

    def read(_):
        with pymysql.connect(host="127.0.0.1", port=port, user="root", database="test",
                             autocommit=True, read_timeout=90) as client, client.cursor() as cursor:
            cursor.execute("SET ob_query_timeout=90000000")
            barrier.wait(timeout=30)
            check_query(cursor, expected)

    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(read, range(4)))


def exercise(binary, directory, port, empty_base):
    log = Path(directory, "log", "seekdb.log")
    with server(binary, directory, port) as cursor:
        cursor.execute("CREATE TABLE items(id INT PRIMARY KEY, v VECTOR(3)) ORGANIZATION INDEX")
        if not empty_base:
            cursor.execute("INSERT INTO items VALUES (1,'[1,0,0]'),(2,'[2,0,0]')")
        cursor.execute("CREATE VECTOR INDEX vi ON items(v) WITH(distance=l2,type=hnsw,lib=vsag)")
        insert_batch(cursor, 3)
        first = wait_for_checkpoint(cursor)

    offset = log.stat().st_size
    with server(binary, directory, port) as cursor:
        # No tail. A restored graph must remain writable.
        check_query(cursor, (3, 4, 5, 6) if empty_base else (1, 2, 3, 4))
        verify_replay(directory, first, 0, offset)
        if empty_base:
            # Move old rows to Index ID while leaving the subsequent tail
            # in Delta Buffer. Their original SCNs need not be consecutive.
            cursor.execute("CALL dbms_vector.refresh_index('vi','items','v',1,'FAST')")
        cursor.execute("BEGIN")
        cursor.execute("INSERT INTO items VALUES (2000,'[0,0,0]')")
        cursor.execute("DELETE FROM items WHERE id=5")
        cursor.execute("ROLLBACK")
        cursor.execute("DELETE FROM items WHERE id=3")
        cursor.execute("UPDATE items SET v='[0.5,0,0]' WHERE id=6")
        cursor.execute("INSERT INTO items VALUES (2001,'[0.25,0,0]')")

    expected = (2001, 6, 4, 5) if empty_base else (2001, 6, 1, 2)
    offset = log.stat().st_size
    with server(binary, directory, port) as cursor:
        # The committed tail must override old membership. Rolled-back vertices
        # must not enter the visible candidate set.
        if empty_base:
            concurrent_first_reads(port, expected)
        else:
            check_query(cursor, expected)
        verify_replay(directory, first, 2, offset)
        insert_batch(cursor, 3000)
        second = wait_for_checkpoint(cursor, first)
        cursor.execute(f"UPDATE {CHECKPOINTS} SET payload_checksum=payload_checksum ^ 1 "
                       "WHERE generation=%s", (second,))
        if cursor.rowcount == 0:
            raise AssertionError("failed to damage test checkpoint")

    offset = log.stat().st_size
    with server(binary, directory, port) as cursor:
        check_query(cursor, expected)
        verify_replay(directory, first, 1026, offset)
        cursor.execute(f"UPDATE {CHECKPOINTS} SET payload_checksum=payload_checksum ^ 1 "
                       "WHERE generation=%s", (first,))
        if cursor.rowcount == 0:
            raise AssertionError("previous generation was not retained")

    with server(binary, directory, port) as cursor:
        check_query(cursor, expected)
        # A cold start without any saved generation must also replay the Delta.
        cursor.execute(f"DELETE FROM {CHECKPOINTS}")
        if cursor.rowcount == 0:
            raise AssertionError("no checkpoints to remove")

    with server(binary, directory, port) as cursor:
        check_query(cursor, expected)


def exercise_deletes(binary, directory, port):
    # A Delta with only tombstones has no graph bytes to deserialize.
    with server(binary, directory, port) as cursor:
        cursor.execute("CREATE TABLE items(id INT PRIMARY KEY, v VECTOR(3)) ORGANIZATION INDEX")
        insert_batch(cursor, 1)
        cursor.execute("INSERT INTO items VALUES (1025,'[1025,0,0]'),(1026,'[1026,0,0]'),"
                       "(1027,'[1027,0,0]'),(1028,'[1028,0,0]')")
        cursor.execute("CREATE VECTOR INDEX vi ON items(v) WITH(distance=l2,type=hnsw,lib=vsag)")
        cursor.execute("DELETE FROM items WHERE id<=1024")
        generation = wait_for_checkpoint(cursor)

    with server(binary, directory, port) as cursor:
        check_query(cursor, (1025, 1026, 1027, 1028))
        verify_replay(directory, generation, 0)


def exercise_async(binary, directory, port):
    with server(binary, directory, port) as cursor:
        cursor.execute("CREATE TABLE items(id INT PRIMARY KEY, v VECTOR(3)) ORGANIZATION HEAP")
        cursor.execute("CREATE VECTOR INDEX vi ON items(v) "
                       "WITH(distance=l2,type=hnsw,lib=vsag,sync_mode=async)")
        insert_batch(cursor, 1)
        generation = wait_for_checkpoint(cursor)

    with server(binary, directory, port) as cursor:
        check_query(cursor, (1, 2, 3, 4))
        verify_replay(directory, generation, 0)
        # Crash before waiting for consumption. A restored graph must not
        # advance the change stream past these new committed rows.
        cursor.execute("INSERT INTO items VALUES (2000,'[0.1,0,0]'),(2001,'[0.2,0,0]')")

    expected = (2000, 2001, 1, 2)
    with server(binary, directory, port) as cursor:
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            cursor.execute(QUERY)
            if tuple(row[0] for row in cursor.fetchall()) == expected:
                break
            time.sleep(0.25)
        check_query(cursor, expected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    for name, scenario, options in (
        ("nonempty Base", exercise, (False,)),
        ("empty Base", exercise, (True,)),
        ("deletes only", exercise_deletes, ()),
        ("async consumption", exercise_async, ()),
    ):
        with tempfile.TemporaryDirectory(prefix="delta-checkpoint-") as directory:
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            try:
                scenario(args.binary.resolve(), directory, port, *options)
            except Exception:
                log = Path(directory, "log", "seekdb.log")
                if log.is_file():
                    with log.open(errors="replace") as events:
                        recent = deque((line for line in events if "HNSW delta checkpoint" in line), 12)
                    print("".join(recent))
                raise
            print(f"PASS {name}")


if __name__ == "__main__":
    main()
