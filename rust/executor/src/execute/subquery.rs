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
use crate::memory::Reservation;
use crate::plan::TableScanOperator;
use crate::plan::{Inner, ProbeKind, Projection, ScalarProbe, SubqueryTest};
use scalar::{ExpressionGroup, ExpressionWorkspace, InputSlot};
use std::cell::RefCell;

struct ProbeState<'a, E> {
    input: Option<RefCell<State<'a, E>>>,
    membership: OnceCell<Option<inner::IntegerKeys<'a>>>,
    lookup: OnceCell<Option<inner::FirstRows<'a>>>,
    constant: OnceCell<(ScalarValue, Reservation<'a>)>,
    value: OnceCell<Result<ScalarValue, E>>,
}

struct ScalarApplyState<'a, R: StatementReader> {
    counters: Counters<'a>,
    child: State<'a, R::Error>,
    pending: RowBatch,
    probes: &'a [ScalarProbe<R::Table, R::Index>],
    states: Vec<ProbeState<'a, R::Error>>,
    projection: Option<Project<'a>>,
    filters: Option<(&'a ExpressionGroup, ExpressionWorkspace)>,
    reader: &'a R,
    control: ExecContext<'a>,
    evaluation: Evaluation<'a>,
    memory: &'a MemoryBudget,
}

impl<'a, 'p, R: StatementReader> StateFactory<'a, '_, 'p, R> {
    pub(super) fn apply(
        &mut self,
        outer: &'p Operator<R::Table, R::Index>,
        probes: &'p [ScalarProbe<R::Table, R::Index>],
        projection: Option<&'p Projection>,
        filters: Option<&'p ExpressionGroup>,
        slots: Option<&'p [usize]>,
    ) -> Result<State<'a, R::Error>, R::Error> {
        let child = self.build(outer, slots)?;
        let mut states = Vec::with_capacity(probes.len());
        for probe in probes {
            let input = match probe.kind {
                ProbeKind::IntegerExists { .. } | ProbeKind::FirstInteger { .. } => None,
                _ => Some(RefCell::new(self.build(&probe.input, None)?)),
            };
            states.push(ProbeState {
                input,
                membership: OnceCell::new(),
                lookup: OnceCell::new(),
                constant: OnceCell::new(),
                value: OnceCell::new(),
            });
        }
        Ok(State::new(ScalarApplyState {
            counters: self.current,
            child,
            pending: RowBatch::new(NonZeroUsize::MIN),
            probes,
            states,
            projection: projection.map(Project::new),
            filters: filters.map(|f| (f, f.workspace())),
            reader: self.reader,
            control: self.control,
            evaluation: self.evaluation,
            memory: self.memory,
        }))
    }

    pub(super) fn subquery_filter(
        &self,
        child: State<'a, R::Error>,
        inner: &'p Inner<R::Table, R::Index>,
        predicates: &'p ExpressionGroup,
        test: &'p SubqueryTest,
    ) -> State<'a, R::Error> {
        State::new(SubqueryFilterState {
            counters: self.current,
            child,
            inner,
            predicates,
            workspace: match test {
                SubqueryTest::Exists { .. } => predicates.workspace(),
                SubqueryTest::Quantified { comparison, .. } => {
                    ExpressionWorkspace::for_groups([predicates, comparison].into_iter())
                }
            },
            test,
            reader: self.reader,
            evaluation: self.evaluation,
            control: self.control,
            memory: self.memory,
            storage: None,
            keys: None,
            decision: None,
        })
    }
}

