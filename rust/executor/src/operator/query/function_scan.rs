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

//! FunctionScan pulls each member of ROWS FROM once per output row.
//! Ordinality belongs to the scan and restarts with every lateral probe.

use super::{Error, EvalContext, Row, ScalarValue};
use crate::operator::memory::Reservation;
use physical_expr::SetCursor;
use physical_plan::RangeFunction;
use std::borrow::Cow;

pub(super) struct FunctionRows {
    members: Vec<(SetCursor, usize)>,
    width: usize,
    ordinal: Option<i64>,
}

impl FunctionRows {
    pub(super) fn open(
        functions: &[RangeFunction],
        ordinality: bool,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        reserved: &mut Reservation,
    ) -> Result<Self, Error> {
        Self::with_members(functions, ordinality, |_, function| {
            function.expression.open_set(
                eval.outer.unwrap_or_default(),
                params,
                eval,
                &mut |bytes| reserved.grow(bytes).is_ok(),
            )
        })
    }

    pub(super) fn with_members(
        functions: &[RangeFunction],
        ordinality: bool,
        mut open: impl FnMut(usize, &RangeFunction) -> Result<SetCursor, Error>,
    ) -> Result<Self, Error> {
        let members = functions
            .iter()
            .enumerate()
            .map(|(i, member)| Ok((open(i, member)?, member.width)))
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            members,
            width: functions.iter().map(|f| f.width).sum::<usize>() + usize::from(ordinality),
            ordinal: ordinality.then_some(0),
        })
    }

    /// Most functions finish evaluating arguments at open. Only retain
    /// bindings when a later pull can still evaluate an outer reference.
    pub(super) fn retain_inputs(
        &self,
        inputs: Cow<'_, [ScalarValue]>,
        reserved: &mut Reservation,
    ) -> Result<Option<Row>, Error> {
        if !self.members.iter().any(|(cursor, _)| cursor.needs_outer()) {
            return Ok(None);
        }
        reserved
            .grow(size_of_val(inputs.as_ref()))
            .map_err(|_| Error::SpillMemory)?;
        Ok(Some(inputs.into_owned()))
    }

    pub(super) fn next_row(
        &mut self,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Option<Row>, Error> {
        if let ([(cursor, _)], None) = (self.members.as_mut_slice(), self.ordinal) {
            return cursor.next_row(params, eval);
        }
        self.next_joined(&[], params, eval)
    }

    /// Prefixes belong to the local join. Enclosing query bindings are
    /// only visible to expressions, never included in the output width.
    pub(super) fn next_joined(
        &mut self,
        left: &[ScalarValue],
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Option<Row>, Error> {
        let mut row = Vec::with_capacity(left.len() + self.width);
        row.extend_from_slice(left);
        let mut emitted = false;
        for (cursor, count) in &mut self.members {
            let end = row.len() + *count;
            if cursor.append_next(&mut row, params, eval)? {
                if row.len() != end {
                    return Err(Error::InvalidRow);
                }
                emitted = true;
            } else {
                row.resize(end, ScalarValue::NULL);
            }
        }
        if !emitted {
            return Ok(None);
        }
        if let Some(number) = &mut self.ordinal {
            *number += 1;
            row.push(ScalarValue::bigint(*number));
        }
        Ok(Some(row))
    }
}

type SavedFunction = std::cell::OnceCell<(std::sync::Arc<Vec<Row>>, Reservation)>;

/// One replay cache per independent member for this join invocation.
pub(super) struct LateralFunctions<'a> {
    pub(super) layout: &'a super::RowLayout,
    functions: &'a [RangeFunction],
    ordinality: bool,
    memory: &'a super::MemoryBudget,
    saved: Vec<Option<SavedFunction>>,
}

pub(super) struct Probe {
    rows: FunctionRows,
    bindings: Option<Row>,
    _charge: Reservation,
}

impl<'a> LateralFunctions<'a> {
    pub(super) fn new(
        layout: &'a super::RowLayout,
        functions: &'a [RangeFunction],
        ordinality: bool,
        memory: &'a super::MemoryBudget,
    ) -> Self {
        let saved = functions
            .iter()
            .map(|f| (!f.has_inputs()).then(SavedFunction::new))
            .collect();
        Self {
            layout,
            functions,
            ordinality,
            memory,
            saved,
        }
    }

