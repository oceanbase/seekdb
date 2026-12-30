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
use physical_plan::{Inner, SubqueryTest};

enum Index {
    Scan,
    Integer(inner::NumericKeys),
    Floating(inner::NumericKeys),
    Text(inner::TextKeys),
    Pair(pair_keys::Index),
}

// A borrowed storage handle cannot outlive a FETCH. A prepared query
// already owns its input rows, while a table can reopen on the snapshot.
enum Input {
    Table,
    Buffered(RowLayout, Vec<Row>, Reservation),
    Query(Vec<Row>, Reservation),
}

pub(super) struct Filter {
    input: Input,
    reusable: bool,
    ordered: bool,
    index: Option<Index>,
    decision: Option<bool>,
}

impl Filter {
    pub(super) fn open<R: StatementReader>(
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<(Self, Option<R::Storage>), R::Error> {
        let OperatorKind::SubqueryFilter {
            outer,
            inner,
            predicates,
            test,
            ..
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
        let storage = inner::prepare(inner, inputs, reader, control, eval, memory, node)?;
        let mut build_rows = control.metrics.map(|_| 0u64);
        let reusable = !matches!(inner, Inner::Table(table) if !reader.cacheable(table));
        let buffer = reusable
            && matches!(storage, inner::Prepared::Table(..))
            && test.materializes(predicates.len());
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
                        let value = predicates[i].evaluate_with_borrowed_input(
                            |slot, declaration| {
                                let index = slot
                                    .0
                                    .checked_sub(*outer_width)
                                    .ok_or(Error::MissingInput)?;
                                Ok(row
                                    .get(index)
                                    .ok_or(Error::MissingInput)?
                                    .view(declaration)?)
                            },
                            params,
                            eval,
                        )?;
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
        // A normal scan keeps its prepared handle (including any catalog
        // replay) for the entire callback. A portal drops it on suspension.
        let mut active = None;
        let input = match storage {
            inner::Prepared::Table(table, _) => {
                active = Some(table);
                Input::Table
            }
            inner::Prepared::Rows {
                values, _memory, ..
            } => Input::Query(values, _memory),
            inner::Prepared::Buffered {
                layout,
                values,
                _memory,
            } => Input::Buffered(layout, values, _memory),
            _ => return Err(R::invalid_row()),
        };
        Ok((
            Self {
                input,
                reusable,
                ordered: !reusable || crate::operator::projection::ordered_probe(outer, predicates, test),
                index: None,
                decision: None,
            },
            active,
        ))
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
                floating: Some((_, slot)),
                ..
            } => {
                let declaration = &storage
                    .layout::<R>()
                    .column(slot.0)
                    .ok_or_else(R::invalid_row)?
                    .sql_type;
                storage
                    .numeric_keys(reader, *slot, declaration, control, memory, read.as_mut())?
                    .map(Index::Floating)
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
                Index::Integer(set) | Index::Floating(set) => set.len(),
                Index::Pair(set) => set.len(),
                Index::Text(set) => set.keys.len(),
                Index::Scan => unreachable!(),
            });
            metrics.record_build(node, rows, kept);
        }
        Ok(index.unwrap_or(Index::Scan))
    }

    pub(super) fn next<R: StatementReader>(
        &mut self,
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        active: &mut Option<R::Storage>,
        child: &mut Pull<'_, R::Error>,
        max: NonZeroUsize,
    ) -> Batch<R::Error> {
        let OperatorKind::SubqueryFilter {
            inner,
            predicates,
            test,
            ..
        } = &node.kind
        else {
            return Err(R::invalid_row());
        };
        let Context {
            reader,
            control,
            eval,
            inputs,
            ..
        } = *ctx;
        let params = inputs.parameters;
        let check = || control.check().map_err(R::Error::from);
        let mut probes = control
            .metrics
            .map(|_| crate::operator::ProbeStats::default());
        let mut removed = 0;
        let mut storage = None;
        let result = collect_rows(max, |request| {
            let request = if self.ordered {
                NonZeroUsize::MIN
            } else {
                request
            };
            let Some(batch) = child(request)? else {
                return Ok(None);
            };
            let candidates = batch.len();
            let mut selected = Vec::new();
            for left in batch {
                if let Some(accept) = self.decision {
                    if accept {
                        selected.push(left);
                    }
                    continue;
                }
                if self.index.is_none() || matches!(self.index, Some(Index::Scan)) {
                    if storage.is_none() {
                        storage = Some(
                            match (std::mem::replace(&mut self.input, Input::Table), inner) {
                                (Input::Table, Inner::Table(table)) => inner::Prepared::Table(
                                    match active.take() {
                                        Some(table) => table,
                                        None => reader.prepare(table)?,
                                    },
                                    control.metrics.map(|metrics| metrics.scan_owner(node)),
                                ),
                                (Input::Buffered(layout, values, _memory), _) => {
                                    inner::Prepared::Buffered {
                                        layout,
                                        values,
                                        _memory,
                                    }
                                }
                                (Input::Query(values, _memory), Inner::Query(plan)) => {
                                    inner::Prepared::Rows {
                                        layout: &plan.output,
                                        values,
                                        _memory,
                                    }
                                }
                                _ => return Err(R::invalid_row()),
                            },
                        );
                    }
                    if self.index.is_none() {
                        self.index = Some(if self.reusable {
                            Self::build(
                                node,
                                ctx,
                                test,
                                storage.as_ref().ok_or_else(R::invalid_row)?,
                            )?
                        } else {
                            Index::Scan
                        });
                    }
                }
                let index = self.index.as_ref().ok_or_else(R::invalid_row)?;
                if let (
                    Index::Floating(set),
                    SubqueryTest::Quantified {
                        floating: Some((expr, _)),
                        ..
                    },
                ) = (index, test)
                {
                    let value = expr.evaluate_with_values(&left, params, eval)?;
                    if value
                        .as_float()
                        .map_err(Error::from)?
                        .is_some_and(|v| set.contains(inner::float_key(v)))
                    {
                        selected.push(left);
                    }
                    continue;
                }
                if let (
                    Index::Text(set),
                    SubqueryTest::Quantified {
                        text: Some(probe), ..
                    },
                ) = (index, test)
                {
                    // The conjuncts must match the same inner row.
                    // Separate successful lookups of distinct keys
                    // would incorrectly implement two ANY tests.
                    let mut key: Option<ScalarValue> = None;
                    let mut matched = !set.keys.is_empty();
                    if matched {
                        for (expr, _) in &probe.keys {
                            let value = expr.evaluate_with_values(&left, params, eval)?;
                            let Some(bytes) = value.as_bytes().map_err(Error::from)? else {
                                matched = false;
                                break;
                            };
                            if let Some(first) = &key {
                                if first.as_bytes().map_err(Error::from)? != Some(bytes) {
                                    matched = false;
                                    break;
                                }
                            } else if set.keys.contains(bytes) {
                                key = Some(value);
                            } else {
                                matched = false;
                                break;
                            }
                        }
                    }
                    if matched {
                        selected.push(left);
                    }
                    continue;
                }
                if let (
                    Index::Pair(index),
                    SubqueryTest::Quantified {
                        pair: Some([(a, _), (b, _)]),
                        ..
                    },
                ) = (index, test)
                {
                    let x = left
                        .get(a.0)
                        .ok_or(Error::MissingInput)?
                        .as_i64()
                        .map_err(Error::from)?;
                    let y = left
                        .get(b.0)
                        .ok_or(Error::MissingInput)?
                        .as_i64()
                        .map_err(Error::from)?;
                    if index.accepts(
                        x,
                        y,
                        matches!(test, SubqueryTest::Quantified { any: true, .. }),
                    ) {
                        selected.push(left);
                    }
                    continue;
                }
                if let (
                    Index::Integer(set),
                    SubqueryTest::Quantified {
                        membership: Some((slot, _)),
                        ..
                    }
                    | SubqueryTest::Exists {
                        membership: Some((slot, _)),
                        ..
                    },
                ) = (index, test)
                {
                    let key = left
                        .get(slot.0)
                        .ok_or(Error::MissingInput)?
                        .as_i64()
                        .map_err(Error::from)?;
                    let accept = match test {
                        SubqueryTest::Quantified { any: false, .. } => set.excludes(key),
                        _ => {
                            key.is_some_and(|k| set.contains(k))
                                != matches!(test, SubqueryTest::Exists { negated: true, .. })
                        }
                    };
                    if accept {
                        selected.push(left);
                    }
                    continue;
                }
                let storage = storage.as_ref().ok_or_else(R::invalid_row)?;
                let mut rows = storage.scan(reader, ScanBounds::Full, None)?;
                if let Some(p) = &mut probes {
                    p.loops += 1;
                }
                let accept = 'probe: loop {
                    check()?;
                    let Some(right) = rows.advance()? else {
                        break match test {
                            SubqueryTest::Exists { negated, .. } => *negated,
                            SubqueryTest::Quantified { any, .. } => !*any,
                        };
                    };
                    if let Some(p) = &mut probes {
                        p.rows += 1;
                    }
                    let matches = |expr: &physical_expr::PhysicalExpr| -> Result<bool, Error> {
                        let value = expr.evaluate_with_borrowed_input(
                            |slot, declaration| {
                                if let Some(value) = left.get(slot.0) {
                                    Ok(value.view(declaration)?)
                                } else {
                                    Ok(right.value(slot.0 - left.len(), declaration)?)
                                }
                            },
                            params,
                            eval,
                        )?;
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
                if accept {
                    selected.push(left);
                }
            }
            removed += (candidates - selected.len()) as u64;
            Ok(Some(selected))
        });
        if matches!(self.index, None | Some(Index::Scan)) && self.decision.is_none() {
            match storage {
                Some(inner::Prepared::Table(table, _)) => *active = Some(table),
                Some(inner::Prepared::Buffered {
                    layout,
                    values,
                    _memory,
                }) => self.input = Input::Buffered(layout, values, _memory),
                Some(inner::Prepared::Rows {
                    values, _memory, ..
                }) => self.input = Input::Query(values, _memory),
                _ => {}
            }
        }
        if let (Some(metrics), Some(probes)) = (control.metrics, probes) {
            metrics.record_probes(node, probes);
            metrics.record_filter(node, removed);
        }
        result
    }
}
