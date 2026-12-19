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

use crate::memory::{row_bytes, MemoryBudget, Reservation};
use crate::plan::{JoinCondition, JoinOutput};
use crate::state::{Counters, OperatorState, OuterBindings, RowBatch, State};
use crate::{MemoryLimit, ReadInterruption};
use scalar::{Error, EvalContext, ExpressionWorkspace};
use std::num::NonZeroUsize;
use values::ScalarValue;

struct Predicate<'a> {
    counters: Counters<'a>,
    condition: &'a JoinCondition,
    parameters: &'a [ScalarValue],
    eval: EvalContext<'a>,
    workspace: ExpressionWorkspace,
}

impl Predicate<'_> {
    // ON sees the enclosing query's prefix followed by the two local inputs.
    // Keep unmatched candidates borrowed until the complete predicate succeeds.
    fn accepts(
        &self,
        parent: OuterBindings<'_>,
        left: &[ScalarValue],
        right: &[ScalarValue],
    ) -> Result<bool, Error> {
        let eval = EvalContext {
            outer: parent,
            ..self.eval
        };
        let prefix = parent
            .unwrap_or_default()
            .get(..self.condition.parent_width)
            .ok_or(Error::MissingInput)?;
        let accepted = self.condition.predicates.matches_with_input(
            |slot, declaration| {
                let value = if slot.0 < prefix.len() {
                    &prefix[slot.0]
                } else if slot.0 - prefix.len() < left.len() {
                    &left[slot.0 - prefix.len()]
                } else {
                    right
                        .get(slot.0 - prefix.len() - left.len())
                        .ok_or(Error::MissingInput)?
                };
                Ok(value.view(declaration)?)
            },
            self.parameters,
            eval,
            &self.workspace,
        )?;
        if !accepted {
            self.counters.record(|stats| stats.filtered += 1);
        }
        Ok(accepted)
    }
}

enum RightPhase {
    Load,
    Probe,
    Drain,
}

/// RIGHT and FULL joins identify each right row by position. Duplicate
/// values and NULLs each need their own match bit until the final drain.
struct PreservedRight<'a> {
    left_width: usize,
    rows: Vec<(Vec<ScalarValue>, bool)>,
    memory: Reservation<'a>,
    phase: RightPhase,
    position: usize,
}

impl PreservedRight<'_> {
    fn load<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        input: &mut State<'_, E>,
        batch: &mut RowBatch,
    ) -> Result<(), E> {
        input.rescan()?;
        loop {
            input.next_batch(batch, None)?;
            if batch.is_empty() {
                self.phase = RightPhase::Probe;
                return Ok(());
            }
            for row in batch.rows_mut() {
                self.memory
                    .grow(row_bytes(row).saturating_add(size_of::<(Vec<ScalarValue>, bool)>()))?;
                self.rows.push((std::mem::take(row), false));
            }
        }
    }

    fn drain<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
        &mut self,
        output: &mut RowBatch,
        predicate: &Predicate<'_>,
    ) -> Result<(), E> {
        self.phase = RightPhase::Drain;
        while let Some((row, matched)) = self.rows.get(self.position) {
            predicate.eval.control.check()?;
            self.position += 1;
            if !matched {
                predicate.counters.record(|stats| stats.null_extended += 1);
                output.write_row(|target| {
                    target.resize(self.left_width, ScalarValue::NULL);
                    target.extend_from_slice(row);
                    Ok(())
                })?;
                if output.len() == output.required_rows().get() {
                    return Ok(());
                }
            }
        }
        self.release_rows()?;
        Ok(())
    }

    fn release_rows(&mut self) -> Result<(), MemoryLimit> {
        self.rows = Vec::new();
        self.position = 0;
        self.memory.resize(0)
    }
}

struct HeldRow {
    bindings: Option<Vec<ScalarValue>>,
    row: Vec<ScalarValue>,
    matched: bool,
}

pub(crate) struct NestedLoopJoinState<'a, E> {
    outer: State<'a, E>,
    inner: State<'a, E>,
    predicate: Predicate<'a>,
    held: Option<HeldRow>,
    memory: Reservation<'a>,
    preserved: Option<PreservedRight<'a>>,
    batch: RowBatch,
}

