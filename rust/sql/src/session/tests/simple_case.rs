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

use super::{database, query, Config, Instance, Session};
use crate::system_view::text;
use sql_types::{
    postgres::builtins::{procedure, OPERATORS},
    Oid,
};
use std::sync::Arc;
use values::ScalarValue;

#[test]
fn simple_case_reuses_the_selector_and_stops_at_the_first_match() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let mut run = |sql| query(&mut session, sql).unwrap();

    assert_eq!(
        run("SELECT CASE 1 WHEN 1 THEN 2 ELSE 3 END"),
        [vec![ScalarValue::integer(2)]]
    );
    assert_eq!(
        run(
            "SELECT CASE 1 WHEN NULL THEN 1/0 WHEN 1 THEN 4 WHEN 1/0 THEN 1 ELSE 1/0 END,
                    CASE NULL::int4 WHEN NULL THEN 1 END,
                    CASE 'abc' WHEN 'abc' THEN 5 END"
        ),
        [vec![
            ScalarValue::integer(4),
            ScalarValue::NULL,
            ScalarValue::integer(5)
        ]]
    );
    assert_eq!(
        run("SELECT CASE set_config('application_name', current_setting('application_name') || 'x', false)
                    WHEN 'no' THEN 1 / (length(current_setting('application_name')) - 1)
                    WHEN 'x' THEN 1 ELSE 1 / (length(current_setting('application_name')) - 1) END"),
        [vec![ScalarValue::integer(1)]]
    );
    assert_eq!(
        run("SELECT current_setting('application_name')"),
        [vec![text("x")]]
    );
    // Evaluate the selector once. The unused ELSE arm has no side effects.
    assert_eq!(
        run("SELECT CASE set_config('application_name', 'y', false)
                    WHEN 'y' THEN 1 ELSE 1/0 END"),
        [vec![ScalarValue::integer(1)]]
    );
    assert_eq!(run("SELECT current_setting('application_name')"), [vec![text("y")]]);
    // A failure in the selected arm must roll back the selector's change.
    let error = query(&mut session, "SELECT CASE set_config('application_name', 'z', false)
                    WHEN 'never' THEN 1 ELSE 1/0 END").unwrap_err();
    assert_eq!(crate::into_diagnostic(error).unwrap().state, sql_error::SqlState::DIVISION_BY_ZERO);
    assert_eq!(query(&mut session, "SELECT current_setting('application_name')").unwrap(), [vec![text("y")]]);
    let error = query(
        &mut session,
        "SELECT CASE NULL::int4 WHEN 1/0 THEN 1 ELSE 2 END",
    )
    .unwrap_err();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::DIVISION_BY_ZERO
    );
}

#[test]
fn simple_case_infers_one_selector_type_across_multiple_when_arms() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let sql = b"SELECT CASE $1 WHEN 1 THEN 10 WHEN 2::int8 THEN 20 ELSE 30 END";
    let error = session.describe_prepared(sql, &[]).err().unwrap();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::UNDEFINED_FUNCTION
    );
    let inferred = session
        .describe_prepared(
            b"SELECT CASE $1 WHEN 'one' THEN 1 WHEN 'two' THEN 2 END",
            &[],
        )
        .unwrap().unwrap();
    assert_eq!(inferred.parameters, [Some(Oid::TEXT.sql_type())]);
    let prepared = session
        .describe_prepared(sql, &[Some(Oid::INT4.sql_type())])
        .unwrap().unwrap();
    assert_eq!(prepared.parameters, [Some(Oid::INT4.sql_type())]);
    for (input, expected) in [(1, 10), (2, 20), (3, 30)] {
        let mut rows = Vec::new();
        let parameters = [ScalarValue::integer(input)];
        session
            .query(sql, Some((&prepared, &parameters)), false, |_, batch, _| {
                rows.extend(batch);
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [vec![ScalarValue::integer(expected)]]);
    }
}

