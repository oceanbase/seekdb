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
use executor::plan::{
    Inner, JoinCondition, JoinOutput, Operator, PhysicalPlan, PrimaryKeyOperand, PrimaryKeySelection,
    PrimaryScan, ScanAccess, TableScanOperator,
};
use executor::RowBatch;

#[test]
fn two_activations_of_one_plan_keep_parameters_and_cursors_separate() {
    let plan = postgres_select(b"SELECT id * 2 + 1 FROM sample WHERE id BETWEEN $1 AND $2", 2);
    let reader = PointReader::default();
    let bounds = [ScalarValue::integer(1), ScalarValue::integer(3)];
    plan.execute_test(&bounds, &reader, ExecContext::default(), None, |mut first| {
        assert_eq!(reader.advances.load(Ordering::Relaxed), 0);
        let mut batch = RowBatch::new(NonZeroUsize::MIN);
        assert!(first.read_into(&mut batch)?);
        assert_eq!(batch.rows(), [vec![ScalarValue::integer(3)]]);
        let bounds = [ScalarValue::integer(7), ScalarValue::integer(9)];
        plan.execute_test(&bounds, &reader, ExecContext::default(), None, |mut second| {
            assert_eq!(
                second.next_batch(NonZeroUsize::MIN)?,
                Some(vec![vec![ScalarValue::integer(15)]])
            );
            second.close();
            second.close();
            assert!(second.next_batch(NonZeroUsize::MIN)?.is_none());
            Ok(())
        })?;
        assert_eq!(reader.closed.load(Ordering::Relaxed), 1);
        assert_eq!(batch.rows(), [vec![ScalarValue::integer(3)]]);
        batch.set_required_rows(NonZeroUsize::new(64).unwrap());
        assert!(first.read_into(&mut batch)?);
        assert_eq!(
            batch.rows(),
            [vec![ScalarValue::integer(5)], vec![ScalarValue::integer(7)]]
        );
        assert!(!first.read_into(&mut batch)?);
        assert!(batch.is_empty());
        assert!(!first.read_into(&mut batch)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(reader.closed.load(Ordering::Relaxed), 2);
}

#[test]
fn selective_limit_stops_after_the_last_qualifying_row() {
    let plan = postgres_select(
        b"SELECT id FROM sample WHERE id BETWEEN 1 AND 100 AND id % 3 = 0 LIMIT 2",
        0,
    );
    for demand in [1, 64] {
        let reader = PointReader::default();
        let mut results = Vec::new();
        plan.execute_test(&[], &reader, ExecContext::default(), None, |mut batches| {
            while let Some(rows) = batches.next_batch(NonZeroUsize::new(demand).unwrap())? {
                results.extend(rows);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            results,
            [vec![ScalarValue::integer(3)], vec![ScalarValue::integer(6)]]
        );
        assert_eq!(reader.advances.load(Ordering::Relaxed), 6);
        assert_eq!(reader.closed.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn right_probe_statistics_count_only_executed_rounds() {
    let reader = PointReader::default();
    let scan = Operator::TableScan(TableScanOperator {
        table: (),
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Range {
            lower: PrimaryKeyOperand::Signed(1),
            upper: PrimaryKeyOperand::Signed(3),
        })),
    });
    let join = Operator::NestedLoop {
        outer: Box::new(scan),
        inner: Inner::Table(()),
        probe: Some(scalar::InputSlot(0)),
        condition: JoinCondition {
            predicates: scalar::ExpressionGroup::predicates(Vec::new()),
            lookup: None,
            parent_width: 0,
            lateral: false,
            output: JoinOutput::Matches,
            left_nulls: None,
        },
    };
    let column = ColumnDesc {
        sql_type: Oid::INT4.sql_type(),
        nullable: false,
    };
    let plan = PhysicalPlan::new(join, RowLayout::new(vec![column; 2]));
    let mut statistics = Vec::new();
    scalar::with_test_context(|evaluation| {
        executor::execute_with_statistics(
            &plan,
            &[],
            &reader,
            ExecContext::default(),
            evaluation,
            &mut statistics,
            |mut input| {
                let mut rows = Vec::new();
                while let Some(batch) = input.next_batch(NonZeroUsize::new(2).unwrap())? {
                    rows.extend(batch);
                }
                assert_eq!(rows, [1, 2, 3].map(|id| vec![ScalarValue::integer(id); 2]));
                Ok(())
            },
        )
    })
    .unwrap();
    assert_eq!(
        statistics.iter().map(|s| s.operator).collect::<Vec<_>>(),
        ["NestedLoop", "TableScan", "InnerScan"]
    );
    let edges = statistics
        .iter()
        .map(|stats| (stats.node_id, stats.parent_id, stats.rows))
        .collect::<Vec<_>>();
    assert_eq!(edges, [(0, None, 3), (1, Some(0), 3), (2, Some(0), 3)]);
    for stats in &statistics {
        assert!(stats.first_batch_time.unwrap() <= stats.inclusive_time);
    }
    let inner = statistics[2];
    assert_eq!((inner.pulls, inner.exhausted, inner.early_closes), (6, 3, 0));
    assert_eq!(
        (
            inner.opens,
            inner.rescans,
            inner.batches,
            inner.rows,
            inner.failures
        ),
        (1, 2, 3, 3, 0)
    );
    assert_eq!(reader.closed.load(Ordering::Relaxed), 4);
}

#[test]
fn limited_join_releases_materialized_rows_before_next_append_input() {
    use executor::plan::LimitOperator;
    let reader = PointReader::default();
    let column = ColumnDesc::new(Oid::INT4.sql_type(), false);
    let scan = |first, last| {
        Operator::TableScan(TableScanOperator {
            table: (),
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Range {
                lower: PrimaryKeyOperand::Signed(first),
                upper: PrimaryKeyOperand::Signed(last),
            })),
        })
    };
    let arm = |key| {
        let right = PhysicalPlan::new(scan(1, 64), RowLayout::new(vec![column.clone()]));
        let join = Operator::NestedLoop {
            outer: Box::new(scan(key, key)),
            inner: Inner::Query(Box::new(right)),
            probe: None,
            condition: JoinCondition {
                predicates: scalar::ExpressionGroup::predicates(Vec::new()),
                lookup: None,
                parent_width: 0,
                lateral: false,
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        };
        Operator::Limit(LimitOperator {
            input: Box::new(join),
            count: 1,
            offset: 0,
        })
    };
    let plan = PhysicalPlan::new(
        Operator::Append {
            children: vec![arm(1), arm(2)],
        },
        RowLayout::new(vec![column; 2]),
    );
    // One outer row and one 64-row materialization fit. Two copies do not.
    let run = |capacity| {
        let mut rows = Vec::new();
        let control = ExecContext::default().with_memory_budget_bytes(capacity * size_of::<ScalarValue>());
        scalar::with_test_context(|evaluation| {
            executor::execute(&plan, &[], &reader, control, evaluation, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(2).unwrap())? {
                    rows.extend(batch);
                }
                Ok(())
            })
        })?;
        Ok::<_, StorageError>(rows)
    };
    assert_eq!(run(64), Err(StorageError::MemoryLimit));
    assert_eq!(
        run(65).unwrap(),
        [1, 2].map(|id| vec![ScalarValue::integer(id), ScalarValue::integer(1)])
    );
}
