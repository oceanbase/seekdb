#!/usr/bin/env python3
"""Verify pg_terminate_backend(pid[, timeout]) using logical backend IDs."""
from pathlib import Path
import select
import signal
import socket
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

                # A deliberately backpressured COPY target cannot finish
                # Session::drop until its client drains/closes the socket.
                # Terminating it must not defeat the caller's own deadline
                # or cancellation while waiting for the target's exit.
                def blocked_copy(*, observe_exit=False):
                    target = conn_as()
                    try:
                        if observe_exit:
                            # Leave receive autotuning on for the bounded drain below.
                            target.execute("BEGIN")
                            target.execute("SELECT pg_advisory_lock(778)")
                            target.execute("UPDATE t SET v = -1 WHERE k = 1")
                            assert bystander.execute("SELECT pg_try_advisory_lock(778)").fetchone() == (False,)
                        else:
                            with socket.fromfd(target.pgconn.socket, socket.AF_INET, socket.SOCK_STREAM) as sock:
                                sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                        rows = 512 if observe_exit else 128
                        target.pgconn.send_query(
                            f"COPY (SELECT repeat('x', 65536) FROM generate_series(1,{rows})) TO STDOUT".encode()
                        )
                        assert target.pgconn.flush() == 0
                        end = time.monotonic() + 4
                        while target.pgconn.is_busy() and time.monotonic() < end:
                            target.pgconn.consume_input()
                            time.sleep(0.01)
                        assert not target.pgconn.is_busy(), "COPY did not start"
                        result = target.pgconn.get_result()
                        assert result is not None and result.status == psycopg.pq.ExecStatus.COPY_OUT, (
                            result.error_message if result is not None else "no response"
                        )
                        # Both payloads exceed the receive window while paused.
                        # Stop consuming after the actual COPY_OUT response.
                        time.sleep(0.1)
                    except BaseException:
                        target.close()
                        raise
                    return target

                def must_remain_blocked(pid):
                    assert bystander.execute(
                        "SELECT count(*) FROM pg_stat_activity WHERE pid = %s",
                        (pid,),
                    ).fetchone() == (1,), "fixture target exited before caller interruption"

                # Expiry is the caller's original statement budget, not the
                # explicit 3-second pg_terminate_backend wait budget.
                target = blocked_copy()
                try:
                    admin.execute("SET statement_timeout = '200ms'")
                    started = time.monotonic()
                    try:
                        result = admin.execute("SELECT pg_terminate_backend(%s, 3000)", (target.info.backend_pid,)).fetchone()
                        raise AssertionError(f"expected 57014 statement timeout, got {result} after {time.monotonic()-started:.3f}s")
                    except psycopg.Error as error:
                        assert error.sqlstate == "57014", error
                        assert "statement timeout" in str(error), error
                    elapsed = time.monotonic() - started
                    print(f"statement timeout while waiting: {elapsed:.3f}s", flush=True)
                    assert elapsed < 1.5, elapsed
                    must_remain_blocked(target.info.backend_pid)
                    admin.execute("RESET statement_timeout")
                    assert admin.execute("SELECT 7").fetchone() == (7,)
                finally:
                    target.close()

                # With no caller deadline, the explicit wait limit still
                # returns false and warns; the already-signalled target is
                # not reported as fully exited.
                target = blocked_copy(observe_exit=True)
                target_pid = target.info.backend_pid
                wait_notices = []
                def record_wait_notice(diag):
                    wait_notices.append((diag.sqlstate, diag.message_primary))
                admin.add_notice_handler(record_wait_notice)
                try:
                    started = time.monotonic()
                    assert admin.execute(
                        "SELECT pg_terminate_backend(%s, 200)", (target_pid,)
                    ).fetchone() == (False,)
                    elapsed = time.monotonic() - started
                    assert 0.15 <= elapsed < 1.5, elapsed
                    assert any(code == "01000" and "did not terminate" in message
                               for code, message in wait_notices), wait_notices
                    must_remain_blocked(target_pid)
                    print(f"explicit wait timeout: {elapsed:.3f}s", flush=True)

                    # No client close or second signal. Drain only until the
                    # server drops the session, releasing locks and rolling back.
                    assert bystander.execute("SELECT pg_try_advisory_lock(778)").fetchone() == (False,)
                    deadline = time.monotonic() + 15
                    pg = target.pgconn
                    draining = True
                    while time.monotonic() < deadline:
                        if bystander.execute(
                            "SELECT count(*) FROM pg_stat_activity WHERE pid = %s", (target_pid,)
                        ).fetchone() == (0,):
                            break
                        if not draining:
                            time.sleep(0.01)
                            continue
                        try:
                            if select.select([pg.socket], [], [], 0.05)[0]:
                                pg.consume_input()
                        except psycopg.OperationalError:
                            # EOF can precede registry removal. Still require the
                            # independent observer to confirm that the PID vanished.
                            draining = False
                    else:
                        raise AssertionError("backend did not exit after COPY reads resumed")
                    assert bystander.execute("SELECT pg_try_advisory_lock(778)").fetchone() == (True,)
                    assert bystander.execute("SELECT pg_advisory_unlock(778)").fetchone() == (True,)
                    assert bystander.execute("SELECT v FROM t WHERE k = 1 FOR UPDATE NOWAIT").fetchone() == (20,)
                    print("COPY drain: target gone, advisory and row locks released, write rolled back", flush=True)
                finally:
                    admin.remove_notice_handler(record_wait_notice)
                    target.close()

                # A transaction deadline is fatal, and must win over the
                # longer statement and pg_terminate_backend timeout.
                target = blocked_copy()
                caller = conn_as()
                try:
                    caller.execute("SET statement_timeout = '5s'")
                    caller.execute("SET transaction_timeout = '300ms'")
                    caller.execute("BEGIN")
                    caller.execute("SELECT pg_sleep(0.1)")
                    started = time.monotonic()
                    try:
                        caller.execute("SELECT pg_terminate_backend(%s, 3000)", (target.info.backend_pid,))
                        raise AssertionError("expected 25P04 transaction timeout")
                    except psycopg.Error as error:
                        assert error.sqlstate == "25P04", error
                    elapsed = time.monotonic() - started
                    print(f"transaction timeout while waiting: {elapsed:.3f}s", flush=True)
                    assert elapsed < 1.5, elapsed
                    must_remain_blocked(target.info.backend_pid)
                finally:
                    caller.close()
                    target.close()

                # Interrupt a caller using the wire-protocol CancelRequest.
                target = blocked_copy()
                caller = conn_as()
                timer = threading.Timer(0.2, caller.cancel)
                try:
                    started = time.monotonic()
                    timer.start()
                    try:
                        caller.execute("SELECT pg_terminate_backend(%s, 3000)", (target.info.backend_pid,))
                        raise AssertionError("expected 57014 cancellation")
                    except psycopg.Error as error:
                        assert error.sqlstate == "57014", error
                        assert "user request" in str(error), error
                    elapsed = time.monotonic() - started
                    print(f"caller cancel while waiting: {elapsed:.3f}s", flush=True)
                    assert elapsed < 1.5, elapsed
                    must_remain_blocked(target.info.backend_pid)
                    assert caller.execute("SELECT 8").fetchone() == (8,)
                finally:
                    timer.cancel()
                    timer.join(timeout=3)
                    caller.close()
                    target.close()

                # Finally a logical-backend termination of the waiting
                # caller must let that caller exit before the target does.
                target = blocked_copy()
                caller = conn_as()
                caller_pid = caller.info.backend_pid
                target_pid = target.info.backend_pid
                outcome = []

                def terminate_target() -> None:
                    try:
                        caller.execute("SELECT pg_terminate_backend(%s, 3000)", (target_pid,))
                        outcome.append("unexpected success")
                    except psycopg.Error as error:
                        outcome.append(error.sqlstate)

                waiting = threading.Thread(target=terminate_target)
                try:
                    waiting.start()
                    end = time.monotonic() + 2
                    while time.monotonic() < end:
                        row = bystander.execute(
                            "SELECT state FROM pg_stat_activity WHERE pid = %s", (caller_pid,)
                        ).fetchone()
                        if row == ("active",):
                            break
                        time.sleep(0.01)
                    else:
                        raise AssertionError("caller did not enter the active state")
                    time.sleep(0.1)
                    started = time.monotonic()
                    assert admin.execute(
                        "SELECT pg_terminate_backend(%s, 1000)", (caller_pid,)
                    ).fetchone() == (True,)
                    elapsed = time.monotonic() - started
                    print(f"caller terminate while waiting: {elapsed:.3f}s", flush=True)
                    waiting.join(timeout=1)
                    assert elapsed < 1.5 and outcome == ["57P01"], (elapsed, outcome)
                    must_remain_blocked(target_pid)
                finally:
                    target.close()
                    waiting.join(timeout=4)
                    caller.close()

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

                # A pinned SQL data snapshot must not authorize a signal
                # using a membership that another transaction has revoked.
                admin.execute("GRANT SELECT ON t TO sig")
                with conn_as("sig", "pw_s") as caller, conn_as("alice", "pw_a") as target:
                    caller.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
                    assert caller.execute("SELECT v FROM t WHERE k = 1").fetchone() == (20,)
                    # Pin the data view too: the new authorization check must
                    # not refresh the transaction's ordinary SQL reads.
                    admin.execute("UPDATE t SET v = 21 WHERE k = 1")
                    admin.execute("REVOKE pg_signal_backend FROM sig")
                    assert caller.execute("SELECT v FROM t WHERE k = 1").fetchone() == (20,)
                    try:
                        result = caller.execute(
                            "SELECT pg_terminate_backend(%s, 1000)", (target.info.backend_pid,)
                        ).fetchone()
                        raise AssertionError(f"revoked membership still permitted termination: {result}")
                    except psycopg.Error as error:
                        assert error.sqlstate == "42501", error
                    assert target.execute("SELECT 42").fetchone() == (42,)
                    assert admin.execute(
                        "SELECT count(*) FROM pg_stat_activity WHERE pid = %s",
                        (target.info.backend_pid,),
                    ).fetchone() == (1,)
                    caller.execute("ROLLBACK")
                    # A fresh committed re-grant must still allow the authorized signal.
                    admin.execute("GRANT pg_signal_backend TO sig")
                    assert caller.execute(
                        "SELECT pg_terminate_backend(%s, 1000)", (target.info.backend_pid,)
                    ).fetchone() == (True,)
                    print("committed revoke in repeatable read: 42501; target survived; regrant allowed", flush=True)

                # Own completed catalog commands are visible as well, even
                # when authorization runs in a different execution role.
                with conn_as() as caller, conn_as("alice", "pw_a") as target:
                    caller.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
                    assert caller.execute("SELECT v FROM t WHERE k = 1").fetchone() == (21,)
                    caller.execute("REVOKE pg_signal_backend FROM sig")
                    caller.execute("SET LOCAL ROLE sig")
                    try:
                        result = caller.execute(
                            "SELECT pg_terminate_backend(%s, 1000)", (target.info.backend_pid,)
                        ).fetchone()
                        raise AssertionError(f"own revoke still permitted termination: {result}")
                    except psycopg.Error as error:
                        assert error.sqlstate == "42501", error
                    assert target.execute("SELECT 43").fetchone() == (43,)
                    caller.execute("ROLLBACK")
                    assert target.execute("SELECT 44").fetchone() == (44,)
                    print("own transactional revoke: 42501; target survived rollback", flush=True)

                # Conversely, grants made after a pinned snapshot and the
                # caller's own completed GRANT must not be hidden by it.
                admin.execute("REVOKE pg_signal_backend FROM sig")
                with conn_as("sig", "pw_s") as caller, conn_as("alice", "pw_a") as target:
                    caller.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
                    assert caller.execute("SELECT v FROM t WHERE k = 1").fetchone() == (21,)
                    admin.execute("GRANT pg_signal_backend TO sig")
                    assert caller.execute(
                        "SELECT pg_terminate_backend(%s, 1000)", (target.info.backend_pid,)
                    ).fetchone() == (True,)
                    caller.execute("ROLLBACK")
                    print("committed grant after repeatable-read pin: allowed", flush=True)
                admin.execute("REVOKE pg_signal_backend FROM sig")
                with conn_as() as caller, conn_as("alice", "pw_a") as target:
                    caller.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
                    caller.execute("SELECT v FROM t WHERE k = 1")
                    caller.execute("GRANT pg_signal_backend TO sig")
                    caller.execute("SET LOCAL ROLE sig")
                    assert caller.execute(
                        "SELECT pg_terminate_backend(%s, 1000)", (target.info.backend_pid,)
                    ).fetchone() == (True,)
                    caller.execute("ROLLBACK")
                    print("own transactional grant: allowed", flush=True)
                admin.execute("GRANT pg_signal_backend TO sig")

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
