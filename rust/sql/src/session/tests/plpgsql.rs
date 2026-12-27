// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::{query, Config, Instance, Session};
use sql_error::SqlState;
use std::sync::Arc;
use values::ScalarValue;

fn with_session(run: impl FnOnce(&mut Session)) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    run(&mut session);
}

fn failure(session: &mut Session, source: &str) -> sql_error::Diagnostic {
    crate::into_diagnostic(query(session, source).unwrap_err()).unwrap()
}

#[test]
fn consecutive_calls_share_one_statement_deadline() {
    with_session(|session| {
        query(session, "CREATE FUNCTION pause_row(v integer) RETURNS integer LANGUAGE plpgsql AS $$
            BEGIN
                PERFORM pg_sleep(0.16);
                IF v = 2 THEN RAISE EXCEPTION 'completed both waits'; END IF;
                RETURN v;
            END $$").unwrap();
        let both = "SELECT sum(pause_row(i)) FROM generate_series(1,2) AS t(i)";
        // Each wait fits separately. If the second call starts another timer,
        // the exception will win over the statement timeout.
        assert_eq!(failure(session, both).state, SqlState::RAISE_EXCEPTION);
        query(session, "SET statement_timeout = '225ms'").unwrap();
        assert_eq!(failure(session, both).state, SqlState::QUERY_CANCELED);
        query(session, "RESET statement_timeout").unwrap();
        assert_eq!(failure(session, both).state, SqlState::RAISE_EXCEPTION);
    });
}

#[test]
fn language_selection_is_local_to_each_instance() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let a = Instance::open(first.path()).unwrap();
    let b = Instance::open(second.path()).unwrap();
    let config = Arc::new(Config::open(&first.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut named_only = Session::new(a.main, config.clone(), || false, 1);
    let mut sql_only = Session::new(b.main, config, || false, 2);

    let create = "CREATE FUNCTION answer() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 42; END $$";
    query(&mut sql_only, "DROP EXTENSION plpgsql").unwrap();
    query(&mut named_only, create).unwrap();
    assert_eq!(failure(&mut sql_only, create).state, SqlState::UNDEFINED_OBJECT);
    assert_eq!(failure(&mut sql_only, "DO $$ BEGIN NULL; END $$").state,
        SqlState::UNDEFINED_OBJECT);
    let inline = "DO LANGUAGE plpgsql $$ BEGIN RAISE NOTICE 'named'; END $$";
    assert_eq!(failure(&mut sql_only, inline).state, SqlState::UNDEFINED_OBJECT);
    query(&mut named_only, inline).unwrap();
    assert_eq!(named_only.drain_notices().next().unwrap().message, "named");
    assert_eq!(query(&mut named_only, "SELECT answer()").unwrap()[0][0].as_i64().unwrap(), Some(42));
    assert_eq!(query(&mut sql_only, "SELECT 6 * 7").unwrap()[0][0].as_i64().unwrap(), Some(42));
}

#[test]
fn notices_capture_the_current_pl_stack_without_leaking_previous_frames() {
    with_session(|session| {
        query(session, "CREATE FUNCTION note() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'inside'; RETURN 1; END $$").unwrap();
        query(session, "DO $$ DECLARE n int; BEGIN n := note(); END $$").unwrap();
        let notices: Vec<_> = session.drain_notices().collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].context.as_deref(),
            Some("PL/pgSQL function note() line 1 at RAISE\nPL/pgSQL function inline_code_block line 1 at assignment")
        );
        query(session, "SET plpgsql.extra_warnings = 'too_many_rows'").unwrap();
        query(
            session,
            "DO $$ DECLARE n int; BEGIN SELECT g INTO n FROM generate_series(1,2) s(g); END $$",
        )
        .unwrap();
        let warnings: Vec<_> = session.drain_notices().collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].state, SqlState::TOO_MANY_ROWS);
        assert_eq!(
            warnings[0].context.as_deref(),
            Some("PL/pgSQL function inline_code_block line 1 at SQL statement")
        );
    });
}

#[test]
fn validation_does_not_execute_expressions_or_replace_a_valid_definition() {
    with_session(|session| {
        query(
            session,
            "CREATE FUNCTION quotient() RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  RETURN 12 / 0;
END $$",
        )
        .unwrap();
        for (format, message) in [
            (
                "'no argument', 1",
                "too many parameters specified for RAISE",
            ),
            ("'missing %'", "too few parameters specified for RAISE"),
        ] {
            let report = failure(
                session,
                &format!(
                    "CREATE OR REPLACE FUNCTION quotient() RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  IF false THEN RAISE NOTICE {format}; END IF;
  RETURN 0;
END $$"
                ),
            );
            assert_eq!(report.state, SqlState::SYNTAX_ERROR);
            assert_eq!(report.message, message);
            assert_eq!(
                report.context.as_deref(),
                Some("compilation of PL/pgSQL function \"quotient\" near line 3")
            );
            let report = failure(session, "SELECT quotient()");
            assert_eq!(report.state, SqlState::DIVISION_BY_ZERO);
            assert_eq!(
                report.context.as_deref(),
                Some(
                    "PL/pgSQL expression \"12 / 0\"\nPL/pgSQL function quotient() line 3 at RETURN"
                )
            );
        }
        let report = failure(
            session,
            "DO $$\nDECLARE x int := x + 1;\nBEGIN NULL; END $$",
        );
        assert_eq!(report.state, SqlState::UNDEFINED_COLUMN);
        assert_eq!(report.internal_query.as_deref(), Some(&sql_error::InternalQuery { sql: "x + 1".into(), position: 1 }));
        assert_eq!(report.context.as_deref(), Some("PL/pgSQL function inline_code_block line 2 during statement block local variable initialization"));
        let report = failure(session, "DO $$ BEGIN RAISE NOTICE '%', $2; END $$");
        assert_eq!(report.state, SqlState::UNDEFINED_PARAMETER);
        assert_eq!(report.internal_query.as_deref(), Some(&sql_error::InternalQuery { sql: "$2".into(), position: 1 }));
    });
}

