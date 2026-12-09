"""Check column updates across snapshots, a tablet freeze, and crash recovery."""

import argparse
from contextlib import closing
from pathlib import Path
import shutil
import socket
import tempfile
import time

from pending_tablet_root import connect, expect, instance, query


def check(conn, value, byte, length):
    actual = query(conn, "SELECT v, pad FROM test.wide_updates WHERE id=1")
    expect(actual, ((value, byte * length),))


def check_point_projection(conn, value):
    expect(query(conn, "SELECT v FROM test.wide_updates WHERE id=1"), ((value,),))
    expect(query(conn, "SELECT id,v FROM test.wide_updates WHERE id IN (1,2) ORDER BY id"),
           ((1, value), (2, value)))
    expect(query(conn, "SELECT v FROM test.wide_updates WHERE id=1 AND LENGTH(pad)=1024"),
           ((value,),))


def check_scan(conn, value):
    rows = query(conn, "SELECT id,v,pad FROM test.wide_updates ORDER BY id")
    expect(len(rows), 1024)
    for key, row in enumerate(rows, start=1):
        expect(row, (key, value, b"y" * 1024 if key == 1 else b"x" * 4096))
    # A filter can need a stored column the client did not select.
    filtered = query(conn, "SELECT v FROM test.wide_updates WHERE id BETWEEN 1 AND 100 "
                           "AND LENGTH(pad)=1024")
    expect(filtered, ((value,),))


def check_generated(conn, qty, price):
    total = None if qty is None else qty * price
    for access in ("", "FORCE INDEX(by_shop)", "FORCE INDEX(by_total)"):
        predicate = "shop=7"
        if access == "FORCE INDEX(by_total)":
            predicate = "total IS NULL" if total is None else f"total={total}"
        expect(query(conn, f"SELECT qty,price,total FROM test.line_items {access} WHERE {predicate}"),
               ((qty, price, total),))


def update_generated(writer, reader):
    query(writer, "CREATE TABLE line_items(id INT PRIMARY KEY, shop INT, qty INT, price INT, "
                  "total INT GENERATED ALWAYS AS (qty*price) STORED, "
                  "INDEX by_shop(shop) STORING(qty,price,total), INDEX by_total(total) STORING(qty,price))")
    query(writer, "INSERT INTO line_items(id,shop,qty,price) VALUES(1,7,2,5)")
    query(reader, "START TRANSACTION READ ONLY")
    check_generated(reader, 2, 5)
    query(writer, "UPDATE line_items SET qty=3,price=4 WHERE id=1")
    check_generated(writer, 3, 4)
    expect(query(writer, "SELECT id FROM line_items FORCE INDEX(by_total) WHERE total=10"), ())
    query(writer, "UPDATE line_items SET qty=qty WHERE id=1")
    expect(query(writer, "SELECT ROW_COUNT()"), ((0,),))
    check_generated(reader, 2, 5)
    query(reader, "COMMIT")
    query(writer, "BEGIN")
    query(writer, "UPDATE line_items SET qty=NULL WHERE id=1")
    check_generated(writer, None, 4)
    query(writer, "ROLLBACK")
    check_generated(writer, 3, 4)


