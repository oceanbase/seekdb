"""Recover clustered keys, secondary postings and hidden IDs from row-store WAL."""

from contextlib import ExitStack
from pathlib import Path
from tempfile import TemporaryDirectory
import shutil
import sys

from native_server import connect, server


def run(binary, root):
    source = root / "source"
    recovered = root / "recovered"
    log = root / "server.log"
    with server(binary, source, "", log) as port, connect(port, "") as db:
        db.execute("CREATE TABLE events(k text, n int, v numeric, PRIMARY KEY(n,k))")
        db.execute("CREATE UNIQUE INDEX amounts ON events(v)")
        db.execute("CREATE TABLE duplicates(k int)")
        db.execute("CREATE INDEX duplicate_keys ON duplicates(k)")

    # Keep the original metadata and data files. Only the WAL from the
    # second process can supply the committed keys and the new ID lease.
    store = source / "store" / "2"
    shutil.copytree(source, recovered, ignore=lambda path, _: ["wal"] if Path(path) == store else [])
    # Close the connection after SIGKILL so the active transaction has no
    # opportunity to commit or roll back before replay.
    with ExitStack() as cleanup, server(binary, source, "", log) as port:
        db = connect(port, "")
        cleanup.callback(db.close)
        db.execute("INSERT INTO events VALUES (repeat('a',300),-1,2.00),('b',3,0.1)")
        db.execute("UPDATE events SET n=1 WHERE v=2")
        db.execute("INSERT INTO duplicates VALUES (1),(1),(2)")
        ids = db.execute("SELECT ctid::text FROM duplicates WHERE k=1 ORDER BY 1").fetchall()
        assert len(ids) == 2 and ids[0] != ids[1]
        db.execute("BEGIN")
        db.execute("DELETE FROM events WHERE v=2.0")
        db.execute("INSERT INTO duplicates VALUES (9)")
        unused = db.execute("SELECT ctid::text FROM duplicates WHERE k=9").fetchone()
        assert unused is not None
    shutil.copytree(store / "wal", recovered / "store" / "2" / "wal")
    with server(binary, recovered, "", log) as port, connect(port, "") as db:
        db.execute("SET enable_seqscan=off")
        assert db.execute("SELECT n,length(k),v::text FROM events WHERE v=2.0").fetchall() == [
            (1, 300, "2.00")
        ]
        assert db.execute("SELECT count(*) FROM events WHERE n=-1").fetchone() == (0,)
        assert db.execute("SELECT ctid::text FROM duplicates WHERE k=1 ORDER BY 1").fetchall() == ids
        assert db.execute("SELECT count(*) FROM duplicates WHERE k=9").fetchone() == (0,)
        db.execute("INSERT INTO duplicates VALUES (3)")
        fresh = db.execute("SELECT ctid::text FROM duplicates WHERE k=3").fetchone()
        assert fresh is not None and fresh != unused and fresh not in ids
        assert db.execute("SELECT count(DISTINCT ctid::text) FROM duplicates").fetchone() == (4,)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        run(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
    print("Clustered keys, secondary lookups and hidden ID replay passed")
