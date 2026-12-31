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

//! State shared by EXISTS and quantified subquery filters. Only an
//! independent inner can be buffered. The outer always honors demand.
use super::*;
use crate::operator::memory::Reservation;
use columnar::FilterFailure;
use physical_expr::{ColumnEvaluation, ExpressionWorkspace, InputSlot};
use physical_plan::{Inner, SubqueryTest};

enum Index {
    Scan,
    Integer(inner::NumericKeys),
    Numeric(inner::NumericKeys),
    Text(inner::TextKeys),
    Pair(pair_keys::Index),
}

impl Index {
    // Read only the probe columns. Preserve the physical position for any
    // functions evaluated against a sparse outer selection.
    fn accepts<R: StatementReader>(
        &self,
        test: &SubqueryTest,
        chunk: &DataChunk,
        layout: &RowLayout,
        position: usize,
        ctx: &Context<'_, R>,
        workspace: &ExpressionWorkspace,
    ) -> Result<bool, Error> {
        let integer = |slot: InputSlot| -> Result<_, Error> {
            let column = chunk.columns().get(slot.0).ok_or(Error::MissingInput)?;
            let field = layout.column(slot.0).ok_or(Error::MissingInput)?;
            Ok(column.read(&field.sql_type, position)?.as_i64()?)
        };
        let evaluate = || {
            workspace.position(
                chunk,
                position,
                ctx.inputs.parameters,
                ctx.eval,
                ctx.inputs.cache,
            )
        };
        match (self, test) {
            (
                Self::Numeric(set),
                SubqueryTest::Quantified {
                    numeric_probe: Some((expr, _)),
                    any,
                    ..
                },
            ) => {
                if set.len() == 0 {
                    return Ok(!*any && set.excludes(None));
                }
                let value = evaluate()?.value(expr)?;
                let key = inner::numeric_key(value.view(expr.result_type())?)?;
                Ok(if *any {
                    key.is_some_and(|key| set.contains(key))
                } else {
                    set.excludes(key)
                })
            }
            (
                Self::Text(set),
                SubqueryTest::Quantified {
                    text: Some(probe), ..
                },
            ) => {
                if set.keys.is_empty() {
                    return Ok(false);
                }
                // Every conjunct must match the same inner text value.
                let mut key: Option<ScalarValue> = None;
                let evaluation = evaluate()?;
                for (expr, _) in &probe.keys {
                    let value = evaluation.value(expr)?;
                    let Some(bytes) = value.as_bytes()? else {
                        return Ok(false);
                    };
                    if let Some(first) = &key {
                        if first.as_bytes()? != Some(bytes) {
                            return Ok(false);
                        }
                    } else if set.keys.contains(bytes) {
                        key = Some(value);
                    } else {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (
                Self::Pair(index),
                SubqueryTest::Quantified {
                    pair: Some([(a, _), (b, _)]),
                    any,
                    ..
                },
            ) => Ok(index.accepts(integer(*a)?, integer(*b)?, *any)),
            (
                Self::Integer(set),
                SubqueryTest::Quantified {
                    membership: Some((slot, _)),
                    ..
                }
                | SubqueryTest::Exists {
                    membership: Some((slot, _)),
                    ..
                },
            ) => {
                let key = integer(*slot)?;
                Ok(match test {
                    SubqueryTest::Quantified { any: false, .. } => set.excludes(key),
                    _ => {
                        key.is_some_and(|k| set.contains(k))
                            != matches!(test, SubqueryTest::Exists { negated: true, .. })
                    }
                })
            }
            _ => Err(Error::InvalidProgram),
        }
    }
}

// A borrowed storage handle cannot outlive a FETCH. A prepared query
// already owns its input rows, while a table can reopen on the snapshot.
enum Input {
    Deferred,
    Table,
    Buffered(RowLayout, Vec<Row>, Reservation),
    Query(Vec<Row>, Reservation),
}

impl Input {
    fn retain<S>(storage: inner::Prepared<'_, S>) -> Result<Self, Error> {
        Ok(match storage {
            inner::Prepared::Table(..) => Input::Table,
            inner::Prepared::Rows {
                values, _memory, ..
            } => Input::Query(values, _memory),
            inner::Prepared::Buffered {
                layout,
                values,
                _memory,
            } => Input::Buffered(layout, values, _memory),
            _ => return Err(Error::InvalidRow),
        })
    }

    fn resume<'plan, R: StatementReader>(
        &mut self,
        inner: &'plan Inner<R::Table, R::Index>,
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<inner::Prepared<'plan, R::Storage>, R::Error> {
        Ok(match (std::mem::replace(self, Self::Table), inner) {
            (Self::Deferred, Inner::Query(_)) => inner::prepare(
                inner,
                ctx.inputs,
                ctx.reader,
                ctx.control,
                ctx.eval,
                ctx.memory,
                node,
            )?,
            (Self::Table, Inner::Table(table)) => inner::Prepared::Table(
                ctx.reader.prepare(table)?,
                ctx.control.metrics.map(|metrics| metrics.scan_owner(node)),
            ),
            (Self::Buffered(layout, values, _memory), _) => inner::Prepared::Buffered {
                layout,
                values,
                _memory,
            },
            (Self::Query(values, _memory), Inner::Query(plan)) => inner::Prepared::Rows {
                layout: &plan.output,
                values,
                _memory,
            },
            _ => return Err(R::invalid_row()),
        })
    }
}

pub(super) struct Filter<E> {
    pairs: Option<pair_keys::Probe<E>>,
    input: Input,
    reusable: bool,
    ordered: bool,
    index: Option<Index>,
    workspace: ExpressionWorkspace,
    decision: Option<bool>,
}

impl<E: From<Error> + From<ReadInterruption>> Filter<E> {
    pub(super) fn open<R: StatementReader>(
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<Self, R::Error> {
        let OperatorKind::SubqueryFilter {
            outer,
            inner,
            predicates,
            test,
            materialize,
        } = &node.kind
        else {
            return Err(R::invalid_row());
        };
        let Context {
            inputs,
            reader,
            control,
            eval,
            memory,
        } = *ctx;
        let params = inputs.parameters;
        if !*materialize && matches!(inner, Inner::Query(_)) {
            // Do not build the membership relation for an empty outer scan.
            return Ok(Self {
                pairs: None,
                input: Input::Deferred,
                reusable: true,
                ordered: crate::operator::order::ordered_probe(outer, predicates, test),
                index: None,
                workspace: ExpressionWorkspace::default(),
                decision: None,
            });
        }
        let storage = inner::prepare(inner, inputs, reader, control, eval, memory, node)?;
        let mut build_rows = control.metrics.map(|_| 0u64);
        let reusable = !matches!(inner, Inner::Table(table) if !reader.cacheable(table));
        let buffer = reusable && matches!(storage, inner::Prepared::Table(..)) && *materialize;
        let storage = match test {
            SubqueryTest::Quantified { .. } if buffer => storage.reuse(
                reader,
                physical_plan::InnerReuse::Materialize,
                control,
                memory,
                |_| {
                    if let Some(read) = &mut build_rows {
                        *read += 1;
                    }
                    Ok(true)
                },
            )?,
            SubqueryTest::Exists {
                membership: None,
                local,
                outer_width,
                ..
            } if buffer => storage.reuse(
                reader,
                physical_plan::InnerReuse::Materialize,
                control,
                memory,
                |row| {
                    if let Some(read) = &mut build_rows {
                        *read += 1;
                    }
                    for &i in local {
                        let value = ColumnEvaluation::borrowed(
                            &|slot, _| {
                                let index = slot
                                    .0
                                    .checked_sub(*outer_width)
                                    .ok_or(Error::MissingInput)?;
                                row.get(index).cloned().ok_or(Error::MissingInput)
                            },
                            params,
                            eval,
                        )
                        .value(&predicates[i])?;
                        if value.truth()? != values::Truth::True {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
            )?,
            _ => storage,
        };
        if buffer {
            let kept = match &storage {
                inner::Prepared::Buffered { values, .. } => Some(values.len()),
                _ => None,
            };

            if let (Some(metrics), Some(read)) = (control.metrics, build_rows) {
                metrics.record_build(node, read, kept);
            }
        }
        let input = Input::retain(storage)?;
        Ok(Self {
            pairs: None,
            input,
            reusable,
            ordered: !reusable || crate::operator::order::ordered_probe(outer, predicates, test),
            index: None,
            workspace: ExpressionWorkspace::default(),
            decision: None,
        })
    }

    // Build once, and only after the first outer row exists. A failed
    // reservation selects a scan for the rest of this invocation.
    fn build<R: StatementReader>(
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        test: &SubqueryTest,
        storage: &inner::Prepared<'_, R::Storage>,
    ) -> Result<Index, R::Error> {
        let Context {
            reader,
            control,
            memory,
            ..
        } = *ctx;
        let mut read = control.metrics.map(|_| 0u64);
        let index = match test {
            SubqueryTest::Quantified {
                numeric_probe: Some((_, slot)),
                ..
            } => {
                let declaration = &storage
                    .layout::<R>()?
                    .column(slot.0)
                    .ok_or_else(R::invalid_row)?
                    .sql_type;
                storage
                    .numeric_keys(reader, *slot, declaration, control, memory, read.as_mut())?
                    .map(Index::Numeric)
            }
            SubqueryTest::Quantified {
                text: Some(probe), ..
            } if probe.hashed() => storage
                .text_keys(reader, probe.inner, control, memory, read.as_mut())?
                .map(Index::Text),
            SubqueryTest::Quantified {
                pair: Some([(_, x), (_, y)]),
                ..
            } => pair_keys::build(storage, reader, [*x, *y], control, memory, read.as_mut())?
                .map(Index::Pair),
            SubqueryTest::Exists {
                membership: Some((_, slot)),
                ..
            }
            | SubqueryTest::Quantified {
                membership: Some((_, slot)),
                ..
            } => storage
                .integer_keys(reader, *slot, control, memory, read.as_mut())?
                .map(Index::Integer),
            _ => return Ok(Index::Scan),
        };
        if let (Some(metrics), Some(rows)) = (control.metrics, read) {
            let kept = index.as_ref().map(|index| match index {
                Index::Integer(set) | Index::Numeric(set) => set.len(),
                Index::Pair(set) => set.len(),
                Index::Text(set) => set.keys.len(),
                Index::Scan => unreachable!(),
            });
            metrics.record_build(node, rows, kept);
        }
        Ok(index.unwrap_or(Index::Scan))
    }

    fn probe<R: StatementReader>(
        storage: &inner::Prepared<'_, R::Storage>,
        ctx: &Context<'_, R>,
        predicates: &physical_expr::ExpressionGroup,
        test: &SubqueryTest,
        position: usize,
        left: &[ScalarValue],
        probes: &mut Option<crate::operator::ProbeStats>,
    ) -> Result<bool, R::Error> {
        let mut rows = storage.scan(ctx.reader)?;
        if let SubqueryTest::Quantified {
            numeric_probe: Some((expr, slot)),
            any,
            ..
        } = test
        {
            let column = storage
                .layout::<R>()?
                .column(slot.0)
                .ok_or_else(R::invalid_row)?;
            if let Some(stats) = probes.as_mut() {
                stats.loops += 1;
            }
            let mut next = || -> Result<_, R::Error> {
                ctx.control.check()?;
                let Some(row) = rows.advance()? else {
                    return Ok(None);
                };
                if let Some(stats) = probes.as_mut() {
                    stats.rows += 1;
                }
                let value = row.value(slot.0, &column.sql_type).map_err(Error::from)?;
                Ok(Some(inner::numeric_key(value)?))
            };
            let Some(mut value) = next()? else {
                return Ok(!*any);
            };
            // Keep a volatile outer key local to this row across the rescan.
            let left = ColumnEvaluation::values(
                left,
                ctx.inputs.parameters,
                ctx.eval.at(position, ctx.inputs.cache),
            )
            .value(expr)?;
            let Some(key) =
                inner::numeric_key(left.view(expr.result_type()).map_err(Error::from)?)?
            else {
                return Ok(false);
            };
            loop {
                if value.map_or(!*any, |v| v == key) {
                    return Ok(*any);
                }
                let Some(v) = next()? else { return Ok(!*any) };
                value = v;
            }
        }
        if let Some(p) = probes.as_mut() {
            p.loops += 1;
        }
        Ok('probe: loop {
            ctx.control.check()?;
            let Some(right) = rows.advance()? else {
                break match test {
                    SubqueryTest::Exists { negated, .. } => *negated,
                    SubqueryTest::Quantified { any, .. } => !*any,
                };
            };
            if let Some(p) = probes.as_mut() {
                p.rows += 1;
            }
            let matches = |expr: &physical_expr::PhysicalExpr| -> Result<bool, Error> {
                let value = ColumnEvaluation::borrowed(
                    &|slot, declaration| {
                        if let Some(value) = left.get(slot.0) {
                            Ok(value.clone())
                        } else {
                            Ok(right.owned_value(slot.0 - left.len(), declaration)?)
                        }
                    },
                    ctx.inputs.parameters,
                    ctx.eval.at(position, ctx.inputs.cache),
                )
                .value(expr)?;
                Ok(value.truth()? == values::Truth::True)
            };
            for (index, predicate) in predicates.iter().enumerate() {
                if matches!(storage, inner::Prepared::Buffered { .. })
                    && matches!(test, SubqueryTest::Exists { local, .. } if local.contains(&index))
                {
                    continue;
                }
                if !matches(predicate)? {
                    continue 'probe;
                }
            }
            match test {
                SubqueryTest::Exists { negated, .. } => break !*negated,
                SubqueryTest::Quantified {
                    comparison, any, ..
                } => {
                    // WHERE treats UNKNOWN as a failed test. ANY continues,
                    // whereas ALL can already reject the outer row.
                    let pass = matches(comparison)?;
                    if pass == *any {
                        break pass;
                    }
                }
            }
        })
    }

    fn probe_query<R: StatementReader<Error = E>>(
        &mut self,
        node: &Operator<R::Table, R::Index>,
        plan: &PhysicalPlan<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        key: i64,
    ) -> Result<bool, E> {
        let control = ctx.control;
        let building = self.index.is_none();
        let mut saved = building.then(|| (std::collections::HashSet::new(), ctx.memory.reserve()));
        let mut read = 0;
        let mut found = false;
        instantiate(
            &plan.root,
            ctx.inputs.subquery(),
            ctx.reader,
            control,
            ctx.eval,
            ctx.memory,
            &mut |input| {
                let mut cursor = columnar::ChunkCursor::default();
                let request = inner::build_request(&plan.root, NonZeroUsize::new(64).unwrap());
                while let Some(value) = cursor.next_value(input, &plan.output, request, 0)? {
                    control.check()?;
                    read += 1;
                    let Some(value) = value.as_i64().map_err(Error::from)? else {
                        continue;
                    };
                    found |= value == key;
                    if let Some((keys, held)) = &mut saved {
                        if !inner::insert_key(keys, held, value) {
                            saved = None;
                        }
                    }
                    if saved.is_none() && found {
                        break;
                    }
                }
                Ok(())
            },
        )?;
        if let Some(metrics) = control.metrics {
            if building {
                metrics.record_build(node, read, saved.as_ref().map(|(keys, _)| keys.len()));
            } else {
                metrics.record_probes(
                    node,
                    crate::operator::ProbeStats {
                        loops: 1,
                        rows: read,
                    },
                );
            }
        }
        self.index = Some(saved.map_or(Index::Scan, |(keys, held)| {
            Index::Integer(inner::NumericKeys::non_null(keys, held))
        }));
        Ok(found)
    }

    pub(super) fn next<R: StatementReader<Error = E>>(
        &mut self,
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        child: &mut ColumnPull<'_, R::Error>,
        child_layout: &RowLayout,
        max: NonZeroUsize,
        output: &mut DataChunk,
    ) -> Result<bool, R::Error> {
        let OperatorKind::SubqueryFilter {
            inner,
            predicates,
            test,
            ..
        } = &node.kind
        else {
            return Err(R::invalid_row());
        };
        let control = ctx.control;
        let cache = ctx.inputs.cache;
        let mut probes = control
            .metrics
            .map(|_| crate::operator::ProbeStats::default());
        let mut removed = 0;
        // For a repeatable single-key subquery, build during the first
        // probe. If the set overflows, finish this probe on the same stream
        // and rescan for subsequent rows without retaining the inner result.
        let stream = match (inner, test, &self.input) {
            (
                Inner::Query(plan),
                SubqueryTest::Quantified {
                    any: true,
                    membership: Some((slot, InputSlot(0))),
                    text: None,
                    numeric_probe: None,
                    pair: None,
                    ..
                },
                Input::Deferred,
            ) if predicates.is_empty() && plan.output.len() == 1 => Some((plan, *slot)),
            _ => None,
        };
        let mut storage = None;
        let request = if self.ordered { NonZeroUsize::MIN } else { max };
        let mut left = Vec::new();
        let result = (|| {
            while child(request, output)? == PullResult::Data {
                if self.decision.is_none()
                    && stream.is_none()
                    && storage.is_none()
                    && matches!(self.index, None | Some(Index::Scan))
                {
                    let source = self.input.resume(inner, node, ctx)?;
                    if self.index.is_none() {
                        self.index = Some(match (test, inner) {
                            (
                                SubqueryTest::Quantified {
                                    pair: Some(keys), ..
                                },
                                Inner::Table(table),
                            ) if self.reusable && !predicates.is_empty() => {
                                let rows = ctx.reader.resume_scan(
                                    ctx.memory,
                                    table,
                                    None,
                                    None,
                                    ScanBounds::Full,
                                    None,
                                )?;
                                self.pairs = Some(pair_keys::Probe::new(rows, *keys, ctx.memory));
                                Index::Scan
                            }
                            _ if self.reusable => Self::build(node, ctx, test, &source)?,
                            _ => Index::Scan,
                        });
                    }
                    // A successful key build no longer needs its source.
                    if matches!(self.index, Some(Index::Scan)) {
                        storage = Some(source);
                    }
                }
                let mut accept = |position: usize| -> Result<bool, R::Error> {
                    if let Some(accept) = self.decision {
                        return Ok(accept);
                    }
                    if let Some((plan, slot)) =
                        stream.filter(|_| matches!(self.index, None | Some(Index::Scan)))
                    {
                        let Some(key) = output
                            .columns()
                            .get(slot.0)
                            .ok_or(Error::MissingInput)?
                            .read(
                                &child_layout
                                    .column(slot.0)
                                    .ok_or(Error::MissingInput)?
                                    .sql_type,
                                position,
                            )
                            .map_err(Error::from)?
                            .as_i64()
                            .map_err(Error::from)?
                        else {
                            return Ok(false);
                        };
                        return self.probe_query(node, plan, ctx, key);
                    }
                    let index = self.index.as_ref().ok_or_else(R::invalid_row)?;
                    if !matches!(index, Index::Scan) {
                        return Ok(index.accepts(
                            test,
                            output,
                            child_layout,
                            position,
                            ctx,
                            &self.workspace,
                        )?);
                    }
                    output
                        .row(child_layout, position, &mut left)
                        .map_err(Error::from)?;
                    if let Some(pairs) = &mut self.pairs {
                        let any = matches!(test, SubqueryTest::Quantified { any: true, .. });
                        let result = pairs.accepts(node, &left, any, ctx.control, |right| {
                            for predicate in predicates {
                                let value = ColumnEvaluation::borrowed(
                                    &|slot, _| {
                                        left.iter()
                                            .chain(right)
                                            .nth(slot.0)
                                            .cloned()
                                            .ok_or(Error::MissingInput)
                                    },
                                    ctx.inputs.parameters,
                                    ctx.eval.at(position, ctx.inputs.cache),
                                )
                                .value(predicate)?;
                                if value.truth()? != values::Truth::True {
                                    return Ok(false);
                                }
                            }
                            Ok(true)
                        })?;
                        if let Some(accept) = result {
                            return Ok(accept);
                        }
                        self.pairs = None;
                    }
                    let storage = storage.as_ref().ok_or_else(R::invalid_row)?;
                    let accept =
                        Self::probe(storage, ctx, predicates, test, position, &left, &mut probes)?;
                    if matches!(test, SubqueryTest::Exists { .. }) {
                        let mut independent = true;
                        for p in predicates {
                            p.visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                        }
                        if independent {
                            self.decision = Some(accept);
                        }
                    }
                    Ok(accept)
                };
                let physical = output.physical_len();
                let rows = output
                    .rows()
                    .filter(physical, cache, |position| {
                        accept(position).map_err(FilterFailure::Row)
                    })
                    .map_err(|error| match error {
                        FilterFailure::Row(error) => error,
                        FilterFailure::Selection(error) => R::Error::from(Error::from(error)),
                    })?;
                let selected = rows.len(physical);
                removed += (output.logical_len() - selected) as u64;
                if selected != 0 {
                    if selected != output.logical_len() {
                        output.select(rows).map_err(Error::from)?;
                    }
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        if self.decision.is_none() {
            if let Some(storage) = storage {
                self.input = Input::retain(storage)?;
            }
        }
        if let (Some(metrics), Some(probes)) = (control.metrics, probes) {
            metrics.record_probes(node, probes);
            metrics.record_filter(node, removed);
        }
        result
    }
}
