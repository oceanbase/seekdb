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

use super::{query, Config, Instance, ScalarValue, Session};
use std::sync::Arc;

fn with_tables(test: impl FnOnce(&mut Session)) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    for sql in [
        "CREATE TABLE buyers(id INT PRIMARY KEY, region INT)",
        "CREATE TABLE orders(id INT PRIMARY KEY, region INT, buyer INT)",
        "CREATE INDEX orders_buyer ON orders(buyer)",
        "INSERT INTO buyers VALUES(1,8),(2,9),(3,7)",
        "INSERT INTO orders VALUES(1,8,1),(2,8,1),(3,9,1),(4,NULL,1),(5,9,2),(6,8,NULL)",
    ] {
        query(&mut session, sql).unwrap();
    }
    test(&mut session);
}

fn check(session: &mut Session, sql: &str, expected: &[i32]) {
    let rows = query(session, sql).unwrap_or_else(|e| panic!("{sql} failed: {e:?}"));
    assert_eq!(
        rows,
        expected
            .iter()
            .map(|&n| vec![ScalarValue::integer(n)])
            .collect::<Vec<_>>(),
        "{sql}"
    );
}

#[test]
fn verbose_explain_shows_the_expression_and_residual_filter_on_the_index_scan() {
    with_tables(|session| {
        query(session, "SET enable_seqscan=off").unwrap();
        query(session, "SET enable_bitmapscan=off").unwrap();
        let rows = query(
            session,
            "EXPLAIN (VERBOSE, COSTS OFF) SELECT id + 1 FROM orders WHERE id IN (1) AND id + 2 > 0",
        ).unwrap();
        let lines = rows.iter().map(|row| {
            std::str::from_utf8(row[0].as_bytes().unwrap().unwrap()).unwrap().trim()
        }).collect::<Vec<_>>();
        assert_eq!(lines, [
            "Result",
            "Output: (orders.id + 1)",
            "->  Index Scan using orders_pkey on public.orders",
            "Output: id, region, buyer",
            "Index Cond: (orders.id = 1)",
            "Filter: ((orders.id + 2) > 0)",
        ]);
    });
}

#[test]
fn point_lookup_checks_coverage_and_returns_duplicate_locators() {
    with_tables(|s| {
        check(s, "SELECT id FROM orders WHERE buyer=2", &[5]);
        check(s, "SELECT id FROM orders WHERE 2=buyer", &[5]);
        check(s, "SELECT region FROM orders WHERE buyer=2", &[9]);
        let mut rows = query(s, "SELECT buyer, id, id FROM orders WHERE buyer=1").unwrap();
        rows.sort_by_key(|v| v[1].as_i64().unwrap());
        let int = ScalarValue::integer;
        assert_eq!(
            rows,
            (1..=4)
                .map(|id| vec![int(1), int(id), int(id)])
                .collect::<Vec<_>>()
        );
        check(s, "SELECT id FROM orders WHERE buyer=2147483648", &[]);
    });
}

#[test]
fn append_limits_secondary_index_reads_to_the_remaining_demand() {
    with_tables(|session| {
        for sql in [
            "INSERT INTO orders SELECT i,42,3 FROM generate_series(7,134) s(i)",
            "SET enable_seqscan=off",
            "SET enable_bitmapscan=off",
        ] {
            query(session, sql).unwrap();
        }
        let arm = "SELECT region FROM orders WHERE buyer=3";
        let first = format!("{arm} UNION ALL SELECT 0 LIMIT 1");
        let plan = query(session, &format!("EXPLAIN (COSTS OFF) {first}")).unwrap();
        assert!(plan.iter().any(|row| row[0]
            .as_bytes()
            .unwrap()
            .unwrap()
            .ends_with(b"Index Scan using orders_buyer on orders")));

        // Only one indexed row is needed in either position. Retaining all
        // 128 matches would exceed this budget before delivering the first.
        session.memory = executor::MemoryBudget::new(4096, None);
        check(session, &first, &[42]);
        check(
            session,
            &format!("({arm} LIMIT 1) UNION ALL SELECT 0"),
            &[42, 0],
        );
        check(
            session,
            &format!("SELECT 0 UNION ALL {arm} LIMIT 2"),
            &[0, 42],
        );
        check(
            session,
            &format!("SELECT 0 UNION ALL {arm} LIMIT 2 OFFSET 1"),
            &[42, 42],
        );

        // Cross several index pages without losing or duplicating a locator.
        let expected = (7..=134).chain([0]).collect::<Vec<_>>();
        check(
            session,
            "SELECT id FROM orders WHERE buyer=3 UNION ALL SELECT 0",
            &expected,
        );

        // A streaming consumer must not retain the entire projected arm either.
        let rows = query(
            session,
            "SELECT sum(length(v)) FROM (
                SELECT repeat('x', 512 + id % 2) AS v FROM orders WHERE buyer=3
                UNION ALL SELECT '') u",
        )
        .unwrap();
        assert_eq!(rows, vec![vec![ScalarValue::bigint(128 * 512 + 64)]]);
    });
}

