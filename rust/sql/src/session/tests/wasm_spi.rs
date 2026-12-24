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

//! Nested SPI calls through the same packaged component used by Server.
use super::{query, Config, Instance, Session};
use std::sync::Arc;

fn scalar(session: &mut Session, sql: &str) -> i64 {
    let result = query(session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    result[0][0].as_i64().unwrap().unwrap()
}

#[test]
fn nested_calls_share_the_transaction_and_rollback_before_when() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let config = Arc::new(config);
    let mut observer = Session::new(instance.main.clone(), config.clone(), || false, 2);
    let mut session = Session::new(instance.main, config, || false, 1);
    for sql in [
        "CREATE TABLE audit_wasm(k int PRIMARY KEY)",
        "CREATE FUNCTION nested_write(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO audit_wasm VALUES (v); RETURN v; END $$",
        "CREATE FUNCTION guarded(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM nested_write(v); RAISE EXCEPTION 'undo';
         EXCEPTION WHEN raise_exception THEN
           RETURN (SELECT count(*)::int FROM audit_wasm WHERE k = v);
         END $$",
        "CREATE FUNCTION keep_write(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM nested_write(v);
           RETURN (SELECT count(*)::int FROM audit_wasm WHERE k = v);
         EXCEPTION WHEN unique_violation THEN RETURN -1; END $$",
        "CREATE FUNCTION recursive_sum(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN RETURN CASE WHEN v = 0 THEN 0 ELSE v + recursive_sum(v - 1) END; END $$",
        "CREATE FUNCTION exhaust(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM nested_write(v); LOOP NULL; END LOOP;
         EXCEPTION WHEN others THEN RETURN -1; END $$",
        "CREATE FUNCTION trap_parent(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM exhaust(v); RETURN 0;
         EXCEPTION WHEN others THEN RETURN -2; END $$",
        "CREATE FUNCTION two_scopes(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO audit_wasm VALUES (v);
           BEGIN
             PERFORM nested_write(v+1);
             RAISE EXCEPTION 'undo inner';
           EXCEPTION WHEN raise_exception THEN NULL; END;
           RETURN (SELECT count(*)::int FROM audit_wasm);
         EXCEPTION WHEN others THEN RETURN -1; END $$",
        "BEGIN",
    ] {
        query(&mut session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert_eq!(scalar(&mut session, "SELECT guarded(7)"), 0);
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);
    assert_eq!(scalar(&mut session, "SELECT keep_write(8)"), 1);
    assert_eq!(scalar(&mut session, "SELECT k FROM audit_wasm"), 8);
    assert_eq!(scalar(&mut session, "SELECT keep_write(8)"), -1);
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 1);
    assert_eq!(scalar(&mut observer, "SELECT count(*) FROM audit_wasm"), 0);
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);

    assert_eq!(scalar(&mut session, "SELECT recursive_sum(4)"), 10);
    query(&mut session, "SET statement_timeout='25ms'").unwrap();
    let trap = query(&mut session, "SELECT trap_parent(9)").unwrap_err();
    let report = crate::into_diagnostic(trap).unwrap();
    assert_eq!(
        report.state,
        sql_error::SqlState::QUERY_CANCELED,
        "{report:?}"
    );
    query(&mut session, "RESET statement_timeout").unwrap();
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);
    query(&mut session, "SET statement_timeout='2ms'").unwrap();
    for _ in 0..10 {
        let timeout = query(&mut session, "SELECT exhaust(10)").unwrap_err();
        let report = crate::into_diagnostic(timeout).unwrap();
        assert_eq!(
            report.state,
            sql_error::SqlState::QUERY_CANCELED,
            "{report:?}"
        );
    }
    query(&mut session, "RESET statement_timeout").unwrap();
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);
    assert_eq!(scalar(&mut session, "SELECT two_scopes(11)"), 1);
    assert_eq!(scalar(&mut observer, "SELECT k FROM audit_wasm"), 11);
}