impl<R: StatementReader> OperatorState<R::Error> for ScalarApplyState<'_, R> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), R::Error> {
        let eval = self.evaluation.bind(outer);
        let params = self.evaluation.parameters;
        let reader = self.reader;
        let control = self.control;
        let memory = self.memory;
        let probes = self.probes;
        self.pending.set_required_rows(output.required_rows());
        loop {
            self.child.next_batch(&mut self.pending, outer)?;
            if self.pending.is_empty() {
                return Ok(());
            }
            for left in self.pending.rows() {
                // Memoization is per row, except for explicitly independent probes.
                for state in &mut self.states {
                    state.value.take();
                }
                let get = |slot: usize| -> Result<&ScalarValue, Error> {
                    if let Some(value) = left.get(slot) {
                        return Ok(value);
                    }
                    let index = slot - left.len();
                    let state = self.states.get(index).ok_or(Error::MissingInput)?;
                    if let Some((value, _)) = state.constant.get() {
                        return Ok(value);
                    }
                    let value = state.value.get_or_init(|| {
                        let parent = left
                            .get(probes[index].outer_skip..)
                            .ok_or(scalar::Error::MissingInput)?;
                        if let crate::plan::ProbeKind::FirstInteger { key, inner, output } =
                            &probes[index].kind
                        {
                            let Operator::TableScan(TableScanOperator { table, .. }) = &probes[index].input
                            else {
                                return Err(R::invalid_row());
                            };
                            return inner::first_integer(
                                &state.lookup,
                                reader,
                                table,
                                || key.evaluate_with_values(parent, params, eval),
                                *inner,
                                *output,
                                control,
                                memory,
                            );
                        }
                        if let crate::plan::ProbeKind::IntegerExists { outer, inner } = probes[index].kind {
                            let Operator::TableScan(TableScanOperator { table, .. }) = &probes[index].input
                            else {
                                return Err(R::invalid_row());
                            };
                            return inner::exists(
                                &state.membership,
                                reader,
                                table,
                                parent.get(outer.0),
                                inner,
                                control,
                                memory,
                            );
                        }
                        let mut input = state.input.as_ref().ok_or_else(R::invalid_row)?.borrow_mut();
                        let value = evaluate_probe(&mut input, &probes[index].kind, parent, control, memory)?;
                        if probes[index].independent {
                            let mut reservation = memory.reserve();
                            reservation.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
                            state.constant.get_or_init(|| (value.clone(), reservation));
                        }
                        Ok(value)
                    });
                    value.as_ref().map_err(|_| Error::InvalidRow)
                };
                let row = (|| -> Result<_, Error> {
                    if let Some((filters, workspace)) = &self.filters {
                        if !filters.matches_with_input(
                            |slot, ty| Ok(get(slot.0)?.view(ty)?),
                            params,
                            eval,
                            workspace,
                        )? {
                            self.counters.record(|stats| stats.filtered += 1);
                            return Ok(None);
                        }
                    }
                    match &self.projection {
                        Some(project) => project.project_slots(get, params, eval).map(Some),
                        None => (0..left.len() + probes.len())
                            .map(|slot| get(slot).cloned())
                            .collect::<Result<Vec<_>, _>>()
                            .map(Some),
                    }
                })();
                if row.is_err() {
                    for state in &mut self.states {
                        if let Some(Err(error)) = state.value.take() {
                            return Err(error);
                        }
                    }
                }
                if let Some(row) = row? {
                    output.push(row);
                }
            }
            if !output.is_empty() {
                return Ok(());
            }
        }
    }
    fn rescan(&mut self) -> Result<(), R::Error> {
        self.pending.clear();
        for state in &mut self.states {
            state.value.take();
        }
        self.child.rescan()
    }
}

fn evaluate_probe<E: From<Error> + From<ReadInterruption> + From<crate::MemoryLimit>>(
    input: &mut State<'_, E>,
    kind: &ProbeKind,
    parent: &[ScalarValue],
    control: ExecContext<'_>,
    memory: &MemoryBudget,
) -> Result<ScalarValue, E> {
    input.rescan()?;
    let mut batch = RowBatch::new(NonZeroUsize::MIN);
    let mut result = None;
    let mut elements = Vec::new();
    let mut reservation = memory.reserve();
    loop {
        input.next_batch(&mut batch, Some(parent))?;
        if matches!(kind, ProbeKind::Exists) {
            input.rescan()?;
            return Ok(ScalarValue::bigint((!batch.is_empty()).into()));
        }
        if batch.is_empty() {
            break;
        }
        for right in batch.rows_mut() {
            control.check()?;
            let value = right.pop().ok_or(scalar::Error::InvalidRow)?;
            if matches!(kind, ProbeKind::Array) {
                let element = if let Some(bytes) = value.as_bytes().map_err(Error::from)? {
                    reservation.grow(bytes.len())?;
                    Some(
                        std::str::from_utf8(bytes)
                            .map_err(|_| Error::InvalidText)?
                            .to_owned(),
                    )
                } else {
                    None
                };
                reservation.grow(std::mem::size_of::<Option<String>>())?;
                elements.push(element);
            } else if result.replace(value).is_some() {
                return Err(scalar::Error::SubqueryCardinality.into());
            }
        }
    }
    Ok(if matches!(kind, ProbeKind::Array) {
        scalar::text_array(elements)
    } else {
        result.unwrap_or(ScalarValue::NULL)
    })
}