#[test]
fn case_binds_when_before_then_and_validates_unknown_comparison_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let description = session
        .describe_prepared(b"SELECT CASE 1 WHEN $1 THEN $1::text ELSE 'other' END", &[])
        .unwrap().unwrap();
    assert_eq!(description.parameters, [Some(Oid::INT4.sql_type())]);
    for sql in [
        "SELECT CASE 1 WHEN 'bad' THEN 0 WHEN false THEN 1 END",
        "SELECT NULLIF('invalid', 1)",
        "SELECT NULLIF(true, '3')",
    ] {
        let error = session.describe_prepared(sql.as_bytes(), &[]).err().unwrap();
        assert_eq!(crate::into_diagnostic(error).unwrap().state,
            sql_error::SqlState::INVALID_TEXT_REPRESENTATION, "{sql}");
    }
}

#[test]
fn case_planning_keeps_bound_conditions_local_to_each_execution() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let sql = b"SELECT CASE WHEN $1 THEN 7 ELSE 1/0 END";
    let prepared = session.describe_prepared(sql, &[]).unwrap().unwrap();
    for condition in [true, false, true] {
        let mut rows = Vec::new();
        let parameters = [ScalarValue::boolean(condition)];
        let result = session.query(sql, Some((&prepared, &parameters)), false, |_, batch, _| {
            rows.extend(batch);
            Ok(())
        });
        if condition {
            result.unwrap();
            assert_eq!(rows, [vec![ScalarValue::integer(7)]]);
        } else {
            let error = result.err().unwrap();
            assert_eq!(crate::into_diagnostic(error).unwrap().state,
                sql_error::SqlState::DIVISION_BY_ZERO);
        }
    }
}

#[test]
fn simple_case_resolves_cross_type_equality_per_when_arm() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    let sql = "SELECT CASE 2 WHEN 3::int8 THEN 1 WHEN 2 THEN 2 ELSE 3 END";
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let transaction = session.active.as_ref().unwrap();
    let operator = OPERATORS
        .iter()
        .find(|operator| operator.procedure.oid == procedure::INT48EQ)
        .unwrap();
    database(engine)
        .edit(
            &engine.catalog_transaction(transaction),
            &engine.catalog_snapshot(transaction).unwrap(),
        )
        .replace_operator_procedure_for_test(operator.oid, procedure::INT48LT)
        .unwrap();
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
}