#[test]
fn batches_keep_order_across_sql_and_procedural_rows() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(
        &mut session,
        "CREATE FUNCTION sequence_rows() RETURNS SETOF int LANGUAGE plpgsql AS $$
           BEGIN RETURN NEXT 0;
             RETURN QUERY SELECT i FROM generate_series(1,513) t(i);
             RETURN NEXT NULL;
           END $$",
    )
    .unwrap();
    let rows = query(&mut session, "SELECT * FROM sequence_rows()").unwrap();
    assert_eq!(rows.len(), 515);
    for (i, row) in rows[..514].iter().enumerate() {
        assert_eq!(row[0].as_i64().unwrap(), Some(i as i64));
    }
    assert!(rows[514][0].is_null());
}

#[test]
fn forwarded_results_preserve_diagnostics_and_reject_mismatched_rows() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(
        &mut session,
        "CREATE FUNCTION forwarded() RETURNS SETOF int LANGUAGE plpgsql AS $$
        DECLARE n int;
        BEGIN
          RETURN QUERY SELECT i FROM generate_series(1,3) t(i);
          GET DIAGNOSTICS n = ROW_COUNT;
          RETURN NEXT n;
          RETURN QUERY SELECT 42 WHERE false;
          GET DIAGNOSTICS n = ROW_COUNT;
          RETURN NEXT n;
          RETURN QUERY EXECUTE 'SELECT 7';
        END $$",
    )
    .unwrap();
    let rows = query(&mut session, "SELECT * FROM forwarded()").unwrap();
    let values: Vec<_> = rows
        .iter()
        .map(|row| row[0].as_i64().unwrap().unwrap())
        .collect();
    assert_eq!(values, [1, 2, 3, 3, 0, 7]);

    query(
        &mut session,
        "CREATE FUNCTION wrong_result() RETURNS SETOF int LANGUAGE plpgsql AS $$
        BEGIN RETURN QUERY SELECT 'x'::text; END $$",
    )
    .unwrap();
    let error = query(&mut session, "SELECT * FROM wrong_result()").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::DATATYPE_MISMATCH
    );
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM forwarded()"), 6);
}

#[test]
fn table_results_mix_forwarded_and_generated_columns() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(
        &mut session,
        "CREATE FUNCTION pairs(n int) RETURNS TABLE (v int, cnt int) LANGUAGE plpgsql AS $$
        BEGIN
          v := n; cnt := -1;
          RETURN NEXT;
          RETURN QUERY SELECT g, g*10 FROM generate_series(1,n) s(g);
          GET DIAGNOSTICS cnt = ROW_COUNT;
          IF FOUND THEN RETURN NEXT; END IF;
        END $$",
    )
    .unwrap();
    let rows = query(&mut session, "SELECT * FROM pairs(2)").unwrap();
    let values: Vec<Vec<_>> = rows
        .iter()
        .map(|row| row.iter().map(|v| v.as_i64().unwrap().unwrap()).collect())
        .collect();
    assert_eq!(values, [[2, -1], [1, 10], [2, 20], [2, 2]]);
}

#[test]
fn scalar_rows_start_with_fresh_locals_after_success_and_failure() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(
        &mut session,
        "CREATE FUNCTION row_local(v int) RETURNS int LANGUAGE plpgsql AS $$
        DECLARE x int := 10;
        BEGIN
            IF v = 0 THEN RAISE EXCEPTION 'zero'; END IF;
            x := x + v;
            RETURN x;
        END $$",
    )
    .unwrap();
    let sum = "SELECT sum(row_local(i)) FROM generate_series(1,20) t(i)";
    assert_eq!(scalar(&mut session, sum), 410);
    let error = query(
        &mut session,
        "SELECT sum(row_local(i)) FROM generate_series(-3,0) t(i)",
    )
    .unwrap_err();
    assert_eq!(crate::into_diagnostic(error).unwrap().message, "zero");
    assert_eq!(scalar(&mut session, sum), 410);
}
