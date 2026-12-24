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
use executor::plan::{ExpressionGroup, InputSlot, PhysicalExpr, PhysicalExprKind};
use executor::plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator, PhysicalPlan, Projection,
};
use executor::{MemoryBudget, PlanMetrics, QueryExecution, RowBatch};
use std::sync::Arc;

#[test]
fn two_activations_of_one_plan_keep_parameters_and_cursors_separate() {
    let plan = postgres_select(
        b"SELECT id * 2 + 1 FROM sample WHERE id BETWEEN $1 AND $2",
        2,
    );
    let reader = PointReader::default();
    let bounds = [ScalarValue::integer(1), ScalarValue::integer(3)];
    plan.execute_test(
        &bounds,
        &reader,
        ExecContext::default(),
        None,
        |mut first| {
            assert_eq!(reader.advances.load(Ordering::Relaxed), 0);
            let mut batch = RowBatch::new(NonZeroUsize::MIN);
            first.read_into(&mut batch)?;
            assert_eq!(batch.rows(), [vec![ScalarValue::integer(3)]]);

            let bounds = [ScalarValue::integer(7), ScalarValue::integer(9)];
            plan.execute_test(
                &bounds,
                &reader,
                ExecContext::default(),
                None,
                |mut second| {
                    let mut other = RowBatch::new(NonZeroUsize::MIN);
                    second.read_into(&mut other)?;
                    assert_eq!(other.rows(), [vec![ScalarValue::integer(15)]]);
                    second.close();
                    second.close();
                    second.read_into(&mut other)?;
                    assert!(other.is_empty());
                    Ok(())
                },
            )?;
            assert_eq!(reader.closed.load(Ordering::Relaxed), 1);
            assert_eq!(batch.rows(), [vec![ScalarValue::integer(3)]]);

            batch.set_required_rows(NonZeroUsize::new(64).unwrap());
            first.read_into(&mut batch)?;
            assert_eq!(
                batch.rows(),
                [vec![ScalarValue::integer(5)], vec![ScalarValue::integer(7)]]
            );
            first.read_into(&mut batch)?;
            assert!(batch.is_empty());
            let advances = reader.advances.load(Ordering::Relaxed);
            first.read_into(&mut batch)?;
            assert!(batch.is_empty());
            assert_eq!(reader.advances.load(Ordering::Relaxed), advances);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(reader.closed.load(Ordering::Relaxed), 2);
}

#[test]
fn failed_projection_discards_previous_and_partial_rows_and_closes_the_stream() {
    let plan = postgres_select(
        b"SELECT 10 / (id - 3) FROM sample WHERE id BETWEEN 1 AND 5",
        0,
    );
    let reader = PointReader::default();
    plan.execute_test(&[], &reader, ExecContext::default(), None, |mut batches| {
        let mut batch = RowBatch::new(NonZeroUsize::MIN);
        batches.read_into(&mut batch)?;
        assert_eq!(batch.rows(), [vec![ScalarValue::integer(-5)]]);

        // Row 2 succeeds, then row 3 fails in the same request.
        batch.set_required_rows(NonZeroUsize::new(4).unwrap());
        assert_eq!(batches.read_into(&mut batch), Err(StorageError::Storage));
        assert!(batch.is_empty());
        let advances = reader.advances.load(Ordering::Relaxed);
        batches.read_into(&mut batch)?;
        assert!(batch.is_empty());
        assert_eq!(reader.advances.load(Ordering::Relaxed), advances);
        Ok(())
    })
    .unwrap();
    assert_eq!(reader.closed.load(Ordering::Relaxed), 1);
}

#[test]
fn append_respects_demand_inside_the_active_arm() {
    let plan = postgres_select(
        b"SELECT 10 / (id - 2) FROM sample WHERE id BETWEEN 1 AND 3 UNION ALL SELECT 7",
        0,
    );
    plan.execute_test(
        &[],
        &PointReader::default(),
        ExecContext::default(),
        None,
        |mut batches| {
            let mut output = RowBatch::new(NonZeroUsize::MIN);
            batches.read_into(&mut output)?;
            assert_eq!(output.rows(), [vec![ScalarValue::integer(-10)]]);
            assert_eq!(batches.read_into(&mut output), Err(StorageError::Storage));
            assert!(output.is_empty());
            Ok(())
        },
    )
    .unwrap();
}

#[test]
fn append_reuses_the_scalar_budget_after_each_arm() {
    let plan = postgres_select(
        b"SELECT (SELECT $1::int) FROM (VALUES (1), (2)) AS a(id)
          UNION ALL
          SELECT (SELECT $2::int) FROM (VALUES (3), (4)) AS b(id)",
        2,
    );
    // Each arm needs one scalar across pulls. Two live results would exceed the limit.
    let run = |bytes| {
        let control = ExecContext::default().with_memory_budget_bytes(bytes);
        let mut rows = Vec::new();
        plan.execute_test(
            &[ScalarValue::integer(7), ScalarValue::integer(9)],
            &PointReader::default(),
            control,
            None,
            |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                    rows.extend(batch);
                }
                Ok(())
            },
        )?;
        Ok(rows)
    };
    let slot = size_of::<ScalarValue>();
    assert_eq!(run(slot - 1), Err(StorageError::MemoryLimit));
    assert_eq!(
        run(slot).unwrap(),
        [7, 7, 9, 9].map(|id| vec![ScalarValue::integer(id)])
    );
}

