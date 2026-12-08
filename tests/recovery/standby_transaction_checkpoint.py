"""Exercise standby bootstrap, Rust tablet image transfer and promotion."""

import argparse
from contextlib import ExitStack
from pathlib import Path
import shutil
import socket
import tempfile
import time

import pymysql

from native_tablet_storage import (FULLTEXT_AFTER_MAJOR, FULLTEXT_READ, HNSW_READ, HNSW_ROWS,
                                   IVF_FLAT_READ, IVF_FLAT_ROWS, MULTIVALUE_DDL, MULTIVALUE_READ,
                                   ONLINE_FULLTEXT_DDL, ONLINE_FULLTEXT_READ, SPATIAL_DDL, SPATIAL_READ,
                                   create_fulltext_rows, create_hnsw_rows, create_ivf_flat_rows,
                                   seed_multivalue_rows, seed_online_fulltext_rows, seed_spatial_rows, wait_for_fork)
from pending_tablet_root import expect, instance, minor_sstable_end, query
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
    with instance(binary, primary_dir, primary, extra_args=primary_args) as (source_process, source):
        query(source, "CREATE DATABASE IF NOT EXISTS test")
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
        expect(minor_sstable_end(source, heap_tablet), 0)
        query(source, "DELETE FROM test.native_baseline WHERE id=2")
        create_fulltext_rows(source)
        major_compact(source)
        expect(query(source, FULLTEXT_READ), FULLTEXT_AFTER_MAJOR)
        query(source, "ALTER SYSTEM MINOR FREEZE")
        expected = ((row_count - 1, row_count - 1, (row_count - 1) * 1024),)
        with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
            wait_for_rows(replica, baseline, expected)
            wait_for_rows(replica, base_sample, ((1,),))
            expect(query(replica, incr_sample), ())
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
            create_ivf_flat_rows(source, online=True)
            wait_for_rows(replica, IVF_FLAT_READ, IVF_FLAT_ROWS)
            create_hnsw_rows(source)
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
            expect(minor_sstable_end(source, tablet), 0)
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
        with instance(binary, standby_dir, standby, extra_args=standby_args) as (_, replica):
            wait_for_rows(replica, statement, ((1, 11),))
            wait_for_rows(replica, catalog_read, catalog_rows)
            wait_for_rows(replica, baseline, expected)
            wait_for_rows(replica, partitioned_index, ((1, 10), (3, 13), (2, 23)))
            wait_for_rows(replica, global_index, ((1, 10), (3, 13), (2, 23)))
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
            expect(minor_sstable_end(replica, sequence_tablet), 0)
            query(replica, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={heap_tablet}")
            expect(minor_sstable_end(replica, heap_tablet), 0)
            expect(query(replica, heap_scan), ((7,), (7,), (7,), (8,)))
            expect(query(replica, heap_replay), ((9,), (9,), (9,)))
            query(replica, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
            expect(minor_sstable_end(replica, tablet), 0)
            expect(query(replica, statement), ((1, 11), (3, 30)))
            expect(query(replica, index_statement), ((1, 11, 22, 14), (3, 30, 60, 33)))
            query(replica, "INSERT INTO test.native_partitioned_index VALUES(4,16)")
            expect(query(replica, partitioned_index), ((1, 10), (3, 13), (4, 16), (2, 23)))
            expect(query(replica, global_index), ((1, 10), (3, 13), (4, 16), (2, 23)))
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
            expect(query(replica, lob), ((b"\x00c" * 160000,),))
            expect(query(replica, document), ((3, 220000, "xy"),))
            expect(query(replica, typed_values), (("POINT(6 7)", 20, 1),))
            major_compact(replica)
            expect(query(replica, base_sample), ((2,),))
            expect(query(replica, incr_sample), ())
            expect(query(replica, global_index), ((1, 10), (3, 13), (4, 16), (2, 23)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    options = parser.parse_args()
    run_dir = Path(tempfile.mkdtemp(prefix="standby-checkpoint-", dir=options.run_dir)).resolve()
    print(f"RUN standby transaction checkpoint in {run_dir}", flush=True)
    run(options.seekdb.resolve(), run_dir)
    print(f"RUN Rust tablet copy, replay and standby promotion in {run_dir}", flush=True)
    run_native(options.seekdb.resolve(), run_dir)
    shutil.rmtree(run_dir)
    print("PASS standby transaction checkpoint", flush=True)
