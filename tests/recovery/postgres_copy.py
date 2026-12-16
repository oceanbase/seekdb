#!/usr/bin/env python3
"""COPY uses protocol messages that pgtest cannot send or consume."""
from contextlib import contextmanager
import os
from pathlib import Path
import signal
import sys
import tempfile

import psycopg

from native_server import connect, server


@contextmanager
def fails(state):
    try:
        yield
    except psycopg.Error as error:
        assert error.sqlstate == state, error
    else:
        raise AssertionError(f"missing SQLSTATE {state}")


def send(db, query, *chunks):
    with db.cursor() as cursor:
        with cursor.copy(query) as stream:
            for chunk in chunks:
                stream.write(chunk)
        return cursor.rowcount


def read(db, query):
    with db.cursor().copy(query) as stream:
        return b"".join(stream)


def exercise_csv(db):
    db.execute("CREATE TABLE records (id int PRIMARY KEY, note text)")
    data = b'id,note\n1,"a,b"\n2,""\n3,\n4,"a""b"\n5,"one\ntwo"\n'
    assert send(db, "COPY records FROM STDIN WITH (FORMAT csv, HEADER true)",
                data[:8], data[8:-5], data[-5:]) == 5
    assert db.execute("SELECT id FROM records WHERE note IS NULL").fetchall() == [(3,)]
    assert db.execute("SELECT note FROM records WHERE id = 4").fetchone() == ('a"b',)
    with fails("22P04"):
        send(db, "COPY records FROM STDIN CSV", b'6,ok\n7,"unterminated\n')
    assert read(db, "COPY records TO STDOUT CSV HEADER") == data
    assert read(db, "COPY records(id) TO STDOUT WITH (FORMAT csv, HEADER false)") == b"1\n2\n3\n4\n5\n"


def exercise(db, root):
    db.execute("CREATE TABLE events (gone int, id int PRIMARY KEY, note text, active bool DEFAULT true)")
    db.execute("ALTER TABLE events DROP COLUMN gone")
    assert send(db, "COPY events (note, id) FROM STDIN",
                b"left\\", b"tright\\nend\t1\r", b"\n\\N\t2\n") == 2
    assert read(db, "COPY public.events TO STDOUT") == b"1\tleft\\tright\\nend\tt\n2\t\\N\tt\n"
    with fails("42703"):
        read(db, "COPY events(gone) TO STDOUT")
    with fails("42701"):
        send(db, "COPY events(id, id) FROM STDIN")
    with fails("23505"):
        send(db, "COPY events(id) FROM STDIN", b"3\n1\n")
    with fails("22P04"):
        send(db, "COPY events(id) FROM STDIN", b"4\n5\t6\n")
    with fails("22P04"):
        send(db, "COPY events FROM STDIN", b"6\n")
    with fails("22P02"):
        send(db, "COPY events(id) FROM STDIN", b"garbage\n")
    with fails("22003"):
        send(db, "COPY events(id) FROM STDIN", b"2147483648\n")
    db.execute("CREATE TABLE widths (x varchar(2))")
    with fails("22001"):
        send(db, "COPY widths FROM STDIN", b"abc\n")
    try:
        with db.cursor().copy("COPY events(id) FROM STDIN") as stream:
            stream.write(b"7\n")
            raise RuntimeError("client cancelled")
    except RuntimeError:
        pass
    assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n"
    db.execute("BEGIN")
    db.execute("SAVEPOINT before_copy")
    send(db, "COPY events(id) FROM STDIN", b"8\n")
    assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n8\n"
    db.execute("ROLLBACK TO before_copy")
    with fails("23505"):
        send(db, "COPY events(id) FROM STDIN", b"10\n1\n")
    db.execute("ROLLBACK TO before_copy")
    db.execute("COMMIT")
    (root / "input").write_text("9\n")
    (root / "link").symlink_to(root / "input")
    for path in [root / "link", root / ".." / "fixtures" / "input", root.parent / "other"]:
        with fails("42501"):
            db.execute(f"COPY events(id) FROM '{path}'")
    db.execute(f"COPY events(id) FROM '{root / 'input'}'")
    assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n9\n"


def main(binary):
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        root = work / "fixtures"
        root.mkdir()
        os.environ["SEEKDB_COPY_ROOT"] = str(root)
        with server(binary, work, None, work / "log", signal.SIGTERM) as port, connect(port, None) as db:
            exercise(db, root)
            exercise_csv(db)
        del os.environ["SEEKDB_COPY_ROOT"]
        with server(binary, work, None, work / "restart", signal.SIGTERM) as port, connect(port, None) as db:
            with fails("42501"):
                db.execute(f"COPY events(id) FROM '{root / 'input'}'")
            assert read(db, "COPY events(id) TO STDOUT") == b"1\n2\n9\n"


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
