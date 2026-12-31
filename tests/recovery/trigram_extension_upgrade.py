"""Upgrade a pg_trgm native-gin-1 catalog in place and keep its GIN index across restarts.

With --base, an older server binary writes the native-gin-1 catalog. Otherwise the
candidate writes it with CREATE EXTENSION ... VERSION 'native-gin-1'.
"""

import argparse
from contextlib import closing
from pathlib import Path
import secrets
import signal
import tempfile

from native_server import connect, expect_error, server

VERSION = "SELECT extversion FROM pg_extension WHERE extname='pg_trgm'"
AVAILABLE = "SELECT name,default_version,installed_version FROM pg_available_extensions WHERE name='pg_trgm'"
INDEX = "SELECT oid::text,relfilenode::text FROM pg_class WHERE relname='docs_body_trgm'"
MEMBERS = """SELECT n.nspname,p.proname,d.deptype FROM pg_depend d
    JOIN pg_extension e ON d.refclassid='pg_extension'::regclass AND d.refobjid=e.oid
    JOIN pg_proc p ON d.classid='pg_proc'::regclass AND d.objid=p.oid
    JOIN pg_namespace n ON n.oid=p.pronamespace WHERE e.extname='pg_trgm'"""
LIKE = "SELECT id FROM docs WHERE body LIKE '%Seek%' ORDER BY id"
ILIKE = "SELECT id FROM docs WHERE body ILIKE '%seekdb%' ORDER BY id"
SIMILARITY = "SELECT trig.similarity('ocean','ocean')"
CURRENT = 'version "native-gin-2" of extension "pg_trgm" is already installed'


def rows(client, sql):
    return client.execute(sql).fetchall()


def check_indexed(client, added=()):
    client.execute("SET enable_seqscan=off")
    for sql in (LIKE, ILIKE):
        plan = "\n".join(line for line, in rows(client, f"EXPLAIN (COSTS OFF) {sql}"))
        assert "Bitmap Index Scan on docs_body_trgm" in plan, plan
    assert rows(client, LIKE) == [(1,), *added]
    assert rows(client, ILIKE) == [(1,), (3,), (6,), *added]


def expect_missing_similarity(client):
    with client.cursor() as cursor:
        expect_error(cursor, SIMILARITY, "42883")


def install_old(binary, data, work, password, clause):
    with server(binary, data, password, work / "install.log", stop=signal.SIGTERM) as port, \
            closing(connect(port, password)) as client:
        client.execute("CREATE SCHEMA trig")
        client.execute(f"CREATE EXTENSION pg_trgm WITH SCHEMA trig{clause}")
        assert rows(client, VERSION) == [("native-gin-1",)]
        assert rows(client, MEMBERS) == []
        client.execute("CREATE TABLE docs(id int PRIMARY KEY, body text)")
        client.execute("INSERT INTO docs VALUES (1,'OceanBase SeekDB'),(2,'alpha_beta'),(3,'SEEKDB trigram'),"
                       "(4,NULL),(5,'unrelated'),(6,'测试搜索_seekdb')")
        client.execute("CREATE INDEX docs_body_trgm ON docs USING gin (body trig.gin_trgm_ops)")
        check_indexed(client)
        return rows(client, INDEX)


