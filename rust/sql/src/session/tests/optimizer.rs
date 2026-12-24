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