#[test]
fn conditionals_evaluate_only_selected_arms() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE inputs(k int PRIMARY KEY, i int)").unwrap();
    assert!(query(&mut session, "SELECT CASE WHEN i+1=2 THEN 1 ELSE 1/0 END
        FROM (SELECT 1 AS i FROM inputs) d").unwrap().is_empty());
    assert_eq!(
        query(&mut session, "SELECT CASE WHEN i IN (1,2) THEN i ELSE 1/0 END FROM (VALUES(1)) v(i)").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    assert_eq!(
        query(&mut session, "SELECT CASE WHEN EXISTS(SELECT 1 FROM inputs ORDER BY count(*))
            AND NOT EXISTS(SELECT 1/0 FROM inputs LIMIT NULL::bigint) THEN 1 ELSE 0 END").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    query(&mut session, "INSERT INTO inputs VALUES (1, 1)").unwrap();
    query(&mut session, "CREATE TABLE missing_input (i int)").unwrap();
    assert_eq!(
        query(&mut session, "SELECT COALESCE(d.x, 1/0),
            CASE WHEN d.x IS NOT NULL THEN 1 ELSE 1/0 END
            FROM (SELECT k AS x FROM inputs) d LEFT JOIN missing_input ON false").unwrap(),
        [vec![ScalarValue::integer(1); 2]]
    );
    assert!(query(&mut session, "SELECT 1 FROM inputs WHERE CASE WHEN k IS NULL THEN 1/0=1 ELSE false END").unwrap().is_empty());
    assert_eq!(
        query(&mut session, "SELECT COALESCE(NOT NOT (i IS NULL),1/0=0) FROM inputs").unwrap(),
        [vec![ScalarValue::boolean(false)]]
    );
    assert_eq!(
        query(&mut session, "SELECT COALESCE(x,1/0), COALESCE(NULLIF(k,NULL),1/0),
            CASE WHEN TIME 'now'=LOCALTIME AND TIMETZ 'now'=CURRENT_TIME THEN 1 ELSE 0 END
            FROM (SELECT k, COALESCE(i,2) AS x FROM inputs) s").unwrap(),
        [vec![ScalarValue::integer(1); 3]]
    );
    assert_eq!(
        query(&mut session, "SELECT COALESCE(NULL, k, 1/0) FROM inputs").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    query(&mut session, "CREATE FUNCTION ident_int(int) RETURNS int IMMUTABLE LANGUAGE SQL AS 'SELECT $1'").unwrap();
    assert_eq!(
        query(&mut session, "SELECT CASE WHEN ident_int(1)=1 THEN i ELSE 1/0 END,
            CASE WHEN false THEN (SELECT 1/0) ELSE i END, COALESCE(1,(SELECT 1/0)) FROM inputs").unwrap(),
        [vec![ScalarValue::integer(1); 3]]
    );
    for sql in [
        "SELECT i FROM inputs WHERE i<0 AND 1/0=1",
        "SELECT 1/0 FROM inputs WHERE false",
        "SELECT COALESCE(i, (SELECT 1/0)) FROM inputs WHERE false",
    ] {
        assert!(query(&mut session, sql).unwrap().is_empty(), "{sql}");
    }
    for sql in [
        "SELECT a.i FROM inputs a JOIN inputs b ON COALESCE(a.i,1/0)=b.i",
        "SELECT COALESCE(i, 1/0) FROM inputs",
    ] {
        assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(1)]], "{sql}");
    }
    assert_eq!(
        query(&mut session, "SELECT i > 100 AND 1/0 = 1, i IN (i, 1/0),
            COALESCE((i=1) IS DISTINCT FROM true,1/0=0) FROM inputs").unwrap(),
        [vec![ScalarValue::boolean(false), ScalarValue::boolean(true), ScalarValue::boolean(false)]]
    );
    for sql in [
        "SELECT CASE WHEN i = 1 THEN 1/0 ELSE 0 END FROM inputs",
        "SELECT COALESCE(NULLIF(i,1), 1/0) FROM inputs",
        "SELECT i IN (0, 1/0) FROM inputs",
        "SELECT COALESCE(d.x, 1/0) FROM inputs LEFT JOIN (SELECT k AS x FROM inputs) d ON false",
    ] {
        let error = query(&mut session, sql).unwrap_err();
        assert_eq!(crate::into_diagnostic(error).unwrap().state,
            sql_error::SqlState::DIVISION_BY_ZERO, "{sql}");
    }
    let error = query(&mut session,
        "SELECT CASE WHEN 1 = 0 THEN 7 ELSE 9223372036854775807 + 1 END").unwrap_err();
    assert_eq!(crate::into_diagnostic(error).unwrap().state, sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    let sql = b"SELECT COALESCE($1::int, 1/0) FROM inputs";
    let prepared = session.describe_prepared(sql, &[]).unwrap().unwrap();
    for value in [ScalarValue::integer(4), ScalarValue::NULL, ScalarValue::integer(7)] {
        let mut rows = Vec::new();
        let result = session.query(sql, Some((&prepared, std::slice::from_ref(&value))), false, |_, batch, _| {
            rows.extend(batch);
            Ok(())
        });
        if value.is_null() {
            let error = result.err().unwrap();
            assert_eq!(crate::into_diagnostic(error).unwrap().state, sql_error::SqlState::DIVISION_BY_ZERO);
        } else {
            result.unwrap();
            assert_eq!(rows, [vec![value]]);
        }
    }
}


#[test]
fn temporal_literals_survive_prepared_rebinding() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "SET TIME ZONE 'Asia/Shanghai'").unwrap();
    query(&mut session, "SET datestyle = 'ISO, DMY'").unwrap();
    let sql = b"SELECT TIMETZ '10:00'=TIMETZ '10:00+08', DATE '31/01/2024'=DATE '2024-01-31'";
    let prepared = session.describe_prepared(sql, &[]).unwrap().unwrap();
    query(&mut session, "SET TIME ZONE 'UTC'").unwrap();
    query(&mut session, "SET datestyle = 'ISO, MDY'").unwrap();
    for path in ["public", "pg_catalog"] {
        query(&mut session, &format!("SET search_path = {path}")).unwrap();
        let mut rows = Vec::new();
        session.query(sql, Some((&prepared, &[])), false, |_, batch, _| {
            rows.extend(batch);
            Ok(())
        }).unwrap();
        assert_eq!(rows, [vec![ScalarValue::boolean(true); 2]]);
    }
}

#[test]
fn prepared_insert_rejects_a_replaced_target_before_writing() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let create = "CREATE TABLE events (id int)";
    let sql = b"INSERT INTO events VALUES ($1)";
    query(&mut session, create).unwrap();
    let old = session.describe_prepared(sql, &[]).unwrap().unwrap();
    query(&mut session, "DROP TABLE events").unwrap();
    query(&mut session, create).unwrap();
    let values = [ScalarValue::integer(7)];
    for _ in 0..2 {
        let err = session.query(sql, Some((&old, &values)), false, |_, _, _| Ok(())).err().unwrap();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::FEATURE_NOT_SUPPORTED);
        assert!(query(&mut session, "SELECT id FROM events").unwrap().is_empty());
    }
    let new = session.describe_prepared(sql, &[]).unwrap().unwrap();
    session.query(sql, Some((&new, &values)), false, |_, _, _| Ok(())).unwrap();
    assert_eq!(query(&mut session, "SELECT id FROM events").unwrap(), [values.to_vec()]);
}

#[test]
fn prepared_explain_and_writable_ctes_check_targets_before_execution() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    for (statement, target, rows) in [
        ("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
          INSERT INTO events(id) VALUES (1)", "events", 1),
        ("WITH w AS (INSERT INTO events(id) VALUES (1) RETURNING id) SELECT * FROM w", "events", 1),
        ("WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<2),
          w AS (INSERT INTO events(id) SELECT i FROM r RETURNING id) SELECT * FROM w", "events", 2),
        ("WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<2),
          w AS (INSERT INTO events(id) SELECT i FROM r RETURNING id)
          INSERT INTO copies(id) SELECT id FROM w", "copies", 2),
    ] {
        query(&mut session, "CREATE TABLE events(id int)").unwrap();
        query(&mut session, "CREATE TABLE copies(id int)").unwrap();
        let sql = statement.as_bytes();
        let old = session.describe_prepared(sql, &[]).unwrap().unwrap();
        query(&mut session, &format!("ALTER TABLE {target} ADD COLUMN tag text")).unwrap();
        for _ in 0..2 {
            let err = session.query(sql, Some((&old, &[])), false, |_, _, _| Ok(())).err().unwrap();
            assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::FEATURE_NOT_SUPPORTED);
            assert!(query(&mut session, "SELECT id FROM events").unwrap().is_empty());
            assert!(query(&mut session, "SELECT id FROM copies").unwrap().is_empty());
        }
        let fresh = session.describe_prepared(sql, &[]).unwrap().unwrap();
        session.query(sql, Some((&fresh, &[])), false, |_, _, _| Ok(())).unwrap();
        assert_eq!(query(&mut session, "SELECT id FROM events").unwrap().len(), rows);
        assert_eq!(query(&mut session, "SELECT id FROM copies").unwrap().len(), if target == "copies" { rows } else { 0 });
        query(&mut session, "DROP TABLE events").unwrap();
        query(&mut session, "DROP TABLE copies").unwrap();
    }
}

#[test]
fn deparsed_timestamptz_array_preserves_instants_across_time_zones() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "SET TIME ZONE 'Asia/Shanghai'").unwrap();
    query(&mut session, r#"CREATE VIEW v AS SELECT '{"2024-02-01 00:00:00",NULL}'::timestamptz[] AS a"#).unwrap();
    query(&mut session, "SET TIME ZONE 'America/New_York'").unwrap();
    let rows = query(&mut session, "SELECT pg_get_viewdef('v'::regclass)").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    query(&mut session, "SET TIME ZONE 'UTC'").unwrap();
    let check = format!("SELECT a[1] = TIMESTAMPTZ '2024-01-31 16:00+00', a[2] IS NULL FROM ({}) x",
        sql.trim().trim_end_matches(';'));
    assert_eq!(query(&mut session, &check).unwrap(), [vec![ScalarValue::boolean(true); 2]]);
}

#[test]
fn explain_execute_of_a_writable_recursive_cte_checks_both_targets() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE src(i int)").unwrap();
    query(&mut session, "CREATE TABLE dst(i int)").unwrap();
    query(&mut session, "CREATE SEQUENCE attempts").unwrap();
    query(&mut session, "PREPARE p(int) AS WITH RECURSIVE
        r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<$1),
        w AS (INSERT INTO src SELECT nextval('attempts') FROM r RETURNING i),
        d AS (INSERT INTO dst(i) SELECT i FROM w RETURNING i)
        SELECT * FROM d").unwrap();
    let analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) EXECUTE p(2)";
    query(&mut session, "EXPLAIN EXECUTE p(2)").unwrap();
    assert!(query(&mut session, "SELECT i FROM src").unwrap().is_empty());
    query(&mut session, analyze).unwrap();
    query(&mut session, "ALTER TABLE dst ADD COLUMN extra int").unwrap();
    for sql in [analyze, "EXECUTE p(2)"] {
        let err = query(&mut session, sql).unwrap_err();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::FEATURE_NOT_SUPPORTED);
    }
    for table in ["src", "dst"] {
        assert_eq!(query(&mut session, &format!("SELECT i FROM {table} ORDER BY i")).unwrap(),
            [vec![ScalarValue::integer(1)], vec![ScalarValue::integer(2)]]);
    }
    assert_eq!(query(&mut session, "SELECT nextval('attempts')").unwrap(), [vec![ScalarValue::bigint(3)]]);
}

