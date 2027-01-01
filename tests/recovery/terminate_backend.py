#!/usr/bin/env python3
"""Verify pg_terminate_backend(pid[, timeout]) using logical backend IDs."""
from pathlib import Path
import signal
import sys
import tempfile
import threading
import time

import psycopg

sys.path.insert(0, str(Path(__file__).resolve().parent))
import native_server


def main(binary: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="terminate_backend_") as tmp:
        work = Path(tmp)
        with native_server.server(binary, work, "pw", work / "srv.log", signal.SIGTERM) as port:
            def conn_as(user="root", password="pw", dbname="term_db", autocommit=True):
                return psycopg.connect(
                    host="127.0.0.1", port=port, user=user, password=password,
                    dbname=dbname, autocommit=autocommit,
                )

            with native_server.connect(port, "pw") as admin:
                admin.execute("CREATE DATABASE term_db")
                admin.execute("CREATE ROLE alice LOGIN PASSWORD 'pw_a'")
                admin.execute("CREATE ROLE bob LOGIN PASSWORD 'pw_b'")
                admin.execute("CREATE ROLE sig LOGIN PASSWORD 'pw_s'")
                admin.execute("GRANT pg_signal_backend TO sig")

            with conn_as() as admin, conn_as() as bystander:
                admin.execute("CREATE TABLE t(k int PRIMARY KEY, v int)")
                admin.execute("INSERT INTO t VALUES (1, 10)")

                assert admin.execute("SELECT pg_terminate_backend(999999)").fetchone() == (False,)
                assert admin.execute("SELECT pg_terminate_backend(999999, 0)").fetchone() == (False,)
                assert admin.execute("SELECT pg_terminate_backend(999999, NULL)").fetchone() == (None,)
                try:
                    admin.execute("SELECT pg_terminate_backend(999999, -1)")
                    raise AssertionError("expected 22003")
                except psycopg.Error as error:
                    assert error.sqlstate == "22003", error

                # Freshly authenticated idle session with zero prior queries.
                fresh = conn_as()
                fresh_pid = fresh.info.backend_pid
                t0 = time.monotonic()
                assert admin.execute(
                    "SELECT pg_terminate_backend(%s, 5000)", (fresh_pid,)
                ).fetchone() == (True,)
                assert time.monotonic() - t0 < 2.0
                try:
                    fresh.execute("SELECT 1")
                    raise AssertionError("expected terminated fresh session")
                except psycopg.Error as error:
                    assert error.sqlstate == "57P01" or isinstance(error, psycopg.OperationalError), error
                fresh.close()

                # Idle-in-transaction holding uncommitted write, row lock, advisory lock, temp table.
                holder = conn_as(autocommit=False)
                holder_pid = holder.info.backend_pid
                holder.execute("SELECT pg_advisory_lock(777)")
                holder.execute("CREATE TEMP TABLE tmp_gone(x int)")
                holder.execute("UPDATE t SET v = 99 WHERE k = 1")
                waiter = conn_as()
                waiter_done = []

                def run_waiter() -> None:
                    try:
                        waiter_done.append(("ok", waiter.execute(
                            "UPDATE t SET v = 20 WHERE k = 1 RETURNING v"
                        ).fetchone()))
                    except Exception as exc:
                        waiter_done.append(("err", exc))

                wt = threading.Thread(target=run_waiter)
                wt.start()
                time.sleep(0.2)
                assert not waiter_done, "waiter should block on holder row lock"
                assert admin.execute(
                    "SELECT pg_terminate_backend(%s, 5000)", (holder_pid,)
                ).fetchone() == (True,)
                wt.join(timeout=5)
                assert waiter_done == [("ok", (20,))], waiter_done
                assert admin.execute("SELECT v FROM t WHERE k = 1").fetchone() == (20,)
                assert admin.execute("SELECT pg_try_advisory_lock(777)").fetchone() == (True,)
                admin.execute("SELECT pg_advisory_unlock(777)")
                assert bystander.execute("SELECT v FROM t WHERE k = 1").fetchone() == (20,)
                try:
                    holder.execute("SELECT 1")
                    raise AssertionError("expected terminated holder")
                except psycopg.Error as error:
                    assert error.sqlstate == "57P01" or isinstance(error, psycopg.OperationalError), error
                holder.close()
                waiter.close()
                assert admin.execute(
                    "SELECT count(*) FROM pg_stat_activity WHERE pid = %s", (holder_pid,)
                ).fetchone() == (0,)

                # Active query terminated promptly.
                sleeper = conn_as()
                sleeper_pid = sleeper.info.backend_pid
                sleep_res = []

                def run_sleep() -> None:
                    try:
                        sleeper.execute("SELECT pg_sleep(30)")
                        sleep_res.append(("ok", ""))
                    except psycopg.Error as error:
                        sleep_res.append((error.sqlstate, str(error)))

                st = threading.Thread(target=run_sleep)
                st.start()
                time.sleep(0.25)
                t0 = time.monotonic()
                assert admin.execute(
                    "SELECT pg_terminate_backend(%s, 5000)", (sleeper_pid,)
                ).fetchone() == (True,)
                st.join(timeout=5)
                assert time.monotonic() - t0 < 3.0
                assert sleep_res and (
                    sleep_res[0][0] == "57P01" or "administrator command" in sleep_res[0][1]
                ), sleep_res
                sleeper.close()
                assert bystander.execute("SELECT 42").fetchone() == (42,)

                # Role-based permission checks using real session role OIDs.
                a1 = conn_as("alice", "pw_a")
                a2 = conn_as("alice", "pw_a")
                b1 = conn_as("bob", "pw_b")
                s1 = conn_as("sig", "pw_s")
                for caller, target in [(b1, a1), (a1, admin), (s1, admin)]:
                    try:
                        caller.execute("SELECT pg_terminate_backend(%s)", (target.info.backend_pid,))
                        raise AssertionError("expected 42501")
                    except psycopg.Error as error:
                        assert error.sqlstate == "42501", error
                assert a2.execute(
                    "SELECT pg_terminate_backend(%s, 5000)", (a1.info.backend_pid,)
                ).fetchone() == (True,)
                assert s1.execute(
                    "SELECT pg_terminate_backend(%s, 5000)", (a2.info.backend_pid,)
                ).fetchone() == (True,)
                a1.close()
                a2.close()
                b1.close()
                s1.close()

                # User-raised 57P01 stays catchable; real self-termination bypasses WHEN OTHERS.
                pl = conn_as()
                notices = []
                pl.add_notice_handler(lambda d: notices.append(d.message_primary))
                pl.execute("DO $$ BEGIN RAISE SQLSTATE '57P01'; EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'caught_others'; END $$;")
                pl.execute("DO $$ BEGIN RAISE SQLSTATE '57P01'; EXCEPTION WHEN admin_shutdown THEN RAISE NOTICE 'caught_admin'; END $$;")
                assert "caught_others" in notices and "caught_admin" in notices, notices
                assert pl.execute("SELECT 99").fetchone() == (99,)
                notices.clear()
                try:
                    pl.execute(
                        "DO $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); "
                        "EXCEPTION WHEN OTHERS THEN RAISE NOTICE 'should_not_catch'; END $$;"
                    )
                    raise AssertionError("expected FATAL 57P01")
                except psycopg.Error as error:
                    assert error.sqlstate == "57P01", error
                assert "should_not_catch" not in notices, notices
                pl.close()

                # Plain self-termination returns FATAL 57P01 without self-deadlock.
                self_conn = conn_as()
                try:
                    self_conn.execute("SELECT pg_terminate_backend(pg_backend_pid(), 5000)")
                    raise AssertionError("expected FATAL 57P01")
                except psycopg.Error as error:
                    assert error.sqlstate == "57P01", error
                self_conn.close()

            # Verify database connection guard released before returning true.
            with native_server.connect(port, "pw") as root:
                bpids = [
                    r[0] for r in root.execute(
                        "SELECT pid FROM pg_stat_activity WHERE datname = 'term_db'"
                    ).fetchall()
                ]
                for pid in bpids:
                    assert root.execute(
                        "SELECT pg_terminate_backend(%s, 5000)", (pid,)
                    ).fetchone() == (True,)
                root.execute("DROP DATABASE term_db")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
