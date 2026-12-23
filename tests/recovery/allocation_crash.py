"""Kill a live allocator with uncommitted callers and compare acknowledged IDs.

Run with python tests/recovery/allocation_crash.py /path/to/seekdb.
"""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier, Event
from time import sleep
import sys

import psycopg

from native_server import connect, server


DATABASES = ("test", "second")
INSERT = """INSERT INTO events SELECT nextval('inc'), nextval('dec')
            FROM generate_series(1, 35) RETURNING _rowid, a, b"""


def create(port):
    with connect(port, "") as db:
        db.execute("CREATE DATABASE second")
    for name in DATABASES:
        with connect(port, "", name) as db:
            db.execute("CREATE SEQUENCE inc CACHE 1")
            db.execute("CREATE SEQUENCE dec INCREMENT -3 CACHE 32")
            db.execute("CREATE TABLE events(a bigint, b bigint)")


def writer(db, ready, stopping, acknowledged):
    # Leave every insert uncommitted. The independent reservation decisions
    # must survive even if the server dies in the middle of the next refill.
    db.execute("BEGIN")
    acknowledged.extend(db.execute(INSERT).fetchall())
    ready.wait(timeout=60)
    try:
        while True:
            acknowledged.extend(db.execute(INSERT).fetchall())
    except psycopg.OperationalError:
        if not stopping.is_set():
            raise
    finally:
        db.close()


def exercise(binary, root):
    directory, log = root / "data", root / "server.log"
    for epoch in range(3):
        ready = Barrier(5)
        stopping = Event()
        issued = {name: [[], []] for name in DATABASES}
        oids = {}
        with ThreadPoolExecutor(max_workers=4) as pool:
            with server(binary, directory, "", log) as port:
                if epoch == 0:
                    create(port)
                futures = []
                for name in DATABASES:
                    with connect(port, "", name) as db:
                        db.execute("BEGIN")
                        db.execute("CREATE TABLE transient(i integer)")
                        oids[name], = db.execute("SELECT oid FROM pg_class WHERE relname='transient'").fetchone()
                        db.execute("ROLLBACK")
                    for batch in issued[name]:
                        futures.append(pool.submit(writer, connect(port, "", name), ready, stopping, batch))
                ready.wait(timeout=60)
                # Vary the cut across refill, publication and covered calls.
                sleep((0.002, 0.025, 0.075)[epoch])
                stopping.set()
            for future in futures:
                future.result(timeout=15)
        with server(binary, directory, "", log) as port:
            for name in DATABASES:
                batches = issued[name]
                assert all(len(batch) >= 35 for batch in batches)
                rows = batches[0] + batches[1]
                with connect(port, "", name) as db:
                    assert db.execute("SELECT count(*) FROM events").fetchone() == (0,)
                    db.execute("CREATE TABLE transient(i integer)")
                    oid, = db.execute("SELECT oid FROM pg_class WHERE relname='transient'").fetchone()
                    assert oid > oids[name], (name, oid, oids[name])
                    db.execute("DROP TABLE transient")
                    db.execute("BEGIN")
                    new = db.execute(INSERT).fetchall()
                    db.execute("ROLLBACK")
                    assert len(new) == 35
                    for column, sign in enumerate((1, 1, -1)):
                        prior = [sign * row[column] for row in rows]
                        following = [sign * row[column] for row in new]
                        assert len(set(prior)) == len(prior), (name, column)
                        assert min(following) > max(prior), (name, column, max(prior), min(following))
                print(epoch, name, len(rows), "acknowledged allocations, no reused IDs after recovery", flush=True)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        exercise(Path(sys.argv[1]).resolve(), Path(tmp))
