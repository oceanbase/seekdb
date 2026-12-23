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

use super::*;
use crate::select::{analyze_select, SelectPurpose};
use sql_function::test_support;
use sql_types::postgres::routines::Volatility;

/// Replace a bound zero-argument int4 call with one whose only effect is to
/// count executions. It does not read the session or install a catalog row.
fn counting_query(source: &[u8]) -> crate::CompiledQuery<(), ()> {
    fn install(expression: &mut query::Expr) {
        if let query::Expr::Call {
            function: query::Function::Procedure(procedure),
            ..
        } = expression
        {
            if procedure.oid == procedure::PG_BACKEND_PID {
                procedure.oid = test_support::VOLATILE_TICK;
                procedure.volatility = Volatility::Volatile;
            }
        }
        expression.for_each_child_mut(install);
    }

    let bounds = StackBounds {
        low: 0,
        high: usize::MAX,
    };
    let parsed = crate::statement::parse_postgres(source, bounds, Default::default())
        .unwrap_or_else(|_| panic!("parse {}", String::from_utf8_lossy(source)));
    let Statement::Select { query, .. } = parsed.classify().unwrap() else {
        panic!("SELECT")
    };
    let directory = tempfile::tempdir().unwrap();
    let rows = crate::RowDirectory::open(directory.path(), true).unwrap();
    let metadata = kv::KVStore::open(directory.path().join("kv")).unwrap();
    let store = rows.start(kv_api::Store::new(metadata), Default::default()).unwrap();
    store.initialize().unwrap();
    let snapshot = store.engine().snapshot(None).unwrap();
    let resolver = store.catalog().unwrap().resolver(&snapshot);
    let mut analyzed = analyze_select(
        resolver,
        b"test",
        query,
        SelectPurpose::Execute(binding::state::Parameters::Simple),
        || Ok(LocalCatalog),
    )
    .unwrap();
    for entry in &mut analyzed.query.projection {
        install(&mut entry.expression);
    }
    for key in &mut analyzed.query.order {
        install(&mut key.expression);
    }
    analyzed.plan(resolver).unwrap()
}

fn execute(plan: &crate::CompiledQuery<(), ()>) -> Vec<Vec<ScalarValue>> {
    let mut rows = Vec::new();
    plan.execute_test(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        None,
        |mut batches| {
            while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                rows.extend(batch);
            }
            Ok(())
        },
    )
    .unwrap();
    rows
}

#[test]
fn output_dependencies_determine_how_often_volatile_calls_run() {
    for (columns, order, limit, calls, expected) in [
        ("pg_backend_pid() AS x", "ORDER BY id DESC", 1, 1, vec![1]),
        ("pg_backend_pid() AS x", "ORDER BY x DESC", 1, 2, vec![2]),
        ("pg_backend_pid() AS x", "ORDER BY 1", 1, 2, vec![1]),
        (
            "pg_backend_pid() AS x",
            "ORDER BY pg_backend_pid()",
            1,
            2,
            vec![1],
        ),
        (
            "pg_backend_pid() AS x, pg_backend_pid() AS x",
            "ORDER BY x",
            1,
            3,
            vec![1, 3],
        ),
        (
            "pg_backend_pid(), row_number() OVER (ORDER BY pg_backend_pid())",
            "",
            1,
            3,
            vec![3, 1],
        ),
        ("pg_backend_pid() AS x", "ORDER BY x", 0, 0, vec![]),
        ("pg_backend_pid() AS x", "", 1, 1, vec![1]),
        ("DISTINCT pg_backend_pid() AS x", "", 1, 2, vec![1]),
        (
            "pg_backend_pid()+1,pg_backend_pid()+1",
            "ORDER BY id",
            1,
            2,
            vec![2, 3],
        ),
        ("nullif(pg_backend_pid(),0)", "ORDER BY id", 1, 1, vec![1]),
        (
            "coalesce(42,pg_backend_pid())",
            "ORDER BY id",
            1,
            0,
            vec![42],
        ),
    ] {
        let source =
            format!("SELECT {columns} FROM sample WHERE id BETWEEN 1 AND 2 {order} LIMIT {limit}");
        let plan = counting_query(source.as_bytes());
        for _ in 0..2 {
            test_support::reset_counts();
            let rows = execute(&plan);
            assert_eq!(test_support::ticks(), calls, "{source}");
            assert_eq!(rows.len(), limit, "{source}");
            let output: Vec<_> = rows
                .iter()
                .flatten()
                .map(|value| value.as_i64().unwrap().unwrap())
                .collect();
            assert_eq!(output, expected, "{source}");
        }
    }
}

#[test]
fn output_errors_follow_the_consumer_of_the_expression() {
    let output = postgres_select(
        b"SELECT 1/(id-1) AS x FROM sample WHERE id BETWEEN 1 AND 2 ORDER BY id DESC LIMIT 1",
        0,
    );
    assert_eq!(execute(&output), [vec![ScalarValue::integer(1)]]);
    let key = postgres_select(
        b"SELECT 1/(id-1) AS x FROM sample WHERE id BETWEEN 1 AND 2 ORDER BY x LIMIT 1",
        0,
    );
    let result = key.execute_test(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        None,
        |mut batches| {
            batches.next_batch(NonZeroUsize::MIN)?;
            Ok(())
        },
    );
    assert_eq!(result, Err(StorageError::Storage));
}