#[test]
fn append_delivers_an_ordinary_batch_before_a_diagnostic_arm() {
    let plan = postgres_select(
        b"SELECT id FROM sample WHERE id BETWEEN 1 AND 3
          UNION ALL
          SELECT 1 / (id - 1) FROM sample WHERE id BETWEEN 1 AND 2 AND id % 2 = 1",
        0,
    );
    let reader = PointReader::default();
    plan.execute_test(&[], &reader, ExecContext::default(), None, |mut batches| {
        let mut batch = RowBatch::new(NonZeroUsize::new(64).unwrap());
        batches.read_into(&mut batch)?;
        assert_eq!(batch.len(), 3);
        let first = batch.take_rows();
        assert_eq!(reader.closed.load(Ordering::Relaxed), 1);
        assert_eq!(batches.read_into(&mut batch), Err(StorageError::Storage));
        assert!(batch.is_empty());
        assert_eq!(first, [1, 2, 3].map(|id| vec![ScalarValue::integer(id)]));
        Ok(())
    })
    .unwrap();
}

fn int4(value: i32) -> Arc<PhysicalExpr> {
    PhysicalExpr::constant(ScalarValue::integer(value), Oid::INT4.sql_type())
}

fn int4_layout(width: usize) -> RowLayout {
    RowLayout::new(vec![ColumnDesc::new(Oid::INT4.sql_type(), false); width])
}

fn join_condition(lateral: bool, predicates: Vec<Arc<PhysicalExpr>>) -> JoinCondition<(), ()> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: Vec::new(),
        lateral,
        parent_width: 0,
        predicates: ExpressionGroup::predicates(predicates),
        output: JoinOutput::Matches,
        left_nulls: None,
    }
}

#[test]
fn right_probe_statistics_count_only_executed_non_null_keys() {
    let null = PhysicalExpr::constant(ScalarValue::NULL, Oid::INT4.sql_type());
    let outer = Operator::Values {
        rows: [int4(1), null, int4(3), int4(7)]
            .into_iter()
            .map(|key| ExpressionGroup::values(vec![key]))
            .collect(),
    };
    let plan = PhysicalPlan {
        root: Operator::Join {
            outer: Box::new(outer),
            inner: Inner::Table(()),
            method: JoinMethod::NestedLoop {
                probe: Some(InputSlot(0)),
            },
            condition: join_condition(false, vec![]),
        },
        output: int4_layout(2),
    };
    for stop_early in [true, false] {
        let metrics = PlanMetrics::default();
        let reader = PointReader::default();
        let control = ExecContext::default().with_metrics(&metrics);
        let mut rows = Vec::new();
        executor::expression::with_test_context(|eval| {
            executor::execute(&plan, &[], &reader, control, eval, |mut batches| {
                let mut batch = RowBatch::new(NonZeroUsize::MIN);
                loop {
                    batches.read_into(&mut batch)?;
                    if batch.is_empty() {
                        break;
                    }
                    rows.extend(batch.take_rows());
                    if stop_early {
                        break;
                    }
                }
                Ok(())
            })
        })
        .unwrap();
        let expected = [1, 3, 7].map(|id| vec![ScalarValue::integer(id); 2]);
        let count = if stop_early { 1 } else { 3 };
        assert_eq!(rows, expected[..count]);
        let probes = metrics.get(&plan.root).unwrap().probes.unwrap();
        assert_eq!((probes.loops, probes.rows), (count as u64, count as u64));
        assert_eq!(reader.closed.load(Ordering::Relaxed), count);
    }
}

#[test]
fn cursor_rescans_lateral_input_and_checks_all_predicates_before_prefix_projection() {
    let outer = Operator::Values {
        rows: [1, 2, 3]
            .map(|key| ExpressionGroup::values(vec![int4(key)]))
            .into(),
    };
    // The final column holds the current outer binding. It is visible to ON
    // predicates but must be dropped before the client sees the joined row.
    let binding = PhysicalExpr::try_new(
        PhysicalExprKind::OuterInput(InputSlot(0)),
        Oid::INT4.sql_type(),
    )
    .unwrap();
    let inner = PhysicalPlan {
        root: Operator::Values {
            rows: [1, 2, 3, 4]
                .map(|value| ExpressionGroup::values(vec![int4(value), binding.clone()]))
                .into(),
        },
        output: int4_layout(2),
    };
    let input = |slot| PhysicalExpr::input(InputSlot(slot), Oid::INT4.sql_type());
    let greater = |left, right| {
        PhysicalExpr::try_new(
            executor::expression::test_call(procedure::INT4GT, [left, right]),
            Oid::BOOL.sql_type(),
        )
        .unwrap()
    };
    let join = Operator::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(inner)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: join_condition(
            true,
            vec![greater(input(1), input(2)), greater(int4(4), input(1))],
        ),
    };
    let plan = PhysicalPlan {
        root: Operator::Projection {
            input: Box::new(join),
            expressions: Projection::Prefix(2),
        },
        output: int4_layout(2),
    };
    let reader = PointReader::default();
    let mut cursor = QueryExecution::start(plan, vec![], &MemoryBudget::default());
    executor::expression::with_test_context(|eval| {
        let mut next = || cursor.next(&reader, ExecContext::default(), eval).unwrap();
        for (left, right) in [(1, 2), (1, 3), (2, 3)] {
            assert_eq!(
                next(),
                Some(vec![
                    ScalarValue::integer(left),
                    ScalarValue::integer(right)
                ])
            );
        }
        assert_eq!(next(), None);
        assert_eq!(next(), None);
    });
}