#[test]
fn resumed_index_scan_checks_cancellation_while_rls_hides_matches() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    with_tables(|session| {
        for sql in [
            "INSERT INTO orders SELECT i,42,3 FROM generate_series(7,134) s(i)",
            "CREATE ROLE order_reader",
            "GRANT SELECT ON orders TO order_reader",
            "ALTER TABLE orders ENABLE ROW LEVEL SECURITY",
            "SET ROLE order_reader",
            "SET enable_seqscan=off",
            "SET enable_bitmapscan=off",
        ] {
            query(session, sql).unwrap();
        }
        // Without a permissive policy all 128 matches are hidden in one pull.
        let sql = b"SELECT region FROM orders WHERE buyer=3";
        let parsed = super::super::parse(sql, session.compile_settings()).unwrap();
        let crate::Statement::Select { query: source, .. } = parsed.classify().ok().unwrap() else {
            panic!("expected SELECT")
        };
        let access = session.read_access().unwrap();
        let plan = super::super::compile_read(&access, source, binding::state::Parameters::Simple)
            .unwrap();
        assert!(super::uses_secondary_lookup(&plan));
        let mut cursor =
            executor::QueryExecution::start(plan.into_physical(), vec![], &session.memory);

        // Bypass the session's time-based polling interval.
        let calls = AtomicUsize::new(0);
        let cancel = |_| calls.fetch_add(1, Ordering::Relaxed) >= 12;
        let control = executor::ExecContext::default().with_cancellation_probe(&cancel);
        let error = physical_expr::with_test_context(|eval| cursor.next(&access, control, eval))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&executor::ReadInterruption::Cancelled)
        );
    });
}

#[test]
fn range_rewrites_preserve_nulls_strict_bounds_and_errors() {
    with_tables(|s| {
        check(
            s,
            "SELECT id FROM orders WHERE id >= 1 AND id > 1+1 AND id <= 5 AND id < 5 ORDER BY id",
            &[3, 4],
        );
        check(
            s,
            "SELECT id FROM orders WHERE buyer >= 1 AND buyer > 1",
            &[5],
        );
        check(s, "SELECT id FROM orders WHERE id > 3 AND id < 3", &[]);
        assert!(query(s, "SELECT id FROM orders WHERE id=2147483647+1").is_err());
        query(s, "UPDATE orders SET region=11 WHERE 2 < id AND id < 5").unwrap();
        check(
            s,
            "SELECT id FROM orders WHERE region=11 ORDER BY id",
            &[3, 4],
        );
        query(s, "DELETE FROM orders WHERE id>=3 AND 4>=id").unwrap();
        check(s, "SELECT id FROM orders ORDER BY id", &[1, 2, 5, 6]);
    });
}

#[test]
fn join_search_preserves_on_bindings_and_outer_nulls() {
    with_tables(|s| {
        for sql in [
            "CREATE TABLE regions(id INT PRIMARY KEY, tag INT)",
            "INSERT INTO regions VALUES (9,42)",
            "ANALYZE buyers",
            "ANALYZE orders",
            "ANALYZE regions",
        ] {
            query(s, sql).unwrap();
        }
        for sql in [
            "SELECT b.id,o.id,r.tag FROM buyers b JOIN orders o ON b.id=o.buyer JOIN regions r ON o.region=r.id",
            "SELECT b.id,o.id,r.tag FROM buyers b, orders o, regions r WHERE b.id=o.buyer AND o.region=r.id",
        ] {
            let mut rows = query(s, sql).unwrap();
            rows.sort_by_key(|v| v[1].as_i64().unwrap());
            let int = ScalarValue::integer;
            assert_eq!(rows, vec![vec![int(1), int(3), int(42)], vec![int(2), int(5), int(42)]]);
        }
        check(
            s,
            "SELECT b.id FROM buyers b LEFT JOIN orders o ON b.id=o.buyer WHERE o.id IS NULL",
            &[3],
        );
    });
}

#[test]
fn reordered_slots_retain_residuals_and_output_identity() {
    with_tables(|s| {
        query(s, "CREATE TABLE shipments(id INT PRIMARY KEY, item INT)").unwrap();
        query(s, "INSERT INTO shipments VALUES (11,5),(12,2)").unwrap();
        let sql = "SELECT o.id AS order_id, b.region, s.id AS shipment_id
                   FROM orders o JOIN buyers b ON o.buyer=b.id
                   JOIN shipments s ON o.id=s.item AND 10+1=s.id
                   WHERE b.region=9 ORDER BY o.region";
        let mut origins = Vec::new();
        s.query(sql.as_bytes(), None, false, |columns, _, _| {
            assert_eq!(columns[0].table, b"o");
            assert_eq!(columns[0].name, b"order_id");
            assert_eq!(columns[0].original_name, b"id");
            assert_eq!(columns[2].table, b"s");
            assert_eq!(columns[2].name, b"shipment_id");
            assert_eq!(columns[2].original_name, b"id");
            origins = columns
                .iter()
                .map(|c| (c.original_table.clone(), c.primary_key))
                .collect();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            origins,
            [
                (b"orders".to_vec(), true),
                (b"buyers".to_vec(), false),
                (b"shipments".to_vec(), true)
            ]
        );
        assert_eq!(
            query(s, sql).unwrap(),
            [vec![
                ScalarValue::integer(5),
                ScalarValue::integer(9),
                ScalarValue::integer(11)
            ]]
        );
        assert!(query(s, &sql.replace("b.region=9", "b.region=8"))
            .unwrap()
            .is_empty());
    });
}
