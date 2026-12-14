"""Exercise Rust-owned SQL rows with python3 native_tablet_storage.py /path/to/seekdb."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
from datetime import datetime
from decimal import Decimal
from hashlib import sha256
import os
from pathlib import Path
import re
import shutil
import tempfile
import time

import pymysql

from pending_tablet_root import (connect, expect, expect_no_non_mds_sstables, expect_no_sstables,
                                 instance, minor_sstable_end, query, reserve_port, sstable_counts)
from wide_row_update import major_compact


def create_row_sample_table(conn, table):
    query(conn, f"CREATE TABLE native_sampling.{table}(id INT PRIMARY KEY, v INT, note VARCHAR(16) DEFAULT 'kept')")
    values = ",".join(f"({i},{i * 2})" for i in range(1, 261))
    query(conn, f"INSERT INTO native_sampling.{table}(id,v) VALUES {values}")
    tablet = int(query(conn, "SELECT tablet_id FROM oceanbase.__all_table "
                             f"WHERE table_name='{table}'")[0][0])
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    return tablet


def sample_rows(conn, table):
    return query(conn, f"SELECT id,v FROM native_sampling.{table} SAMPLE (30) SEED (23333) ORDER BY id")


def check_native_row_sample(conn, expected):
    expect(sample_rows(conn, "native_sample"), expected)
    query(conn, "BEGIN")
    row_id = expected[0][0]
    query(conn, f"UPDATE native_sampling.native_sample SET v=999 WHERE id={row_id}")
    expect(sample_rows(conn, "native_sample"), ((row_id, 999), *expected[1:]))
    query(conn, "ROLLBACK")
    expect(sample_rows(conn, "native_sample"), expected)


def block_sample_rows(conn, order="ASC", percent=50):
    return query(conn, "SELECT id,v FROM native_sampling.native_blocks "
                       f"SAMPLE BLOCK ({percent}) SEED (23333) "
                       f"WHERE id > 3 AND id <= 4090 ORDER BY id {order}")


def check_scoped_samples(conn):
    table = "native_sampling.native_sample"
    for block in ("", "BLOCK "):
        base = f"SELECT id,v FROM {table} SAMPLE {block}BASE (99.9999) SEED (23333)"
        expect(query(conn, base + " WHERE id <= 4 OR id = 261 ORDER BY id DESC"),
               ((4, 8), (3, 6), (2, 4), (1, 2)))
        incr = f"SELECT id,v,note FROM {table} SAMPLE {block}INCR (99.9999) SEED (23333)"
        expect(query(conn, incr + " WHERE id <= 4 OR id = 261 ORDER BY id"),
               ((1, -10, "kept"), (261, 522, "kept")))
        expect(query(conn, incr + " WHERE id=3"), ())


def check_pending_major_history(conn):
    query(conn, "ALTER SYSTEM SET undo_retention=0")
    query(conn, "ALTER SYSTEM SET merger_check_interval='10s'")
    query(conn, "ALTER SYSTEM SET ob_compaction_schedule_interval='3s'")
    query(conn, "ALTER SYSTEM SUSPEND MERGE")
    query(conn, "ALTER SYSTEM MAJOR FREEZE")
    cutoff = int(query(conn, "SELECT MAX(frozen_scn) FROM oceanbase.__all_freeze_info")[0][0])
    assert cutoff > 1
    table = "native_sampling.native_sample"
    query(conn, f"UPDATE {table} SET v=-10 WHERE id=1")
    query(conn, f"DELETE FROM {table} WHERE id=2")
    query(conn, f"INSERT INTO {table}(id,v) VALUES(261,522)")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    scan = f"SELECT v FROM {table} AS OF SNAPSHOT"
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        expect(query(conn, f"{scan} {cutoff} WHERE id=1"), ((2,),))
        try:
            query(conn, f"{scan} {cutoff - 1} WHERE id=1")
        except pymysql.MySQLError as error:
            if error.args[0] not in (4138, 9145):
                raise
            break
        time.sleep(1)
    else:
        raise AssertionError("history floor did not reach the pending major cutoff")

    query(conn, "ALTER SYSTEM RESUME MERGE")
    status = "SELECT frozen_scn,last_scn,is_error FROM oceanbase.DBA_OB_MAJOR_COMPACTION"
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        frozen, merged, error = query(conn, status)[0]
        assert error != "YES", (frozen, merged, error)
        if int(merged) >= cutoff:
            expect(query(conn, f"SELECT v FROM {table} WHERE id=1"), ((-10,),))
            check_scoped_samples(conn)
            query(conn, "BEGIN")
            query(conn, f"UPDATE {table} SET v=-30 WHERE id=3")
            query(conn, f"DELETE FROM {table} WHERE id=261")
            expect(query(conn, f"SELECT id,v,note FROM {table} SAMPLE BLOCK INCR (99.9999) SEED (23333) "
                               "WHERE id <= 4 OR id = 261 ORDER BY id"),
                   ((1, -10, "kept"), (3, -30, "kept")))
            query(conn, "ROLLBACK")
            return
        time.sleep(1)
    raise AssertionError("major merge did not complete after resume")


def check_native_block_sample(conn):
    query(conn, "CREATE TABLE native_sampling.native_blocks(id INT PRIMARY KEY, v INT)")
    for start in range(1, 4097, 512):
        values = ",".join(f"({i},{2 * i})" for i in range(start, start + 512))
        query(conn, f"INSERT INTO native_sampling.native_blocks VALUES {values}")
    complete = tuple((i, 2 * i) for i in range(4, 4091))
    expect(block_sample_rows(conn, percent=3), complete)
    tablet = int(query(conn, "SELECT tablet_id FROM oceanbase.__all_table "
                             "WHERE table_name='native_blocks'")[0][0])
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect_no_sstables(conn, tablet)
    sampled = block_sample_rows(conn)
    assert 128 < len(sampled) < len(complete), len(sampled)
    assert set(sampled).issubset(complete)
    assert len(set(sampled)) == len(sampled)
    expect(block_sample_rows(conn), sampled)
    expect(block_sample_rows(conn, order="DESC"), sampled[::-1])
    expect(query(conn, "SELECT id FROM native_sampling.native_blocks "
                       "SAMPLE BLOCK (99.9999) SEED (23333) "
                       "WHERE id BETWEEN 12 AND 20 OR id BETWEEN 3001 AND 3013 ORDER BY id"),
           tuple((i,) for i in (*range(12, 21), *range(3001, 3014))))
    query(conn, "BEGIN")
    updated, deleted = sampled[0][0], sampled[1][0]
    query(conn, f"UPDATE native_sampling.native_blocks SET v=-1 WHERE id={updated}")
    query(conn, f"DELETE FROM native_sampling.native_blocks WHERE id={deleted}")
    expect(block_sample_rows(conn), ((updated, -1), *sampled[2:]))
    query(conn, "ROLLBACK")
    expect(block_sample_rows(conn), sampled)
    return sampled


def check_parallel_range_scan(conn):
    aggregate = ("SELECT /*+ PARALLEL(4) */ COUNT(*),SUM(id),SUM(LENGTH(pad)) "
                 "FROM native_sampling.parallel_ranges")
    expect(query(conn, aggregate), ((4300, sum(range(1, 4301)), 4300 * 4096),))
    expect(query(conn, aggregate + " WHERE tag='tag'"), ((0, None, None),))
    expect(query(conn, aggregate + " WHERE tag='Tag' AND id>382 AND id<=3888"),
           ((3506, sum(range(383, 3889)), 3506 * 4096),))
    for bounds in (((1, 1200), (1700, 2800), (3300, 4300)),
                   ((1, 1700), (1200, 2800), (2800, 4300))):
        predicates = [f"(tag='Tag' AND id BETWEEN {start} AND {end})" for start, end in bounds]
        ids = {i for start, end in bounds for i in range(start, end + 1)}
        expect(query(conn, aggregate + " WHERE " + " OR ".join(predicates)),
               ((len(ids), sum(ids), len(ids) * 4096),))
    expect(query(conn, "SELECT /*+ PARALLEL(4) */ id FROM native_sampling.parallel_ranges "
                       "WHERE tag='Tag' AND id>1100 AND id<1650 ORDER BY id DESC"),
           tuple((i,) for i in range(1649, 1100, -1)))


def check_grouped_aggregation(conn):
    table = "native_sampling.grouped_rows"
    query(conn, f"CREATE TABLE {table}(id INT PRIMARY KEY, g INT, v INT)")
    query(conn, f"INSERT INTO {table} VALUES(1,1,10),(2,2,20),(3,1,30),(4,NULL,40),(5,1,NULL)")
    tablet = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='grouped_rows'")[0][0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expected = ((None, 1, 40, 40, 40), (1, 3, 40, 10, 30), (2, 1, 20, 20, 20))
    force_plan = "ALTER SYSTEM SET_TP tp_name='EN_FORCE_GBY_PUSHDOWN_STORAGE', occur=100, error_code="
    query(conn, force_plan + "1")
    try:
        for rowset in (16, 0):
            sql = (f"SELECT /*+ OPT_PARAM('ROWSETS_MAX_ROWS' {rowset}) */ g,COUNT(*),SUM(v),MIN(v),MAX(v) "
                   f"FROM {table} GROUP BY g ORDER BY g")
            plan = query(conn, "EXPLAIN " + sql)
            assert any("pushdown_groupby(" in row[0] for row in plan), plan
            expect(query(conn, sql), expected)
            query(conn, "BEGIN")
            query(conn, f"UPDATE {table} SET v=31 WHERE id=3")
            query(conn, f"DELETE FROM {table} WHERE id=2")
            expect(query(conn, sql), ((None, 1, 40, 40, 40), (1, 3, 41, 10, 31)))
            query(conn, "ROLLBACK")
            expect(query(conn, sql), expected)
    finally:
        query(conn, force_plan + "0")


def check_range_estimation(conn):
    table = "native_sampling.estimated_rows"
    query(conn, f"CREATE TABLE {table}(id INT PRIMARY KEY, v INT, pad VARBINARY(8192))")
    values = ",".join(f"({i},{i},REPEAT('x',8192))" for i in range(1, 129))
    query(conn, f"INSERT INTO {table} VALUES {values}")
    tablet = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='estimated_rows'")[0][0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    query(conn, f"DELETE FROM {table} WHERE id BETWEEN 40 AND 49")
    query(conn, f"INSERT INTO {table}(id,v) VALUES(130,130),(131,131)")
    for predicate, expected in (("", 120), (" WHERE id BETWEEN 30 AND 60", 21),
                                (" WHERE id BETWEEN 5 AND 12 OR id BETWEEN 41 AND 55", 14)):
        sql = f"SELECT id,v FROM {table}" + predicate
        expect(len(query(conn, sql)), expected)
        plan = query(conn, "EXPLAIN " + sql)
        scans = [line.split("|") for (line,) in plan if "TABLE" in line and "estimated_rows" in line]
        assert len(scans) == 1, plan
        expect(int(scans[0][4]), expected)


def create_parallel_range_scan(conn):
    query(conn, "CREATE TABLE native_sampling.parallel_ranges("
                "tag VARCHAR(16) COLLATE C, id INT, pad VARBINARY(4096), "
                "PRIMARY KEY(tag,id)) ORGANIZATION INDEX")
    for start in range(1, 4301, 100):
        values = ",".join(f"('Tag',{i},REPEAT('x',4096))" for i in range(start, min(start + 100, 4301)))
        query(conn, f"INSERT INTO native_sampling.parallel_ranges VALUES {values}")
    tablet = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='parallel_ranges'")[0][0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect_no_sstables(conn, tablet)
    check_parallel_range_scan(conn)


def check_string_rows(conn):
    expect(query(conn, "SELECT value_bytes FROM native_strings.by_name WHERE name='Alpha' AND seq=1"),
           ((b"a\x00",),))
    expect(query(conn, "SELECT seq FROM native_strings.by_name WHERE name='aLPHA' ORDER BY seq DESC"), ())
    expect(query(conn, "SELECT seq FROM native_strings.by_name WHERE name='alpha'"), ((2,),))
    expect(query(conn, "SELECT name FROM native_strings.by_name WHERE name<'bETA' ORDER BY name,seq"),
           (("Alpha",), ("Beta",), ("alpha",)))
    expect(query(conn, "SELECT k,tag FROM native_strings.by_bytes WHERE k >= X'6100' ORDER BY k,seq"),
           ((b"a\x00", "prefix"), (b"a" + bytes(1024), "long"), (b"a\x00\xff", "suffix")))


def create_string_rows(conn):
    query(conn, "CREATE DATABASE native_strings")
    query(conn, "CREATE TABLE native_strings.by_name ("
                "name VARCHAR(24) CHARACTER SET utf8mb4 COLLATE C, "
                "seq INT, value_bytes VARBINARY(32), PRIMARY KEY(name,seq))")
    query(conn, "INSERT INTO native_strings.by_name VALUES "
                "('Alpha',1,X'6100'),('alpha',2,X'62'),('Beta',1,X'63')")
    query(conn, "CREATE TABLE native_strings.by_bytes ("
                "k VARBINARY(2048), seq INT, tag CHAR(24), PRIMARY KEY(k,seq))")
    query(conn, "INSERT INTO native_strings.by_bytes VALUES "
                "(X'61',1,'short'),(X'6100',1,'prefix'),(X'6100ff',1,'suffix'),"
                "(CONCAT(X'61',REPEAT(X'00',1024)),1,'long')")
    check_string_rows(conn)
    for table in ("by_name", "by_bytes"):
        tablet = int(query(conn, f"SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='{table}'")[0][0])
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect_no_sstables(conn, tablet)
    check_string_rows(conn)
    try:
        query(conn, "INSERT INTO native_strings.by_name VALUES('Alpha',1,X'ff')")
    except pymysql.IntegrityError as error:
        expect(error.args[0], 1062)
    else:
        raise AssertionError("insert accepted a duplicate disk-only key")


SCALAR_TABLE = "native_rows.scalar_rows"


def check_extended_keys(conn):
    expect(query(conn, "SELECT state,opts,id FROM native_strings.enum_keys FORCE INDEX(PRIMARY) "
                       "WHERE state BETWEEN 1 AND 2 ORDER BY state,opts"),
           (("z", "", 3), ("z", "x,y", 1), ("a", "y", 2)))
    expect(query(conn, "SELECT id FROM native_strings.text_prefix FORCE INDEX(ux_body) "
                       "WHERE body=CONCAT('wxyz',REPEAT('c',6000))"), ((3,),))
    expect(query(conn, "SELECT id FROM native_strings.text_prefix FORCE INDEX(ux_body) "
                       "WHERE body=CONCAT('Abcd',REPEAT('a',6000))"), ((1,),))
    expect(query(conn, "SELECT id FROM native_strings.text_prefix FORCE INDEX(ux_body) "
                       "WHERE body=CONCAT('efgh',REPEAT('b',6000))"), ())
    expect(query(conn, "SELECT id FROM native_strings.blob_prefix FORCE INDEX(ux_body) "
                       "WHERE body=CONCAT(X'010004',REPEAT(X'FE',6000))"), ((2,),))
    for statement in (
        "INSERT INTO native_strings.enum_keys VALUES('z','y,x',99)",
        "INSERT INTO native_strings.text_prefix VALUES(99,'abcd-same-prefix')",
        "INSERT INTO native_strings.text_prefix VALUES(99,CONCAT('abcd',REPEAT('z',6000)))",
        "INSERT INTO native_strings.blob_prefix VALUES(99,X'010004AA')",
    ):
        try:
            query(conn, statement)
        except pymysql.IntegrityError as error:
            expect(error.args[0], 1062)
        else:
            raise AssertionError(f"insert accepted duplicate key: {statement}")


def create_extended_keys(conn):
    query(conn, "CREATE TABLE native_strings.enum_keys ("
                "state ENUM('z','a','no') NOT NULL, opts SET('x','y') NOT NULL, id INT, "
                "PRIMARY KEY(state,opts)) ORGANIZATION INDEX")
    query(conn, "INSERT INTO native_strings.enum_keys VALUES "
                "('z','x,y',1),('a','y',2),('z','',3),('no','x',4)")
    query(conn, "CREATE TABLE native_strings.text_prefix "
                "(id INT PRIMARY KEY, body TEXT COLLATE C) LOB_INROW_THRESHOLD=1024")
    query(conn, "INSERT INTO native_strings.text_prefix VALUES "
                "(1,CONCAT('Abcd',REPEAT('a',6000))),(2,CONCAT('efgh',REPEAT('b',6000))),(3,NULL)")
    query(conn, "CREATE UNIQUE INDEX ux_body ON native_strings.text_prefix(body(4))")
    query(conn, "UPDATE native_strings.text_prefix SET body=CONCAT('wxyz',REPEAT('c',6000)) WHERE id=3")
    query(conn, "DELETE FROM native_strings.text_prefix WHERE id=2")
    query(conn, "CREATE TABLE native_strings.blob_prefix "
                "(id INT PRIMARY KEY, body BLOB, UNIQUE KEY ux_body(body(3))) LOB_INROW_THRESHOLD=1024")
    query(conn, "INSERT INTO native_strings.blob_prefix VALUES "
                "(1,X'010003'),(2,CONCAT(X'010004',REPEAT(X'FE',6000)))")
    tablets = query(conn, "SELECT s.tablet_id FROM oceanbase.__all_table s "
                          "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                          "WHERE d.table_name IN ('enum_keys','text_prefix','blob_prefix')")
    expect(len(tablets), 9)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))
    check_extended_keys(conn)


def check_scalar_rows(conn):
    query(conn, "SET time_zone='+00:00'")
    expect(query(conn, f"SELECT tag,moment,stamp FROM {SCALAR_TABLE} WHERE amount=-200.5 AND day='2024-02-29'"),
           (("before", datetime(2024, 2, 29, 23, 0, 0, 125000), datetime(2024, 2, 28, 14, 0, 0, 125000)),))
    expect(query(conn, f"SELECT amount,tag FROM {SCALAR_TABLE} "
                       "WHERE amount BETWEEN -200.5 AND 100.125 ORDER BY amount DESC"),
           ((Decimal("100.125"), "after"), (Decimal("-2"), "middle"), (Decimal("-200.5"), "before")))
    expect(query(conn, f"SELECT tag, score, flags+0, state, options, yr FROM {SCALAR_TABLE} "
                       "FORCE INDEX(ux_clock) WHERE clock >= '-01:30:00' AND clock < '02:00:00' "
                       "ORDER BY clock"),
           (("before", -2.5, 3, "open", "a", 2024), ("middle", 4.5, 5, "closed", "a,b", 2035)))
    expect(query(conn, f"SELECT moment IS NULL, stamp IS NULL, f, clock IS NULL "
                       f"FROM {SCALAR_TABLE} WHERE amount=100.125"), ((1, 1, 0.5, 1),))


def create_scalar_rows(conn):
    query(conn, "SET time_zone='+00:00'")
    query(conn, f"CREATE TABLE {SCALAR_TABLE} (amount DECIMAL(40,8), day DATE, tag VARCHAR(12), "
                "moment DATETIME(6), stamp TIMESTAMP(6) NULL, clock TIME(6), yr YEAR, "
                "f FLOAT, score DOUBLE, flags BIT(8), state ENUM('open','closed'), options SET('a','b'), "
                "PRIMARY KEY(amount,day))")
    query(conn, f"INSERT INTO {SCALAR_TABLE} VALUES "
                "(100.125,'2025-09-01','after',NULL,NULL,NULL,2000,0.5,1.25,b'00000001','open',''),"
                "(-200.5,'2024-02-29','before','2024-02-29 23:00:00.125','2024-02-28 14:00:00.125',"
                "'-01:30:00',2024,-0.5,-2.5,b'00000011','open','a'),"
                "(-2,'2026-01-01','middle','2026-01-01 02:00:00','2026-01-01 02:00:00',"
                "'01:55:00',2035,1.5,3.5,b'00000101','closed','a,b')")
    (tablet,) = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='scalar_rows'")[0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect_no_sstables(conn, tablet)
    query(conn, f"CREATE UNIQUE INDEX ux_clock ON {SCALAR_TABLE}(clock) PARALLEL 4")
    check_rust_index_storage(conn, "scalar_rows")
    query(conn, f"UPDATE {SCALAR_TABLE} SET score=4.5 WHERE amount=-2 AND day='2026-01-01'")
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    check_scalar_rows(conn)
    try:
        query(conn, f"INSERT INTO {SCALAR_TABLE}(amount,day,clock) VALUES (9,'2024-02-29','-01:30:00')")
    except pymysql.IntegrityError as error:
        expect(error.args[0], 1062)
    else:
        raise AssertionError("insert accepted a duplicate time key in the native index")


HEAP_TABLE = "native_heap.heap_rows"
HEAP_INDEX_READ = (f"SELECT k,payload FROM {HEAP_TABLE} FORCE INDEX(ix_heap_k) "
                   "WHERE k BETWEEN 1 AND 3 ORDER BY k,payload")
HEAP_INDEX_ROWS = ((1, "same"), (1, "same"), (2, "changed"))


def check_heap_rows(conn):
    expect(query(conn, HEAP_INDEX_READ), HEAP_INDEX_ROWS)
    expect(query(conn, f"SELECT payload FROM {HEAP_TABLE} FORCE INDEX(ix_heap_k) WHERE k IS NULL"),
           (("null",),))
    expect(query(conn, f"SELECT COUNT(*) FROM {HEAP_TABLE}"), ((4,),))


def wait_for_fork(conn, target):
    statement = ("SELECT COUNT(*) FROM oceanbase.__all_ddl_task_status WHERE ddl_type=10009 "
                 "AND target_object_id IN (SELECT table_id FROM oceanbase.__all_table "
                 f"WHERE table_name='{target}')")
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if query(conn, statement) == ((0,),):
            return
        time.sleep(0.1)
    raise AssertionError(f"fork task did not complete for {target}")


def create_heap_rows(conn):
    query(conn, "CREATE DATABASE native_heap")
    query(conn, f"CREATE TABLE {HEAP_TABLE}(k INT, payload VARCHAR(20))")
    query(conn, f"INSERT INTO {HEAP_TABLE} VALUES "
                "(1,'same'),(2,'old'),(1,'same'),(3,'gone'),(NULL,'null')")
    (tablet,) = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='heap_rows'")[0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect_no_sstables(conn, tablet)
    query(conn, f"FORK TABLE {HEAP_TABLE} TO native_heap.fork_rows")
    wait_for_fork(conn, "fork_rows")
    expect(query(conn, "SELECT COUNT(*) FROM native_heap.fork_rows"), ((5,),))
    query(conn, "INSERT INTO native_heap.fork_rows VALUES(9,'fork row')")
    expect(query(conn, "SELECT COUNT(*) FROM native_heap.fork_rows"), ((6,),))
    expect(query(conn, f"SELECT COUNT(*) FROM {HEAP_TABLE}"), ((5,),))
    query(conn, f"CREATE INDEX ix_heap_k ON {HEAP_TABLE}(k) PARALLEL 4")
    check_rust_index_storage(conn, "heap_rows")
    query(conn, "BEGIN")
    query(conn, f"UPDATE {HEAP_TABLE} SET payload='rolled back' WHERE k=1")
    query(conn, "ROLLBACK")
    query(conn, f"UPDATE {HEAP_TABLE} SET payload='changed' WHERE k=2")
    query(conn, f"DELETE FROM {HEAP_TABLE} WHERE k=3")
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    check_heap_rows(conn)


def redefine_heap_rows(conn):
    table = "native_heap.redefined_rows"
    tablet_id = "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='redefined_rows'"
    query(conn, f"CREATE TABLE {table}(k INT, v VARCHAR(40), old_col CHAR(10) DEFAULT 'old')")
    query(conn, f"INSERT INTO {table}(k,v) VALUES (1,'17'),(1,'17'),(2,'29')")
    (source_tablet,) = query(conn, tablet_id)[0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={source_tablet}")
    expect_no_sstables(conn, source_tablet)
    query(conn, f"ALTER TABLE {table} MODIFY COLUMN v INT")
    (new_tablet,) = query(conn, tablet_id)[0]
    assert new_tablet != source_tablet, "alter did not rebuild the tablet"
    query(conn, f"ALTER TABLE {table} DROP COLUMN old_col, ADD COLUMN new_col CHAR(10) DEFAULT 'new'")
    (target_tablet,) = query(conn, tablet_id)[0]
    assert target_tablet != new_tablet, "combined column change did not rebuild the tablet"
    query(conn, f"INSERT INTO {table}(k,v) VALUES (1,17),(3,38)")
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={target_tablet}")
    check_redefined_heap_rows(conn)

    query(conn, "CREATE TABLE native_heap.redefine_invalid(id INT PRIMARY KEY, v VARCHAR(40))")
    query(conn, "INSERT INTO native_heap.redefine_invalid VALUES(1,'not an integer')")
    try:
        query(conn, "ALTER TABLE native_heap.redefine_invalid MODIFY COLUMN v INT")
    except pymysql.MySQLError as error:
        expect(error.args[0], 1366)
    else:
        raise AssertionError("invalid conversion replaced the original table")
    expect(query(conn, "SELECT v FROM native_heap.redefine_invalid WHERE id=1"), (("not an integer",),))


def check_redefined_heap_rows(conn):
    expect(query(conn, "SELECT k,v,new_col FROM native_heap.redefined_rows ORDER BY k,v"),
           ((1, 17, "new"), (1, 17, "new"), (1, 17, "new"), (2, 29, "new"), (3, 38, "new")))
    tablet = int(query(conn, "SELECT tablet_id FROM oceanbase.__all_table "
                              "WHERE table_name='redefined_rows'")[0][0])
    expect_no_non_mds_sstables(conn, tablet)


def prepare_sequence_rebuild(conn):
    query(conn, "CREATE TABLE native_heap.redefined_sequence "
                "(id INT AUTO_INCREMENT PRIMARY KEY, keep INT, old_col INT, drop_only INT) ORGANIZATION INDEX")
    query(conn, "INSERT INTO native_heap.redefined_sequence VALUES(1,7,1,2),(70000,8,2,3)")
    query(conn, "DELETE FROM native_heap.redefined_sequence WHERE id=70000")


def add_and_convert_sequences(conn):
    for suffix, layout in (("ordered", "INDEX"), ("heap", "HEAP")):
        for operation in ("added", "converted"):
            table = f"native_heap.{operation}_{suffix}"
            query(conn, f"CREATE TABLE {table}(id INT PRIMARY KEY, v BIGINT) ORGANIZATION {layout}")
            query(conn, f"INSERT INTO {table} VALUES(1,0),(2,17),(3,70000)")
            if operation == "added":
                query(conn, f"ALTER TABLE {table} ADD seq BIGINT AUTO_INCREMENT")
                expect(query(conn, f"SELECT id,v,seq FROM {table} ORDER BY id"),
                       ((1, 0, 1), (2, 17, 2), (3, 70000, 3)))
            else:
                query(conn, f"ALTER TABLE {table} MODIFY v BIGINT AUTO_INCREMENT")
                expect(query(conn, f"SELECT id,v FROM {table} ORDER BY id"), ((1, 1), (2, 17), (3, 70000)))
            tablets = query(conn, "SELECT s.tablet_id FROM oceanbase.__all_table s "
                                  "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                                  f"WHERE d.table_name='{operation}_{suffix}'")
            expect(len(tablets), 1 if layout == "INDEX" else 2)
            for (tablet,) in tablets:
                query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
                expect_no_sstables(conn, tablet)


def check_added_sequences_after_restart(conn):
    for suffix in ("ordered", "heap"):
        for operation, column, maximum in (("added", "seq", 3), ("converted", "v", 70000)):
            table = f"native_heap.{operation}_{suffix}"
            expect(query(conn, f"SELECT MAX({column}) FROM {table}"), ((maximum,),))
            query(conn, f"INSERT INTO {table}(id) VALUES(4)")
            expect(query(conn, f"SELECT COUNT(*),COUNT(DISTINCT {column}),MAX({column})>{maximum} "
                               f"FROM {table}"), ((4, 4, 1),))


def rebuild_sequence_after_restart(conn):
    query(conn, "ALTER TABLE native_heap.redefined_sequence DROP COLUMN old_col, "
                "ADD COLUMN new_col INT DEFAULT 11")
    query(conn, "ALTER TABLE native_heap.redefined_sequence DROP COLUMN drop_only")
    query(conn, "INSERT INTO native_heap.redefined_sequence(keep) VALUES(9)")
    expect(query(conn, "SELECT keep,new_col FROM native_heap.redefined_sequence ORDER BY id"),
           ((7, 11), (9, 11)))
    expect(query(conn, "SELECT MAX(id)>70000 FROM native_heap.redefined_sequence"), ((1,),))
    tablet = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='redefined_sequence'")[0][0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                       f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))


HEAP_PK_TABLE = "native_heap.heap_with_key"
HEAP_PK_READ = (f"SELECT id,tag,payload FROM {HEAP_PK_TABLE} FORCE INDEX(PRIMARY) "
                "WHERE id BETWEEN 1 AND 4 ORDER BY id")
HEAP_PK_BEFORE = ((1, 20, "one"), (2, 10, "two"), (3, 30, "three"))
HEAP_PK_AFTER = ((1, 21, "replacement"), (3, 30, "three"), (4, 40, "upsert"))


def check_heap_primary_key(conn):
    expect(query(conn, HEAP_PK_READ), HEAP_PK_AFTER)
    expect(query(conn, f"SELECT id,payload FROM {HEAP_PK_TABLE} FORCE INDEX(ix_tag) "
                       "WHERE tag BETWEEN 20 AND 40 ORDER BY tag"), ((1, "replacement"), (3, "three"), (4, "upsert")))
    expect(query(conn, f"SELECT id FROM {HEAP_PK_TABLE} FORCE INDEX(ix_tag) WHERE tag=10"), ())


def create_heap_primary_key_rows(conn, port):
    query(conn, f"CREATE TABLE {HEAP_PK_TABLE}(id INT PRIMARY KEY, tag INT, payload VARCHAR(20)) ORGANIZATION HEAP")
    query(conn, f"INSERT INTO {HEAP_PK_TABLE} VALUES(1,20,'one'),(2,10,'two'),(3,30,'three')")
    tablets = query(conn, "SELECT i.tablet_id FROM oceanbase.__all_table i "
                          "JOIN oceanbase.__all_table d ON i.table_id=d.table_id OR i.data_table_id=d.table_id "
                          "WHERE d.table_name='heap_with_key'")
    expect(len(tablets), 2)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))
    query(conn, f"CREATE INDEX ix_tag ON {HEAP_PK_TABLE}(tag) PARALLEL 4")

    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        expect(query(reader, HEAP_PK_READ), HEAP_PK_BEFORE)
        try:
            query(conn, f"INSERT INTO {HEAP_PK_TABLE} VALUES(2,99,'duplicate')")
        except pymysql.IntegrityError as error:
            expect(error.args[0], 1062)
        else:
            raise AssertionError("heap accepted a duplicate primary key after freeze")

        query(conn, f"UPDATE {HEAP_PK_TABLE} SET id=4,tag=40 WHERE id=2")
        query(conn, f"INSERT INTO {HEAP_PK_TABLE} VALUES(4,40,'upsert') ON DUPLICATE KEY UPDATE payload='upsert'")
        query(conn, f"REPLACE INTO {HEAP_PK_TABLE} VALUES(1,21,'replacement')")
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr m "
                           "JOIN oceanbase.__all_table i ON i.tablet_id=m.tablet_id "
                           "JOIN oceanbase.__all_table d ON i.data_table_id=d.table_id "
                           "WHERE d.table_name='heap_with_key' AND m.table_type BETWEEN 10 AND 22"), ((0,),))
        check_heap_primary_key(conn)
        expect(query(reader, HEAP_PK_READ), HEAP_PK_BEFORE)
        query(reader, "COMMIT")


GENERATED_TABLE = "native_generated.calculated_rows"


def check_generated_rows(conn, old_snapshot=False):
    qty = 3 if old_snapshot else 5
    total, label = (6, 23) if old_snapshot else (10, 25)
    expect(query(conn, f"SELECT id,total,label,JSON_UNQUOTE(JSON_EXTRACT(doc,'$.qty')) "
                       f"FROM {GENERATED_TABLE} ORDER BY id"),
           ((1, total, label, str(qty)), (2, 12, 34, "4"), (3, None, None, "7")))
    expect(query(conn, f"SELECT id,qty,label FROM {GENERATED_TABLE} FORCE INDEX(ux_total) WHERE total={total}"),
           ((1, qty, label),))
    expect(query(conn, f"SELECT id,qty,total FROM {GENERATED_TABLE} FORCE INDEX(ix_label) WHERE label={label}"),
           ((1, qty, total),))
    expect(query(conn, f"SELECT id,total FROM {GENERATED_TABLE} FORCE INDEX(ix_qty_expr) WHERE qty+1={qty+1}"),
           ((1, total),))
    if not old_snapshot:
        expect(query(conn, f"SELECT id FROM {GENERATED_TABLE} FORCE INDEX(ux_total) WHERE total=6"), ())
        expect(query(conn, f"SELECT id FROM {GENERATED_TABLE} FORCE INDEX(ix_label) WHERE label=23"), ())
        expect(query(conn, f"SELECT id FROM {GENERATED_TABLE} FORCE INDEX(ix_qty_expr) WHERE qty+1=4"), ())


def create_generated_rows(conn, port):
    query(conn, "CREATE DATABASE native_generated")
    query(conn, f"CREATE TABLE {GENERATED_TABLE} (id INT PRIMARY KEY, price INT, qty INT, "
                "total INT GENERATED ALWAYS AS (price * qty) STORED, "
                "label INT GENERATED ALWAYS AS (price * 10 + qty) VIRTUAL, "
                "doc JSON GENERATED ALWAYS AS (JSON_OBJECT('qty',qty)) VIRTUAL, UNIQUE KEY ux_total(total))")
    query(conn, f"INSERT INTO {GENERATED_TABLE}(id,price,qty) VALUES (1,2,3),(2,3,4),(3,NULL,7)")
    (tablet,) = query(conn, "SELECT tablet_id FROM oceanbase.__all_table WHERE table_name='calculated_rows'")[0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect_no_sstables(conn, tablet)
    query(conn, f"CREATE INDEX ix_label ON {GENERATED_TABLE}(label) PARALLEL 4")
    query(conn, f"CREATE INDEX ix_qty_expr ON {GENERATED_TABLE} ((qty+1)) PARALLEL 4")
    tablets = query(conn, "SELECT i.tablet_id FROM oceanbase.__all_table i "
                          "JOIN oceanbase.__all_table d ON i.data_table_id=d.table_id "
                          "WHERE d.table_name='calculated_rows' AND i.table_type=5")
    expect(len(tablets), 3)
    for (index_tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={index_tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={index_tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))

    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        check_generated_rows(reader, old_snapshot=True)
        query(conn, f"UPDATE {GENERATED_TABLE} SET qty=5 WHERE id=1")
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        check_generated_rows(reader, old_snapshot=True)
        query(reader, "COMMIT")

    try:
        query(conn, f"UPDATE {GENERATED_TABLE} SET price=2,qty=5 WHERE id=2")
    except pymysql.IntegrityError as error:
        expect(error.args[0], 1062)
    else:
        raise AssertionError("generated unique key accepted a duplicate")
    check_generated_rows(conn)


def check_partitioned_rows(conn):
    expected = tuple((1000 + i, i + 10) for i in range(4, 36))
    expected += tuple((3000 + i, i + 10) for i in range(4, 8))
    expect(query(conn, "SELECT id,v FROM native_partitioned.px_rows ORDER BY id"), expected)


PARTITIONED_INDEX_READ = ("SELECT id,v,w FROM native_partitioned.indexed_rows FORCE INDEX(ux_v) "
                          "WHERE v BETWEEN 10 AND 30 ORDER BY v")
PARTITIONED_INDEX_ROWS = ((5, 11, 7), (3, 13, 3), (4, 16, 5), (2, 23, 4))


def create_partitioned_index(conn, port, log_path):
    query(conn, "CREATE TABLE native_partitioned.indexed_rows "
                "(id INT NOT NULL, v INT NOT NULL, w INT, PRIMARY KEY(id,v)) "
                "PARTITION BY HASH(v) PARTITIONS 4")
    initial_rows = ((1, 10, 1), (5, 11, 7), (3, 13, 3), (2, 20, 2))
    query(conn, "INSERT INTO native_partitioned.indexed_rows VALUES"
                "(1,10,1),(2,20,2),(3,13,3),(5,11,7)")
    write_count = expect_partition_backfill_rows(conn, "native_partitioned.indexed_rows", initial_rows)
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    build_index_during_writes(conn, port, log_path,
                              "CREATE UNIQUE INDEX ux_v ON native_partitioned.indexed_rows(v) PARALLEL 4",
                              lambda: None, during_table="native_partitioned.indexed_rows",
                              stages=(("AFTER_NATIVE_INDEX_BACKFILL_WRITE", 2),),
                              tablet_write_count=write_count)
    expect(query(conn, PARTITIONED_INDEX_READ), initial_rows)
    query(conn, "UPDATE native_partitioned.indexed_rows SET v=23,w=4 WHERE id=2 AND v=20")
    query(conn, "DELETE FROM native_partitioned.indexed_rows WHERE id=1 AND v=10")
    query(conn, "INSERT INTO native_partitioned.indexed_rows VALUES(4,16,5)")
    expect(query(conn, PARTITIONED_INDEX_READ), PARTITIONED_INDEX_ROWS)
    try:
        query(conn, "INSERT INTO native_partitioned.indexed_rows VALUES(5,23,6)")
    except pymysql.IntegrityError as error:
        expect(error.args[0], 1062)
    else:
        raise AssertionError("partitioned unique index accepted a duplicate")
    tablets = query(conn, "SELECT p.tablet_id FROM oceanbase.__all_part p "
                         "JOIN oceanbase.__all_table i ON p.table_id=i.table_id "
                         "JOIN oceanbase.__all_table t ON i.data_table_id=t.table_id "
                         "WHERE t.table_name='indexed_rows' AND i.table_id!=t.table_id")
    expect(len(tablets), 4)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))


def subpartitioned_index_read(table_name="subpartitioned_rows", index_name="ux_subpart_v"):
    return (f"SELECT id,v,w FROM native_partitioned.{table_name} FORCE INDEX({index_name}) "
            "WHERE v BETWEEN 10 AND 40 ORDER BY v,id")


SUBPARTITIONED_INDEX_READ = subpartitioned_index_read()
SUBPARTITIONED_INDEX_ROWS = ((2, 11, "two"), (12, 15, "new"), (11, 20, "two"),
                             (12, 21, "four"), (22, 31, "six"), (21, 40, "changed"))


def subpartitioned_index_tablets(conn, table_name="subpartitioned_rows"):
    data_table_id = unique_data_table_id(conn, f"native_partitioned.{table_name}")
    indexes = query(conn, "SELECT table_id FROM oceanbase.__all_table "
                          f"WHERE data_table_id={data_table_id} AND index_type=2")
    expect(len(indexes), 1)
    return physical_tablets(conn, data_table_id, int(indexes[0][0]))


def check_subpartitioned_index_rows(conn, table_name="subpartitioned_rows",
                                    index_name="ux_subpart_v", expected_rows=SUBPARTITIONED_INDEX_ROWS):
    expect(query(conn, subpartitioned_index_read(table_name, index_name)), expected_rows)
    targets = subpartitioned_index_tablets(conn, table_name)
    expect(sum(1 for target in targets if target[3] == "subpartition"), 12)
    for name, tablet, index, partition, table_id, index_type in targets:
        counts = sstable_counts(conn, tablet)
        print("SUBPARTITIONED_TABLET", name, tablet, "index" if index else "data", partition,
              "table_id", table_id, "index_type", index_type, counts, flush=True)
        non_mds = {kind: count for kind, count in counts.items() if count and kind not in (17, 18)}
        expect(non_mds, {})


def create_subpartitioned_index(conn, port, log_path, table_name="subpartitioned_rows",
                                index_name="ux_subpart_v"):
    table = f"native_partitioned.{table_name}"
    query(conn, f"CREATE TABLE {table} "
                "(id INT NOT NULL, v INT NOT NULL, w VARCHAR(16), PRIMARY KEY(id,v)) "
                "PARTITION BY RANGE(id) SUBPARTITION BY HASH(v) SUBPARTITIONS 2 "
                "(PARTITION p0 VALUES LESS THAN(10),"
                " PARTITION p1 VALUES LESS THAN(20),"
                " PARTITION p2 VALUES LESS THAN MAXVALUE)")
    initial_rows = ((1, 10, "one"), (2, 11, "two"), (11, 20, "two"),
                    (12, 21, "four"), (21, 30, "three"), (22, 31, "six"))
    query(conn, f"INSERT INTO {table} VALUES "
                "(1,10,'one'),(2,11,'two'),(11,20,'two'),(12,21,'four'),"
                "(21,30,'three'),(22,31,'six')")
    write_count = expect_partition_backfill_rows(conn, table, initial_rows)
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    build_index_during_writes(
        conn, port, log_path,
        f"CREATE UNIQUE INDEX {index_name} ON {table}(v,id) PARALLEL 8",
        lambda: None, during_table=table,
        stages=(("AFTER_NATIVE_INDEX_BACKFILL_WRITE", 2),), negative_controls=True,
        tablet_write_count=write_count)
    query(conn, f"UPDATE {table} SET v=40,w='changed' WHERE id=21")
    query(conn, f"DELETE FROM {table} WHERE id=1")
    query(conn, f"INSERT INTO {table} VALUES(12,15,'new')")
    expect(query(conn, subpartitioned_index_read(table_name, index_name)), SUBPARTITIONED_INDEX_ROWS)
    targets = subpartitioned_index_tablets(conn, table_name)
    for _, tablet, _, _, _, _ in targets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect_no_sstables(conn, tablet)
    check_subpartitioned_index_rows(conn, table_name, index_name)


GLOBAL_INDEX_TABLE = "native_global.partitioned_rows"
GLOBAL_INDEX_READ = (f"SELECT id,v,p,payload FROM {GLOBAL_INDEX_TABLE} FORCE INDEX(ux_global_v) "
                     "WHERE v BETWEEN 10 AND 60 ORDER BY v")
GLOBAL_INDEX_BEFORE = ((1, 10, 7, "one"), (2, 20, 7, "two"), (3, 30, 9, "three"))
GLOBAL_INDEX_AFTER = ((1, 10, 7, "one"), (3, 30, 9, "three"), (2, 43, 13, "upsert"))


def check_global_index_rows(conn):
    expect(query(conn, GLOBAL_INDEX_READ), GLOBAL_INDEX_AFTER)
    expect(query(conn, f"SELECT id,payload FROM {GLOBAL_INDEX_TABLE} FORCE INDEX(ix_global_p) "
                       "WHERE p=13"), ((2, "upsert"),))
    expect(query(conn, f"SELECT id FROM {GLOBAL_INDEX_TABLE} FORCE INDEX(ix_global_p) WHERE p=7"), ((1,),))
    expect(query(conn, f"SELECT id,payload FROM {GLOBAL_INDEX_TABLE} FORCE INDEX(ux_global_v) "
                       "WHERE v IS NULL ORDER BY id"), ((4, "null-one"), (6, "null-two")))
    expect(query(conn, f"SELECT id FROM {GLOBAL_INDEX_TABLE} WHERE id=5"), ())
    expect(query(conn, "SELECT id,payload FROM native_global.single_rows FORCE INDEX(ux_global_v) WHERE v=22"),
           ((2, "single"),))


def create_global_index_rows(conn, port):
    query(conn, "CREATE DATABASE native_global")
    query(conn, "CREATE TABLE native_global.single_rows(id INT PRIMARY KEY,v INT,payload VARCHAR(20))")
    query(conn, "INSERT INTO native_global.single_rows VALUES (1,10,'other'),(2,22,'single')")
    query(conn, "CREATE UNIQUE INDEX ux_global_v ON native_global.single_rows(v) GLOBAL PARALLEL 4")
    check_rust_index_storage(conn, "single_rows")

    query(conn, f"CREATE TABLE {GLOBAL_INDEX_TABLE}(id INT PRIMARY KEY,v INT,p INT,payload VARCHAR(20)) "
                "PARTITION BY HASH(id) PARTITIONS 4")
    query(conn, f"INSERT INTO {GLOBAL_INDEX_TABLE} VALUES(1,10,7,'one'),(2,20,7,'two'),(3,30,9,'three'),"
                "(4,NULL,8,'null-one'),(6,NULL,9,'null-two')")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    query(conn, f"CREATE INDEX ix_global_p ON {GLOBAL_INDEX_TABLE}(p) GLOBAL PARTITION BY HASH(p) PARTITIONS 3")
    query(conn, f"CREATE UNIQUE INDEX ux_global_v ON {GLOBAL_INDEX_TABLE}(v) GLOBAL "
                "PARTITION BY HASH(v) PARTITIONS 4")
    tablets = query(conn, "SELECT p.tablet_id FROM oceanbase.__all_part p "
                          "JOIN oceanbase.__all_table i ON p.table_id=i.table_id "
                          "JOIN oceanbase.__all_table d ON i.data_table_id=d.table_id "
                          "WHERE d.table_name='partitioned_rows' AND i.index_type IN (3,4)")
    expect(len(tablets), 7)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))

    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        expect(query(reader, GLOBAL_INDEX_READ), GLOBAL_INDEX_BEFORE)
        query(conn, f"UPDATE {GLOBAL_INDEX_TABLE} SET v=43,p=13 WHERE id=2")
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        try:
            query(conn, f"INSERT INTO {GLOBAL_INDEX_TABLE} VALUES(5,43,13,'duplicate')")
        except pymysql.IntegrityError as error:
            expect(error.args[0], 1062)
        else:
            raise AssertionError("partitioned global unique index accepted a duplicate")
        query(conn, f"INSERT INTO {GLOBAL_INDEX_TABLE} VALUES(5,43,13,'upsert') "
                    "ON DUPLICATE KEY UPDATE payload='upsert'")
        check_global_index_rows(conn)
        expect(query(reader, GLOBAL_INDEX_READ), GLOBAL_INDEX_BEFORE)
        query(reader, "COMMIT")


PARTITION_TRUNCATE_READ = ("SELECT a,b,v FROM native_global.range_rows FORCE INDEX(ix_global_b) "
                           "WHERE b>0 ORDER BY b")
PARTITION_TRUNCATE_ROWS = ((1, 1, 25), (11, 11, 40))


def change_global_index_partitions(conn):
    query(conn, "CREATE TABLE native_global.range_rows(a INT,b INT,v INT,PRIMARY KEY(a,b)) "
                "PARTITION BY RANGE(b) (PARTITION p0 VALUES LESS THAN(10), "
                "PARTITION p1 VALUES LESS THAN(100), PARTITION p2 VALUES LESS THAN(MAXVALUE))")
    query(conn, "INSERT INTO native_global.range_rows VALUES(1,1,20),(11,11,40),(111,111,60)")
    query(conn, "CREATE UNIQUE INDEX ix_global_b ON native_global.range_rows(b) "
                "GLOBAL PARTITION BY HASH(b) PARTITIONS 3")
    index_ids = ("SELECT table_id FROM oceanbase.__all_table i WHERE i.index_type=4 AND "
                 "i.data_table_id IN (SELECT table_id FROM oceanbase.__all_table "
                 "WHERE table_name='range_rows')")
    original = query(conn, index_ids)
    expect(len(original), 1)
    expect(query(conn, PARTITION_TRUNCATE_READ), ((1, 1, 20), (11, 11, 40), (111, 111, 60)))
    query(conn, "ALTER TABLE native_global.range_rows TRUNCATE PARTITION p0")
    assert query(conn, index_ids) != original, "truncate left the original global index installed"
    expect(query(conn, PARTITION_TRUNCATE_READ), ((11, 11, 40), (111, 111, 60)))
    query(conn, "INSERT INTO native_global.range_rows VALUES(1,1,25)")
    query(conn, "ALTER TABLE native_global.range_rows DROP PARTITION p2")
    expect(query(conn, PARTITION_TRUNCATE_READ), PARTITION_TRUNCATE_ROWS)


FORK_READ = ("SELECT id,v FROM native_fork.target FORCE INDEX(ix_v) "
             "WHERE v>0 ORDER BY id")
FORK_ROWS = ((2, 21), (4, 40), (5, 50))
FORK_LOB_READ = "SELECT id,b FROM native_fork.lob_target ORDER BY id"
FORK_LOB_ROWS = ((1, b"\x00b" * 40000 + b"\x01" * 20000), (2, b"inline"))

FULLTEXT_MATCH = "MATCH(body) AGAINST('apple' IN NATURAL LANGUAGE MODE)"
FULLTEXT_READ = (f"SELECT id,ROUND({FULLTEXT_MATCH},9) AS score FROM native_fts.search_docs "
                 f"WHERE {FULLTEXT_MATCH} ORDER BY score DESC,id")
FULLTEXT_BEFORE_MAJOR = ((1, 0.497987928), (2, 0.126146789))
FULLTEXT_AFTER_MAJOR = ((1, 0.529847674), (2, 0.251982379))
ONLINE_FULLTEXT_DDL = "CREATE FULLTEXT INDEX fts ON native_fts.online_docs(body) WITH PARSER space"
ONLINE_FULLTEXT_READ = ("SELECT id FROM native_fts.online_docs WHERE MATCH(body) "
                        "AGAINST('apple' IN BOOLEAN MODE) ORDER BY id")


def create_fulltext_rows(conn):
    query(conn, "CREATE DATABASE native_fts")
    query(conn, "CREATE TABLE native_fts.search_docs(id INT PRIMARY KEY,body VARCHAR(2048),"
                "FULLTEXT INDEX fts(body) WITH PARSER space)")
    query(conn, "INSERT INTO native_fts.search_docs VALUES (1,CONCAT(REPEAT('apple ',27),'blue')),"
                "(2,CONCAT('apple ',REPEAT('green ',32),'green')),(3,REPEAT('hidden ',42)),(4,'apple hidden')")
    query(conn, "DELETE FROM native_fts.search_docs WHERE id=4")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    tablets = query(conn, "SELECT a.index_type,a.tablet_id FROM oceanbase.__all_table a "
                           "JOIN oceanbase.__all_table d ON a.data_table_id=d.table_id OR a.table_id=d.table_id "
                           "WHERE d.table_name='search_docs' ORDER BY a.index_type")
    expect(tuple(kind for kind, _ in tablets), (0, 11, 12, 13, 14))
    for _, tablet in tablets:
        expect_no_sstables(conn, tablet)
    expect(query(conn, FULLTEXT_READ), FULLTEXT_BEFORE_MAJOR)


def check_fulltext_rows(conn):
    expect(query(conn, FULLTEXT_READ), FULLTEXT_AFTER_MAJOR)
    expect(query(conn, FULLTEXT_READ + " LIMIT 1"), FULLTEXT_AFTER_MAJOR[:1])
    expect(query(conn, "SELECT id FROM native_fts.search_docs WHERE MATCH(body) "
                       "AGAINST('+apple -hidden' IN BOOLEAN MODE) ORDER BY id"), ((1,), (2,)))


def seed_online_fulltext_rows(conn):
    query(conn, "ALTER SYSTEM SET _enable_add_fulltext_index_to_existing_table=True")
    query(conn, "CREATE TABLE native_fts.online_docs(id INT PRIMARY KEY,body VARCHAR(255))")
    query(conn, "INSERT INTO native_fts.online_docs VALUES "
                "(1,'apple red'),(2,'apple pear'),(3,'pear yellow'),(5,'apple blue')")


def create_online_fulltext_rows(conn, port, log_path):
    seed_online_fulltext_rows(conn)

    def changes():
        query(conn, "UPDATE native_fts.online_docs SET body='pear' WHERE id=1")
        query(conn, "DELETE FROM native_fts.online_docs WHERE id=2")
        query(conn, "INSERT INTO native_fts.online_docs VALUES (4,'apple green')")
        query(conn, "ALTER SYSTEM MINOR FREEZE")

    build_index_during_writes(conn, port, log_path, ONLINE_FULLTEXT_DDL, changes,
                              during_table="native_fts.online_docs",
                              stages=(("AFTER_NATIVE_ROWKEY_DOC_BACKFILL_WRITE", 11),
                                      ("AFTER_NATIVE_DOC_ROWKEY_BACKFILL_WRITE", 12),
                                      ("AFTER_NATIVE_FTS_INDEX_BACKFILL_WRITE", 13),
                                      ("AFTER_NATIVE_FTS_DOC_WORD_BACKFILL_WRITE", 14)))
    expect(query(conn, ONLINE_FULLTEXT_READ), ((4,), (5,)))
    query(conn, "UPDATE native_fts.online_docs SET body='apple yellow' WHERE id=3")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    expect(query(conn, ONLINE_FULLTEXT_READ), ((3,), (4,), (5,)))
    tablets = query(conn, "SELECT a.index_type,a.tablet_id FROM oceanbase.__all_table a "
                          "JOIN oceanbase.__all_table d ON a.data_table_id=d.table_id OR a.table_id=d.table_id "
                          "WHERE d.table_name='online_docs' ORDER BY a.index_type")
    expect(tuple(kind for kind, _ in tablets), (0, 11, 12, 13, 14))
    for _, tablet in tablets:
        expect_no_sstables(conn, tablet)


MULTIVALUE_DDL = "CREATE INDEX elements ON native_multivalue.docs ((CAST(j->'$.v' AS UNSIGNED ARRAY)))"
MULTIVALUE_READ = ("SELECT id FROM native_multivalue.docs FORCE INDEX(elements) "
                   "WHERE 7 MEMBER OF(j->'$.v') ORDER BY id")


def seed_multivalue_rows(conn):
    query(conn, "CREATE DATABASE native_multivalue")
    query(conn, "CREATE TABLE native_multivalue.docs(id INT PRIMARY KEY,j JSON)")
    query(conn, """INSERT INTO native_multivalue.docs VALUES (1,'{"v":[7,9]}'),(2,'{"v":[2]}'),(3,'{"v":[7]}')""")


def create_multivalue_rows(conn, port, log_path):
    seed_multivalue_rows(conn)

    def changes():
        query(conn, """UPDATE native_multivalue.docs SET j='{"v":[9]}' WHERE id=1""")
        query(conn, "DELETE FROM native_multivalue.docs WHERE id=3")
        query(conn, """INSERT INTO native_multivalue.docs VALUES (4,'{"v":[7,7]}')""")
        query(conn, "ALTER SYSTEM MINOR FREEZE")

    build_index_during_writes(conn, port, log_path, MULTIVALUE_DDL, changes,
                              during_table="native_multivalue.docs",
                              stages=(("AFTER_NATIVE_ROWKEY_DOC_BACKFILL_WRITE", 11),
                                      ("AFTER_NATIVE_DOC_ROWKEY_BACKFILL_WRITE", 12),
                                      ("AFTER_NATIVE_MULTIVALUE_BACKFILL_WRITE", 21)),
                              required_aux_types=(12, 13))
    expect(query(conn, MULTIVALUE_READ), ((4,),))
    query(conn, """UPDATE native_multivalue.docs SET j='{"v":[7]}' WHERE id=2""")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    tablets = query(conn, "SELECT a.index_type,a.tablet_id FROM oceanbase.__all_table a "
                          "JOIN oceanbase.__all_table d ON a.data_table_id=d.table_id "
                          "WHERE d.database_id=(SELECT database_id FROM oceanbase.__all_database "
                          "WHERE database_name='native_multivalue') AND d.table_name='docs' "
                          "AND a.index_type IN (11,12,21) ORDER BY a.index_type")
    expect(tuple(kind for kind, _ in tablets), (11, 12, 21))
    for _, tablet in tablets:
        expect_no_sstables(conn, tablet)
    expect(query(conn, MULTIVALUE_READ), ((2,), (4,)))


SPATIAL_DDL = "CREATE SPATIAL INDEX ix_geo ON native_spatial.geo_rows(g)"
SPATIAL_READ = ("SELECT id FROM native_spatial.geo_rows FORCE INDEX(ix_geo) WHERE "
                "ST_Intersects(g,ST_GeomFromText('POLYGON((0 0,10 0,10 10,0 10,0 0),"
                "(4 4,4 6,6 6,6 4,4 4))',0)) ORDER BY id")


def seed_spatial_rows(conn, partitioned=False):
    query(conn, "CREATE DATABASE native_spatial")
    layout = " PARTITION BY HASH(id) PARTITIONS 3" if partitioned else ""
    query(conn, "CREATE TABLE native_spatial.geo_rows(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 0)" + layout)
    query(conn, "INSERT INTO native_spatial.geo_rows VALUES (1,ST_GeomFromText('POINT(2 2)')),"
                "(2,ST_GeomFromText('POINT(5 5)')),(3,ST_GeomFromText('POINT(20 20)'))")


def create_spatial_rows(conn, port, log_path):
    seed_spatial_rows(conn, partitioned=True)

    def changes():
        query(conn, "DELETE FROM native_spatial.geo_rows WHERE id=1")
        query(conn, "UPDATE native_spatial.geo_rows SET g=ST_GeomFromText('POINT(8 8)') WHERE id=3")
        query(conn, "INSERT INTO native_spatial.geo_rows VALUES(4,ST_GeomFromText('LINESTRING(2 2,8 8)'))")
        query(conn, "ALTER SYSTEM MINOR FREEZE")

    build_index_during_writes(conn, port, log_path, SPATIAL_DDL + " LOCAL", changes,
                              during_table="native_spatial.geo_rows",
                              required_aux_types=(12, 13))
    expect(query(conn, SPATIAL_READ), ((3,), (4,)))
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    tablets = query(conn, "SELECT p.tablet_id FROM oceanbase.__all_part p "
                          "JOIN oceanbase.__all_table a ON p.table_id=a.table_id "
                          "JOIN oceanbase.__all_table d ON a.data_table_id=d.table_id "
                          "WHERE d.table_name='geo_rows' AND a.index_type=8")
    expect(len(tablets), 3)
    for (tablet,) in tablets:
        expect_no_sstables(conn, tablet)


IVF_FLAT_READ = ("SELECT id FROM native_vector.items FORCE INDEX(ix_vec) "
                 "ORDER BY l2_distance(v,[0,0,0]) APPROXIMATE LIMIT 3")
IVF_FLAT_ROWS = ((4,), (5,), (2,))


def create_ivf_flat_rows(conn, online=False, port=None, log_path=None):
    query(conn, "CREATE DATABASE native_vector")
    inline_index = "" if online else ",VECTOR INDEX ix_vec(v) WITH (distance=l2,type=ivf_flat,nlist=1)"
    query(conn, "CREATE TABLE native_vector.items(id INT PRIMARY KEY,v VECTOR(3)" + inline_index + ")")
    query(conn, "INSERT INTO native_vector.items VALUES "
                "(1,'[1,0,0]'),(2,'[2,0,0]'),(3,'[3,0,0]'),(4,'[4,0,0]')")
    if online:
        statement = ("CREATE VECTOR INDEX ix_vec ON native_vector.items(v) "
                     "WITH (distance=l2,type=ivf_flat,nlist=4,sample_per_nlist=3)")
        if port is None or log_path is None:
            query(conn, statement)
        else:
            query(conn, "ALTER SYSTEM MINOR FREEZE")
            build_index_during_writes(
                conn, port, log_path, statement, lambda: None,
                during_table="native_vector.items",
                stages=(("AFTER_NATIVE_VECTOR_CENTROID_BACKFILL_WRITE", 28, ()),
                        ("AFTER_NATIVE_VECTOR_CID_VECTOR_BACKFILL_WRITE", 29, (28,)),
                        ("AFTER_NATIVE_VECTOR_ROWKEY_CID_BACKFILL_WRITE", 30, (28, 29))),
                prearm_stages=True)
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        (center_tablet,) = query(conn, "SELECT a.tablet_id FROM oceanbase.__all_table a "
                                "JOIN oceanbase.__all_table d ON a.data_table_id=d.table_id "
                                "WHERE d.table_name='items' AND a.index_type=28")[0]
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={center_tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))
    expect(query(conn, IVF_FLAT_READ), ((1,), (2,), (3,)))
    query(conn, "BEGIN")
    query(conn, "UPDATE native_vector.items SET v='[0,0,0]' WHERE id=4")
    query(conn, "DELETE FROM native_vector.items WHERE id=1")
    expect(query(conn, IVF_FLAT_READ), ((4,), (2,), (3,)))
    query(conn, "ROLLBACK")
    expect(query(conn, IVF_FLAT_READ), ((1,), (2,), (3,)))
    query(conn, "DELETE FROM native_vector.items WHERE id=1")
    query(conn, "UPDATE native_vector.items SET v='[0,0,0]' WHERE id=4")
    query(conn, "INSERT INTO native_vector.items VALUES(5,'[1,0,0]')")
    expect(query(conn, IVF_FLAT_READ), IVF_FLAT_ROWS)


HNSW_READ = ("SELECT id FROM native_vector.hnsw_items FORCE INDEX(ix_hnsw) "
             "ORDER BY l2_distance(v,[0,0,0]) APPROXIMATE LIMIT 3")
HNSW_ROWS = ((4,), (5,), (2,))


def create_hnsw_rows(conn, port=None, log_path=None):
    query(conn, "CREATE TABLE native_vector.hnsw_items(id INT PRIMARY KEY,v VECTOR(3))")
    query(conn, "INSERT INTO native_vector.hnsw_items VALUES "
                "(1,'[1,0,0]'),(2,'[2,0,0]'),(3,'[3,0,0]'),(4,'[4,0,0]')")
    statement = ("CREATE VECTOR INDEX ix_hnsw ON native_vector.hnsw_items(v) "
                 "WITH (distance=l2,type=hnsw,lib=vsag)")
    if port is None or log_path is None:
        query(conn, statement)
    else:
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        build_index_during_writes(
            conn, port, log_path, statement, lambda: None,
            during_table="native_vector.hnsw_items",
            stages=(("AFTER_NATIVE_VECTOR_ROWKEY_VID_BACKFILL_WRITE", 23, ()),
                    ("AFTER_NATIVE_VECTOR_SNAPSHOT_BACKFILL_WRITE", 27, (23, 24, 25, 26))),
            prearm_stages=True)
    expect(query(conn, HNSW_READ), ((1,), (2,), (3,)))
    query(conn, "DELETE FROM native_vector.hnsw_items WHERE id=1")
    query(conn, "UPDATE native_vector.hnsw_items SET v='[0,0,0]' WHERE id=4")
    query(conn, "INSERT INTO native_vector.hnsw_items VALUES (5,'[1,0,0]')")
    expect(query(conn, HNSW_READ), HNSW_ROWS)


def fork_native_rows(conn):
    query(conn, "CREATE DATABASE native_fork")
    query(conn, "CREATE TABLE native_fork.source(id INT PRIMARY KEY,v INT,KEY ix_v(v)) "
                "PARTITION BY HASH(id) PARTITIONS 3")
    query(conn, "INSERT INTO native_fork.source VALUES(1,10),(2,20),(3,30)")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    query(conn, "UPDATE native_fork.source SET v=21 WHERE id=2")
    query(conn, "DELETE FROM native_fork.source WHERE id=3")
    query(conn, "INSERT INTO native_fork.source VALUES(4,40)")
    query(conn, "FORK TABLE native_fork.source TO native_fork.target")
    wait_for_fork(conn, "target")
    expect(query(conn, FORK_READ), ((1, 10), (2, 21), (4, 40)))
    query(conn, "UPDATE native_fork.source SET v=25 WHERE id=2")
    query(conn, "DELETE FROM native_fork.target WHERE id=1")
    query(conn, "INSERT INTO native_fork.target VALUES(5,50)")
    expect(query(conn, "SELECT id,v FROM native_fork.source ORDER BY id"), ((1, 10), (2, 25), (4, 40)))
    query(conn, "SET SESSION recyclebin=OFF")
    query(conn, "DROP TABLE native_fork.source")
    expect(query(conn, FORK_READ), FORK_ROWS)


def fork_native_lob_rows(conn):
    query(conn, "CREATE TABLE native_fork.lob_source(id INT PRIMARY KEY,b LONGBLOB) "
                "PARTITION BY HASH(id) PARTITIONS 3")
    query(conn, "INSERT INTO native_fork.lob_source VALUES(1,REPEAT(X'0061',40000)),(2,'inline')")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    query(conn, "UPDATE native_fork.lob_source SET b=REPEAT(X'0062',50000) WHERE id=1")
    query(conn, "FORK TABLE native_fork.lob_source TO native_fork.lob_target")
    wait_for_fork(conn, "lob_target")
    expect(query(conn, FORK_LOB_READ), ((1, b"\x00b" * 50000), (2, b"inline")))
    query(conn, "UPDATE native_fork.lob_target SET b=CONCAT(SUBSTR(b,1,80000),REPEAT(X'01',20000)) WHERE id=1")
    expect(query(conn, "SELECT b FROM native_fork.lob_source WHERE id=1"), ((b"\x00b" * 50000,),))
    query(conn, "SET SESSION recyclebin=OFF")
    query(conn, "DROP TABLE native_fork.lob_source")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    expect(query(conn, FORK_LOB_READ), FORK_LOB_ROWS)


def create_partitioned_rows(conn):
    query(conn, "CREATE DATABASE native_partitioned")
    query(conn, "CREATE TABLE native_partitioned.px_rows (id INT PRIMARY KEY, v INT) "
                "PARTITION BY HASH(id) PARTITIONS 4")
    insert = ("INSERT /*+ ENABLE_PARALLEL_DAS_DML ENABLE_PARALLEL_DML PARALLEL(4) */ "
              "INTO native_partitioned.px_rows SELECT ")
    select_rows = " FROM native_rows.rows_by_id WHERE id BETWEEN 4 AND "
    populate = insert + "1000+id, v" + select_rows + "35"
    plan = "\n".join(row[0] for row in query(conn, "EXPLAIN EXTENDED " + populate))
    assert "das_dop=4" in plan, "insert did not plan parallel DAS writes"
    query(conn, populate)
    tablets = query(conn, "SELECT p.tablet_id FROM oceanbase.__all_part p "
                          "JOIN oceanbase.__all_table t ON p.table_id=t.table_id WHERE t.table_name='px_rows'")
    expect(len(tablets), 4)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect_no_sstables(conn, tablet)

    try:
        query(conn, insert + "CASE WHEN id=9 THEN 1000+id ELSE 2000+id END, v" + select_rows + "19")
    except pymysql.IntegrityError as error:
        expect(error.args[0], 1062)
    else:
        raise AssertionError("parallel insert accepted a disk-only duplicate")

    query(conn, insert + "3000+id, v" + select_rows + "7")
    check_partitioned_rows(conn)


INDEX_READ = ("SELECT id, u, tag, payload FROM native_indexes.indexed_rows FORCE INDEX(ix_tag) "
              "WHERE tag BETWEEN 4 AND 10 ORDER BY tag,id")
INDEX_OLD_ROWS = ((4, None, 4, "four"), (1, 10, 5, "one"), (2, 20, 5, "two"), (3, None, 7, "three"))
INDEX_NEW_ROWS = ((4, None, 4, "four"), (3, None, 7, "three"), (2, 21, 9, "changed"))


def check_index_rows(conn):
    expect(query(conn, INDEX_READ), INDEX_NEW_ROWS)
    expect(query(conn, "SELECT id,payload FROM native_indexes.indexed_rows FORCE INDEX(ux_u) WHERE u=21"),
           ((2, "changed"),))
    expect(query(conn, "SELECT id FROM native_indexes.indexed_rows FORCE INDEX(ux_u) "
                       "WHERE u IS NULL ORDER BY id"), ((3,), (4,)))


def create_index_rows(conn, port):
    query(conn, "CREATE DATABASE native_indexes")
    query(conn, "CREATE TABLE native_indexes.indexed_rows "
                "(id INT PRIMARY KEY, u INT, tag INT, payload VARCHAR(32), "
                "KEY ix_tag(tag), UNIQUE KEY ux_u(u)) MICRO_INDEX_CLUSTERED=TRUE")
    query(conn, "INSERT INTO native_indexes.indexed_rows VALUES "
                "(1,10,5,'one'),(2,20,5,'two'),(3,NULL,7,'three'),(4,NULL,4,'four')")
    tablets = query(conn, "SELECT s.tablet_id FROM oceanbase.__all_table s "
                          "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                          "WHERE d.table_name='indexed_rows'")
    expect(len(tablets), 3)

    def freeze():
        for (tablet,) in tablets:
            query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
            expect_no_sstables(conn, tablet)

    freeze()
    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        expect(query(reader, INDEX_READ), INDEX_OLD_ROWS)
        try:
            query(conn, "INSERT INTO native_indexes.indexed_rows VALUES "
                        "(5,50,5,'rollback'),(6,20,6,'duplicate')")
        except pymysql.IntegrityError as error:
            expect(error.args[0], 1062)
        else:
            raise AssertionError("insert accepted a disk-only duplicate in the unique index")
        expect(query(conn, INDEX_READ), INDEX_OLD_ROWS)
        query(conn, "INSERT INTO native_indexes.indexed_rows VALUES (9,20,8,'upserted') "
                    "ON DUPLICATE KEY UPDATE payload=VALUES(payload)")
        expect(query(conn, "SELECT id,payload FROM native_indexes.indexed_rows FORCE INDEX(ux_u) WHERE u=20"),
               ((2, "upserted"),))
        query(conn, "UPDATE native_indexes.indexed_rows SET u=21, tag=9, payload='changed' WHERE id=2")
        query(conn, "DELETE FROM native_indexes.indexed_rows WHERE id=1")
        freeze()
        check_index_rows(conn)
        expect(query(reader, INDEX_READ), INDEX_OLD_ROWS)
        query(reader, "COMMIT")


def check_online_index_rows(conn):
    expect(query(conn, "SELECT id,w FROM native_indexes.added_empty FORCE INDEX(ux_empty) "
                       "WHERE v BETWEEN 10 AND 20 ORDER BY v"), ((1, 100), (2, 200)))
    expect(query(conn, "SELECT id,w FROM native_indexes.backfilled FORCE INDEX(ux_backfilled) "
                       "WHERE v BETWEEN 10 AND 24 ORDER BY v"), ((2, 200), (4, 500), (3, 400)))


def unique_data_table_id(conn, qualified_table):
    database, table = qualified_table.rsplit(".", 1)
    rows = query(conn, "SELECT t.table_id FROM oceanbase.__all_table t "
                       "JOIN oceanbase.__all_database d ON t.database_id=d.database_id "
                       f"WHERE d.database_name='{database}' AND t.table_name='{table}'")
    expect(len(rows), 1)
    return int(rows[0][0])


def expect_partition_backfill_rows(conn, qualified_table, expected_rows):
    data_table_id = unique_data_table_id(conn, qualified_table)
    part_level = int(query(conn, f"SELECT part_level FROM oceanbase.__all_table "
                                 f"WHERE table_id={data_table_id}")[0][0])
    if part_level == 1:
        partitions = query(conn, "SELECT part_name,tablet_id FROM oceanbase.__all_part "
                                 f"WHERE table_id={data_table_id} ORDER BY part_id")
    else:
        expect(part_level, 2)
        partitions = query(conn, "SELECT sub_part_name,tablet_id FROM oceanbase.__all_sub_part "
                                 f"WHERE table_id={data_table_id} ORDER BY part_id,sub_part_id")
    expect(len(partitions), len(expected_rows))
    observed_rows = []
    for partition, tablet in partitions:
        rows = query(conn, f"SELECT id,v,w FROM {qualified_table} PARTITION(`{partition}`) ORDER BY id,v")
        expect(len(rows), 1)
        observed_rows.extend(rows)
        print("DDL_BACKFILL_SOURCE_ROUTE", qualified_table, partition, tablet, rows, flush=True)
    expect(sorted(observed_rows), sorted(expected_rows))
    return len(partitions)


def active_backfill_target_id(conn, data_table_id, expected_index_type):
    index_filter = "" if expected_index_type is None else f"AND s.index_type={expected_index_type} "
    task_targets = query(conn, "SELECT t.task_id,t.status,t.target_object_id,s.table_name "
                               "FROM oceanbase.__all_ddl_task_status t "
                               "JOIN oceanbase.__all_table s ON s.table_id=t.target_object_id "
                               f"WHERE t.object_id={data_table_id} AND t.status NOT IN (99,100) "
                               + index_filter + "ORDER BY t.task_id")
    target_ids = {int(row[2]) for row in task_targets}
    expect(len(target_ids), 1)
    expected_target_id = target_ids.pop()
    print("DDL_BACKFILL_TARGET", data_table_id, expected_index_type,
          expected_target_id, task_targets, flush=True)
    return expected_target_id


def physical_tablet_metadata(conn, data_table_id, target_table_id):
    table_ids = (data_table_id, target_table_id)
    id_list = ",".join(str(table_id) for table_id in table_ids)
    schemas = query(conn, "SELECT table_id,table_name,data_table_id,index_type,part_level,tablet_id "
                          f"FROM oceanbase.__all_table WHERE table_id IN ({id_list}) ORDER BY table_id")
    part_info = query(conn, "SELECT table_id,part_num FROM oceanbase.__all_part_info "
                            f"WHERE table_id IN ({id_list})")
    parts = query(conn, "SELECT table_id,tablet_id,sub_part_num FROM oceanbase.__all_part "
                        f"WHERE table_id IN ({id_list}) ORDER BY table_id,part_id")
    subparts = query(conn, "SELECT table_id,tablet_id FROM oceanbase.__all_sub_part "
                           f"WHERE table_id IN ({id_list}) ORDER BY table_id,part_id,sub_part_id")
    return schemas, part_info, parts, subparts


def decode_physical_tablets(data_table_id, target_table_id, metadata):
    schemas, part_info_rows, parts, subparts = metadata
    table_ids = (data_table_id, target_table_id)
    expect({int(row[0]) for row in schemas}, set(table_ids))
    target_schema = next(row for row in schemas if int(row[0]) == target_table_id)
    expect(int(target_schema[2]), data_table_id)
    part_info = {int(table_id): int(part_num) for table_id, part_num in part_info_rows}
    targets = []
    all_tablets = []
    for table_id, name, _, index_type, part_level, direct_tablet in schemas:
        table_id = int(table_id)
        part_level = int(part_level)
        partition_rows = [row for row in parts if int(row[0]) == table_id]
        if part_level == 0:
            expected_count = 1
            tablets = [(int(direct_tablet), "nonpartition")]
        elif part_level == 1:
            expect(table_id in part_info, True)
            expected_count = part_info[table_id]
            tablets = [(int(tablet), "partition") for _, tablet, _ in partition_rows]
        else:
            expect(part_level, 2)
            expect(table_id in part_info, True)
            expect(len(partition_rows), part_info[table_id])
            expected_count = sum(int(sub_part_num) for _, _, sub_part_num in partition_rows)
            tablets = [(int(tablet), "subpartition") for row_table_id, tablet in subparts
                       if int(row_table_id) == table_id]
        expect(len(tablets), expected_count)
        expect(all(tablet > 0 for tablet, _ in tablets), True)
        all_tablets.extend(tablet for tablet, _ in tablets)
        targets.extend((name, tablet, table_id != data_table_id, placement, table_id, int(index_type))
                       for tablet, placement in tablets)
        print("DDL_BACKFILL_PHYSICAL_SET", name, table_id, "part_level", part_level,
              "expected", expected_count, "tablets", sorted(tablet for tablet, _ in tablets), flush=True)
    expect(len(all_tablets), len(set(all_tablets)))
    return sorted(targets)


def physical_tablets(conn, data_table_id, target_table_id):
    metadata = physical_tablet_metadata(conn, data_table_id, target_table_id)
    return decode_physical_tablets(data_table_id, target_table_id, metadata)


def required_backfill_tablets(conn, data_table_id, target_table_id, required_aux_types=(),
                              required_aux_index_types=()):
    targets = physical_tablets(conn, data_table_id, target_table_id)
    required_aux = tuple((aux_type, "table_type") for aux_type in required_aux_types)
    required_aux += tuple((aux_type, "index_type") for aux_type in required_aux_index_types)
    for aux_type, column in required_aux:
        aux_tables = query(conn, "SELECT table_id FROM oceanbase.__all_table "
                                 f"WHERE data_table_id={data_table_id} AND {column}={aux_type}")
        expect(len(aux_tables), 1)
        aux_table_id = int(aux_tables[0][0])
        aux_targets = physical_tablets(conn, data_table_id, aux_table_id)
        targets.extend(target for target in aux_targets if target[4] == aux_table_id)
    tablets = [target[1] for target in targets]
    expect(len(tablets), len(set(tablets)))
    return sorted(targets)


def expect_probe_rejection(description, probe):
    try:
        probe()
    except AssertionError as error:
        print("DDL_BACKFILL_NEGATIVE_PASS", description, str(error), flush=True)
    else:
        raise AssertionError(f"backfill probe accepted {description}")


def check_backfill_probe_negative_controls(conn, data_table_id, target_table_id):
    schemas, part_info, parts, subparts = physical_tablet_metadata(conn, data_table_id, target_table_id)
    missing_target = (tuple(row for row in schemas if int(row[0]) != target_table_id),
                      part_info, parts, subparts)
    expect_probe_rejection(
        "missing target table",
        lambda: decode_physical_tablets(data_table_id, target_table_id, missing_target))
    missing_index = next(index for index, row in enumerate(subparts)
                         if int(row[0]) == target_table_id)
    missing_subpartition = (schemas, part_info, parts,
                            subparts[:missing_index] + subparts[missing_index + 1:])
    expect_probe_rejection(
        "missing target subpartition",
        lambda: decode_physical_tablets(data_table_id, target_table_id, missing_subpartition))


class DebugSyncWaitLog:
    def __init__(self, events):
        self.events = tuple((event, event.encode()) for event in events)
        self.pending = set()
        self.wait_counts = {event: 0 for event in events}
        self.tablet_waits = {event: [] for event in events}
        self.write_tablets = {}
        self.tablet_wait_threads = {}
        self.tablet_start_signal_counts = {}
        self.tablet_wait_ids = {}
        self.wait_records = {}
        self.active_waits = {}
        self.finished_waits = {event: [] for event in events}
        self.wait_serial = 0

    def read(self, lines):
        for line in lines:
            thread_match = re.search(rb"\[(\d+)\]", line)
            thread = thread_match.group(1) if thread_match else None
            if b"native index backfill write" in line:
                tablet_match = re.search(rb"tablet_id=(\d+)", line)
                expect(thread is not None, True)
                expect(tablet_match is not None, True)
                self.write_tablets[thread] = int(tablet_match.group(1))
            if b"finish wait" in line:
                for event, encoded in self.events:
                    if encoded in line and thread is not None:
                        active_key = (event, thread)
                        if active_key in self.active_waits:
                            wait_id = self.active_waits.pop(active_key)
                            self.finished_waits[event].append(wait_id)
                continue
            if b"start wait" not in line:
                continue
            for event, encoded in self.events:
                if encoded in line:
                    self.pending.add(event)
                    self.wait_counts[event] += 1
                    if thread in self.write_tablets:
                        tablet = self.write_tablets[thread]
                        signal_match = re.search(rb"signal_cnt=(\d+)", line)
                        self.tablet_waits[event].append(tablet)
                        self.tablet_wait_threads[(event, tablet)] = thread
                        self.tablet_start_signal_counts[(event, tablet)] = (
                            int(signal_match.group(1)) if signal_match else None)
                        self.wait_serial += 1
                        wait_id = self.wait_serial
                        self.tablet_wait_ids[(event, tablet)] = wait_id
                        self.wait_records[wait_id] = (event, thread, tablet)
                        self.active_waits[(event, thread)] = wait_id

    def consume(self, event):
        if event not in self.pending:
            return False
        self.pending.remove(event)
        return True

    def tablet_wait_count(self, event):
        return self.wait_counts[event]

    def finish_count(self, event):
        return len(self.finished_waits[event])

    def tablet_thread(self, event, tablet):
        return self.tablet_wait_threads[(event, tablet)]

    def assert_tablets_waiting(self, event, tablets):
        finished = set(self.finished_waits[event])
        for tablet in tablets:
            key = (event, tablet)
            expect(key in self.tablet_wait_threads, True)
            expect(self.tablet_start_signal_counts[key], 0)
            wait_id = self.tablet_wait_ids[key]
            expect(wait_id not in finished, True)
            expect(self.active_waits.get((event, self.tablet_wait_threads[key])), wait_id)

    def assert_batch_release(self, event, finish_offset, tablets):
        released = self.finished_waits[event][finish_offset:]
        expected_waits = {self.tablet_wait_ids[(event, tablet)] for tablet in tablets}
        expect(len(released), len(tablets))
        expect(set(released), expected_waits)
        return tuple(self.wait_records[wait_id][1] for wait_id in released)

    def consume_tablets(self, event):
        tablets = tuple(self.tablet_waits[event])
        expect(len(tablets), self.wait_counts[event])
        self.assert_tablets_waiting(event, tablets)
        self.pending.discard(event)
        self.wait_counts[event] = 0
        self.tablet_waits[event] = []
        return tablets


def check_backfill_targets(conn, during_table, targets, expect_ddl_kv):
    ddl_kvs = query(conn, "SELECT tablet_id,freeze_log_scn,start_log_scn,min_log_scn,"
                          "macro_block_cnt,ref_cnt FROM oceanbase.__all_virtual_tablet_ddl_kv_info "
                          "ORDER BY tablet_id,start_log_scn")
    for name, tablet, index, partition, table_id, index_type in targets:
        own_ddl_kvs = tuple(row for row in ddl_kvs if int(row[0]) == tablet)
        counts = sstable_counts(conn, tablet)
        print("DDL_BACKFILL_TABLET", during_table, name, tablet,
              "index" if index else "data", partition,
              "table_id", table_id, "index_type", index_type, counts, own_ddl_kvs, flush=True)
        if not expect_ddl_kv:
            expect({kind: count for kind, count in counts.items() if count}, {})
            expect(own_ddl_kvs, ())
    index_ddl_kvs = tuple(row for row in ddl_kvs
                          if int(row[0]) in {tablet for _, tablet, index, _, _, _ in targets if index}
                          and int(row[4]) > 0)
    if expect_ddl_kv:
        expect(bool(index_ddl_kvs), True)


def build_index_during_tablet_writes(conn, port, log_path, statement, changes, during_table,
                                     stage_spec, tablet_write_count, expect_ddl_kv, negative_controls,
                                     required_aux_types, required_aux_index_types):
    stage_sync_point, expected_index_type = stage_spec[:2]
    stage_aux_index_types = (stage_spec[2] if len(stage_spec) == 3 else required_aux_index_types)
    event = f"index_backfill_{time.monotonic_ns():x}"
    query(conn, "ALTER SYSTEM SET debug_sync_timeout='90s'")
    query(conn, f"SET ob_global_debug_sync='{stage_sync_point} WAIT_FOR {event} "
                f"EXECUTE {tablet_write_count}'")

    def create():
        with closing(connect(port)) as ddl:
            query(ddl, statement)

    with log_path.open("rb") as log, ThreadPoolExecutor(1) as workers:
        log.seek(0, 2)
        result = workers.submit(create)
        wait_log = DebugSyncWaitLog((event,))
        observed = set()
        expected_write_tablets = set()
        first_batch = True
        deadline = time.monotonic() + 40
        try:
            while len(observed) < tablet_write_count:
                while not wait_log.tablet_wait_count(event):
                    if result.done():
                        result.result()
                        raise AssertionError("backfill finished before every target tablet wrote")
                    if time.monotonic() >= deadline:
                        raise AssertionError(f"backfill tablet writes incomplete: {sorted(observed)}")
                    wait_log.read(log.readlines())
                    time.sleep(0.05)
                wait_log.read(log.readlines())
                batch = wait_log.consume_tablets(event)
                data_table_id = unique_data_table_id(conn, during_table)
                expected_target_id = active_backfill_target_id(conn, data_table_id, expected_index_type)
                targets = required_backfill_tablets(conn, data_table_id, expected_target_id,
                                                    required_aux_types, stage_aux_index_types)
                expected_write_tablets = {tablet for _, tablet, index, _, _, _ in targets if index}
                expect(len(expected_write_tablets), tablet_write_count)
                expect(all(tablet in expected_write_tablets for tablet in batch), True)
                expect(observed.isdisjoint(batch), True)
                observed.update(batch)
                for tablet in sorted(batch):
                    print("DDL_BACKFILL_WRITE_CONFIRMED", during_table, tablet, event, flush=True)
                check_backfill_targets(conn, during_table, targets, expect_ddl_kv)
                if first_batch:
                    if negative_controls:
                        check_backfill_probe_negative_controls(conn, data_table_id, expected_target_id)
                    changes()
                    first_batch = False
                wait_log.read(log.readlines())
                wait_log.assert_tablets_waiting(event, batch)
                for tablet in sorted(batch):
                    print("DDL_BACKFILL_WAIT_VERIFIED", during_table, tablet,
                          "thread", wait_log.tablet_thread(event, tablet),
                          "start_signal_cnt", 0, flush=True)
                if len(observed) < tablet_write_count:
                    finish_offset = wait_log.finish_count(event)
                    for _ in batch:
                        query(conn, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                    while wait_log.finish_count(event) - finish_offset < len(batch):
                        if time.monotonic() >= deadline:
                            raise AssertionError(f"backfill batch did not release: {sorted(batch)}")
                        wait_log.read(log.readlines())
                        time.sleep(0.05)
                    released_threads = wait_log.assert_batch_release(event, finish_offset, batch)
                    print("DDL_BACKFILL_BATCH_RELEASED", during_table, sorted(batch),
                          "threads", released_threads, flush=True)
            expect(observed, expected_write_tablets)
        finally:
            query(conn, f"SET ob_global_debug_sync='{stage_sync_point} CLEAR'")
            query(conn, f"SET ob_global_debug_sync='now BROADCAST {event}'")
        result.result(timeout=60)


def build_index_during_writes(conn, port, log_path, statement, changes, *, during_table=None,
                              sync_point="AFTER_NATIVE_INDEX_BACKFILL_WRITE", expect_ddl_kv=False,
                              stages=None, negative_controls=False, required_aux_types=(),
                              required_aux_index_types=(), prearm_stages=False, tablet_write_count=0):
    stages = stages or ((sync_point, None),)
    if tablet_write_count:
        expect(len(stages), 1)
        expect(prearm_stages, False)
        expect(during_table is not None, True)
        return build_index_during_tablet_writes(
            conn, port, log_path, statement, changes, during_table, stages[0], tablet_write_count,
            expect_ddl_kv, negative_controls, required_aux_types, required_aux_index_types)
    events = [f"index_backfill_{time.monotonic_ns():x}_{stage}" for stage in range(len(stages))]
    query(conn, "ALTER SYSTEM SET debug_sync_timeout='90s'")
    for stage_spec, event in zip(stages if prearm_stages else stages[:1], events):
        query(conn, f"SET ob_global_debug_sync='{stage_spec[0]} WAIT_FOR {event}'")

    def create():
        with closing(connect(port)) as ddl:
            query(ddl, statement)

    with log_path.open("rb") as log, ThreadPoolExecutor(1) as workers:
        log.seek(0, 2)
        result = workers.submit(create)
        current_event = events[0]
        wait_log = DebugSyncWaitLog(events)
        try:
            for stage, (stage_spec, event) in enumerate(zip(stages, events)):
                stage_sync_point, expected_index_type = stage_spec[:2]
                stage_aux_index_types = (stage_spec[2] if len(stage_spec) == 3
                                         else required_aux_index_types)
                current_event = event
                deadline = time.monotonic() + 40
                while time.monotonic() < deadline:
                    if wait_log.consume(event):
                        break
                    if result.done():
                        result.result()
                        raise AssertionError(f"backfill finished without waiting for {stage_sync_point}")
                    wait_log.read(log.readlines())
                    if wait_log.consume(event):
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError(f"backfill did not reach {stage_sync_point}")
                if during_table is None:
                    if stage + 1 < len(stages) and not prearm_stages:
                        query(conn, f"SET ob_global_debug_sync='{stages[stage + 1][0]} "
                                    f"WAIT_FOR {events[stage + 1]}'")
                    query(conn, f"SET ob_global_debug_sync='now SIGNAL {event}'")
                    continue
                data_table_id = unique_data_table_id(conn, during_table)
                expected_target_id = active_backfill_target_id(conn, data_table_id, expected_index_type)
                targets = required_backfill_tablets(conn, data_table_id, expected_target_id,
                                                    required_aux_types, stage_aux_index_types)
                if negative_controls:
                    check_backfill_probe_negative_controls(conn, data_table_id, expected_target_id)
                check_backfill_targets(conn, during_table, targets, expect_ddl_kv)
                if stage == 0:
                    changes()
                if stage + 1 < len(stages) and not prearm_stages:
                    query(conn, f"SET ob_global_debug_sync='{stages[stage + 1][0]} "
                                f"WAIT_FOR {events[stage + 1]}'")
                query(conn, f"SET ob_global_debug_sync='now SIGNAL {event}'")
        finally:
            for pending_event in events if prearm_stages else (current_event,):
                query(conn, f"SET ob_global_debug_sync='now SIGNAL {pending_event}'")
        result.result(timeout=60)


def check_rust_index_storage(conn, table):
    (index_tablet,) = query(conn, "SELECT i.tablet_id FROM oceanbase.__all_table i "
                                "JOIN oceanbase.__all_table d ON i.data_table_id=d.table_id "
                                f"WHERE d.table_name='{table}' AND i.table_id!=d.table_id")[0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={index_tablet}")
    expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                       f"WHERE tablet_id={index_tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))


def create_online_indexes(conn, port, log_path):
    query(conn, "CREATE TABLE native_indexes.added_empty (id INT PRIMARY KEY, v INT, w INT)")
    query(conn, "INSERT INTO native_indexes.added_empty VALUES(1,1,1)")
    query(conn, "DELETE FROM native_indexes.added_empty WHERE id=1")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    query(conn, "CREATE UNIQUE INDEX ux_empty ON native_indexes.added_empty(v)")
    query(conn, "INSERT INTO native_indexes.added_empty VALUES(1,10,100),(2,20,200)")

    query(conn, "CREATE TABLE native_indexes.backfilled (id INT PRIMARY KEY, v INT, w INT)")
    query(conn, "INSERT INTO native_indexes.backfilled VALUES(1,11,100),(2,12,200),(3,13,300)")
    query(conn, "ALTER SYSTEM MINOR FREEZE")
    def changes():
        query(conn, "UPDATE native_indexes.backfilled SET v=24,w=400 WHERE id=3")
        query(conn, "DELETE FROM native_indexes.backfilled WHERE id=1")
        query(conn, "INSERT INTO native_indexes.backfilled VALUES(4,15,500)")
        query(conn, "ALTER SYSTEM MINOR FREEZE")

    build_index_during_writes(conn, port, log_path,
                             "CREATE UNIQUE INDEX ux_backfilled ON native_indexes.backfilled(v) PARALLEL 4", changes,
                             during_table="native_indexes.backfilled",
                             stages=(("AFTER_NATIVE_INDEX_BACKFILL_WRITE", 2),))

    for table, duplicate in (("added_empty", 20), ("backfilled", 24)):
        try:
            query(conn, f"INSERT INTO native_indexes.{table} VALUES(9,{duplicate},900)")
        except pymysql.IntegrityError as error:
            expect(error.args[0], 1062)
        else:
            raise AssertionError(f"{table} accepted a duplicate unique index key")
        check_rust_index_storage(conn, table)
    check_online_index_rows(conn)
    query(conn, "CREATE TABLE native_indexes.duplicate_source (id INT PRIMARY KEY, v INT)")
    query(conn, "INSERT INTO native_indexes.duplicate_source VALUES(1,7),(2,7)")
    try:
        query(conn, "CREATE UNIQUE INDEX ux_duplicate ON native_indexes.duplicate_source(v) PARALLEL 4")
    except pymysql.IntegrityError as error:
        expect(error.args[0], 1062)
    else:
        raise AssertionError("online unique backfill accepted duplicate source rows")
    query(conn, "DELETE FROM native_indexes.duplicate_source WHERE id=2")
    query(conn, "CREATE UNIQUE INDEX ux_duplicate ON native_indexes.duplicate_source(v)")
    expect(query(conn, "SELECT id FROM native_indexes.duplicate_source FORCE INDEX(ux_duplicate) WHERE v=7"),
           ((1,),))
    query(conn, "CREATE TABLE native_indexes.non_unique (id INT PRIMARY KEY, v VARCHAR(25))")
    query(conn, "INSERT INTO native_indexes.non_unique VALUES(1,'bb'),(2,'aa'),(3,'aa'),(4,NULL)")
    query(conn, "CREATE INDEX ix_v ON native_indexes.non_unique(v)")
    expect(query(conn, "SELECT id FROM native_indexes.non_unique FORCE INDEX(ix_v) WHERE v='aa' ORDER BY id"),
           ((2,), (3,)))
    expect(query(conn, "SELECT id FROM native_indexes.non_unique FORCE INDEX(ix_v) WHERE v IS NULL"),
           ((4,),))
    check_rust_index_storage(conn, "non_unique")


LOB_READ = "SELECT v,b FROM native_lob.lob_rows WHERE id=1"
LOB_ORIGINAL = b"\x00a" * 33000
LOB_REPLACEMENT = b"\x00b" * 300000


def check_lob_rows(conn):
    expect(query(conn, LOB_READ), ((2, LOB_REPLACEMENT),))
    expect(query(conn, "SELECT b FROM native_lob.lob_rows WHERE id=2"), ((b"inline",),))
    expect(query(conn, "SELECT id FROM native_lob.lob_rows WHERE id=3"), ())
    expect(query(conn, "SELECT COUNT(*),SUM(v) FROM native_lob.lob_rows"), ((2, 2),))

    tablets = query(conn, "SELECT s.table_name,s.tablet_id FROM oceanbase.__all_table s "
                          "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                          "WHERE d.table_name='lob_rows' ORDER BY s.tablet_id")
    expect(len(tablets), 3)
    for _, tablet in tablets:
        expect_no_non_mds_sstables(conn, tablet)


def create_lob_rows(conn, port):
    query(conn, "CREATE DATABASE native_lob")
    query(conn, "CREATE TABLE native_lob.lob_rows (id INT PRIMARY KEY, v INT, b LONGBLOB)")
    query(conn, "INSERT INTO native_lob.lob_rows VALUES(1,0,REPEAT(X'0061',33000)),"
                "(2,0,'inline'),(3,0,REPEAT(X'63',66000))")
    tablets = query(conn, "SELECT s.tablet_id FROM oceanbase.__all_table s "
                          "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                          "WHERE d.table_name='lob_rows'")
    expect(len(tablets), 3)

    def freeze():
        for (tablet,) in tablets:
            query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
            expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                               f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))

    freeze()
    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        expect(query(reader, LOB_READ), ((0, LOB_ORIGINAL),))
        query(conn, "UPDATE native_lob.lob_rows SET v=1 WHERE id=1")
        expect(query(conn, LOB_READ), ((1, LOB_ORIGINAL),))
        query(conn, "BEGIN")
        query(conn, "UPDATE native_lob.lob_rows SET v=2,b=REPEAT(X'0062',300000) WHERE id=1")
        expect(query(conn, LOB_READ), ((2, LOB_REPLACEMENT),))
        query(conn, "SAVEPOINT replacement")
        query(conn, "UPDATE native_lob.lob_rows SET b=NULL WHERE id=1")
        expect(query(conn, LOB_READ), ((2, None),))
        query(conn, "ROLLBACK TO SAVEPOINT replacement")
        query(conn, "DELETE FROM native_lob.lob_rows WHERE id=3")
        query(conn, "COMMIT")
        freeze()
        check_lob_rows(conn)
        expect(query(reader, LOB_READ), ((0, LOB_ORIGINAL),))
        query(reader, "COMMIT")

    query(conn, "ALTER TABLE native_lob.lob_rows ADD COLUMN old_col INT DEFAULT 1")
    query(conn, "ALTER TABLE native_lob.lob_rows DROP COLUMN old_col, ADD COLUMN new_col INT DEFAULT 2")
    current = query(conn, "SELECT s.tablet_id FROM oceanbase.__all_table s "
                          "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                          "WHERE d.table_name='lob_rows'")
    expect(len(current), 3)
    assert set(current).isdisjoint(tablets), "column rebuild did not replace all LOB tablet bindings"
    expect(query(conn, "SELECT id,new_col FROM native_lob.lob_rows ORDER BY id"), ((1, 2), (2, 2)))
    for (tablet,) in current:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    check_lob_rows(conn)


JSON_TABLE = "native_json.documents"
JSON_BODY = "JSON_UNQUOTE(JSON_EXTRACT(doc,'$.body'))"
JSON_READ = f"SELECT rev,LENGTH({JSON_BODY}),SHA2({JSON_BODY},256) FROM {JSON_TABLE} WHERE id=1"
JSON_BEFORE = ((1, 160000, sha256(b"ab" * 80000).hexdigest()),)
JSON_AFTER = ((2, 220000, sha256(b"cd" * 110000).hexdigest()),)


def check_json_rows(conn):
    expect(query(conn, JSON_READ), JSON_AFTER)
    expect(query(conn, f"SELECT id,JSON_LENGTH(doc,'$.body') FROM {JSON_TABLE} "
                       "FORCE INDEX(ix_revision) WHERE rev=2"), ((1, 1),))
    expect(query(conn, f"SELECT id FROM {JSON_TABLE} FORCE INDEX(ix_revision) WHERE rev=1"), ())
    expect(query(conn, f"SELECT JSON_UNQUOTE(JSON_EXTRACT(doc,'$.body')) FROM {JSON_TABLE} WHERE id=2"),
           (("inline",),))
    expect(query(conn, f"SELECT doc IS NULL FROM {JSON_TABLE} WHERE id=3"), ((1,),))


def rebuild_lob_table(conn, table, tablet_query, source_tablets):
    query(conn, f"ALTER TABLE {table} ADD COLUMN old_col INT DEFAULT 1")
    query(conn, f"ALTER TABLE {table} DROP COLUMN old_col, ADD COLUMN new_col INT DEFAULT 2")
    target_tablets = query(conn, tablet_query)
    expect(len(target_tablets), len(source_tablets))
    assert set(target_tablets).isdisjoint(source_tablets), "rebuild did not replace the tablet group"
    expect(query(conn, f"SELECT id,new_col FROM {table} ORDER BY id"), ((1, 2), (2, 2), (3, 2)))
    for (tablet,) in target_tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))


def create_json_rows(conn, port):
    query(conn, "CREATE DATABASE native_json")
    query(conn, f"CREATE TABLE {JSON_TABLE}(id INT PRIMARY KEY, doc JSON, "
                "rev INT GENERATED ALWAYS AS (CAST(JSON_EXTRACT(doc,'$.rev') AS SIGNED)) STORED, "
                "KEY ix_revision(rev))")
    query(conn, f"INSERT INTO {JSON_TABLE}(id,doc) VALUES "
                "(1,JSON_OBJECT('rev',1,'body',REPEAT('ab',80000))),"
                "(2,JSON_OBJECT('rev',7,'body','inline')),(3,NULL)")
    tablet_query = ("SELECT s.tablet_id FROM oceanbase.__all_table s "
                    "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                    "WHERE d.table_name='documents'")
    tablets = query(conn, tablet_query)
    expect(len(tablets), 4)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))

    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        expect(query(reader, JSON_READ), JSON_BEFORE)
        query(conn, "BEGIN")
        query(conn, f"UPDATE {JSON_TABLE} SET doc=JSON_SET(doc,'$.rev',2,'$.body',REPEAT('cd',110000)) WHERE id=1")
        check_json_rows(conn)
        query(conn, "SAVEPOINT replaced")
        query(conn, f"UPDATE {JSON_TABLE} SET doc=JSON_REMOVE(doc,'$.body') WHERE id=1")
        expect(query(conn, JSON_READ), ((2, None, None),))
        query(conn, "ROLLBACK TO SAVEPOINT replaced")
        query(conn, "COMMIT")
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        check_json_rows(conn)
        expect(query(reader, JSON_READ), JSON_BEFORE)
        expect(query(reader, f"SELECT id FROM {JSON_TABLE} FORCE INDEX(ix_revision) WHERE rev=1"), ((1,),))
        query(reader, "COMMIT")

    rebuild_lob_table(conn, JSON_TABLE, tablet_query, tablets)
    check_json_rows(conn)


TYPED_TABLE = "native_typed.payloads"
TYPED_READ = (f"SELECT ST_Length(shape),CARDINALITY(samples),ARRAY_SUM(samples),"
              f"L2_DISTANCE(embedding,'[1,2,3]') FROM {TYPED_TABLE} WHERE id=1")
TYPED_BEFORE = ((4999, 20000, 20000, 0),)
TYPED_AFTER = ((5999, 23000, 46000, 5),)


def check_typed_rows(conn):
    expect(query(conn, TYPED_READ), TYPED_AFTER)
    expect(query(conn, f"SELECT ST_AsText(shape),CARDINALITY(samples),ARRAY_SUM(samples),"
                       f"L2_DISTANCE(embedding,'[1,2,3]') FROM {TYPED_TABLE} WHERE id=2"),
           (("POINT(2 3)", 3, 6, 0),))
    expect(query(conn, f"SELECT shape IS NULL,samples IS NULL,embedding IS NULL FROM {TYPED_TABLE} WHERE id=3"),
           ((1, 1, 1),))


def create_typed_rows(conn, port):
    query(conn, "CREATE DATABASE native_typed")
    query(conn, f"CREATE TABLE {TYPED_TABLE}(id INT PRIMARY KEY, shape GEOMETRY, "
                "samples ARRAY(INT), embedding VECTOR(3)) LOB_INROW_THRESHOLD=0")
    shape = ",".join(f"{x} 0" for x in range(5000))
    samples = ",".join(["1"] * 20000)
    query(conn, f"INSERT INTO {TYPED_TABLE} VALUES "
                f"(1,ST_GeomFromText('LINESTRING({shape})'),'[{samples}]','[1,2,3]'),"
                "(2,ST_GeomFromText('POINT(2 3)'),'[1,2,3]','[1,2,3]'),(3,NULL,NULL,NULL)")
    tablet_query = ("SELECT s.tablet_id FROM oceanbase.__all_table s "
                    "JOIN oceanbase.__all_table d ON s.data_table_id=d.table_id OR s.table_id=d.table_id "
                    "WHERE d.table_name='payloads'")
    tablets = query(conn, tablet_query)
    expect(len(tablets), 3)
    for (tablet,) in tablets:
        query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(conn, "SELECT COUNT(*) FROM oceanbase.__all_virtual_table_mgr "
                           f"WHERE tablet_id={tablet} AND table_type BETWEEN 10 AND 22"), ((0,),))

    with closing(connect(port)) as reader:
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        expect(query(reader, TYPED_READ), TYPED_BEFORE)
        shape = ",".join(f"{x} 1" for x in range(6000))
        samples = ",".join(["2"] * 23000)
        query(conn, "BEGIN")
        query(conn, f"UPDATE {TYPED_TABLE} SET shape=ST_GeomFromText('LINESTRING({shape})'),"
                    f"samples='[{samples}]',embedding='[4,6,3]' WHERE id=1")
        check_typed_rows(conn)
        query(conn, "SAVEPOINT replaced")
        query(conn, f"UPDATE {TYPED_TABLE} SET shape=NULL,samples=NULL,embedding=NULL WHERE id=1")
        query(conn, "ROLLBACK TO SAVEPOINT replaced")
        query(conn, "COMMIT")
        query(conn, "ALTER SYSTEM MINOR FREEZE")
        check_typed_rows(conn)
        expect(query(reader, TYPED_READ), TYPED_BEFORE)
        query(reader, "COMMIT")

    rebuild_lob_table(conn, TYPED_TABLE, tablet_query, tablets)
    check_typed_rows(conn)


def run(binary, directory):
    port = reserve_port()
    disable = ("--parameter", "_enable_rust_tablet_storage=False")
    enable = ("--parameter", "_enable_rust_tablet_storage=True",
              "--parameter", "_enable_parallel_das_dml=True",
              "--parameter", "_ob_enable_truncate_partition_preserve_global_index=True")
    row_store = directory / "store/tablet/data"
    with instance(binary, directory, port, extra_args=disable) as (_, writer):
        query(writer, "CREATE DATABASE native_rows")
        query(writer, "CREATE TABLE native_rows.legacy_rows(id INT PRIMARY KEY, v BLOB)")
        query(writer, "INSERT INTO native_rows.legacy_rows VALUES(1,'legacy')")
        legacy = int(query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                                  "WHERE table_name='legacy_rows'")[0][0])
        query(writer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={legacy}")
        assert minor_sstable_end(writer, legacy) > 0, "the legacy table did not retain its storage path"
        query(writer, "CREATE DATABASE native_sampling")
        sampled_legacy = create_row_sample_table(writer, "legacy_sample")
        assert minor_sstable_end(writer, sampled_legacy) > 0
        expected_sample = sample_rows(writer, "legacy_sample")
        assert 0 < len(expected_sample) < 260
    with instance(binary, directory, port, extra_args=enable) as (_, writer):
        query(writer, "USE native_rows")
        sampled_native = create_row_sample_table(writer, "native_sample")
        expect_no_sstables(writer, sampled_native)
        check_native_row_sample(writer, expected_sample)
        expect(query(writer, "SELECT COUNT(*) FROM native_sampling.native_sample "
                             "SAMPLE BASE (99.9999) SEED (23333)"), ((0,),))
        expect(query(writer, "SELECT id FROM native_sampling.native_sample SAMPLE INCR (99.9999) SEED (23333) "
                             "WHERE id IN (3,5) ORDER BY id"), ((3,), (5,)))
        query(writer, "CREATE TABLE rows_by_id (id INT PRIMARY KEY, v INT, w INT DEFAULT 9)")
        tablet = int(query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                                  "WHERE table_name='rows_by_id'")[0][0])
        freeze = f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}"
        values = ",".join(f"({i},{i + 10})" for i in range(1, 261))
        query(writer, f"INSERT INTO rows_by_id(id,v) VALUES {values}")
        size_before = row_store.stat().st_size
        query(writer, freeze)
        assert row_store.stat().st_size > size_before, "freeze did not persist rows in the Rust store"
        expect_no_sstables(writer, tablet)

        expect(query(writer, "SELECT v,w FROM rows_by_id WHERE id=2"), ((12, 9),))
        expect(query(writer, "SELECT id FROM rows_by_id WHERE id IN (2,50,999) ORDER BY id"), ((2,), (50,)))
        expect(query(writer, "SELECT id FROM rows_by_id WHERE id >= 2 ORDER BY id DESC"),
               tuple((i,) for i in range(260, 1, -1)))
        try:
            query(writer, "INSERT INTO rows_by_id VALUES(2,999,999)")
        except pymysql.IntegrityError as error:
            expect(error.args[0], 1062)
        else:
            raise AssertionError("insert did not reject a disk-only duplicate")

        with closing(connect(port)) as reader:
            query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            query(reader, "START TRANSACTION READ ONLY")
            point = "SELECT v,w FROM native_rows.rows_by_id WHERE id=2"
            expect(query(reader, point), ((12, 9),))
            query(writer, "BEGIN")
            query(writer, "UPDATE rows_by_id SET v=200 WHERE id=2")
            expect(query(writer, point), ((200, 9),))
            query(writer, "ROLLBACK")
            expect(query(writer, point), ((12, 9),))
            query(writer, "UPDATE rows_by_id SET v=21 WHERE id=2")
            query(writer, "DELETE FROM rows_by_id WHERE id=3")
            query(writer, freeze)
            expect(query(reader, point), ((12, 9),))
            query(reader, "COMMIT")

        expect(query(writer, point), ((21, 9),))
        expect(query(writer, "SELECT id FROM rows_by_id WHERE id=3"), ())
        create_parallel_range_scan(writer)
        check_grouped_aggregation(writer)
        check_range_estimation(writer)
        create_string_rows(writer)
        create_extended_keys(writer)
        create_scalar_rows(writer)
        create_heap_rows(writer)
        create_heap_primary_key_rows(writer, port)
        redefine_heap_rows(writer)
        prepare_sequence_rebuild(writer)
        add_and_convert_sequences(writer)
        create_generated_rows(writer, port)
        create_index_rows(writer, port)
        create_online_indexes(writer, port, directory / "log/seekdb.log")
        create_lob_rows(writer, port)
        create_json_rows(writer, port)
        create_typed_rows(writer, port)
        create_partitioned_rows(writer)
        create_partitioned_index(writer, port, directory / "log/seekdb.log")
        create_subpartitioned_index(writer, port, directory / "log/seekdb.log")
        create_global_index_rows(writer, port)
        change_global_index_partitions(writer)
        fork_native_rows(writer)
        fork_native_lob_rows(writer)
        create_fulltext_rows(writer)
        create_online_fulltext_rows(writer, port, directory / "log/seekdb.log")
        create_multivalue_rows(writer, port, directory / "log/seekdb.log")
        create_spatial_rows(writer, port, directory / "log/seekdb.log")
        create_ivf_flat_rows(writer)
        create_hnsw_rows(writer, port, directory / "log/seekdb.log")
        query(writer, "CREATE TABLE native_global.empty_rows(id INT PRIMARY KEY,v INT,INDEX ix_v(v))")
        with closing(connect(port)) as historical_reader:
            query(historical_reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            query(historical_reader, "START TRANSACTION READ ONLY")
            expect(query(historical_reader, GLOBAL_INDEX_READ), GLOBAL_INDEX_AFTER)
            query(writer, f"UPDATE {GLOBAL_INDEX_TABLE} SET payload='new-major' WHERE id=2")
            major_compact(writer)
            check_fulltext_rows(writer)
            expect(query(historical_reader, GLOBAL_INDEX_READ), GLOBAL_INDEX_AFTER)
            expect(query(writer, f"SELECT payload FROM {GLOBAL_INDEX_TABLE} WHERE id=2"), (("new-major",),))
            query(historical_reader, "COMMIT")
        query(writer, f"UPDATE {GLOBAL_INDEX_TABLE} SET payload='upsert' WHERE id=2")
        query(writer, "UPDATE native_fts.search_docs SET body=REPEAT('brown ',61) WHERE id=3")
        check_fulltext_rows(writer)
        expected_blocks = check_native_block_sample(writer)

    with instance(binary, directory, port, extra_args=disable) as (_, reader):
        expect(query(reader, "SELECT id,v,w FROM native_rows.rows_by_id "
                             "WHERE id <= 4 ORDER BY id"), ((1, 11, 9), (2, 21, 9), (4, 14, 9)))
        expect(query(reader, "SELECT v FROM native_rows.legacy_rows WHERE id=1"), ((b"legacy",),))
        expect_no_sstables(reader, tablet)
        expect(sample_rows(reader, "native_sample"), expected_sample)
        expect(block_sample_rows(reader), expected_blocks)
        expect_no_sstables(reader, sampled_native)
        check_parallel_range_scan(reader)
        check_string_rows(reader)
        check_extended_keys(reader)
        check_scalar_rows(reader)
        check_heap_rows(reader)
        check_redefined_heap_rows(reader)
        rebuild_sequence_after_restart(reader)
        check_added_sequences_after_restart(reader)
        check_heap_primary_key(reader)
        check_generated_rows(reader)
        query(reader, f"INSERT INTO {HEAP_TABLE} VALUES (1,'same')")
        expect(query(reader, HEAP_INDEX_READ), ((1, "same"), *HEAP_INDEX_ROWS))
        check_partitioned_rows(reader)
        expect(query(reader, PARTITIONED_INDEX_READ), PARTITIONED_INDEX_ROWS)
        check_subpartitioned_index_rows(reader)
        check_index_rows(reader)
        check_online_index_rows(reader)
        check_global_index_rows(reader)
        expect(query(reader, FORK_READ), FORK_ROWS)
        expect(query(reader, FORK_LOB_READ), FORK_LOB_ROWS)
        check_fulltext_rows(reader)
        expect(query(reader, ONLINE_FULLTEXT_READ), ((3,), (4,), (5,)))
        expect(query(reader, MULTIVALUE_READ), ((2,), (4,)))
        expect(query(reader, SPATIAL_READ), ((3,), (4,)))
        expect(query(reader, IVF_FLAT_READ), IVF_FLAT_ROWS)
        expect(query(reader, HNSW_READ), HNSW_ROWS)
        expect(query(reader, PARTITION_TRUNCATE_READ), PARTITION_TRUNCATE_ROWS)
        check_lob_rows(reader)
        check_json_rows(reader)
        check_typed_rows(reader)

    store_directory = row_store.parent
    saved_store = store_directory.with_name("tablet.saved")
    log = directory / "log/seekdb.log"
    saved_offset = log.stat().st_size
    store_directory.rename(saved_store)
    try:
        try:
            with instance(binary, directory, port, extra_args=disable +
                          ("--parameter", "enable_async_syslog=False")):
                raise AssertionError("restart accepted a missing Rust row store")
        except RuntimeError:
            with log.open() as server_log:
                server_log.seek(saved_offset)
                assert any("finish loading local storage metadata" in line and "ret=-4103" in line
                           for line in server_log), "startup failed before checking the Rust root"
    finally:
        if store_directory.exists():
            shutil.rmtree(store_directory)
        saved_store.rename(store_directory)

    with instance(binary, directory, port, extra_args=disable) as (_, reader):
        expect(query(reader, "SELECT v,w FROM native_rows.rows_by_id WHERE id=2"), ((21, 9),))

    settings = disable + ("--parameter", "enable_async_syslog=False")
    with instance(binary, directory, port, extra_args=settings) as (_, writer):
        query(writer, "ALTER SYSTEM SET undo_retention=0")
        query(writer, "SET SESSION recyclebin=OFF")
        query(writer, "DROP TABLE native_rows.rows_by_id")
        query(writer, f"DROP TABLE {SCALAR_TABLE}")
        query(writer, "UPDATE native_rows.legacy_rows SET v='retained' WHERE id=1")
        with ExitStack() as log_files:
            server_log = log_files.enter_context(log.open())
            server_log.seek(0, 2)
            deadline = time.monotonic() + 75
            while time.monotonic() < deadline:
                query(writer, "ALTER SYSTEM MINOR FREEZE")
                if any("gc tablet finish" in line and str(tablet) in line for line in server_log.readlines()):
                    break
                if os.fstat(server_log.fileno()).st_ino != log.stat().st_ino:
                    server_log = log_files.enter_context(log.open())
                    continue
                time.sleep(1)
            else:
                raise AssertionError(f"the dropped Rust tablet {tablet} was not reclaimed")

    with instance(binary, directory, port, extra_args=disable) as (_, reader):
        expect(query(reader, "SHOW TABLES FROM native_rows"), (("legacy_rows",),))
        expect(query(reader, "SELECT v FROM native_rows.legacy_rows WHERE id=1"), ((b"retained",),))
        check_pending_major_history(reader)

    with instance(binary, directory, port, extra_args=disable) as (_, reader):
        check_scoped_samples(reader)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    args = parser.parse_args()
    directory = Path(tempfile.mkdtemp(prefix="native-row-store-", dir=args.run_dir)).resolve()
    print(f"RUN Rust-owned tablet SQL in {directory}", flush=True)
    run(args.seekdb.resolve(), directory)
    shutil.rmtree(directory)
    print("PASS Rust-owned tablet SQL, freeze, and restart", flush=True)
