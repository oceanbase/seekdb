"""Compare prepared rebinding and CancelRequest during DDL with a disposable PG 19 database."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
import sys
import tempfile

import psycopg
from native_server import connect, server, wait_for_blocker


def execute(db, statement):
    try:
        result = db.execute(statement)
        return result.fetchall() if result.description else result.statusmessage
    except psycopg.Error as exc:
        return exc.sqlstate


def compare_rebinding(a, b, outcomes):
    a.execute("CREATE TABLE ddl_binding(k INT PRIMARY KEY, v INT)")
    a.execute("INSERT INTO ddl_binding VALUES (1,7)")
    pg = b.pgconn
    for name, query in [(b"read_binding", b"SELECT v FROM ddl_binding WHERE k=1"),
                        (b"write_binding", b"UPDATE ddl_binding SET v=9 WHERE k=1")]:
        result = pg.prepare(name, query)
        assert result.status == psycopg.pq.ExecStatus.COMMAND_OK, result.error_message

    def run(name=b"read_binding"):
        response = pg.exec_prepared(name, [])
        if response.status == psycopg.pq.ExecStatus.FATAL_ERROR:
            return response.error_field(psycopg.pq.DiagnosticField.SQLSTATE)
        if response.status == psycopg.pq.ExecStatus.COMMAND_OK:
            return response.command_tuples
        return [response.get_value(i, 0) for i in range(response.ntuples)]

    outcomes["prepared original"] = run()
    a.execute("ALTER TABLE ddl_binding RENAME TO ddl_archived")
    outcomes["prepared missing"] = run()
    a.execute("CREATE TABLE ddl_binding(k INT PRIMARY KEY, v INT)")
    a.execute("INSERT INTO ddl_binding VALUES (1,8)")
    outcomes["prepared replacement"] = run()
    outcomes["prepared write"] = run(b"write_binding")
    outcomes["prepared new row"] = run()
    outcomes["prepared original row"] = execute(a, "SELECT v FROM ddl_archived")
    a.execute("TRUNCATE TABLE ddl_binding")
    outcomes["prepared truncate"] = run()
    a.execute("DROP TABLE ddl_binding")
    a.execute("CREATE TABLE ddl_binding(k INT PRIMARY KEY, v BIGINT)")
    outcomes["prepared changed type"] = run()
    a.execute("DROP TABLE ddl_binding, ddl_archived")


def compare_column_dependencies(db, outcomes):
    db.execute("CREATE TABLE drop_source(x int DEFAULT 9, y int)")
    db.execute("CREATE VIEW drop_first AS SELECT x FROM drop_source")
    db.execute("CREATE VIEW drop_second AS SELECT x FROM drop_first")
    command = "ALTER TABLE drop_source DROP COLUMN x"
    try:
        db.execute(command)
    except psycopg.errors.DependentObjectsStillExist as exc:
        d = exc.diag
        outcomes["restrict"] = (exc.sqlstate, d.message_primary, d.message_detail, d.message_hint)
        assert d.message_detail and d.message_hint
    else:
        raise AssertionError("DROP COLUMN ignored dependent views")
    notices = []

    def record(d):
        notices.append((d.sqlstate, d.message_primary, d.message_detail))

    db.add_notice_handler(record)
    try:
        db.execute(command + " CASCADE")
    finally:
        db.remove_notice_handler(record)
    assert len(notices) == 1 and notices[0][2]
    outcomes["cascade"] = notices
    assert execute(db, "SELECT * FROM drop_second") == "42P01"
    db.execute("DROP TABLE drop_source")

    db.execute("CREATE TABLE tickets(k int GENERATED ALWAYS AS IDENTITY, v int)")
    db.execute("CREATE TABLE client(n int DEFAULT nextval('tickets_k_seq'))")
    for sql in ("ALTER TABLE tickets DROP COLUMN k", "DROP TABLE tickets"):
        try:
            db.execute(sql)
        except psycopg.errors.DependentObjectsStillExist as exc:
            d = exc.diag
            outcomes[sql] = (exc.sqlstate, d.message_primary, d.message_detail, d.message_hint)
            assert d.message_detail and "tickets_k_seq" in d.message_detail
        else:
            raise AssertionError("DROP ignored a reference to an owned sequence")
    db.execute("DROP TABLE client")
    db.execute("DROP TABLE tickets")


def protocol_outcomes(open_connection, reference):
    # The SQL schedules live in pgtest/concurrency and ddl.statement_errors.
    outcomes = {}
    with (closing(open_connection()) as a, closing(open_connection()) as b,
          closing(open_connection()) as observer, ThreadPoolExecutor(1) as pool):
        if reference:
            assert a.info.server_version // 10000 == 19
        assert observer.execute("SELECT pg_backend_pid()").fetchone() == (observer.info.backend_pid,)
        compare_rebinding(a, b, outcomes)
        compare_column_dependencies(a, outcomes)
        a.execute("CREATE TABLE ddl_race(id INT PRIMARY KEY, v INT)")
        a.execute("INSERT INTO ddl_race VALUES(1,42)")
        a.execute("BEGIN")
        a.execute("SELECT * FROM ddl_race")
        a.execute("SAVEPOINT s")
        a.execute("ALTER TABLE ddl_race ADD COLUMN temp_col INT")
        a.execute("ROLLBACK TO s")
        pending = pool.submit(execute, b, "DROP TABLE ddl_race")
        wait_for_blocker(observer, a, b, pending)
        b.cancel()
        outcomes["cancel"] = pending.result(timeout=5)
        a.execute("ROLLBACK")
        outcomes["after cancel"] = execute(b, "SELECT * FROM ddl_race ORDER BY id")
        a.execute("DROP TABLE ddl_race")
    return outcomes


if __name__ == "__main__":
    binary, dsn = sys.argv[1:]
    expected = protocol_outcomes(lambda: psycopg.connect(dsn, autocommit=True, prepare_threshold=None), True)
    with tempfile.TemporaryDirectory() as tmp:
        with server(Path(binary).resolve(), Path(tmp) / "db", "", Path(tmp) / "log") as port:
            actual = protocol_outcomes(lambda: connect(port, ""), False)
    for key, value in expected.items():
        print(key, value, actual[key], flush=True)
    assert expected == actual