def check_lob_redo(writer, reader):
    query(writer, "CREATE TABLE lob_redo(id INT PRIMARY KEY, v INT, b LONGBLOB)")
    payload = b"abcd" * 16500
    query(writer, "BEGIN")
    values = ",".join(f"({key},0,REPEAT('abcd',16500))" for key in range(32))
    query(writer, "INSERT INTO lob_redo VALUES " + values)
    expect(query(writer, "SELECT b FROM lob_redo WHERE id=1"), ((payload,),))
    query(writer, "COMMIT")
    lsn = "SELECT end_lsn FROM oceanbase.__all_virtual_log_stat"
    start = int(query(writer, lsn)[0][0])
    query(writer, "UPDATE lob_redo SET v=v+1")
    size = int(query(writer, lsn)[0][0]) - start
    expect(query(writer, "SELECT SUM(v) FROM lob_redo"), ((32,),))
    if size >= 32 * 4096:
        raise AssertionError(f"scalar UPDATE advanced WAL by {size} bytes for 32 unchanged LOBs")

    query(reader, "START TRANSACTION READ ONLY")
    read = "SELECT v,b FROM test.lob_redo WHERE id=1"
    expect(query(reader, read), ((1, payload),))
    query(writer, "BEGIN")
    query(writer, "UPDATE lob_redo SET v=v+1 WHERE id=2")
    expect(query(writer, "SELECT LENGTH(b) FROM lob_redo WHERE id=1"), ((len(payload),),))
    expect(query(writer, read), ((1, payload),))
    query(writer, "UPDATE lob_redo SET b=REPEAT('z',600000) WHERE id=1")
    expect(query(writer, read), ((1, b"z" * 600000),))
    expect(query(writer, "SELECT LENGTH(b) FROM lob_redo WHERE id=1"), ((600000,),))
    expect(query(writer, "SELECT HEX(b) FROM lob_redo WHERE id=1"), (("7A" * 600000,),))
    expect(query(writer, "SELECT SUM(LENGTH(b)) FROM lob_redo WHERE v=1 AND id=1"), ((600000,),))
    expect(query(writer, "SELECT LENGTH(TRIM(b)) FROM lob_redo WHERE id=1"), ((600000,),))
    expect(query(writer, "SELECT @saved_photo := b FROM lob_redo WHERE id=1"), ((b"z" * 600000,),))
    query(writer, "SAVEPOINT replaced")
    query(writer, "DELETE FROM lob_redo WHERE id=1")
    expect(query(writer, read), ())
    query(writer, "ROLLBACK TO SAVEPOINT replaced")
    expect(query(writer, read), ((1, b"z" * 600000),))
    query(writer, "INSERT INTO lob_redo SELECT 33,v,b FROM lob_redo WHERE id=1")
    query(writer, "DELETE FROM lob_redo WHERE id=1")
    query(writer, "COMMIT")
    expect(query(reader, read), ((1, payload),))
    expect(query(writer, "SELECT @saved_photo"), ((b"z" * 600000,),))
    query(reader, "COMMIT")
    expect(query(writer, read), ())
    expect(query(writer, "SELECT b FROM lob_redo WHERE id=33"), ((b"z" * 600000,),))


def end_lsn(conn):
    return int(query(conn, "SELECT SUM(end_lsn) FROM oceanbase.__all_virtual_log_stat")[0][0])


def check_narrow_update(conn, statement, rows):
    start = end_lsn(conn)
    query(conn, statement)
    size = end_lsn(conn) - start
    if not 0 < size < rows * 2048:
        raise AssertionError(f"{statement} advanced WAL by {size} bytes for {rows} rows")
    print(f"{rows} narrow updates advanced WAL by {size} bytes", flush=True)


def check_pending_predecessor(writer, reader, first_image, pending_on_disk):
    table = "pending_" + first_image.lower()
    query(writer, f"CREATE TABLE {table}(id INT PRIMARY KEY, v INT, w INT, pad VARBINARY(4096))")
    query(writer, f"INSERT INTO {table} VALUES(1,10,100,REPEAT('p',4096)),(2,20,200,'next')")
    tablet = query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                           f"WHERE table_name='{table}'")[0][0]
    freeze = f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}"
    query(writer, freeze)
    query(reader, "START TRANSACTION READ ONLY")
    point = f"SELECT v,w,pad FROM test.{table} WHERE id=1"
    expect(query(reader, point), ((10, 100, b"p" * 4096),))

    query(writer, f"SET SESSION binlog_row_image='{first_image}'")
    query(writer, "BEGIN")
    query(writer, f"UPDATE {table} SET v=11 WHERE id=1")
    query(writer, "SAVEPOINT flush_redo")
    query(writer, f"INSERT INTO {table} VALUES(99,99,99,'undo')")
    query(writer, "ROLLBACK TO SAVEPOINT flush_redo")
    with closing(connect(reader.port)) as freezer:
        query(freezer, freeze)
        expect(query(freezer, "SELECT COUNT(*) > 0 FROM oceanbase.__all_virtual_table_mgr "
                              f"WHERE tablet_id={tablet} AND table_type=12 "
                              "AND contain_uncommitted_row='YES'"), ((pending_on_disk,),))

    query(writer, "SET SESSION binlog_row_image='MINIMAL'")
    query(writer, f"UPDATE {table} SET w=101 WHERE id=1")
    visible = ((11, 101, b"p" * 4096),)
    batch = f"SELECT id,v,w,LENGTH(pad) FROM {table} WHERE id IN (1,2) ORDER BY id"
    expect(query(writer, point), visible)
    expect(query(writer, batch), ((1, 11, 101, 4096), (2, 20, 200, 4)))
    query(writer, "COMMIT")
    expect(query(writer, point), visible)
    expect(query(reader, point), ((10, 100, b"p" * 4096),))
    query(reader, "COMMIT")
    query(writer, freeze)
    expect(query(writer, point), visible)