struct SubqueryFilterState<'a, R: StatementReader> {
    counters: Counters<'a>,
    child: State<'a, R::Error>,
    inner: &'a Inner<R::Table, R::Index>,
    predicates: &'a ExpressionGroup,
    workspace: ExpressionWorkspace,
    test: &'a SubqueryTest,
    reader: &'a R,
    evaluation: Evaluation<'a>,
    control: ExecContext<'a>,
    memory: &'a MemoryBudget,
    storage: Option<inner::Prepared<'a, R::Storage>>,
    keys: Option<(InputSlot, inner::IntegerKeys<'a>)>,
    decision: Option<bool>,
}

impl<R: StatementReader> OperatorState<R::Error> for SubqueryFilterState<'_, R> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), R::Error> {
        let reader = self.reader;
        let control = self.control;
        let eval = self.evaluation.bind(outer);
        let params = self.evaluation.parameters;
        let predicates = self.predicates;
        let test = self.test;
        loop {
            self.child.next_batch(output, outer)?;
            if output.is_empty() {
                return Ok(());
            }
            if self.storage.is_none() {
                let storage = inner::prepare(self.inner, params, reader, control, eval, self.memory)?;
                let membership = match test {
                    SubqueryTest::Exists { membership, .. } | SubqueryTest::Quantified { membership, .. } => {
                        *membership
                    }
                };
                if let Some((slot, inner)) = membership {
                    self.keys = storage
                        .integer_keys(reader, inner, control, self.memory)?
                        .map(|keys| (slot, keys));
                }
                self.storage = Some(storage);
            }
            let storage = self.storage.as_ref().unwrap();
            let mut count = 0;
            for index in 0..output.len() {
                let left = &output.rows()[index];
                let accepted = if let Some((slot, set)) = &self.keys {
                    let found = left
                        .get(slot.0)
                        .ok_or(Error::MissingInput)?
                        .as_i64()
                        .map_err(Error::from)?
                        .is_some_and(|k| set.contains(k));
                    found != matches!(test, SubqueryTest::Exists { negated: true, .. })
                } else if let Some(decision) = self.decision {
                    decision
                } else {
                    let mut rows = storage.scan(reader)?;
                    let accept = 'probe: loop {
                        control.check()?;
                        let Some(right) = rows.advance()? else {
                            break match test {
                                SubqueryTest::Exists { negated, .. } => *negated,
                                SubqueryTest::Quantified { any, .. } => !*any,
                            };
                        };
                        let matches = |group: &ExpressionGroup| {
                            group.matches_with_input(
                                |slot, declaration| {
                                    if let Some(value) = left.get(slot.0) {
                                        Ok(value.view(declaration)?)
                                    } else {
                                        Ok(right.value(slot.0 - left.len(), declaration)?)
                                    }
                                },
                                params,
                                eval,
                                &self.workspace,
                            )
                        };
                        if !matches(predicates)? {
                            continue 'probe;
                        }
                        match test {
                            SubqueryTest::Exists { negated, .. } => break !*negated,
                            SubqueryTest::Quantified { comparison, any, .. } => {
                                // WHERE treats UNKNOWN as a failed test. ANY continues,
                                // whereas ALL can already reject the outer row.
                                let pass = matches(comparison)?;
                                if pass == *any {
                                    break pass;
                                }
                            }
                        }
                    };
                    if matches!(test, SubqueryTest::Exists { .. }) {
                        let mut independent = true;
                        for p in predicates {
                            p.visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                        }
                        if independent {
                            self.decision = Some(accept);
                        }
                    }
                    accept
                };
                if accepted {
                    output.rows_mut().swap(count, index);
                    count += 1;
                } else {
                    self.counters.record(|stats| stats.filtered += 1);
                }
            }
            output.truncate(count);
            if count != 0 {
                return Ok(());
            }
        }
    }
    fn rescan(&mut self) -> Result<(), R::Error> {
        self.keys = None;
        self.decision = None;
        self.storage = None;
        self.child.rescan()
    }
}