#[test]
fn loop_expressions_read_current_slots_and_preserve_exception_semantics() {
    with_session(|session| {
        query(session, "CREATE FUNCTION fold_values(seed int) RETURNS int LANGUAGE plpgsql AS $$
          DECLARE s int := seed;
          BEGIN
            FOR i IN 1..4 LOOP
              IF i % 2 = 0 THEN s := s + i; ELSE s := s + s - i; END IF;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        for (input, expected) in [("1", Some(7)), ("NULL", None), ("4", Some(19))] {
            let rows = query(session, &format!("SELECT fold_values({input})")).unwrap();
            assert_eq!(rows[0][0].as_i64().unwrap(), expected);
        }
        query(session, "CREATE TABLE totals (v int)").unwrap();
        query(session, "INSERT INTO totals VALUES (0)").unwrap();
        query(session, "DO $$ DECLARE s int := 0; BEGIN
            FOR i IN 1..3 LOOP
              UPDATE totals SET v = v + 1;
              s := s + (SELECT v FROM totals);
            END LOOP;
            UPDATE totals SET v = s;
            BEGIN
              UPDATE totals SET v = -1;
              FOR i IN 1..4 LOOP s := 100 / (3-i); END LOOP;
            EXCEPTION WHEN division_by_zero THEN
              UPDATE totals SET v = v + s;
            END;
          END $$").unwrap();
        assert_eq!(query(session, "SELECT v FROM totals").unwrap()[0][0].as_i64().unwrap(), Some(106));
    });
}

#[test]
fn loop_diagnostics_point_at_the_failing_statement() {
    with_session(|session| {
        for (sql, token) in [
            ("DO $$ BEGIN EXIT; END $$", "EXIT"),
            ("DO $$ <<b>> BEGIN CONTINUE b; END $$", "b;"),
            ("DO $$ BEGIN LOOP EXIT absent; END LOOP; END $$", "absent"),
            ("DO $$ BEGIN <<a>> LOOP EXIT; END LOOP b; END $$", "b;"),
            (
                "DO $$ DECLARE r record; BEGIN FOR r IN SELECT x alias unexpected LOOP NULL; END LOOP; END $$",
                "unexpected",
            ),
        ] {
            let report = failure(session, sql);
            assert_eq!(report.state, SqlState::SYNTAX_ERROR);
            assert_eq!(report.position, Some(sql.find(token).unwrap() + 1));
        }
        let report = failure(
            session,
            "DO $$ DECLARE x int; BEGIN
                FOR x IN EXECUTE 'SELECT ''unused $2'', $2, $8' USING 1 LOOP NULL; END LOOP;
             END $$",
        );
        assert_eq!(report.state, SqlState::UNDEFINED_PARAMETER);
        assert_eq!(report.message, "there is no parameter $2");
        assert_eq!(
            report.internal_query.as_deref(),
            Some(&sql_error::InternalQuery { sql: "SELECT 'unused $2', $2, $8".into(), position: 21 })
        );
        assert_eq!(
            report.context.as_deref(),
            Some("PL/pgSQL function inline_code_block line 2 at FOR over EXECUTE statement")
        );
        let report = failure(
            session,
            "DO $$ DECLARE x int; BEGIN
                FOR x IN SELECT 1 LOOP
                    RAISE EXCEPTION 'body error';
                END LOOP;
             END $$",
        );
        assert_eq!(report.state, SqlState::RAISE_EXCEPTION);
        assert_eq!(
            report.context.as_deref(),
            Some("PL/pgSQL function inline_code_block line 3 at RAISE")
        );
    });
}

#[test]
fn recursion_limit_unwinds_frames_and_rolls_back_the_statement() {
    with_session(|session| {
        query(session, "CREATE TABLE visited(n int)").unwrap();
        query(
            session,
            "CREATE FUNCTION visit(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO visited VALUES (n);
  IF n = 0 THEN RETURN 1; END IF;
  RETURN visit(n - 1) + 1;
END $$",
        )
        .unwrap();
        let report = failure(session, "SELECT visit(20)");
        assert_eq!(report.state, SqlState::STATEMENT_TOO_COMPLEX);
        assert_eq!(report.message, "stack depth limit exceeded");
        assert!(query(session, "SELECT * FROM visited").unwrap().is_empty());
        assert_eq!(
            query(session, "SELECT visit(3)").unwrap(),
            [vec![ScalarValue::bigint(4)]]
        );
        assert_eq!(
            query(session, "SELECT count(*) FROM visited").unwrap(),
            [vec![ScalarValue::bigint(4)]]
        );
        let nested = format!(
            "DO $$ {} NULL; {} $$",
            "BEGIN ".repeat(70),
            "END; ".repeat(70)
        );
        assert_eq!(
            failure(session, &nested).state,
            SqlState::STATEMENT_TOO_COMPLEX
        );
        assert_eq!(
            query(session, "SELECT 1").unwrap(),
            [vec![ScalarValue::bigint(1)]]
        );
    });
}

#[test]
fn stored_constraints_keep_a_session_free_projection() {
    with_session(|session| {
        query(
            session,
            "CREATE FUNCTION positive(n int) RETURNS bool STABLE LANGUAGE plpgsql AS $$
BEGIN RETURN n > 0; END $$",
        )
        .unwrap();
        query(session, "CREATE TABLE checked(n int CHECK(positive(n)))").unwrap();
        query(session, "INSERT INTO checked VALUES (5)").unwrap();
        assert_eq!(
            failure(session, "INSERT INTO checked VALUES (-2)").state,
            SqlState::CHECK_VIOLATION
        );
        let replacement =
            "CREATE OR REPLACE FUNCTION positive(n int) RETURNS bool LANGUAGE plpgsql AS $$
BEGIN IF n > 0 THEN RETURN true; END IF; RETURN false; END $$";
        assert_eq!(
            failure(session, replacement).state,
            SqlState::FEATURE_NOT_SUPPORTED
        );
        query(session, "INSERT INTO checked VALUES (9)").unwrap();
        assert_eq!(
            failure(session, "INSERT INTO checked VALUES (-7)").state,
            SqlState::CHECK_VIOLATION
        );
        query(session, "DROP TABLE checked").unwrap();
        query(session, replacement).unwrap();
        assert_eq!(
            query(session, "SELECT positive(3)").unwrap(),
            [vec![ScalarValue::bigint(1)]]
        );
        assert_eq!(
            failure(session, "CREATE TABLE other(n int CHECK(positive(n)))").state,
            SqlState::FEATURE_NOT_SUPPORTED
        );
    });
}

#[test]
fn late_resolution_and_casting_use_the_calling_snapshot() {
    with_session(|session| {
        query(session, "CREATE FUNCTION outer_f() RETURNS int LANGUAGE plpgsql AS $$BEGIN RETURN inner_f(); END$$").unwrap();
        assert_eq!(
            failure(session, "SELECT outer_f()").state,
            SqlState::UNDEFINED_FUNCTION
        );
        query(
            session,
            "CREATE FUNCTION inner_f() RETURNS int LANGUAGE plpgsql AS $$BEGIN RETURN 17; END$$",
        )
        .unwrap();
        assert_eq!(
            query(session, "SELECT outer_f()").unwrap(),
            [vec![ScalarValue::bigint(17)]]
        );
        query(session, "CREATE OR REPLACE FUNCTION inner_f() RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$BEGIN RETURN 'wrong'; END$$").unwrap();
        let report = failure(session, "SELECT inner_f()");
        assert_eq!(report.state, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(
            report.context.as_deref(),
            Some(
                "PL/pgSQL function inner_f() while casting return value to function's return type"
            )
        );
    });
}

#[test]
fn repeated_scalar_calls_distinguish_expression_and_result_cast_failures() {
    with_session(|session| {
        query(
            session,
            "CREATE FUNCTION quotient(x int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  RETURN 100 / (x - 3);
END$$",
        )
        .unwrap();
        query(
            session,
            "CREATE FUNCTION narrow(x int) RETURNS smallint LANGUAGE plpgsql AS $$
BEGIN
  RETURN x + 32764;
END$$",
        )
        .unwrap();

        // Both calls succeed on the first two rows. Keep the error site
        // precise if a later row reuses an expression with new arguments.
        let report = failure(session, "SELECT quotient(i) FROM generate_series(1, 4) g(i)");
        assert_eq!(report.state, SqlState::DIVISION_BY_ZERO);
        assert_eq!(
            report.context.as_deref(),
            Some("PL/pgSQL function quotient(integer) line 3 at RETURN")
        );
        let report = failure(session, "SELECT narrow(i) FROM generate_series(1, 4) g(i)");
        assert_eq!(report.state, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
        assert_eq!(
            report.context.as_deref(),
            Some("PL/pgSQL function narrow(integer) while casting return value to function's return type")
        );
        assert_eq!(
            query(session, "SELECT quotient(5), narrow(3)").unwrap(),
            [vec![ScalarValue::integer(50), ScalarValue::smallint(32767)]]
        );
    });
}

#[test]
fn recursive_return_query_unwinds_frames_and_pending_writes() {
    with_session(|session| {
        query(session, "CREATE TABLE trace_srf (n int)").unwrap();
        query(
            session,
            "CREATE FUNCTION visit_srf(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO trace_srf VALUES (n);
  RETURN NEXT n;
  IF n > 1 THEN RETURN QUERY SELECT * FROM visit_srf(n-1); END IF;
END $$",
        )
        .unwrap();
        let report = failure(session, "SELECT * FROM visit_srf(22)");
        assert_eq!(report.state, SqlState::STATEMENT_TOO_COMPLEX);
        assert!(query(session, "SELECT * FROM trace_srf")
            .unwrap()
            .is_empty());
        assert_eq!(
            query(session, "SELECT * FROM visit_srf(3)").unwrap(),
            [3, 2, 1].map(|v| vec![ScalarValue::bigint(v)])
        );
        assert_eq!(
            query(session, "SELECT count(*) FROM trace_srf").unwrap(),
            [vec![ScalarValue::bigint(3)]]
        );
    });
}

#[test]
fn plpgsql_sets_account_for_retained_values_before_sending_rows() {
    with_session(|session| {
        query(
            session,
            "CREATE FUNCTION wide_srf(t text) RETURNS SETOF text LANGUAGE plpgsql AS $$
BEGIN
  RETURN QUERY SELECT t FROM generate_series(1,4096);
END $$",
        )
        .unwrap();
        let sql = format!("SELECT count(*) FROM wide_srf('{}')", "v".repeat(32768));
        let report = failure(session, &sql);
        assert_eq!(report.state, SqlState::OUT_OF_MEMORY);
        assert_eq!(
            query(session, "SELECT count(*) FROM wide_srf('v')").unwrap(),
            [vec![ScalarValue::bigint(4096)]]
        );
    });
}

#[test]
fn repeated_nested_calls_release_memory_after_a_late_error_and_success() {
    const LIMIT: usize = 8 * 1024;
    with_session(|session| {
        query(
            session,
            "CREATE FUNCTION divide_by(d int) RETURNS int LANGUAGE plpgsql AS $$
             BEGIN RETURN 12 / d; END $$",
        )
        .unwrap();
        query(
            session,
            "CREATE FUNCTION add_parts(n int) RETURNS int LANGUAGE plpgsql AS $$
             DECLARE s int := 0;
             BEGIN
               FOR i IN 1..3 LOOP s := s + divide_by(n - i); END LOOP;
               SELECT sum(x) + s INTO s FROM generate_series(1,40) t(x);
               RETURN s;
             END $$",
        )
        .unwrap();
        session.memory = executor::MemoryBudget::new(LIMIT, None);
        // The same expression succeeds twice before its argument reaches zero.
        assert_eq!(
            failure(session, "SELECT add_parts(3)").state,
            SqlState::DIVISION_BY_ZERO
        );
        session.memory.reserve().grow(LIMIT).unwrap();
        // Optional reuse must leave room for the subsequent aggregate. Try
        // several tight budgets so this does not depend on one object layout.
        for available in (3 * 1024..=4 * 1024).step_by(128) {
            session.memory = executor::MemoryBudget::new(available, None);
            assert_eq!(
                query(session, "SELECT add_parts(4)").unwrap(),
                [vec![ScalarValue::bigint(842)]]
            );
            session.memory.reserve().grow(available).unwrap();
        }
    });
}

#[test]
fn nested_scalar_plans_leave_working_memory_for_the_caller() {
    with_session(|session| {
        let steps = (1..=40)
            .map(|i| format!("x := x + {i};\n"))
            .collect::<String>();
        query(
            session,
            &format!(
                "CREATE FUNCTION advance(n int) RETURNS int LANGUAGE plpgsql AS $$
                 DECLARE x int := n;
                 BEGIN {steps} RETURN x; END $$"
            ),
        )
        .unwrap();
        query(
            session,
            "CREATE FUNCTION finish_sum(n int) RETURNS int LANGUAGE plpgsql AS $$
             DECLARE s int;
             BEGIN
               s := advance(n);
               SELECT sum(x) + s INTO s FROM generate_series(1,40) t(x);
               RETURN s;
             END $$",
        )
        .unwrap();
        // The caller must be able to aggregate after both a small and a
        // nearly complete set of scalar plans was eligible for retention.
        for kib in [4, 22] {
            for bytes in (kib * 1024..=(kib + 1) * 1024).step_by(128) {
                session.memory = executor::MemoryBudget::new(bytes, None);
                assert_eq!(
                    query(session, "SELECT finish_sum(3)").unwrap(),
                    [vec![ScalarValue::bigint(1643)]]
                );
                session.memory.reserve().grow(bytes).unwrap();
            }
        }
    });
}

#[test]
fn nested_expressions_release_statement_memory_on_success_and_error() {
    const LIMIT: usize = 8 * 1024;
    with_session(|session| {
        query(
            session,
            "CREATE FUNCTION quotient(v int, d int) RETURNS int LANGUAGE plpgsql AS $$
             BEGIN RETURN v / d; END $$",
        )
        .unwrap();
        // More distinct call sites than can be retained. The second pass
        // must still read the current arguments even after eviction.
        let steps = (0..40)
            .map(|offset| format!("s := s + quotient(i + {offset}, 1);\n"))
            .collect::<String>();
        query(
            session,
            &format!(
                "CREATE FUNCTION accumulate(d int) RETURNS int LANGUAGE plpgsql AS $$
                 DECLARE s int := 0;
                 BEGIN
                   FOR i IN 1..2 LOOP {steps} END LOOP;
                   RETURN quotient(s, d);
                 END $$"
            ),
        )
        .unwrap();
        session.memory = executor::MemoryBudget::new(LIMIT, None);
        assert_eq!(
            failure(session, "SELECT accumulate(0)").state,
            SqlState::DIVISION_BY_ZERO
        );
        session.memory.reserve().grow(LIMIT).unwrap();
        for divisor in [1, 2] {
            assert_eq!(
                query(session, &format!("SELECT accumulate({divisor})")).unwrap(),
                [vec![ScalarValue::bigint(1680 / divisor)]]
            );
            session.memory.reserve().grow(LIMIT).unwrap();
        }
    });
}

#[test]
fn after_rows_and_transition_tables_share_the_statement_budget() {
    const LIMIT: usize = 12 * 1024;
    with_session(|session| {
        session.memory = executor::MemoryBudget::new(LIMIT, None);
        for sql in [
            "CREATE TABLE sales(id int PRIMARY KEY, body text)",
            "CREATE TABLE audit(id int)",
            "CREATE TABLE copies(body text)",
            "CREATE FUNCTION log_row() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               INSERT INTO audit VALUES(NEW.id);
               IF NEW.id = 4 THEN RAISE EXCEPTION 'rejected'; END IF;
               IF NEW.id = 5 THEN INSERT INTO copies VALUES (NEW.body); END IF;
               RETURN NULL;
             END $$",
            "CREATE FUNCTION log_set() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO audit SELECT -id FROM inserted; RETURN NULL; END $$",
            "CREATE FUNCTION produce_body(t text) RETURNS SETOF text LANGUAGE plpgsql AS $$
             BEGIN RETURN NEXT t; END $$",
            "CREATE FUNCTION copy_row() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RETURN NULL; END $$",
            "CREATE TRIGGER row_log AFTER INSERT ON sales FOR EACH ROW EXECUTE FUNCTION log_row()",
            "CREATE TRIGGER set_log AFTER INSERT ON sales REFERENCING NEW TABLE AS inserted EXECUTE FUNCTION log_set()",
            "CREATE TRIGGER copied AFTER INSERT ON copies FOR EACH ROW EXECUTE FUNCTION copy_row()",
        ] {
            query(session, sql).unwrap();
        }
        let wide = "x".repeat(8192);
        let insert = |id| format!("INSERT INTO sales VALUES ({id},'{wide}')");
        query(session, &insert(1)).unwrap();
        session.memory.reserve().grow(LIMIT).unwrap();
        for (sql, state) in [
            (
                format!("{},(3,'{wide}')", insert(2)),
                SqlState::OUT_OF_MEMORY,
            ),
            (insert(4), SqlState::RAISE_EXCEPTION),
            (insert(5), SqlState::OUT_OF_MEMORY),
            (
                format!("INSERT INTO copies SELECT * FROM produce_body('{wide}')"),
                SqlState::OUT_OF_MEMORY,
            ),
            (
                format!("INSERT INTO copies VALUES ('{wide}'),('{wide}')"),
                SqlState::OUT_OF_MEMORY,
            ),
        ] {
            assert_eq!(failure(session, &sql).state, state);
            session.memory.reserve().grow(LIMIT).unwrap();
        }
        query(session, "BEGIN").unwrap();
        query(session, &insert(6)).unwrap();
        query(session, "ROLLBACK").unwrap();
        session.memory.reserve().grow(LIMIT).unwrap();
        query(session, &insert(7)).unwrap();
        assert_eq!(
            query(session, "SELECT id FROM audit ORDER BY id").unwrap(),
            [-7, -1, 1, 7].map(|id| vec![ScalarValue::bigint(id)])
        );
        assert_eq!(
            query(session, "SELECT id FROM sales ORDER BY id").unwrap(),
            [1, 7].map(|id| vec![ScalarValue::bigint(id)])
        );
        assert!(query(session, "SELECT * FROM copies").unwrap().is_empty());
        query(session, "DROP TRIGGER row_log ON sales").unwrap();
        assert_eq!(
            failure(session, &format!("{},(3,'{wide}')", insert(2))).state,
            SqlState::OUT_OF_MEMORY
        );
        session.memory.reserve().grow(LIMIT).unwrap();
        query(session, &insert(8)).unwrap();
    });
}

#[test]
fn cancelling_after_capture_releases_the_queue_and_rolls_back() {
    use executor::StatementWriter;
    use std::sync::atomic::{AtomicBool, Ordering};

    const LIMIT: usize = 12 * 1024;
    with_session(|session| {
        session.memory = executor::MemoryBudget::new(LIMIT, None);
        query(
            session,
            "CREATE TABLE cancel_target(id bigint PRIMARY KEY, body text)",
        )
        .unwrap();
        query(session, "CREATE FUNCTION on_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$").unwrap();
        query(session, "CREATE TRIGGER r AFTER INSERT ON cancel_target FOR EACH ROW EXECUTE FUNCTION on_write()").unwrap();
        query(session, "CREATE TRIGGER s AFTER INSERT ON cancel_target REFERENCING NEW TABLE AS added EXECUTE FUNCTION on_write()").unwrap();
        let signal = Arc::new(AtomicBool::new(false));
        let cancelled = signal.clone();
        session.disconnected = Arc::new(move || cancelled.load(Ordering::Acquire));
        let error = session
            .with_statement(true, |_, access, writer, _, _| {
                let target = access.write_target(
                    crate::TableReference {
                        name: b"cancel_target",
                        schema: None,
                    },
                    &crate::WriteKind::Insert,
                    None,
                )?;
                let table = access.resolve(target.handle.stored()?)?;
                writer
                    .transitions
                    .bind(&table, &table, catalog::TriggerEvent::Insert)?;
                let row = [
                    ScalarValue::bigint(1),
                    crate::system_view::text("x".repeat(8192)),
                ];
                assert!(writer.direct().insert(&table, &row, false)?);
                assert!(access.memory.reserve().grow(LIMIT - 8192).is_err());
                signal.store(true, Ordering::Release);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&executor::ReadInterruption::Cancelled)
        );
        signal.store(false, Ordering::Release);
        session.memory.reserve().grow(LIMIT).unwrap();
        assert!(query(session, "SELECT * FROM cancel_target")
            .unwrap()
            .is_empty());
        query(session, "INSERT INTO cancel_target VALUES (1,'ok')").unwrap();
    });
}

#[test]
fn describe_fetch_reports_columns_without_advancing_sql_or_pl_cursors() {
    with_session(|session| {
        query(session, "CREATE TABLE cursor_input (n int)").unwrap();
        query(session, "INSERT INTO cursor_input VALUES (37)").unwrap();
        query(session, "BEGIN").unwrap();
        query(session, "DECLARE ordinary CURSOR FOR SELECT n FROM cursor_input").unwrap();
        query(session, "DO $$ DECLARE c refcursor := 'procedural';
            BEGIN OPEN c FOR SELECT n FROM cursor_input; END $$").unwrap();
        for name in ["ordinary", "procedural"] {
            let fetch = format!("FETCH NEXT FROM {name}");
            let metadata = session.describe_prepared(fetch.as_bytes(), &[]).unwrap().unwrap();
            assert_eq!(metadata.columns.len(), 1);
            assert_eq!(metadata.columns[0].descriptor.sql_type, sql_types::Oid::INT4.sql_type());
            let movement = format!("MOVE NEXT FROM {name}");
            assert!(session.describe_prepared(movement.as_bytes(), &[]).unwrap().unwrap().columns.is_empty());
            assert_eq!(query(session, &fetch).unwrap()[0][0].as_i64().unwrap(), Some(37));
        }
        query(session, "ROLLBACK").unwrap();
    });
}

#[test]
fn repeated_expressions_follow_their_scope_across_nested_loops_and_rollback() {
    with_session(|session| {
        query(session, "CREATE FUNCTION scoped_sum() RETURNS int LANGUAGE plpgsql AS $$
          DECLARE s int := 0; x int := 1;
          BEGIN
            FOR i IN 1..4 LOOP
              s := s + x;
              DECLARE x int := 10;
              BEGIN s := s + x; END;
              s := s + x;
              FOR j IN 1..3 LOOP s := s + i*j; END LOOP;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        assert_eq!(query(session, "SELECT scoped_sum()").unwrap()[0][0].as_i64().unwrap(), Some(108));
        query(session, "CREATE FUNCTION caught_sum() RETURNS int LANGUAGE plpgsql AS $$
          DECLARE s int := 0;
          BEGIN
            FOR i IN 1..4 LOOP
              BEGIN s := s + 6/(2-i);
              EXCEPTION WHEN division_by_zero THEN s := s + 100; END;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        assert_eq!(query(session, "SELECT caught_sum()").unwrap()[0][0].as_i64().unwrap(), Some(97));
    });
}

#[test]
fn expressions_distinguish_reordered_locals_from_changing_record_fields() {
    with_session(|session| {
        query(session, "CREATE FUNCTION use_slots(a int, b int) RETURNS int LANGUAGE plpgsql AS $$
          DECLARE z int := b - a; s int := 0;
          BEGIN
            FOR i IN 1..4 LOOP
              s := i + z*10 + a + s + i;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        query(session, "CREATE FUNCTION use_fields(a int, b int) RETURNS int LANGUAGE plpgsql AS $$
          DECLARE r record; x int := a*2; s int := 0;
          BEGIN
            FOR i IN 1..4 LOOP
              IF i%2=0 THEN SELECT a+i AS lo, b+i AS hi INTO r;
              ELSE SELECT b+i AS hi, a+i AS lo INTO r; END IF;
              s := s + x*3 + b*2 + x + i + r.lo*10 + r.hi;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        for (a, b, slots, fields) in [(3, 17, 592, 540), (5, -1, -200, 468), (3, 17, 592, 540)] {
            let sql = format!("SELECT use_slots({a},{b}), use_fields({a},{b})");
            let rows = query(session, &sql).unwrap();
            assert_eq!(rows[0][0].as_i64().unwrap(), Some(slots));
            assert_eq!(rows[0][1].as_i64().unwrap(), Some(fields));
        }
    });
}

#[test]
fn implicit_function_reads_obey_transaction_modes_and_keep_table_bindings() {
    with_session(|session| {
        query(session, "CREATE TABLE changes (v int)").unwrap();
        query(session, "CREATE TABLE inputs (v int)").unwrap();
        query(session, "INSERT INTO inputs VALUES (4)").unwrap();
        query(session, "CREATE FUNCTION remember(x int) RETURNS int LANGUAGE plpgsql AS $$
            BEGIN INSERT INTO changes VALUES (x); RETURN 12 / x; END $$").unwrap();
        let call = "SELECT remember(3)";
        query(session, "SET default_transaction_read_only=on").unwrap();
        assert_eq!(failure(session, call).state, SqlState::READ_ONLY_SQL_TRANSACTION);
        query(session, "RESET default_transaction_read_only").unwrap();
        assert_eq!(query(session, call).unwrap()[0][0].as_i64().unwrap(), Some(4));
        assert_eq!(failure(session, "SELECT remember(0)").state, SqlState::DIVISION_BY_ZERO);
        let rows = query(session, "SELECT remember(v) FROM inputs").unwrap();
        assert_eq!(rows[0][0].as_i64().unwrap(), Some(3));
        let rows = query(session, "SELECT v FROM changes ORDER BY v").unwrap();
        assert_eq!(rows, vec![vec![ScalarValue::bigint(3)], vec![ScalarValue::bigint(4)]]);
    });
}

#[test]
fn row_calls_rebind_parameters_and_see_replaced_definitions() {
    with_session(|session| {
        for (increment, sum) in [(1, 152), (7, 248)] {
            query(session, &format!("CREATE OR REPLACE FUNCTION shift_value(x int)
              RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x + {increment}; END $$")).unwrap();
            let rows = query(session,
                "SELECT sum(shift_value(i)) FROM generate_series(1,16) t(i)").unwrap();
            assert_eq!(rows[0][0].as_i64().unwrap(), Some(sum));
        }
    });
}

#[test]
fn many_routines_rebind_their_arguments_and_casts_when_revisited() {
    with_session(|session| {
        // Create all routines first. DDL in the execution loop would
        // invalidate earlier plans instead of exercising a busy session.
        for i in 1..=40 {
            query(session, &format!("CREATE FUNCTION offset_{i}(x int)
                RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN RETURN x + {i}; END $$")).unwrap();
        }
        for i in (1..=40).chain([1, 40, 3, 39]) {
            let sql = format!("SELECT sum(offset_{i}(x))::bigint FROM generate_series(1,3) t(x)");
            assert_eq!(query(session, &sql).unwrap()[0][0].as_i64().unwrap(), Some(6 + i * 3));
        }

        // Reach more definitions in one statement than can be retained.
        // Revisit both ends with different arguments before starting the next row.
        let columns = (1..=40)
            .map(|i| format!("offset_{i}(x)"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT {columns}, offset_1(x+100), offset_40(x+100)
                           FROM generate_series(1,3) t(x) ORDER BY x");
        let rows = query(session, &sql).unwrap();
        assert_eq!(rows.len(), 3);
        for (x, row) in (1..=3).zip(rows) {
            let got: Vec<_> = row.iter().map(|v| v.as_i64().unwrap()).collect();
            let expected: Vec<_> = (1..=40).chain([101, 140]).map(|i| Some(x + i)).collect();
            assert_eq!(got, expected);
        }
    });
}

#[test]
fn local_type_names_follow_the_current_search_path() {
    with_session(|session| {
        query(session, "CREATE SCHEMA shadow").unwrap();
        query(session, "CREATE DOMAIN shadow.int4 AS pg_catalog.int4 CHECK (VALUE < 5)").unwrap();
        query(session, "CREATE FUNCTION local_value(v int) RETURNS int LANGUAGE plpgsql AS $$
            DECLARE x int4;
            BEGIN x := v; RETURN x; END $$").unwrap();
        let sql = "SELECT sum(public.local_value(i)) FROM generate_series(1,8) t(i)";
        assert_eq!(query(session, sql).unwrap()[0][0].as_i64().unwrap(), Some(36));
        query(session, "SET search_path = shadow, pg_catalog, public").unwrap();
        assert_eq!(failure(session, sql).state, SqlState::CHECK_VIOLATION);
        query(session, "RESET search_path").unwrap();
        assert_eq!(query(session, sql).unwrap()[0][0].as_i64().unwrap(), Some(36));
        // A routine's own path takes precedence over the caller's path.
        query(session, "ALTER FUNCTION public.local_value(integer)
            SET search_path = shadow, pg_catalog, public").unwrap();
        assert_eq!(failure(session, sql).state, SqlState::CHECK_VIOLATION);
        query(session, "BEGIN").unwrap();
        query(session, "ALTER FUNCTION public.local_value(integer) RESET search_path").unwrap();
        assert_eq!(query(session, sql).unwrap()[0][0].as_i64().unwrap(), Some(36));
        query(session, "ROLLBACK").unwrap();
        assert_eq!(failure(session, sql).state, SqlState::CHECK_VIOLATION);
        query(session, "ALTER FUNCTION public.local_value(integer) RESET search_path").unwrap();
        assert_eq!(query(session, sql).unwrap()[0][0].as_i64().unwrap(), Some(36));
        // The same search path can resolve a different object after DDL.
        query(session, "DROP DOMAIN shadow.int4").unwrap();
        query(session, "SET search_path = shadow, pg_catalog, public").unwrap();
        assert_eq!(query(session, sql).unwrap()[0][0].as_i64().unwrap(), Some(36));
        query(session, "BEGIN").unwrap();
        query(session, "CREATE DOMAIN shadow.int4 AS pg_catalog.int4 CHECK (VALUE < 5)").unwrap();
        assert_eq!(failure(session, sql).state, SqlState::CHECK_VIOLATION);
        query(session, "ROLLBACK").unwrap();
        assert_eq!(query(session, sql).unwrap()[0][0].as_i64().unwrap(), Some(36));
    });
}

#[test]
fn assignment_casts_use_fresh_values_after_overflow_and_rollback() {
    with_session(|session| {
        query(session, "CREATE FUNCTION narrow_value(v int) RETURNS bigint LANGUAGE plpgsql AS $$
            DECLARE x smallint;
            BEGIN x := v; RETURN x; END $$").unwrap();
        let read = |session: &mut Session, n| {
            query(session, &format!("SELECT narrow_value({n})")).unwrap()[0][0].as_i64().unwrap()
        };
        assert_eq!(read(session, -32768), Some(-32768));
        query(session, "BEGIN").unwrap();
        query(session, "SAVEPOINT before_error").unwrap();
        assert_eq!(
            failure(session, "SELECT narrow_value(32768)").state,
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        );
        query(session, "ROLLBACK TO SAVEPOINT before_error").unwrap();
        assert_eq!(read(session, 32767), Some(32767));
        query(session, "COMMIT").unwrap();
        assert_eq!(read(session, 13), Some(13));
    });
}

#[test]
fn nested_assignment_casts_rebind_after_sql_and_error_recovery() {
    with_session(|session| {
        query(session, "CREATE FUNCTION collect_values(n int) RETURNS bigint LANGUAGE plpgsql AS $$
          DECLARE x smallint; y bigint; total bigint := 0;
          BEGIN
            FOR i IN 1..3 LOOP
              BEGIN
                x := n + i;
                y := x;
                total := total + y;
              EXCEPTION WHEN numeric_value_out_of_range THEN
                x := -i;
                y := x;
                total := total + y;
              END;
              PERFORM 1;
              x := i;
              y := x;
              total := total + y;
            END LOOP;
            RETURN total;
          END $$").unwrap();
        query(session, "CREATE FUNCTION outer_values(n int) RETURNS bigint LANGUAGE plpgsql AS $$
          BEGIN RETURN collect_values(n); END $$").unwrap();
        let read = |session: &mut Session, n| {
            query(session, &format!("SELECT outer_values({n})")).unwrap()[0][0].as_i64().unwrap()
        };
        assert_eq!(read(session, 32766), Some(32768));
        assert_eq!(read(session, 32767), Some(0));
        assert_eq!(read(session, 10), Some(42));
    });
}

#[test]
fn repeated_case_and_boolean_conditions_skip_unselected_divisions() {
    with_session(|session| {
        query(session, "CREATE FUNCTION guarded_sum() RETURNS int LANGUAGE plpgsql AS $$
          DECLARE s int := 0;
          BEGIN
            FOR i IN 1..4 LOOP
              s := s + CASE WHEN i=2 THEN 1 ELSE 6/(2-i) END;
              IF i=2 OR 6/(i-2)>0 THEN s := s + 10; END IF;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        assert_eq!(query(session, "SELECT guarded_sum()").unwrap()[0][0].as_i64().unwrap(), Some(28));
    });
}

#[test]
fn repeated_conditions_observe_current_parameters_and_unknown_values() {
    with_session(|session| {
        query(session, "CREATE FUNCTION repeated_conditions(n int, b bool) RETURNS int LANGUAGE plpgsql AS $$
          DECLARE s int := 0;
          BEGIN
            FOR i IN 1..n LOOP
              s := s + CASE WHEN (i%2=0 AND b) OR i%3=0 THEN 2
                            WHEN (i%2=0 AND b) IS NULL THEN 1
                            ELSE 0 END;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        let row = query(session, "SELECT repeated_conditions(12,NULL), repeated_conditions(12,true),
            repeated_conditions(12,false), repeated_conditions(5,NULL)").unwrap();
        assert_eq!(row[0], [12, 16, 8, 4].map(ScalarValue::integer));
    });
}

#[test]
fn repeated_select_into_uses_current_locals_and_observes_table_replacement() {
    with_session(|session| {
        query(session, "CREATE TABLE lookup_values(k int, v int)").unwrap();
        query(session, "INSERT INTO lookup_values VALUES (1,10),(2,20),(3,30)").unwrap();
        query(session, "CREATE FUNCTION scoped_read() RETURNS int LANGUAGE plpgsql AS $$
          DECLARE wanted int := 1; x int; s int;
          BEGIN
            SELECT v INTO x FROM lookup_values WHERE k=wanted;
            s := x;
            DECLARE wanted int := 2;
            BEGIN
              SELECT v INTO x FROM lookup_values WHERE k=wanted;
              s := s*100+x;
            END;
            SELECT v INTO x FROM lookup_values WHERE k=wanted;
            RETURN s*100+x;
          END $$").unwrap();
        query(session, "CREATE FUNCTION replace_during_read() RETURNS int LANGUAGE plpgsql AS $$
          DECLARE total int := 0; bias int := 1; x int; y int;
          BEGIN
            FOR i IN 1..4 LOOP
              SELECT v+bias,k INTO x,y FROM lookup_values WHERE k=i;
              IF FOUND THEN total := total+x+y; ELSE total := total-1; END IF;
              bias := bias+1;
              IF i=2 THEN
                ALTER TABLE lookup_values RENAME TO old_values;
                CREATE TABLE lookup_values(k int,v int);
                INSERT INTO lookup_values VALUES(3,300);
              END IF;
            END LOOP;
            RETURN total;
          END $$").unwrap();
        let scoped = "SELECT scoped_read()";
        assert_eq!(query(session, scoped).unwrap()[0][0].as_i64().unwrap(), Some(102010));
        query(session, "BEGIN").unwrap();
        let rows = query(session, "SELECT replace_during_read()").unwrap();
        assert_eq!(rows[0][0].as_i64().unwrap(), Some(341));
        query(session, "ROLLBACK").unwrap();
        assert_eq!(query(session, scoped).unwrap()[0][0].as_i64().unwrap(), Some(102010));
    });
}

#[test]
fn procedural_point_reads_follow_keys_writes_and_missing_rows() {
    with_session(|session| {
        query(session, "CREATE TABLE key_values (k int PRIMARY KEY, v int)").unwrap();
        query(session, "INSERT INTO key_values VALUES (1,10),(2,20)").unwrap();
        query(session, "CREATE FUNCTION collect_keys() RETURNS int LANGUAGE plpgsql AS $$
          DECLARE x int; s int := 0;
          BEGIN
            FOR i IN 1..3 LOOP
              SELECT v INTO x FROM key_values WHERE k=i;
              IF FOUND THEN s := s + x; ELSE s := s + 1; END IF;
              IF i=1 THEN UPDATE key_values SET v=v+5 WHERE k=2; END IF;
            END LOOP;
            RETURN s;
          END $$").unwrap();
        for expected in [36, 41] {
            let rows = query(session, "SELECT collect_keys()").unwrap();
            assert_eq!(rows[0][0].as_i64().unwrap(), Some(expected));
        }
    });
}

#[test]
fn repeated_scalar_calls_keep_independent_plans_and_fresh_nulls() {
    with_session(|session| {
        query(session, "CREATE FUNCTION signed_delta(x int, y int) RETURNS int LANGUAGE plpgsql AS $$
            BEGIN
              IF x IS NULL THEN RETURN y; END IF;
              IF x < 0 THEN RETURN y-x; END IF;
              RETURN x-y;
            END $$").unwrap();
        query(session, "CREATE FUNCTION shift_arg(x int) RETURNS int LANGUAGE plpgsql AS $$
            BEGIN RETURN x+1; END $$").unwrap();
        let sql = "SELECT signed_delta(a,b), shift_arg(b), signed_delta(b,a)
                   FROM (VALUES (1,5,2),(2,-3,9),(3,NULL::int,6),(4,7,1)) t(n,a,b) ORDER BY n";
        let expected = [
            [Some(3), Some(3), Some(-3)],
            [Some(12), Some(10), Some(12)],
            [Some(6), Some(7), None],
            [Some(6), Some(2), Some(-6)],
        ];
        for _ in 0..2 {
            let rows = query(session, sql).unwrap();
            assert_eq!(rows.len(), expected.len());
            for (row, want) in rows.iter().zip(expected) {
                let got: Vec<_> = row.iter().map(|v| v.as_i64().unwrap()).collect();
                assert_eq!(got, want);
            }
        }
    });
}

#[test]
fn saved_scalar_plans_follow_date_style_and_rollback() {
    with_session(|session| {
        query(session, "SET DateStyle = 'ISO, MDY'").unwrap();
        query(session, "CREATE FUNCTION read_month(x int) RETURNS int LANGUAGE plpgsql AS $$
            BEGIN RETURN x + extract(month from date '02/03/2026')::int; END $$").unwrap();
        let read = |session: &mut Session| {
            query(session, "SELECT read_month(10)").unwrap()[0][0].as_i64().unwrap()
        };
        assert_eq!(read(session), Some(12));
        query(session, "BEGIN").unwrap();
        // The same statement may change the binding environment after a
        // routine has already run. Revisit it on both sides of each change.
        let rows = query(session,
            "SELECT read_month(i),
                    set_config('DateStyle', CASE WHEN i % 2 = 1 THEN 'ISO, DMY' ELSE 'ISO, MDY' END, true),
                    read_month(i)
               FROM generate_series(1, 3) AS g(i) ORDER BY i"
        ).unwrap();
        let months = rows.iter().map(|row| {
            (row[0].as_i64().unwrap(), row[2].as_i64().unwrap())
        }).collect::<Vec<_>>();
        assert_eq!(months, [(Some(3), Some(4)), (Some(5), Some(4)), (Some(5), Some(6))]);
        query(session, "SET LOCAL DateStyle = 'ISO, DMY'").unwrap();
        assert_eq!(read(session), Some(13));
        query(session, "ROLLBACK").unwrap();
        assert_eq!(read(session), Some(12));
    });
}