def upgrade(binary, data, work, password, identity):
    with server(binary, data, password, work / "upgrade.log") as port, \
            closing(connect(port, password)) as client:
        assert rows(client, VERSION) == [("native-gin-1",)]
        assert rows(client, AVAILABLE) == [("pg_trgm", "native-gin-2", "native-gin-1")]
        expect_missing_similarity(client)
        assert rows(client, "SELECT 16382::regproc::text") == [("16382",)]
        check_indexed(client)
        assert rows(client, INDEX) == identity

        with client.transaction(force_rollback=True):
            client.execute("ALTER EXTENSION pg_trgm UPDATE")
            assert rows(client, VERSION) == [("native-gin-2",)]
            assert rows(client, SIMILARITY) == [(1.0,)]
        assert rows(client, VERSION) == [("native-gin-1",)]
        expect_missing_similarity(client)

        client.execute("CREATE ROLE unpriv_u")
        client.execute("SET ROLE unpriv_u")
        with client.cursor() as cursor:
            expect_error(cursor, "ALTER EXTENSION pg_trgm UPDATE", "42501", "must be owner of extension pg_trgm")
        client.execute("RESET ROLE")
        client.execute("DROP ROLE unpriv_u")

        client.execute("SET search_path TO public")
        assert client.execute("ALTER EXTENSION pg_trgm UPDATE").statusmessage == "ALTER EXTENSION"
        client.execute("RESET search_path")
        assert rows(client, VERSION) == [("native-gin-2",)]
        assert rows(client, AVAILABLE) == [("pg_trgm", "native-gin-2", "native-gin-2")]
        assert rows(client, MEMBERS) == [("trig", "similarity", "e")]
        assert rows(client, "SELECT trig.similarity('ocean','ocean'),trig.similarity(NULL,'ocean')") == [(1.0, None)]

        notices = []
        client.add_notice_handler(lambda notice: notices.append((notice.sqlstate, notice.message_primary)))
        for sql in ("ALTER EXTENSION pg_trgm UPDATE", "ALTER EXTENSION pg_trgm UPDATE TO 'native-gin-2'"):
            assert client.execute(sql).statusmessage == "ALTER EXTENSION"
        assert notices == [("00000", CURRENT)] * 2, notices
        with client.cursor() as cursor:
            for target in ("native-gin-1", "9.9"):
                expect_error(cursor, f"ALTER EXTENSION pg_trgm UPDATE TO '{target}'", "22023",
                             f'extension "pg_trgm" has no update path from version "native-gin-2" '
                             f'to version "{target}"')
            expect_error(cursor, "ALTER EXTENSION no_such_ext UPDATE", "42704", 'extension "no_such_ext" does not exist')

        assert rows(client, INDEX) == identity
        check_indexed(client)
        client.execute("INSERT INTO docs VALUES (7,'Post-Upgrade SeekDB')")
        check_indexed(client, [(7,)])


def restart(binary, data, work, password, identity):
    with server(binary, data, password, work / "restart.log", stop=signal.SIGTERM) as port, \
            closing(connect(port, password)) as client:
        assert rows(client, VERSION) == [("native-gin-2",)]
        assert rows(client, SIMILARITY) == [(1.0,)]
        assert rows(client, INDEX) == identity
        check_indexed(client, [(7,)])
        with client.cursor() as cursor:
            expect_error(cursor, "DROP EXTENSION pg_trgm", "2BP01")
        client.execute("DROP EXTENSION pg_trgm CASCADE")
        expect_missing_similarity(client)
        assert rows(client, INDEX) == []
        assert rows(client, "SELECT count(*) FROM pg_opclass WHERE opcname='gin_trgm_ops'") == [(0,)]

    with server(binary, data, password, work / "dropped.log", stop=signal.SIGTERM) as port, \
            closing(connect(port, password)) as client:
        assert rows(client, VERSION) == []
        assert rows(client, ILIKE) == [(1,), (3,), (6,), (7,)]
        client.execute("DROP TABLE docs")
        client.execute("DROP SCHEMA trig")


def run_trigram_upgrade(candidate, work, base=None):
    password = secrets.token_hex(16)
    data = work / "trigram-upgrade"
    clause = "" if base else " VERSION 'native-gin-1'"
    identity = install_old(base or candidate, data, work, password, clause)
    upgrade(candidate, data, work, password, identity)
    restart(candidate, data, work, password, identity)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, help="older server that writes the native-gin-1 catalog")
    parser.add_argument("binary", type=Path)
    options = parser.parse_args()
    base = options.base and options.base.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="seekdb-trigram-") as directory:
        run_trigram_upgrade(options.binary.resolve(strict=True), Path(directory), base)
    print("pg_trgm native-gin-1 catalog upgraded in place to native-gin-2 and survived restarts")


if __name__ == "__main__":
    main()