    pub(super) fn open(
        &self,
        left: &[ScalarValue],
        parameters: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Probe, Error> {
        let Self {
            functions,
            ordinality,
            memory,
            saved,
            ..
        } = self;
        // Bound slots start with the enclosing query, then preceding
        // local FROM entries. Only correlated scans need both.
        let left = if let Some(parent) = eval.outer {
            Cow::Owned([parent, left].concat())
        } else {
            Cow::Borrowed(left)
        };
        let mut reserved = memory.reserve();
        let context = EvalContext {
            outer: Some(&left),
            ..eval
        };
        let rows = FunctionRows::with_members(functions, *ordinality, |i, function| {
            let open = |charge: &mut Reservation| {
                function
                    .expression
                    .open_set(&left, parameters, context, &mut |bytes| {
                        charge.grow(bytes).is_ok()
                    })
            };
            let Some(cache) = &saved[i] else {
                return open(&mut reserved);
            };
            if cache.get().is_none() {
                let mut retained = memory.reserve();
                let mut values = Vec::new();
                let mut working = memory.reserve();
                let mut cursor = open(&mut working)?;
                while let Some(row) = cursor.next_row(parameters, context)? {
                    retained
                        .reserve_slot(&mut values)
                        .map_err(|_| physical_expr::Error::SpillMemory)?;
                    retained
                        .grow(super::row_bytes(&row))
                        .map_err(|_| physical_expr::Error::SpillMemory)?;
                    values.push(row);
                }
                cache
                    .set((std::sync::Arc::new(values), retained))
                    .map_err(|_| physical_expr::Error::InvalidRow)?;
            }
            let rows = cache
                .get()
                .ok_or(physical_expr::Error::InvalidRow)?
                .0
                .clone();
            let cached = (0..rows.len()).map(move |i| Ok(rows[i].clone()));
            Ok(physical_expr::SetCursor::from_rows(Box::new(cached)))
        })?;
        // JoinState already owns the local tuple for the entire probe.
        let slots = match left {
            Cow::Borrowed(_) => None,
            owned => rows.retain_inputs(owned, &mut reserved)?,
        };

        Ok(Probe {
            rows,
            bindings: slots,
            _charge: reserved,
        })
    }

    pub(super) fn next_batch<E: From<Error>>(
        &self,
        probe: &mut Probe,
        left: &[ScalarValue],
        parameters: &[ScalarValue],
        eval: EvalContext<'_>,
        limit: std::num::NonZeroUsize,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<Option<Vec<Row>>, E> {
        let eval = EvalContext {
            outer: Some(probe.bindings.as_deref().unwrap_or(left)),
            ..eval
        };
        let mut batch = Vec::new();
        if let ([(cursor, width)], None) = (probe.rows.members.as_mut_slice(), probe.rows.ordinal) {
            check()?;
            if cursor.visit_table_batch(limit, parameters, eval, |right| {
                self.validate(right)?;
                if right.len() != *width {
                    return Err(Error::InvalidRow);
                }
                let mut row = Vec::with_capacity(left.len() + right.len());
                row.extend_from_slice(left);
                row.extend_from_slice(right);
                batch.push(row);
                Ok(())
            })? {
                return Ok((!batch.is_empty()).then_some(batch));
            }
        }
        while batch.len() < limit.get() {
            check()?;
            let Some(row) = probe.rows.next_joined(left, parameters, eval)? else {
                break;
            };
            self.validate(&row[left.len()..])?;
            batch.push(row);
        }
        Ok((!batch.is_empty()).then_some(batch))
    }

    fn validate(&self, right: &[ScalarValue]) -> Result<(), Error> {
        if right.len() != self.layout.len() {
            return Err(Error::InvalidRow);
        }
        for (value, column) in right.iter().zip(self.layout.columns()) {
            value.validate_type(&column.sql_type)?;
        }
        Ok(())
    }
}

use super::{batch, instantiate, Context, Invocation, Operator, StatementReader};
use physical_plan::{Inner, InnerReuse, JoinMethod, JoinOutput};
use std::num::NonZeroUsize;

/// An unqualified cross join emits exactly one row per function result.
/// No ON test, outer padding or zipped member may change its cardinality.
pub(super) struct JsonSource<'a, T, I> {
    join: &'a Operator<T, I>,
    outer: &'a Operator<T, I>,
    layout: &'a super::RowLayout,
    functions: &'a [RangeFunction],
}

impl<'a, T, I> JsonSource<'a, T, I> {
    pub(super) fn bind(join: &'a Operator<T, I>) -> Option<Self> {
        let Operator::Join {
            outer, inner: Inner::Query(plan),
            method: JoinMethod::NestedLoop { probe: None }, condition,
        } = join else { return None };
        if condition.output != JoinOutput::Matches || condition.left_nulls.is_some()
            || condition.lateral || condition.parent_width != 0 || condition.reuse != InnerReuse::Scan
            || !condition.predicates.is_empty() || !condition.on_probes.is_empty() {
            return None;
        }
        let (functions, false) = plan.root.parameterized_function()? else { return None };
        let [function] = functions else { return None };
        if !function.expression.is_json_row_source() || function.width != plan.output.len() {
            return None;
        }
        Some(Self { join, outer, layout: &plan.output, functions })
    }

