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
fn record_send_uses_network_order_and_skips_dropped_attributes() {
    with_session(|s| {
        query(
            s,
            "CREATE TYPE pair AS (a int, b bytea, flag bool, more text)",
        )
        .unwrap();
        let rows = query(
            s,
            r"SELECT record_send(ROW(-7,'\x001aff'::bytea,true,NULL)::pair)",
        )
        .unwrap();
        assert_eq!(
            rows[0][0].as_bytes().unwrap().unwrap(),
            &[
                0, 0, 0, 4, 0, 0, 0, 23, 0, 0, 0, 4, 255, 255, 255, 249, 0, 0, 0, 17, 0, 0, 0, 3,
                0, 26, 255, 0, 0, 0, 16, 0, 0, 0, 1, 1, 0, 0, 0, 25, 255, 255, 255, 255,
            ]
        );
        query(s, "ALTER TYPE pair DROP ATTRIBUTE b").unwrap();
        let rows = query(s, "SELECT record_send(ROW(42,false,'abc')::pair)").unwrap();
        let anonymous = query(s, "SELECT record_send(ROW(42,false,'abc'::text))").unwrap();
        assert_eq!(rows, anonymous);
    });
}

#[test]
fn domain_checks_invoke_procedural_functions_and_recheck_records() {
    with_session(|s| {
        query(
            s,
            "CREATE FUNCTION positive(x int) RETURNS boolean LANGUAGE plpgsql AS $$
            BEGIN IF x <= 0 THEN RETURN false; END IF; RETURN true; END $$",
        )
        .unwrap();
        query(s, "CREATE DOMAIN pos AS int CHECK (positive(VALUE))").unwrap();
        query(s, "SELECT 1::pos").unwrap();
        for stmt in [
            "SELECT (-1)::pos",
            "DO $$DECLARE v pos := -1; BEGIN NULL; END$$",
        ] {
            assert_eq!(failure(s, stmt).state, SqlState::CHECK_VIOLATION);
        }
        query(s, "CREATE TYPE pair AS (a int,b bytea)").unwrap();
        query(
            s,
            "CREATE FUNCTION change_pair() RETURNS bool LANGUAGE plpgsql AS $$
            BEGIN ALTER TYPE pair ALTER ATTRIBUTE b TYPE text; RETURN true; END$$",
        )
        .unwrap();
        query(
            s,
            "CREATE DOMAIN pair_checked AS pair CHECK (change_pair())",
        )
        .unwrap();
        assert_eq!(
            failure(s, "SELECT (ROW(1,'a'::bytea)::pair)::pair_checked").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
    });
}

#[test]
fn sql_body_rechecks_polymorphic_arguments_after_ddl() {
    with_session(|s| {
        query(s, "CREATE TYPE pair AS (a int, b text)").unwrap();
        query(
            s,
            "CREATE FUNCTION read_pair(x anyelement) RETURNS text LANGUAGE sql
            SET plan_cache_mode = force_generic_plan AS $$
            ALTER TYPE pair ALTER ATTRIBUTE b TYPE int;
            SELECT x::text; $$",
        )
        .unwrap();
        let error = failure(s, "SELECT read_pair('(1,old)'::pair)");
        assert_eq!(error.state, SqlState::DATUM_VERSION_MISMATCH);
        assert!(error.context.unwrap().contains("statement 2"));
        query(s, "SELECT '(1,old)'::pair").unwrap();
    });
}

#[test]
fn sql_body_settings_are_local_and_cached_records_keep_their_type() {
    with_session(|s| {
        query(s, "CREATE SCHEMA reports").unwrap();
        query(s, "CREATE TYPE reports.pair AS (a int, b text)").unwrap();
        query(
            s,
            "CREATE FUNCTION pair_value() RETURNS text LANGUAGE sql
            SET search_path = reports, public AS $$ SELECT '(1,old)'::pair::text $$",
        )
        .unwrap();
        let rows = query(s, "SELECT pair_value()").unwrap();
        assert_eq!(rows[0][0].as_bytes().unwrap().unwrap(), b"(1,old)");
        query(s, "ALTER TYPE reports.pair ALTER ATTRIBUTE b TYPE int").unwrap();
        assert_eq!(
            failure(s, "SELECT pair_value()").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
        let rows = query(s, "SELECT current_schema()").unwrap();
        assert_eq!(rows[0][0].as_bytes().unwrap().unwrap(), b"public");
    });
}

#[test]
fn prepared_index_keys_recheck_records_after_domain_coercion() {
    with_session(|s| {
        for sql in [
            "CREATE TYPE lookup AS (k text)",
            "CREATE TYPE incoming AS (k int)",
            "CREATE TABLE t (v lookup, i int)",
            "CREATE INDEX ON t (v, i)",
            "INSERT INTO t VALUES (ROW('9'), 1)",
            "CREATE FUNCTION change_layout(int) RETURNS boolean LANGUAGE plpgsql AS $$
               BEGIN ALTER TYPE incoming ALTER ATTRIBUTE k TYPE text; RETURN true; END $$",
            "CREATE DOMAIN checked AS int CHECK (change_layout(VALUE))",
            "PREPARE find(text, int) AS SELECT i FROM t WHERE v = $1::incoming AND i = $2::checked",
        ] {
            query(s, sql).unwrap();
        }
        assert_eq!(
            failure(s, "EXECUTE find('(9)', 1)").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
        query(
            s,
            "PREPARE other(text) AS SELECT i FROM t WHERE v = $1::incoming",
        )
        .unwrap();
        assert_eq!(
            failure(s, "EXECUTE other('(9)')").state,
            SqlState::DATATYPE_MISMATCH
        );
    });
}

#[test]
fn obsolete_records_can_be_replaced_without_reading_their_fields() {
    with_session(|s| {
        for suffix in ["", "[]"] {
            let input = if suffix.is_empty() {
                "ROW(10)"
            } else {
                "ARRAY[ROW(10)]"
            };
            query(s, "CREATE TYPE item AS (i int)").unwrap();
            query(
                s,
                &format!(
                    "DO $$ DECLARE v item{suffix}; BEGIN
                        v := {input};
                        ALTER TYPE item ALTER ATTRIBUTE i TYPE text;
                        CREATE TABLE sink (v item{suffix});
                        INSERT INTO sink VALUES (v);
                    END $$"
                ),
            )
            .unwrap();
            assert_eq!(
                failure(s, "SELECT v FROM sink").state,
                SqlState::DATUM_VERSION_MISMATCH
            );
            query(s, "UPDATE sink SET v = NULL").unwrap();
            let rows = query(s, "SELECT v FROM sink").unwrap();
            assert_eq!(rows.len(), 1);
            assert!(rows[0][0].is_null());
            query(s, "DROP TABLE sink").unwrap();
            query(s, "DROP TYPE item").unwrap();
        }
    });
}

#[test]
fn record_sets_retain_the_layout_used_when_each_row_was_formed() {
    with_session(|s| {
        query(s, "CREATE TYPE pair AS (a int, b text)").unwrap();
        query(
            s,
            "CREATE FUNCTION pairs() RETURNS SETOF record LANGUAGE sql AS $$
             SELECT '(3,old)'::pair FROM generate_series(1,2) $$",
        )
        .unwrap();
        let rows = query(s, "SELECT pairs()").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].as_bytes().unwrap().unwrap(), b"(3,old)");
        query(
            s,
            "CREATE FUNCTION changes() RETURNS TABLE (i int, item pair)
             LANGUAGE plpgsql AS $$ BEGIN
               i := 1; item := ROW(1, 'old'); RETURN NEXT;
               ALTER TYPE pair ALTER ATTRIBUTE b TYPE int;
             END $$",
        )
        .unwrap();
        assert_eq!(
            failure(s, "SELECT * FROM changes()").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
        query(s, "SELECT '(1,old)'::pair").unwrap();
    });
}

#[test]
fn composite_constants_are_checked_on_reuse_and_while_fetching() {
    with_session(|s| {
        query(s, "CREATE TYPE pair AS (a int, b text)").unwrap();
        query(s, "PREPARE pair_value AS SELECT '(7,old)'::pair").unwrap();
        query(s, "EXECUTE pair_value").unwrap();
        query(s, "BEGIN").unwrap();
        query(
            s,
            "DECLARE cur CURSOR FOR WITH w AS (SELECT '(7,old)'::pair AS r)
            SELECT r::text FROM w UNION ALL SELECT r::text FROM w",
        )
        .unwrap();
        query(s, "FETCH NEXT FROM cur").unwrap();
        query(s, "ALTER TYPE pair ALTER ATTRIBUTE b TYPE int").unwrap();
        assert_eq!(
            failure(s, "FETCH NEXT FROM cur").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
        query(s, "ROLLBACK").unwrap();
        query(s, "EXECUTE pair_value").unwrap();
        query(s, "ALTER TYPE pair ALTER ATTRIBUTE b TYPE int").unwrap();
        assert_eq!(
            failure(s, "EXECUTE pair_value").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
    });
}

#[test]
fn live_record_values_follow_drops_and_check_retyped_attributes() {
    with_session(|s| {
        query(s, "CREATE TYPE pair AS (a int, b text)").unwrap();
        query(
            s,
            "DO $$ DECLARE v pair := ROW(1, 'old'); BEGIN
            ALTER TYPE pair DROP ATTRIBUTE b;
            ALTER TYPE pair ADD ATTRIBUTE c int;
            IF v::text <> '(1,)' THEN RAISE EXCEPTION 'bad projection'; END IF;
            END $$",
        )
        .unwrap();
        let result = failure(
            s,
            "DO $$ DECLARE v pair; BEGIN
            v := ROW(1, 2); COMMIT;
            ALTER TYPE pair ALTER ATTRIBUTE a TYPE text;
            RAISE NOTICE '%', v; END $$",
        );
        assert_eq!(result.state, SqlState::DATUM_VERSION_MISMATCH);
        let result = failure(
            s,
            "DO $$ DECLARE v pair; r pair; BEGIN
            v := ROW(1, 2);
            ALTER TYPE pair ALTER ATTRIBUTE a TYPE text;
            r := v; END $$",
        );
        assert_eq!(result.state, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
    });
}

#[test]
fn transaction_chain_preserves_commits_and_restarts_the_block() {
    with_session(|s| {
        query(s, "CREATE TABLE saved(n int)").unwrap();
        query(
            s,
            "DO $$DECLARE n int := 6; BEGIN
            INSERT INTO saved VALUES(n); COMMIT AND CHAIN;
            n := n + 1; INSERT INTO saved VALUES(n); ROLLBACK AND CHAIN;
            n := n + 1; INSERT INTO saved VALUES(n); END$$",
        )
        .unwrap();
        failure(
            s,
            "DO $$BEGIN INSERT INTO saved VALUES(11); COMMIT;
            INSERT INTO saved VALUES(12); RAISE EXCEPTION 'after'; END$$",
        );
        let rows = query(s, "SELECT n FROM saved ORDER BY n").unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r[0].as_i64().unwrap().unwrap())
                .collect::<Vec<_>>(),
            [6, 8, 11]
        );
        query(s, "BEGIN").unwrap();
        assert_eq!(
            failure(s, "DO $$ BEGIN COMMIT; END $$").state,
            SqlState::INVALID_TRANSACTION_TERMINATION
        );
        query(s, "ROLLBACK").unwrap();
        query(
            s,
            "DO $$ BEGIN ROLLBACK; EXCEPTION WHEN SQLSTATE '2D000' THEN NULL; END $$",
        )
        .unwrap();
    });
}

#[test]
fn nested_ddl_preserves_the_updated_row_and_rechecks_its_layout() {
    with_session(|s| {
        query(s, "CREATE TABLE pair(a int)").unwrap();
        query(s, "CREATE TABLE holder(c pair[])").unwrap();
        query(s, "INSERT INTO holder VALUES (ARRAY[ROW(1)]::pair[])").unwrap();
        query(
            s,
            "CREATE FUNCTION grow_pair() RETURNS int LANGUAGE plpgsql AS $$
             BEGIN ALTER TABLE pair ADD COLUMN b text; RETURN 9; END $$",
        )
        .unwrap();
        query(s, "UPDATE holder SET c[1].a = abs(grow_pair())").unwrap();
        let rows = query(s, "SELECT c::text FROM holder").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].as_bytes().unwrap().unwrap(), br#"{"(9,)"}"#);
    });
}

#[test]
fn dynamic_explain_reports_the_inner_query_identifier() {
    with_session(|session| {
        query(session, "SET compute_query_id = on").unwrap();
        query(session, "CREATE TABLE items(k int)").unwrap();
        query(session, "CREATE FUNCTION plan_lines(text) RETURNS SETOF text LANGUAGE plpgsql AS $$
            DECLARE line text;
            BEGIN
                FOR line IN EXECUTE $1 LOOP
                    RETURN NEXT line;
                END LOOP;
            END $$").unwrap();
        let direct = query(session, "EXPLAIN (VERBOSE) SELECT * FROM items").unwrap();
        let label = direct.last().unwrap()[0].as_bytes().unwrap().unwrap();
        assert!(label.starts_with(b"Query Identifier: "));
        for statement in [
            "SELECT * FROM items",
            "DECLARE cur CURSOR FOR SELECT * FROM items",
            "CREATE TABLE saved AS SELECT * FROM items",
        ] {
            let sql = format!("SELECT plan_lines('EXPLAIN (VERBOSE) {statement}')");
            let rows = query(session, &sql).unwrap();
            assert_eq!(rows.last().unwrap()[0].as_bytes().unwrap(), Some(label), "{statement}");
        }
        // The top-level CTE policy fences the volatile input before planning.
        let sql = "EXPLAIN (VERBOSE) WITH c AS NOT MATERIALIZED
            (SELECT k, random() AS n FROM items) SELECT * FROM c";
        let top = query(session, sql).unwrap();
        let dynamic = query(session, &format!("SELECT plan_lines('{sql}')")).unwrap();
        assert_eq!(top.last(), dynamic.last());
        assert_ne!(top.last(), direct.last());
    });
}

#[test]
fn language_selection_is_local_to_each_instance() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let named = crate::LanguageRegistry::new(None, &[&::plpgsql::Handler]).unwrap();
    let a = Instance::with_languages(first.path(), true, named).unwrap();
    let b = Instance::with_languages(second.path(), true, Default::default()).unwrap();
    let config =
        Arc::new(Config::open(&first.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut named_only = Session::new(a.main, config.clone(), || false, 1);
    let mut sql_only = Session::new(b.main, config, || false, 2);

    let create =
        "CREATE FUNCTION answer() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 42; END $$";
    query(&mut named_only, create).unwrap();
    assert_eq!(
        failure(&mut sql_only, create).state,
        SqlState::FEATURE_NOT_SUPPORTED
    );
    assert_eq!(
        failure(&mut named_only, "DO $$ BEGIN NULL; END $$").state,
        SqlState::FEATURE_NOT_SUPPORTED
    );
    let inline = "DO LANGUAGE plpgsql $$ BEGIN RAISE NOTICE 'named'; END $$";
    assert_eq!(
        failure(&mut sql_only, inline).state,
        SqlState::FEATURE_NOT_SUPPORTED
    );
    query(&mut named_only, inline).unwrap();
    assert_eq!(named_only.drain_notices().next().unwrap().message, "named");
    assert_eq!(
        query(&mut named_only, "SELECT answer()").unwrap()[0][0]
            .as_i64()
            .unwrap(),
        Some(42)
    );
    assert_eq!(
        query(&mut sql_only, "SELECT 6 * 7").unwrap()[0][0]
            .as_i64()
            .unwrap(),
        Some(42)
    );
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
            warnings[0].hint.as_deref(),
            Some("Make sure the query returns a single row, or use LIMIT 1.")
        );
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
        assert_eq!(
            report.internal_query.as_deref(),
            Some(&sql_error::InternalQuery {
                sql: "x + 1".into(),
                position: 1
            })
        );
        assert_eq!(report.context.as_deref(), Some("PL/pgSQL function inline_code_block line 2 during statement block local variable initialization"));
        let report = failure(session, "DO $$ BEGIN RAISE NOTICE '%', $2; END $$");
        assert_eq!(report.state, SqlState::UNDEFINED_PARAMETER);
        assert_eq!(
            report.internal_query.as_deref(),
            Some(&sql_error::InternalQuery {
                sql: "$2".into(),
                position: 1
            })
        );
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
            Some(&sql_error::InternalQuery {
                sql: "SELECT 'unused $2', $2, $8".into(),
                position: 21
            })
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
fn index_keys_and_predicates_reject_procedural_blocks_before_backfill() {
    with_session(|session| {
        for sql in [
            "CREATE TABLE ledger(n int)",
            "INSERT INTO ledger VALUES (2)",
            "CREATE FUNCTION checked_key(n int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
             BEGIN PERFORM n + 1; RETURN n; END $$",
            "CREATE FUNCTION wrapped_key(n int) RETURNS int IMMUTABLE LANGUAGE SQL AS 'SELECT checked_key(n)'",
            "CREATE FUNCTION looked_up(x int) RETURNS int IMMUTABLE LANGUAGE SQL AS 'SELECT n FROM ledger WHERE n = x'",
        ] {
            query(session, sql).unwrap();
        }
        for sql in [
            "CREATE INDEX ledger_ix ON ledger (checked_key(n))",
            "CREATE INDEX ledger_ix ON ledger (wrapped_key(n))",
            "CREATE INDEX ledger_ix ON ledger (looked_up(n))",
            "CREATE INDEX ledger_ix ON ledger (n) WHERE wrapped_key(n) > 0",
            "CREATE TABLE derived(n int, m int GENERATED ALWAYS AS (wrapped_key(n)) STORED)",
            "CREATE TABLE parts(n int) PARTITION BY RANGE (checked_key(n))",
            "CREATE INDEX ledger_ix ON ledger ((n + checked_key(0)))",
            "CREATE INDEX ledger_ix ON ledger (n) WHERE checked_key(n) > 0",
        ] {
            assert_eq!(
                failure(session, sql).state,
                SqlState::FEATURE_NOT_SUPPORTED,
                "{sql}"
            );
        }
        query(
            session,
            "CREATE INDEX ledger_constant ON ledger (n) WHERE checked_key(2) > 0",
        )
        .unwrap();
        query(session, "DROP INDEX ledger_constant").unwrap();
        query(session, "ALTER FUNCTION checked_key(int) VOLATILE").unwrap();
        assert_eq!(
            failure(session, "CREATE INDEX ledger_ix ON ledger (checked_key(n))").state,
            SqlState::INVALID_OBJECT_DEFINITION
        );
        query(session, "CREATE INDEX ledger_ix ON ledger (n)").unwrap();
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
fn deleting_a_self_reference_rejects_trigger_updates_to_pending_rows() {
    with_session(|session| {
        for sql in [
            "CREATE TABLE tree(id int PRIMARY KEY, parent int REFERENCES tree, children int)",
            "INSERT INTO tree VALUES (1,NULL,1),(2,1,0)",
            "CREATE FUNCTION unlink_node() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF OLD.parent IS NOT NULL THEN
                 IF OLD.*::text <> '(2,1,0)' THEN RAISE EXCEPTION 'invalid row'; END IF;
                 UPDATE tree SET children = children - 1 WHERE id = OLD.parent;
               END IF;
               RETURN OLD;
             END $$",
            "CREATE TRIGGER unlink BEFORE DELETE ON tree FOR EACH ROW EXECUTE FUNCTION unlink_node()",
        ] {
            query(session, sql).unwrap();
        }
        assert_eq!(
            failure(session, "DELETE FROM tree").state,
            SqlState::TRIGGERED_DATA_CHANGE_VIOLATION
        );
        assert_eq!(
            query(session, "SELECT children FROM tree ORDER BY id").unwrap(),
            [1, 0].map(|n| vec![ScalarValue::bigint(n)])
        );
        query(session, "DELETE FROM tree WHERE id = 2").unwrap();
        assert_eq!(
            query(session, "SELECT children FROM tree").unwrap(),
            [vec![ScalarValue::bigint(0)]]
        );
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
fn held_cursors_preserve_position_and_validate_original_field_types() {
    with_session(|s| {
        query(s, "BEGIN").unwrap();
        query(
            s,
            "DECLARE kept CURSOR WITH HOLD FOR SELECT generate_series(1, 3)",
        )
        .unwrap();
        query(s, "FETCH NEXT FROM kept").unwrap();
        query(s, "COMMIT").unwrap();
        query(s, "BEGIN").unwrap();
        query(s, "DECLARE lost CURSOR WITH HOLD FOR SELECT 42").unwrap();
        query(s, "ROLLBACK").unwrap();
        assert_eq!(
            failure(s, "FETCH NEXT FROM lost").state,
            SqlState::INVALID_CURSOR_NAME
        );
        assert_eq!(
            query(s, "FETCH NEXT FROM kept").unwrap(),
            [vec![ScalarValue::integer(2)]]
        );
        query(s, "CREATE TYPE pair AS (n int, data bytea)").unwrap();
        query(
            s,
            "DECLARE held CURSOR WITH HOLD FOR SELECT ROW(1,'a'::bytea)::pair",
        )
        .unwrap();
        query(s, "ALTER TYPE pair ALTER ATTRIBUTE data TYPE text").unwrap();
        assert_eq!(
            failure(s, "FETCH NEXT FROM held").state,
            SqlState::DATUM_VERSION_MISMATCH
        );
    });
}

#[test]
fn describe_fetch_reports_columns_without_advancing_sql_or_pl_cursors() {
    with_session(|session| {
        query(session, "CREATE TABLE cursor_input (n int)").unwrap();
        query(session, "INSERT INTO cursor_input VALUES (37)").unwrap();
        query(session, "BEGIN").unwrap();
        query(
            session,
            "DECLARE ordinary CURSOR FOR SELECT n FROM cursor_input",
        )
        .unwrap();
        query(
            session,
            "DO $$ DECLARE c refcursor := 'procedural';
            BEGIN OPEN c FOR SELECT n FROM cursor_input; END $$",
        )
        .unwrap();
        for name in ["ordinary", "procedural"] {
            let fetch = format!("FETCH NEXT FROM {name}");
            let metadata = session
                .describe_prepared(fetch.as_bytes(), &[])
                .unwrap()
                .unwrap();
            assert_eq!(metadata.columns.len(), 1);
            assert_eq!(
                metadata.columns[0].descriptor.sql_type,
                sql_types::Oid::INT4.sql_type()
            );
            let movement = format!("MOVE NEXT FROM {name}");
            assert!(session
                .describe_prepared(movement.as_bytes(), &[])
                .unwrap()
                .unwrap()
                .columns
                .is_empty());
            assert_eq!(
                query(session, &fetch).unwrap()[0][0].as_i64().unwrap(),
                Some(37)
            );
        }
        query(session, "ROLLBACK").unwrap();
    });
}

#[test]
fn obsolete_records_are_rejected_at_read_copy_and_rewrite_boundaries() {
    with_session(|s| {
        for (ty, value) in [
            ("item", "ROW(4)"),
            ("item[]", "ARRAY[ROW(4)]"),
            ("holder", "ROW(ROW(4)::item)"),
        ] {
            query(s, "CREATE TYPE item AS (i int)").unwrap();
            query(s, "CREATE TYPE holder AS (v item)").unwrap();
            query(
                s,
                &format!(
                    "DO $$ DECLARE r {ty}; BEGIN
                r := {value};
                ALTER TYPE item ALTER ATTRIBUTE i TYPE text;
                CREATE TABLE stale (c {ty});
                INSERT INTO stale VALUES (r);
            END $$"
                ),
            )
            .unwrap();
            query(s, &format!("CREATE TABLE target(c {ty})")).unwrap();
            for sql in [
                "INSERT INTO target SELECT c FROM stale",
                "SELECT coalesce(c, NULL) FROM stale",
                "DO $$DECLARE r record; BEGIN SELECT c INTO r FROM stale; END$$",
                "ALTER TYPE item ADD ATTRIBUTE more int",
            ] {
                assert_eq!(
                    failure(s, sql).state,
                    SqlState::DATUM_VERSION_MISMATCH,
                    "{ty} {sql}"
                );
            }
            if ty != "item[]" {
                for sql in [
                    "SELECT record_send(c) FROM stale",
                    "SELECT c *< c FROM stale",
                ] {
                    assert_eq!(
                        failure(s, sql).state,
                        SqlState::DATUM_VERSION_MISMATCH,
                        "{sql}"
                    );
                }
            }
            assert!(query(s, "SELECT * FROM target").unwrap().is_empty());
            query(s, "UPDATE stale SET c = NULL").unwrap();
            query(s, "ALTER TYPE item ADD ATTRIBUTE more int").unwrap();
            query(s, "DROP TABLE target, stale").unwrap();
            query(s, "DROP TYPE holder").unwrap();
            query(s, "DROP TYPE item").unwrap();
        }
    });
}

#[test]
fn obsolete_records_still_obey_domain_checks() {
    with_session(|s| {
        query(s, "CREATE TYPE item AS (i int)").unwrap();
        let err = failure(
            s,
            "DO $$ DECLARE v item; BEGIN
            v := ROW(10);
            ALTER TYPE item ALTER ATTRIBUTE i TYPE text;
            CREATE DOMAIN blocked AS item CHECK (false);
            CREATE TABLE sink (c blocked);
            INSERT INTO sink VALUES (v);
        END $$",
        );
        assert_eq!(err.state, SqlState::CHECK_VIOLATION, "{err:?}");
    });
}

#[test]
fn held_sql_cursor_checks_layout_when_fetched_by_plpgsql() {
    with_session(|s| {
        query(s, "CREATE TYPE entry AS (i int)").unwrap();
        query(
            s,
            "DECLARE held CURSOR WITH HOLD FOR SELECT '(2)'::entry::text",
        )
        .unwrap();
        query(s, "ALTER TYPE entry ALTER ATTRIBUTE i TYPE text").unwrap();
        let err = failure(
            s,
            "DO $$ DECLARE c refcursor := 'held'; v text; BEGIN FETCH c INTO v; END $$",
        );
        assert_eq!(err.state, SqlState::DATUM_VERSION_MISMATCH, "{err:?}");
    });
}

#[test]
fn prepared_records_follow_bound_field_origins_and_nested_constants() {
    with_session(|s| {
        for sql in [
            "CREATE TYPE item AS (i int)",
            "CREATE TYPE holder AS (v item)",
            "CREATE DOMAIN boxed AS item",
            "PREPARE aliased AS SELECT (r).i AS renamed FROM (VALUES ('(4)'::item), ('(5)'::item)) v(r)",
            "PREPARE unrelated AS SELECT 1 AS i, '(4)'::item",
            "PREPARE container AS SELECT ARRAY[ROW(4)::item]::item[]",
            "PREPARE nested AS SELECT ROW(ROW(2+2)::item)::holder",
            "PREPARE wrapped AS SELECT '(4)'::boxed",
            "ALTER TYPE item ALTER ATTRIBUTE i TYPE text",
        ] {
            query(s, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
        assert_eq!(
            failure(s, "EXECUTE aliased").state,
            SqlState::DATATYPE_MISMATCH
        );
        for sql in [
            "EXECUTE unrelated",
            "EXECUTE container",
            "EXECUTE nested",
            "EXECUTE wrapped",
        ] {
            assert_eq!(
                failure(s, sql).state,
                SqlState::DATUM_VERSION_MISMATCH,
                "{sql}"
            );
        }
    });
}

#[test]
fn routine_layout_cache_obeys_rollback_replacement_and_discard() {
    with_session(|s| {
        let create = "CREATE OR REPLACE FUNCTION cached() RETURNS text LANGUAGE SQL SET search_path=public AS
            $$ SELECT '(4)'::item::text $$";
        query(s, "CREATE TYPE item AS (i int)").unwrap();
        query(s, create).unwrap();
        for rollback in ["ROLLBACK", "ROLLBACK TO sp"] {
            query(s, "BEGIN").unwrap();
            query(s, "SAVEPOINT sp").unwrap();
            query(s, "ALTER TYPE item ALTER ATTRIBUTE i TYPE text").unwrap();
            query(s, "SELECT cached()").unwrap();
            query(s, rollback).unwrap();
            if rollback != "ROLLBACK" {
                query(s, "COMMIT").unwrap();
            }
        }
        for reset in [create, "DISCARD PLANS", "DISCARD ALL"] {
            query(s, "SELECT cached()").unwrap();
            query(s, "ALTER TYPE item ALTER ATTRIBUTE i TYPE text").unwrap();
            assert_eq!(
                failure(s, "SELECT cached()").state,
                SqlState::DATUM_VERSION_MISMATCH
            );
            query(s, reset).unwrap();
            assert_eq!(
                query(s, "SELECT cached()").unwrap()[0][0]
                    .as_bytes()
                    .unwrap(),
                Some(&b"(4)"[..])
            );
            query(s, "ALTER TYPE item ALTER ATTRIBUTE i TYPE int").unwrap();
            query(s, create).unwrap();
        }
    });
}

#[test]
fn sql_source_validates_recursive_signatures_and_assigns_the_result() {
    with_session(|s| {
        for sql in [
            "CREATE TABLE nums(i int)",
            "INSERT INTO nums VALUES (1)",
            "CREATE FUNCTION rec_set(n int) RETURNS SETOF int LANGUAGE sql AS 'SELECT * FROM rec_set(n-1)'",
            "CREATE FUNCTION rec_void(n int) RETURNS void LANGUAGE sql AS 'SELECT rec_void(n-1)'",
            "CREATE FUNCTION rec_row(n int) RETURNS nums LANGUAGE sql AS 'SELECT rec_row(n-1)'",
            "CREATE FUNCTION rec_from(n int) RETURNS int LANGUAGE sql AS 'SELECT CASE WHEN n=0 THEN i ELSE rec_from(n-1)+i END FROM nums'",
            "CREATE FUNCTION v() RETURNS varchar LANGUAGE sql SECURITY DEFINER AS $$ SELECT 1; SELECT 'abc'::text $$",
        ] {
            query(s, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
        assert_eq!(
            query(s, "SELECT rec_from(2)").unwrap(),
            [vec![ScalarValue::integer(3)]]
        );
        assert_eq!(
            query(s, "SELECT v()").unwrap()[0][0].as_bytes().unwrap(),
            Some(&b"abc"[..])
        );
        assert_eq!(
            failure(
                s,
                "CREATE FUNCTION bad() RETURNS SETOF int LANGUAGE sql AS 'SELECT missing()'"
            )
            .state,
            SqlState::UNDEFINED_FUNCTION
        );
        assert_eq!(
            failure(s, "SELECT bad()").state,
            SqlState::UNDEFINED_FUNCTION
        );
    });
}

#[test]
fn routine_star_targets_expand_and_deletes_follow_all_ancestors() {
    with_session(|s| {
        for sql in [
            "CREATE TABLE tree(id int PRIMARY KEY, parent int REFERENCES tree)",
            "CREATE FUNCTION expand_row(r tree) RETURNS SETOF tree LANGUAGE sql AS 'SELECT r.*'",
            "CREATE TABLE removed(id int, parent int, seq serial)",
            "CREATE FUNCTION log_old() RETURNS trigger LANGUAGE plpgsql AS $$
              BEGIN INSERT INTO removed(id,parent) SELECT OLD.*; RETURN OLD; END $$",
            "CREATE TRIGGER log BEFORE DELETE ON tree FOR EACH ROW EXECUTE FUNCTION log_old()",
            "INSERT INTO tree VALUES (1,NULL),(2,1),(3,2),(4,3)",
            "DELETE FROM tree",
        ] {
            query(s, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
        assert_eq!(
            query(s, "SELECT * FROM expand_row(ROW(9,8)::tree)").unwrap(),
            [vec![ScalarValue::integer(9), ScalarValue::integer(8)]]
        );
        assert_eq!(
            query(s, "SELECT id FROM removed ORDER BY seq").unwrap(),
            [4, 3, 2, 1].map(|i| vec![ScalarValue::integer(i)])
        );
    });
}

#[test]
fn routine_metadata_excludes_aggregates_and_windows() {
    with_session(|s| {
        for sql in [
            "SELECT routine_name FROM information_schema.routines WHERE routine_name IN ('sum','row_number')",
            "SELECT specific_name FROM information_schema.parameters WHERE specific_name LIKE 'sum_%'",
        ] {
            assert!(query(s, sql).unwrap().is_empty(), "{sql}");
        }
    });
}

#[test]
fn record_images_compare_non_integer_fields() {
    with_session(|s| {
        query(s, "CREATE TYPE part AS (i int)").unwrap();
        query(s, "CREATE TYPE image AS (p part)").unwrap();
        query(s, "CREATE TYPE bin_image AS (v bytea)").unwrap();
        query(s, "CREATE TYPE uuid_image AS (v uuid)").unwrap();
        query(s, "CREATE TYPE array_image AS (v int[])").unwrap();
        for sql in [
            r"SELECT ROW('\x00'::bytea)::bin_image *< ROW('\xff'::bytea)::bin_image",
            "SELECT ROW('00000000-0000-0000-0000-000000000001'::uuid)::uuid_image *< ROW('00000000-0000-0000-0000-000000000002'::uuid)::uuid_image",
            "SELECT ROW(ARRAY[2])::array_image *< ROW(ARRAY[10])::array_image",
            "SELECT ROW(ROW(1)::part)::image *< ROW(ROW(2)::part)::image",
        ] {
            assert_eq!(query(s, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}")), [vec![ScalarValue::boolean(true)]], "{sql}");
        }
    });
}

#[test]
fn stored_calls_recover_polymorphic_signatures() {
    with_session(|s| {
        for sql in [
            "CREATE FUNCTION head_of(anyarray) RETURNS anyelement LANGUAGE SQL AS 'SELECT $1[1]'",
            "CREATE FUNCTION copy_of(anynonarray) RETURNS anyelement LANGUAGE SQL AS 'SELECT $1'",
            "CREATE FUNCTION choose(anycompatible, anycompatible) RETURNS anycompatible LANGUAGE SQL AS 'SELECT $2'",
            "CREATE FUNCTION to_arr(anyelement) RETURNS anyarray LANGUAGE SQL AS 'SELECT ARRAY[$1]'",
            "CREATE VIEW calls AS SELECT head_of(ARRAY[7]) a, copy_of(3) b, choose(4::smallint, 5) c, to_arr(6) d",
        ] {
            query(s, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
        let rows = query(s, "SELECT a,b,c,d FROM calls").unwrap();
        assert_eq!(&rows[0][..3], &[7, 3, 5].map(ScalarValue::integer));
        assert_eq!(rows[0][3].as_bytes().unwrap(), Some(&b"{6}"[..]));
    });
}

#[test]
fn rolled_back_attributes_cannot_be_assigned_to_a_shorter_variable() {
    with_session(|s| {
        query(s, "CREATE TYPE item AS (i int)").unwrap();
        let error = failure(
            s,
            "DO $$ DECLARE src item; dst item; BEGIN
            dst := ROW(1);
            ALTER TYPE item ADD ATTRIBUTE j int;
            src := ROW(2,3);
            ROLLBACK AND CHAIN;
            dst := src;
        END $$",
        );
        assert_eq!(
            error.state,
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "{error:?}"
        );
    });
}

#[test]
fn sql_routine_rechecks_a_layout_after_exception_rollback() {
    with_session(|s| {
        query(s, "CREATE TYPE item AS (i int)").unwrap();
        query(s, "CREATE FUNCTION cached() RETURNS text LANGUAGE SQL SET search_path=public AS $$ SELECT '(2)'::item::text $$").unwrap();
        query(
            s,
            "DO $$ BEGIN BEGIN
            ALTER TYPE item ALTER ATTRIBUTE i TYPE text;
            PERFORM cached();
            RAISE EXCEPTION 'undo';
            EXCEPTION WHEN raise_exception THEN NULL;
            END; END $$",
        )
        .unwrap();
        assert_eq!(
            query(s, "SELECT cached()").unwrap()[0][0]
                .as_bytes()
                .unwrap(),
            Some(&b"(2)"[..])
        );
    });
}

#[test]
fn infinite_random_bounds_take_precedence_over_ordering() {
    with_session(|s| {
        for sql in [
            "SELECT random('infinity'::date, '2000-01-01'::date)",
            "SELECT random('2000-01-01'::timestamp, '-infinity'::timestamp)",
        ] {
            assert_eq!(
                failure(s, sql).message,
                "lower and upper bounds must be finite"
            );
        }
    });
}

#[test]
fn routine_values_follow_compatible_column_changes_and_scalar_domain_arrays() {
    with_session(|s| {
        query(s, "SELECT ARRAY['a'::information_schema.sql_identifier, 'b'::information_schema.sql_identifier]").unwrap();
        query(s, "CREATE TABLE point_data(x int, label text, y int)").unwrap();
        query(s, "INSERT INTO point_data VALUES (1, 'discard', 2)").unwrap();
        query(
            s,
            "DO $$ DECLARE p point_data; BEGIN
            SELECT * INTO p FROM point_data;
            ALTER TABLE point_data DROP COLUMN label;
            ALTER TABLE point_data ADD COLUMN z int;
            p := t FROM point_data t;
            ASSERT p.x = 1 AND p.y = 2 AND p.z IS NULL;
        END $$",
        )
        .unwrap();
    });
}

#[test]
fn nested_old_records_obey_the_new_field_domain() {
    with_session(|s| {
        query(s, "CREATE DOMAIN blocked AS text CHECK (false)").unwrap();
        query(s, "CREATE TYPE item AS (i int)").unwrap();
        query(s, "CREATE TYPE holder AS (v item)").unwrap();
        for (ty, value) in [
            ("item", "ROW(10)"),
            ("item[]", "ARRAY[ROW(10)]"),
            ("holder", "ROW(ROW(10)::item)"),
        ] {
            let err = failure(
                s,
                &format!(
                    "DO $$ DECLARE v {ty}; BEGIN
                v := {value};
                ALTER TYPE item ALTER ATTRIBUTE i TYPE blocked;
                CREATE TABLE sink (c {ty});
                INSERT INTO sink VALUES (v);
            END $$"
                ),
            );
            assert_eq!(err.state, SqlState::CHECK_VIOLATION, "{ty}: {err:?}");
        }
    });
}

#[test]
fn unsupported_ddl_identifies_the_object_and_feature() {
    with_session(|s| {
        query(s, "CREATE TABLE row_data (i int)").unwrap();
        let error = failure(s, "CREATE TYPE row_range AS RANGE (SUBTYPE = row_data)");
        assert!(error.message.contains("row_data"), "{error:?}");
        query(
            s,
            "CREATE FUNCTION atomic_example() RETURNS int BEGIN ATOMIC SELECT 1; END",
        )
        .unwrap();
        let error = failure(s, "ALTER FUNCTION atomic_example() SECURITY DEFINER");
        assert_eq!(error.state, SqlState::FEATURE_NOT_SUPPORTED, "{error:?}");
    });
}

#[test]
fn assigning_matching_saved_layouts_keeps_field_validation_lazy() {
    with_session(|s| {
        query(s, "CREATE TYPE item AS (i int)").unwrap();
        let error = failure(
            s,
            "DO $$ DECLARE src item; dst item; BEGIN
            src := ROW(4);
            dst := src;
            ALTER TYPE item ALTER ATTRIBUTE i TYPE text;
            dst := src;
            RAISE NOTICE '%', dst;
        END $$",
        );
        assert_eq!(error.state, SqlState::DATUM_VERSION_MISMATCH, "{error:?}");
        assert!(error.context.as_deref().unwrap().contains("at RAISE"));
    });
}
