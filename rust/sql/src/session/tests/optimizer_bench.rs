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

use super::optimizer::explain;
use super::{query, Config, Instance, Session};
use std::{hint::black_box, sync::Arc, time::Instant};

#[test]
#[ignore = "release benchmark, run serially"]
fn compare_paths() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut s = Session::new(instance.main.clone(), config, || false, 1);
    for stmt in [
        "CREATE TABLE buyers(id INT PRIMARY KEY, region INT)",
        "CREATE TABLE orders(id INT PRIMARY KEY, buyer INT, region INT, grp INT, code INT)",
        "CREATE TABLE tiny(id INT PRIMARY KEY, buyer INT)",
        "INSERT INTO tiny VALUES(1,1),(2,1),(3,1),(4,2),(5,1),(6,2)",
    ] {
        query(&mut s, stmt).unwrap();
    }
    for (name, n) in [("buyers", 500), ("orders", 10000)] {
        for start in (1..=n).step_by(200) {
            let rows = (start..=(start + 199).min(n))
                .map(|i| {
                    let b = (i - 1) % 500 + 1;
                    if name == "buyers" {
                        format!("({i},{})", i % 7)
                    } else {
                        format!("({i},{b},{},{},{})", b % 7, i32::from(i <= 9000), i + 10000)
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            query(&mut s, &format!("INSERT INTO {name} VALUES {rows}")).unwrap();
        }
    }
    for stmt in [
        "CREATE INDEX orders_grp ON orders(grp)",
        "CREATE INDEX orders_buyer ON orders(buyer)",
        "CREATE UNIQUE INDEX orders_code ON orders(code)",
        "CREATE INDEX tiny_buyer ON tiny(buyer)",
        "ANALYZE orders",
        "ANALYZE buyers",
        "ANALYZE tiny",
    ] {
        query(&mut s, stmt).unwrap_or_else(|e| panic!("{stmt}: {e:?}"));
    }
    let cases: Vec<(&str,&str,Vec<i64>)> = vec![
        ("pk","SELECT buyer FROM orders WHERE id=9997",vec![497]),
        ("pk_sort","SELECT buyer FROM orders WHERE id=9997 ORDER BY region DESC",vec![497]),
        ("fold","SELECT buyer FROM orders WHERE id=9900+97",vec![497]),
        ("bounds","SELECT id FROM orders WHERE id BETWEEN 1 AND 10000 AND id>9980 ORDER BY id LIMIT 5",(9981..=9985).collect()),
        ("unique","SELECT id FROM orders WHERE grp=1 AND code=18997",vec![8997]),
        ("probe","SELECT o.id FROM buyers b JOIN orders o ON b.region=o.region AND b.id=o.buyer WHERE b.id=497 ORDER BY o.id",(0..20).map(|j|j*500+497).collect()),
        ("point_join","SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer WHERE o.id=9997",vec![497]),
        ("analyze_join","SELECT o.id FROM orders o JOIN buyers b ON o.id=b.id ORDER BY o.id",(1..=500).collect()),
        ("tiny","SELECT id FROM tiny WHERE buyer=2 ORDER BY id",vec![4,6]),
        ("sparse","SELECT id FROM orders WHERE id BETWEEN 1 AND 10000 AND buyer=497 ORDER BY id",(0..20).map(|j|j*500+497).collect()),
        ("skew","SELECT id FROM orders WHERE id BETWEEN 1 AND 10000 AND grp=1 ORDER BY id",(1..=9000).collect()),
        ("unique_sort","SELECT id FROM orders WHERE code=18997 ORDER BY region DESC",vec![8997]),
        ("distinct_pk","SELECT DISTINCT id FROM orders WHERE id<=1000",(1..=1000).collect()),
        ("redundant","SELECT id FROM orders WHERE region>0 AND region>2 AND region>4 AND region>5 ORDER BY id LIMIT 5",vec![6,13,20,27,34]),
        ("inferred","SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer JOIN tiny t ON t.buyer=o.buyer WHERE t.buyer=2",vec![2;40]),
        ("covered","SELECT id FROM orders WHERE buyer=497 ORDER BY id LIMIT 5",(0..5).map(|j|j*500+497).collect()),
        ("full","SELECT id FROM orders WHERE region=88",vec![]),
    ];
    let queries: Vec<_> = cases.iter().map(|(_, sql, _)| *sql).collect();
    for (name, sql, expected) in cases {
        let run =
            |s: &mut Session| query(s, black_box(sql)).unwrap_or_else(|e| panic!("{name} {e:?}"));
        let plan = explain(&mut s, sql);
        let paths = plan
            .lines()
            .map(str::trim)
            .filter(|l| l.contains(" on ") && !l.starts_with("Filter"))
            .collect::<Vec<_>>()
            .join(" / ");
        println!("PLAN|{name}|{paths}");
        let mut result = run(&mut s);
        if name == "distinct_pk" { result.sort_unstable_by_key(|row| row[0].as_i64().unwrap()); }
        assert_eq!(result.len(), expected.len(), "{name}");
        for (row, n) in result.iter().zip(&expected) {
            assert_eq!(row[0].as_i64().unwrap(), Some(*n), "{name}");
        }
        for _ in 0..2 {
            black_box(run(&mut s));
        }
        let start = Instant::now();
        black_box(run(&mut s));
        let repeat = (4000 / start.elapsed().as_micros().max(1)).clamp(1, 80);
        let mut samples = vec![];
        for _ in 0..9 {
            let start = Instant::now();
            for _ in 0..repeat {
                black_box(run(&mut s));
            }
            samples.push(start.elapsed().as_nanos() as f64 / 1000. / repeat as f64);
        }
        println!("BENCH|{name}|{}|{repeat}|{samples:?}", expected.len());
    }

    for _ in 0..11 {
        let start = Instant::now();
        for sql in &queries {
            black_box(query(&mut s, black_box(sql)).unwrap());
        }
        let elapsed = start.elapsed();
        let plan_start = Instant::now();
        for _ in 0..20 {
            for sql in &queries {
                let parsed =
                    super::super::parse(black_box(sql.as_bytes()), s.compile_settings()).unwrap();
                let crate::Statement::Select { query: source, .. } =
                    parsed.classify().ok().unwrap()
                else {
                    unreachable!()
                };
                let access = s.read_access().unwrap();
                black_box(
                    super::super::compile_read(&access, source, crate::catalog::Parameters::Simple)
                        .unwrap(),
                );
            }
        }
        println!(
            "ROUND|{}|{}",
            elapsed.as_nanos(),
            plan_start.elapsed().as_nanos() / 20
        );
    }
}