    pub(super) fn count<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        consume: &mut impl FnMut(&mut batch::Stream<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error> {
        let Context { inputs, reader, control, eval, memory } = ctx;
        let params = inputs.parameters;
        let control = control.with_sort_bound(None);
        instantiate(self.outer, inputs, reader, control, eval, memory, &mut |outer| {
            let functions = LateralFunctions::new(self.layout, self.functions, false, memory);
            let path = matches!(self.layout.columns(), [c] if c.sql_type == sql_types::Oid::JSONB.sql_type());
            let mut charge = memory.reserve();
            let mut current: Option<(Row, Probe)> = None;
            let mut stats = crate::operator::ProbeStats::default();
            let mut sample = control.metrics.map(|metrics| Invocation::new(metrics, self.join));
            let result = consume(&mut |limit, output| {
                if output.is_some() {
                    return Err(Error::InvalidProgram.into());
                }
                let mut next = || loop {
                    control.check()?;
                    if let Some((left, probe)) = &mut current {
                        let context = EvalContext { outer: Some(probe.bindings.as_deref().unwrap_or(left)), ..eval };
                        let cursor = &mut probe.rows.members[0].0;
                        let mut count = 0;
                        if let Some(n) = if path { cursor.count_path_batch(limit, context)? } else { None } {
                            count = n;
                        } else if !cursor.visit_table_batch(limit, params, context, |row| {
                            functions.validate(row)?;
                            count += 1;
                            Ok(())
                        })? {
                            // ERROR ON ERROR and defaults can require a fully
                            // evaluated set before even the first result.
                            while count < limit.get() {
                                context.check_iteration(count)?;
                                let Some(row) = cursor.next_row(params, context)? else { break };
                                functions.validate(&row)?;
                                count += 1;
                            }
                        }
                        if let Some(size) = NonZeroUsize::new(count) {
                            stats.rows += count as u64;
                            return Ok(Some(size));
                        }
                        current = None;
                        charge.resize(0)?;
                    }
                    let Some(mut batch) = outer(NonZeroUsize::MIN)? else { return Ok(None) };
                    if batch.len() != 1 {
                        return Err(Error::InvalidRow.into());
                    }
                    let left = batch.pop().ok_or(Error::InvalidRow)?;
                    charge.resize(super::row_bytes(&left))?;
                    let probe = functions.open(&left, params, eval)?;
                    current = Some((left, probe));
                    stats.loops += 1;
                };
                match &mut sample {
                    Some(sample) => sample.pull(next, |n| n.get()),
                    None => next(),
                }
            });
            if let Some(metrics) = control.metrics {
                metrics.record_probes(self.join, stats);
            }
            result
        })
    }
}
