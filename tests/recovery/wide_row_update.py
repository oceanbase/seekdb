"""Check column updates across snapshots, a tablet freeze, and crash recovery."""

import argparse
from contextlib import closing
from pathlib import Path
import shutil
import socket
import tempfile

from pending_tablet_root import connect, expect, instance, query


def check(conn, value, byte, length):
    actual = query(conn, "SELECT v, pad FROM test.wide_updates WHERE id=1")
    expect(actual, ((value, byte * length),))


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


def run(binary, directory):
    with closing(socket.socket()) as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    with instance(binary, directory, port) as (_, writer), closing(connect(port)) as reader:
        query(writer, "CREATE DATABASE IF NOT EXISTS test")
        query(writer, "USE test")
        query(writer, "CREATE TABLE wide_updates(id INT PRIMARY KEY, v INT, pad VARBINARY(4096))")
        for start in range(1, 1025, 64):
            values = ",".join(f"({key},0,REPEAT('x',4096))" for key in range(start, start + 64))
            query(writer, "INSERT INTO wide_updates VALUES " + values)
        query(writer, "UPDATE wide_updates SET pad=REPEAT('y',1024) WHERE id=1")
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        check(reader, 0, b"y", 1024)
        for value in range(1, 11):
            query(writer, f"UPDATE wide_updates SET v={value}")
        # Decode multiple scan pages while both complete and older rows are pinned.
        check_scan(writer, 10)
        check_scan(reader, 0)
        tablet = query(writer, "SELECT tablet_id FROM oceanbase.__all_table "
                               "WHERE table_name='wide_updates'")[0][0]
        query(writer, f"ALTER SYSTEM MINOR FREEZE TABLET_ID={tablet}")
        check_scan(writer, 10)
        check_scan(reader, 0)
        query(writer, "BEGIN")
        query(writer, "UPDATE wide_updates SET v=NULL WHERE id=1")
        query(writer, "SAVEPOINT keep_null")
        query(writer, "UPDATE wide_updates SET pad='' WHERE id=1")
        check(writer, None, b"", 0)
        query(writer, "ROLLBACK TO SAVEPOINT keep_null")
        check(writer, None, b"y", 1024)
        check(reader, 0, b"y", 1024)
        query(writer, "COMMIT")
        query(reader, "COMMIT")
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
        # SIGKILL on leaving instance() forces recovery of the committed update
        # against the previously frozen tablet and the rolled-back assignment.
    with instance(binary, directory, port) as (_, writer), closing(connect(port)) as reader:
        check_generated(writer, 3, 4)
        expect(query(writer, "SELECT b FROM test.lob_redo WHERE id=33"), ((b"z" * 600000,),))
        expect(query(writer, read_lob), ((3, large),))
        check(writer, None, b"y", 1024)
        query(reader, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        query(reader, "START TRANSACTION READ ONLY")
        check(reader, None, b"y", 1024)
        query(writer, "DELETE FROM test.wide_updates WHERE id=1")
        expect(query(writer, "SELECT v,pad FROM test.wide_updates WHERE id=1"), ())
        query(writer, "INSERT INTO test.wide_updates VALUES(1,99,'')")
        check(writer, 99, b"", 0)
        check(reader, None, b"y", 1024)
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