def freeze_large_index(conn):
    query(conn, "CREATE TABLE test.large_index(k VARBINARY(1000) PRIMARY KEY, "
                "pad VARCHAR(4096)) COMPRESSION='none' ROW_FORMAT=DYNAMIC")
    for start in range(1, 8001, 80):
        values = ",".join(f"(CONCAT('{key:08d}',REPEAT('k',992)),REPEAT('x',4096))"
                          for key in range(start, start + 80))
        query(conn, "INSERT INTO test.large_index VALUES " + values)
    tablet = query(conn, "SELECT tablet_id FROM oceanbase.__all_table "
                         "WHERE table_name='large_index'")[0][0]
    query(conn, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect(query(conn, "SELECT COUNT(*) > 0 FROM oceanbase.__all_virtual_table_mgr "
                       f"WHERE tablet_id={tablet} AND table_type=12 AND index_block_count > 0"),
           ((1,),))
    check_large_index(conn)


def check_large_index(conn):
    expect(query(conn, "SELECT COUNT(*),SUM(LENGTH(pad)) FROM test.large_index"),
           ((8000, 8000 * 4096),))
    expect(query(conn, "SELECT LENGTH(pad) FROM test.large_index "
                       "WHERE k=CONCAT('00008000',REPEAT('k',992))"), ((4096,),))
    expect(query(conn, "SELECT LEFT(k,8) FROM test.large_index ORDER BY k DESC LIMIT 2"),
           ((b"00008000",), (b"00007999",)))

    bounds = "k>CONCAT('00001000',REPEAT('k',992)) AND k<=CONCAT('00003000',REPEAT('k',992))"
    expect(query(conn, f"SELECT COUNT(*) FROM test.large_index WHERE {bounds}"), ((2000,),))
    expect(query(conn, f"SELECT LEFT(k,8) FROM test.large_index WHERE {bounds} ORDER BY k DESC LIMIT 2"),
           ((b"00003000",), (b"00002999",)))
    expect(query(conn, "SELECT k FROM test.large_index WHERE k>CONCAT('00008000',REPEAT('k',992))"),
           ())


def major_compact(conn):
    query(conn, "ALTER SYSTEM SET merger_check_interval='10s'")
    query(conn, "ALTER SYSTEM SET ob_compaction_schedule_interval='3s'")
    status = "SELECT frozen_scn,last_scn,is_error FROM oceanbase.DBA_OB_MAJOR_COMPACTION"
    start = None
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        progress = query(conn, status)
        if progress:
            frozen, merged, error = progress[0]
            if error == "YES":
                raise AssertionError(f"major compaction failed at {frozen}")
            if start is None and merged == frozen:
                # A promoted standby can still be finishing the preceding round.
                # The SQL command can return successfully without starting a new round.
                start = frozen
                query(conn, "ALTER SYSTEM MAJOR FREEZE")
            elif start is not None and frozen > start and merged == frozen:
                return
        time.sleep(1)
    raise AssertionError(f"major compaction did not finish after {start=}, last status {progress!r}")


def check_many_columns(writer):
    columns = ",".join(f"c{i} VARBINARY(8)" for i in range(1, 21))
    values = ",".join(f"X'{i:02x}'" for i in range(1, 21))
    query(writer, f"CREATE TABLE many_columns(id INT PRIMARY KEY,{columns})")
    query(writer, f"INSERT INTO many_columns VALUES(1,{values})")
    read = "SELECT * FROM test.many_columns WHERE id=1"
    expected = (1,) + tuple(bytes([i]) for i in range(1, 21))
    expect(query(writer, read), (expected,))
    query(writer, "UPDATE many_columns SET c1=NULL,c2=X'' WHERE id=1")
    expected = (1, None, b"") + expected[3:]
    expect(query(writer, read), (expected,))
    tablet = query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                           "WHERE table_name='many_columns'")[0][0]
    query(writer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
    expect(query(writer, read), (expected,))
    return read, expected


def run(binary, directory):
    with closing(socket.socket()) as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    with instance(binary, directory, port) as (_, writer), \
            closing(connect(port)) as reader, closing(connect(port)) as middle:
        query(writer, "CREATE DATABASE IF NOT EXISTS test")
        query(writer, "USE test")
        query(writer, "CREATE TABLE wide_updates(id INT PRIMARY KEY, v INT, pad VARBINARY(4096))")
        for start in range(1, 1025, 64):
            values = ",".join(f"({key},0,REPEAT('x',4096))" for key in range(start, start + 64))
            query(writer, "INSERT INTO wide_updates VALUES " + values)
        query(writer, "UPDATE wide_updates SET pad=REPEAT('y',1024) WHERE id=1")
        query(writer, "SET SESSION binlog_row_image='MINIMAL'")
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        check(reader, 0, b"y", 1024)
        check_narrow_update(writer, "UPDATE wide_updates SET v=1", 1024)
        for value in range(2, 11):
            query(writer, f"UPDATE wide_updates SET v={value}")
            if value == 5:
                middle_scn = int(query(writer, "SELECT CURRENT_SCN()")[0][0])
                query(middle, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                query(middle, "START TRANSACTION READ ONLY")
                check(middle, 5, b"y", 1024)
        check_point_projection(writer, 10)
        check_point_projection(reader, 0)
        # Decode multiple scan pages while both complete and older rows are pinned.
        check_scan(writer, 10)
        check_scan(reader, 0)
        tablet = query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                               "WHERE table_name='wide_updates'")[0][0]
        query(writer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(writer, "SELECT COUNT(*) > 0 FROM oceanbase.__all_virtual_table_mgr "
                             f"WHERE tablet_id={tablet} AND table_type=12"), ((1,),))
        check_scan(writer, 10)
        check_scan(reader, 0)
        check_scan(middle, 5)
        check_narrow_update(writer, "UPDATE wide_updates SET v=11", 1024)
        check_point_projection(writer, 11)
        check_scan(writer, 11)
        query(writer, "BEGIN")
        query(writer, "UPDATE wide_updates SET v=NULL WHERE id=1")
        query(writer, "SAVEPOINT keep_null")
        query(writer, "UPDATE wide_updates SET pad='' WHERE id=1")
        check(writer, None, b"", 0)
        query(writer, "ROLLBACK TO SAVEPOINT keep_null")
        check(writer, None, b"y", 1024)
        check(reader, 0, b"y", 1024)
        query(writer, "COMMIT")
        query(writer, "BEGIN")
        query(writer, "UPDATE wide_updates SET v=66 WHERE id=2")
        query(writer, "UPDATE wide_updates SET pad=REPEAT('z',4096) WHERE id=2")
        query(writer, "COMMIT")
        combined = "SELECT v,pad FROM test.wide_updates WHERE id=2"
        expect(query(writer, combined), ((66, b"z" * 4096),))
        expect(query(reader, combined), ((0, b"x" * 4096),))
        query(writer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        expect(query(writer, combined), ((66, b"z" * 4096),))
        expect(query(reader, combined), ((0, b"x" * 4096),))
        query(reader, "COMMIT")
        check_point_projection(middle, 5)
        check_scan(middle, 5)
        query(middle, "COMMIT")
        check_pending_predecessor(writer, reader, "FULL", 1)
        check_pending_predecessor(writer, reader, "MINIMAL", 0)
        update_generated(writer, reader)
        query(writer, "CREATE TABLE lob_updates(id INT PRIMARY KEY, v INT, b LONGBLOB)")
        original = b"\x00a" * 512
        large = b"\x00b" * 33000
        query(writer, "INSERT INTO lob_updates VALUES(1,0,REPEAT(X'0061',512))")
        query(reader, "START TRANSACTION READ ONLY")
        read_lob = "SELECT v,b FROM test.lob_updates WHERE id=1"
        expect(query(reader, read_lob), ((0, original),))
        query(writer, "UPDATE lob_updates SET v=1 WHERE id=1")
        query(writer, "UPDATE lob_updates SET b=REPEAT(X'0062',33000) WHERE id=1")
        query(writer, "UPDATE lob_updates SET v=2 WHERE id=1")
        expect(query(writer, read_lob), ((2, large),))
        lob_tablet = query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                                   "WHERE table_name='lob_updates'")[0][0]
        query(writer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={lob_tablet}")
        query(writer, "UPDATE lob_updates SET v=3 WHERE id=1")
        expect(query(reader, read_lob), ((0, original),))
        query(reader, "COMMIT")
        query(writer, "BEGIN")
        query(writer, "UPDATE lob_updates SET b=NULL WHERE id=1")
        expect(query(writer, read_lob), ((3, None),))
        query(writer, "UPDATE lob_updates SET b=X'' WHERE id=1")
        expect(query(writer, read_lob), ((3, b""),))
        query(writer, "ROLLBACK")
        check_lob_redo(writer, reader)
        many_columns_read, many_columns_row = check_many_columns(writer)
        freeze_large_index(writer)
        # SIGKILL on leaving instance() forces recovery of the committed update
        # against the previously frozen tablet and the rolled-back assignment.
    with instance(binary, directory, port) as (_, writer), closing(connect(port)) as reader:
        expect(query(writer, many_columns_read), (many_columns_row,))
        check_large_index(writer)
        query(writer, "DROP TABLE test.large_index")
        historical = f"SELECT v,pad FROM test.wide_updates AS OF SNAPSHOT {middle_scn} WHERE id=1"
        expect(query(writer, historical), ((5, b"y" * 1024),))
        check_generated(writer, 3, 4)
        expect(query(writer, "SELECT b FROM test.lob_redo WHERE id=33"), ((b"z" * 600000,),))
        expect(query(writer, read_lob), ((3, large),))
        expect(query(writer, combined), ((66, b"z" * 4096),))
        check(writer, None, b"y", 1024)
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        check(reader, None, b"y", 1024)
        query(writer, "DELETE FROM test.wide_updates WHERE id=1")
        expect(query(writer, "SELECT v,pad FROM test.wide_updates WHERE id=1"), ())
        query(writer, "INSERT INTO test.wide_updates VALUES(1,99,'')")
        check(writer, 99, b"", 0)
        check(reader, None, b"y", 1024)
        major_compact(writer)
        check(writer, 99, b"", 0)
        check(reader, None, b"y", 1024)
        expect(query(writer, historical), ((5, b"y" * 1024),))
        query(reader, "COMMIT")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seekdb", type=Path)
    parser.add_argument("--run-dir", type=Path, default=Path.cwd())
    args = parser.parse_args()
    path = Path(tempfile.mkdtemp(prefix="wide-update-", dir=args.run_dir)).resolve()
    print(f"RUN wide row update in {path}", flush=True)
    run(args.seekdb.resolve(), path)
    shutil.rmtree(path)
    print("PASS wide row update", flush=True)