#[test]
fn prepared_write_checks_main_target_before_materializing_reads() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "CREATE SEQUENCE calls").unwrap();
    for source in [
        "WITH r(i) AS MATERIALIZED (SELECT nextval('calls')::int)",
        "WITH RECURSIVE r(i) AS (SELECT nextval('calls')::int UNION ALL SELECT i+1 FROM r WHERE i<2)",
    ] {
        query(&mut session, "CREATE TABLE target(i int)").unwrap();
        query(&mut session, &format!("PREPARE p AS {source} INSERT INTO target(i) SELECT i FROM r")).unwrap();
        query(&mut session, "ALTER TABLE target ADD COLUMN b int").unwrap();
        let analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) EXECUTE p";
        for sql in ["EXECUTE p", "EXECUTE p", analyze] {
            let err = query(&mut session, sql).unwrap_err();
            assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::FEATURE_NOT_SUPPORTED);
        }
        assert!(query(&mut session, "SELECT i FROM target").unwrap().is_empty());
        query(&mut session, "DROP TABLE target").unwrap();
        let err = query(&mut session, analyze).unwrap_err();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::UNDEFINED_TABLE);
        query(&mut session, "DEALLOCATE p").unwrap();
    }
    assert_eq!(query(&mut session, "SELECT nextval('calls')").unwrap(), [vec![ScalarValue::bigint(1)]]);
}