impl<'a, E> NestedLoopJoinState<'a, E> {
    pub(crate) fn new(
        outer: State<'a, E>,
        inner: State<'a, E>,
        condition: &'a JoinCondition,
        parameters: &'a [ScalarValue],
        eval: EvalContext<'a>,
        memory: &'a MemoryBudget,
    ) -> Self {
        Self {
            outer,
            inner,
            predicate: Predicate {
                counters: Counters::default(),
                condition,
                parameters,
                eval,
                workspace: condition.predicates.workspace(),
            },
            held: None,
            memory: memory.reserve(),
            preserved: condition.left_nulls.map(|left_width| PreservedRight {
                left_width,
                rows: Vec::new(),
                memory: memory.reserve(),
                phase: RightPhase::Load,
                position: 0,
            }),
            batch: RowBatch::new(NonZeroUsize::MIN),
        }
    }

    pub(crate) fn with_counters(mut self, counters: Counters<'a>) -> Self {
        self.predicate.counters = counters;
        self
    }

    fn finish_outer(&mut self, output: &mut RowBatch) -> Result<(), MemoryLimit> {
        let HeldRow { mut row, matched, .. } = self.held.take().unwrap();
        self.memory.resize(0)?;
        if !matched {
            match self.predicate.condition.output {
                JoinOutput::Matches => return Ok(()),
                JoinOutput::PreserveLeft { null_width } => {
                    self.predicate.counters.record(|stats| stats.null_extended += 1);
                    row.resize(row.len() + null_width, ScalarValue::NULL);
                }
                JoinOutput::Anti => {}
            }
            output.push(row);
        }
        Ok(())
    }
}

impl<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> OperatorState<E>
    for NestedLoopJoinState<'_, E>
{
    fn next_batch(&mut self, output: &mut RowBatch, parent: OuterBindings<'_>) -> Result<(), E> {
        let anti = self.predicate.condition.output == JoinOutput::Anti;
        let limit = output.required_rows();
        if let Some(right) = &mut self.preserved {
            if anti {
                return Err(Error::InvalidProgram.into());
            }
            match right.phase {
                RightPhase::Load => {
                    self.batch.set_required_rows(limit);
                    right.load(&mut self.inner, &mut self.batch)?;
                }
                RightPhase::Probe => {}
                RightPhase::Drain => return right.drain(output, &self.predicate),
            }
        }
        while output.len() < limit.get() {
            if self.held.is_none() {
                self.batch.set_required_rows(NonZeroUsize::MIN);
                self.outer.next_batch(&mut self.batch, parent)?;
                if self.batch.is_empty() {
                    if let Some(right) = &mut self.preserved {
                        return right.drain(output, &self.predicate);
                    }
                    return Ok(());
                }
                let row = std::mem::take(&mut self.batch.rows_mut()[0]);
                if let Some(right) = &self.preserved {
                    if row.len() != right.left_width {
                        return Err(Error::InvalidRow.into());
                    }
                } else {
                    self.inner.rebind()?;
                }
                let condition = self.predicate.condition;
                let bindings = if condition.lateral && condition.parent_width != 0 {
                    let prefix = parent
                        .unwrap_or_default()
                        .get(..condition.parent_width)
                        .ok_or(Error::MissingInput)?;
                    Some([prefix, row.as_slice()].concat())
                } else {
                    None
                };
                self.memory
                    .resize(row_bytes(&row).saturating_add(bindings.as_ref().map_or(0, row_bytes)))?;
                self.held = Some(HeldRow {
                    bindings,
                    row,
                    matched: false,
                });
            }

            let left = self.held.as_mut().unwrap();
            if let Some(right) = &mut self.preserved {
                while let Some((row, matched)) = right.rows.get_mut(right.position) {
                    self.predicate.eval.control.check()?;
                    right.position += 1;
                    if self.predicate.accepts(parent, &left.row, row)? {
                        left.matched = true;
                        *matched = true;
                        output.write_row(|target| {
                            target.extend_from_slice(&left.row);
                            target.extend_from_slice(row);
                            Ok(())
                        })?;
                        if output.len() == limit.get() {
                            return Ok(());
                        }
                    }
                }
                right.position = 0;
                self.finish_outer(output)?;
            } else {
                // One outer row owns the whole input batch. Anti joins stop at the first match.
                self.batch
                    .set_required_rows(if anti { NonZeroUsize::MIN } else { limit });
                self.inner.next_batch(
                    &mut self.batch,
                    Some(left.bindings.as_deref().unwrap_or(&left.row)),
                )?;
                if self.batch.is_empty() {
                    self.finish_outer(output)?;
                } else {
                    for row in self.batch.rows_mut() {
                        if self.predicate.accepts(parent, &left.row, row)? {
                            left.matched = true;
                            if anti {
                                break;
                            }
                            output.write_row(|target| {
                                target.extend_from_slice(&left.row);
                                target.append(row);
                                Ok(())
                            })?;
                        }
                    }
                    self.batch.clear();
                    if anti && left.matched {
                        self.inner.rebind()?;
                        self.finish_outer(output)?;
                    }
                }
                if !output.is_empty() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.held = None;
        self.batch.clear();
        self.memory.resize(0)?;
        if let Some(right) = &mut self.preserved {
            right.release_rows()?;
            right.phase = RightPhase::Load;
        }
        // Discard the old cursor now. Opening the next one requires a new outer row.
        self.inner.rescan()?;
        self.outer.rescan()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scalar::{ExpressionGroup, InputSlot, PhysicalExpr};
    use sql_types::{postgres::builtins::procedure, Oid};

    #[derive(Debug)]
    struct TestError;

    impl From<Error> for TestError {
        fn from(_: Error) -> Self {
            Self
        }
    }
    impl From<MemoryLimit> for TestError {
        fn from(_: MemoryLimit) -> Self {
            Self
        }
    }
    impl From<ReadInterruption> for TestError {
        fn from(_: ReadInterruption) -> Self {
            Self
        }
    }

    struct Rows {
        values: Vec<ScalarValue>,
        position: usize,
    }

    fn rows(values: &[Option<i64>]) -> State<'static, TestError> {
        State::new(Rows {
            values: values
                .iter()
                .map(|v| v.map_or(ScalarValue::NULL, ScalarValue::bigint))
                .collect(),
            position: 0,
        })
    }

    impl OperatorState<TestError> for Rows {
        fn next_batch(&mut self, output: &mut RowBatch, _: OuterBindings<'_>) -> Result<(), TestError> {
            for value in self.values[self.position..]
                .iter()
                .take(output.required_rows().get())
            {
                output.push(vec![value.clone()]);
                self.position += 1;
            }
            Ok(())
        }

        fn rescan(&mut self) -> Result<(), TestError> {
            self.position = 0;
            Ok(())
        }
    }

    struct Probe(i64);

    impl OperatorState<TestError> for Probe {
        fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), TestError> {
            let end = match outer.unwrap()[0].as_i64().unwrap() {
                Some(1) => 5,
                None | Some(2) => 0,
                Some(3) => 3,
                _ => panic!(),
            };
            for index in (self.0..end).take(output.required_rows().get()) {
                output.push(vec![ScalarValue::bigint(index)]);
                self.0 += 1;
            }
            Ok(())
        }

        fn rescan(&mut self) -> Result<(), TestError> {
            self.0 = 0;
            Ok(())
        }
    }

    fn condition(output: JoinOutput) -> JoinCondition {
        JoinCondition {
            lateral: false,
            parent_width: 0,
            lookup: None,
            predicates: ExpressionGroup::predicates(Vec::new()),
            output,
            left_nulls: None,
        }
    }

    #[test]
    fn preserves_both_cursors_across_short_and_full_batches() {
        scalar::with_test_context(|eval| {
            let memory = MemoryBudget::new(1 << 16, None);
            let condition = condition(JoinOutput::Matches);
            let outer = rows(&[None, Some(1), Some(2), Some(3)]);
            let mut join = State::new(NestedLoopJoinState::new(
                outer,
                State::new(Probe(0)),
                &condition,
                &[],
                eval,
                &memory,
            ));
            let mut batch = RowBatch::new(NonZeroUsize::MIN);
            join.next_batch(&mut batch, None).unwrap();
            assert_eq!(
                batch.rows(),
                [vec![ScalarValue::bigint(1), ScalarValue::bigint(0)]]
            );
            join.rescan().unwrap();
            let mut result = Vec::new();
            for limit in [2, 1, 3, 1, 4] {
                batch.set_required_rows(NonZeroUsize::new(limit).unwrap());
                join.next_batch(&mut batch, None).unwrap();
                assert!((1..=limit).contains(&batch.len()));
                for row in batch.rows() {
                    assert_eq!(row.len(), 2);
                    result.push((
                        row[0].as_i64().unwrap().unwrap(),
                        row[1].as_i64().unwrap().unwrap(),
                    ));
                }
            }
            join.next_batch(&mut batch, None).unwrap();
            assert!(batch.is_empty());
            assert_eq!(
                result,
                [(1, 0), (1, 1), (1, 2), (1, 3), (1, 4), (3, 0), (3, 1), (3, 2)]
            );
        });
    }

    fn equality(left: usize, right: usize) -> ExpressionGroup {
        let input = |slot| PhysicalExpr::input(InputSlot(slot), Oid::INT8.sql_type());
        let predicate = PhysicalExpr::try_new(
            scalar::test_call(procedure::INT8EQ, [input(left), input(right)]),
            Oid::BOOL.sql_type(),
        )
        .unwrap();
        ExpressionGroup::predicates(vec![predicate])
    }

    #[test]
    fn full_join_resets_match_bits_and_drain_position_for_a_new_parent() {
        scalar::with_test_context(|eval| {
            let memory = MemoryBudget::new(1 << 16, None);
            let mut condition = condition(JoinOutput::PreserveLeft { null_width: 1 });
            condition.left_nulls = Some(1);
            condition.parent_width = 1;
            condition.predicates = equality(0, 2);
            let mut join = State::new(NestedLoopJoinState::new(
                rows(&[Some(7)]),
                rows(&[Some(1), Some(1), None]),
                &condition,
                &[],
                eval,
                &memory,
            ));
            let value = ScalarValue::bigint;
            let null = ScalarValue::NULL;
            let mut batch = RowBatch::new(NonZeroUsize::MIN);
            for right in [value(1), value(1), null.clone()] {
                join.next_batch(&mut batch, Some(&[value(1)])).unwrap();
                let left = if right.is_null() { null.clone() } else { value(7) };
                assert_eq!(batch.rows(), [vec![left, right]]);
            }
            join.rescan().unwrap();
            for expected in [
                vec![value(7), null.clone()],
                vec![null.clone(), value(1)],
                vec![null.clone(), value(1)],
                vec![null.clone(), null],
            ] {
                join.next_batch(&mut batch, Some(&[value(2)])).unwrap();
                assert_eq!(batch.rows(), [expected]);
            }
            join.next_batch(&mut batch, Some(&[value(2)])).unwrap();
            assert!(batch.is_empty());
        });
    }

    #[test]
    fn empty_left_skips_probes_but_right_join_drains_duplicates_after_rescan() {
        scalar::with_test_context(|eval| {
            let memory = MemoryBudget::new(1 << 16, None);
            let condition = condition(JoinOutput::Matches);
            let mut batch = RowBatch::new(NonZeroUsize::MIN);
            let mut inner = State::new(NestedLoopJoinState::new(
                rows(&[]),
                State::new(Probe(0)),
                &condition,
                &[],
                eval,
                &memory,
            ));
            inner.next_batch(&mut batch, None).unwrap();
            assert!(batch.is_empty());
            drop(inner);

            let right = JoinCondition {
                left_nulls: Some(1),
                ..condition
            };
            let mut join = State::new(NestedLoopJoinState::new(
                rows(&[]),
                rows(&[None, Some(8), Some(8)]),
                &right,
                &[],
                eval,
                &memory,
            ));
            join.next_batch(&mut batch, None).unwrap();
            assert_eq!(batch.rows(), [vec![ScalarValue::NULL, ScalarValue::NULL]]);
            join.rescan().unwrap();
            batch.set_required_rows(NonZeroUsize::new(4).unwrap());
            join.next_batch(&mut batch, None).unwrap();
            let expected = [ScalarValue::NULL, ScalarValue::bigint(8), ScalarValue::bigint(8)];
            assert_eq!(batch.rows(), expected.map(|v| vec![ScalarValue::NULL, v]));
            join.next_batch(&mut batch, None).unwrap();
            assert!(batch.is_empty());
        });
    }

    #[test]
    fn anti_and_left_joins_consider_only_rows_passing_on() {
        scalar::with_test_context(|eval| {
            let memory = MemoryBudget::new(1 << 16, None);
            let value = ScalarValue::bigint;
            for output in [JoinOutput::Anti, JoinOutput::PreserveLeft { null_width: 1 }] {
                let mut condition = condition(output);
                condition.predicates = equality(0, 1);
                let mut join = State::new(NestedLoopJoinState::new(
                    rows(&[Some(2), Some(3)]),
                    rows(&[Some(1), Some(2)]),
                    &condition,
                    &[],
                    eval,
                    &memory,
                ));
                let mut batch = RowBatch::new(NonZeroUsize::MIN);
                join.next_batch(&mut batch, None).unwrap();
                if output == JoinOutput::Anti {
                    assert_eq!(batch.rows(), [vec![value(3)]]);
                } else {
                    assert_eq!(batch.rows(), [vec![value(2), value(2)]]);
                    join.next_batch(&mut batch, None).unwrap();
                    assert_eq!(batch.rows(), [vec![value(3), ScalarValue::NULL]]);
                }
                join.next_batch(&mut batch, None).unwrap();
                assert!(batch.is_empty());
            }
        });
    }
}
