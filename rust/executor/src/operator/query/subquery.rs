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

//! Input reuse and per-row evaluation of WHERE subquery tests.

use super::*;
use crate::operator::ProbeStats;
use physical_expr::{InputSlot, PhysicalExpr};
use physical_plan::{Inner, InnerReuse, SubqueryTest, TextProbe};
use std::sync::Arc;

pub(super) struct Filter<'a, T, I> {
    pub(super) node: &'a Operator<T, I>,
    pub(super) inner: &'a Inner<T, I>,
    pub(super) predicates: &'a [Arc<PhysicalExpr>],
    pub(super) test: &'a SubqueryTest,
    pub(super) materialize: bool,
}

impl<T, I> Filter<'_, T, I> {
    // A table may be reopened. A non-materialized independent query
    // instead needs a fresh input for each probe.
    fn prepare<'a, R: StatementReader<Table = T, Index = I>>(
        &'a self,
        context: &Context<'a, R>,
    ) -> Result<inner::Prepared<'a, R::Storage>, R::Error> {
        let Context { reader, inputs, control, eval, memory } = *context;
        inner::prepare(self.inner, inputs, reader, control, eval, memory, self.node)
    }

    fn buffer<'a, R: StatementReader<Table = T, Index = I>>(
        &'a self,
        context: &Context<'a, R>,
        read: &mut Option<u64>,
    ) -> Result<inner::Prepared<'a, R::Storage>, R::Error> {
        let Context { reader, inputs, control, eval, memory } = *context;
        let storage = self.prepare(context)?;
        let local = match self.test {
            SubqueryTest::Quantified { .. } => None,
            SubqueryTest::Exists { membership: None, local, outer_width, .. } => Some((local, *outer_width)),
            _ => return Ok(storage),
        };
        storage.reuse(reader, InnerReuse::Materialize, control, memory, |row| {
            if let Some(count) = read { *count += 1; }
            if let Some((local, width)) = local {
                for &index in local {
                    let value = self.predicates[index].evaluate_with_borrowed_input(
                        |slot, declaration| {
                            let column = slot.0.checked_sub(width).ok_or(Error::MissingInput)?;
                            Ok(row.get(column).ok_or(Error::MissingInput)?.view(declaration)?)
                        },
                        inputs.parameters, eval,
                    )?;
                    if value.truth()? != values::Truth::True { return Ok(false); }
                }
            }
            Ok(true)
        })
    }

    fn scan<R: StatementReader<Table = T, Index = I>>(
        &self,
        context: &Context<'_, R>,
        storage: &inner::Prepared<'_, R::Storage>,
        row: &ProbeRow<'_>,
        mut probes: Option<&mut ProbeStats>,
    ) -> Result<bool, R::Error> {
        let mut rows = storage.scan(context.reader, ScanBounds::Full, None)?;
        if let Some(stats) = &mut probes { stats.loops += 1; }
        'probe: loop {
            context.control.check()?;
            let Some(right) = rows.advance()? else {
                return Ok(match self.test {
                    SubqueryTest::Exists { negated, .. } => *negated,
                    SubqueryTest::Quantified { any, .. } => !*any,
                });
            };
            if let Some(stats) = &mut probes { stats.rows += 1; }
            for (index, predicate) in self.predicates.iter().enumerate() {
                if matches!(storage, inner::Prepared::Buffered { .. })
                    && matches!(self.test, SubqueryTest::Exists { local, .. } if local.contains(&index)) {
                    continue;
                }
                if !row.matches(predicate, &right)? {
                    continue 'probe;
                }
            }
            match self.test {
                SubqueryTest::Exists { negated, .. } => return Ok(!*negated),
                SubqueryTest::Quantified { comparison, any, .. } => {
                    // WHERE rejects UNKNOWN. ANY can still find a match,
                    // whereas ALL can already reject this row.
                    let pass = row.matches(comparison, &right)?;
                    if pass == *any { return Ok(pass); }
                }
            }
        }
    }

    pub(super) fn run<R: StatementReader<Table = T, Index = I>>(
        &self,
        context: Context<'_, R>,
        child: &mut Pull<'_, R::Error>,
        run: &mut Run<'_, R::Error>,
    ) -> Result<(), R::Error> {
        let Context { inputs, reader, control, eval, memory } = context;
        let Self { node, inner, predicates, test, materialize } = *self;
        let reusable = !matches!(inner, Inner::Table(table) if !reader.cacheable(table));
        let buffer = materialize && reusable && matches!(inner, Inner::Table(_));
        let rescan = !materialize && matches!(inner, Inner::Query(_));
        // The planner opts in only for a repeatable single-column key
        // query. Ordinary independent queries retain their materialization.
        let mut stream = match (inner, test) {
            (Inner::Query(plan), SubqueryTest::Quantified {
                any: true, membership: Some((slot, InputSlot(0))),
                text: None, numeric_probe: None, pair: None, ..
            }) if rescan && predicates.is_empty() && plan.output.len() == 1 =>
                Some((*slot, plan, inner::QueryKeys::Unbuilt)),
            _ => None,
        };
        // Building a key set, reading a saved batch, and probing
        // after a failed build are separate physical operations.
        let mut build_rows = control.metrics.map(|_| 0u64);
        let report_build = |read: Option<u64>, kept| {
            if let (Some(metrics), Some(rows)) = (control.metrics, read) {
                metrics.record_build(node, rows, kept);
            }
        };
        let mut probes = control.metrics.map(|_| ProbeStats::default());
        let mut removed = control.metrics.map(|_| 0u64);
        let mut membership = match test {
            SubqueryTest::Exists { membership, .. } | SubqueryTest::Quantified { membership, .. } => {
                *membership
            }
        };
        let mut pair = match test {
            SubqueryTest::Quantified { pair, .. } => *pair,
            _ => None,
        };
        let mut text = match test {
            SubqueryTest::Quantified { text: Some(probe), .. } if probe.hashed() => Some(probe),
            _ => None,
        };
        let mut text_keys = None;
        let mut numeric_keys = if reusable { inner::QueryKeys::Unbuilt } else { inner::QueryKeys::Rescan };
        if !reusable {
            membership = None;
            pair = None;
            text = None;
        }
        let shared = if rescan {
            None
        } else if buffer {
            let storage = self.buffer(&context, &mut build_rows)?;
            let kept = match &storage {
                inner::Prepared::Buffered { values, .. } => Some(values.len()),
                _ => None,
            };
            report_build(build_rows, kept);
            Some(storage)
        } else {
            Some(self.prepare(&context)?)
        };
        let build = || shared.as_ref().ok_or_else(R::invalid_row);
        let mut keys = None;
        let mut decision = None;
        let mut pair_keys = None;
        let result = select(child, run, reusable, |left| {
            let row = ProbeRow { left, params: inputs.parameters, eval };
            if let Some((slot, plan, keys)) = &mut stream {
                let Some(key) = row.integer(*slot)? else { return Ok(false) };
                return keys.contains(key, plan, node, Context { ..context });
            }
            if let SubqueryTest::Quantified { numeric_probe: Some((expr, slot)), any, .. } = test {
                let key = || {
                    let value = expr.evaluate_with_values(left, row.params, eval)?;
                    inner::numeric_key(value.view(expr.result_type())?)
                };
                return numeric_keys.test_numeric(
                    build()?, *slot, *any, key, node, Context { ..context }, probes.as_mut(),
                );
            }
            if let Some(probe) = text.take() {
                text_keys = build()?.text_keys(reader, probe.inner, control, memory, build_rows.as_mut())?
                    .map(|set| (probe, set));
                report_build(build_rows, text_keys.as_ref().map(|(_, set)| set.keys.len()));
            }
            if let Some((probe, set)) = &text_keys {
                return Ok(row.matches_text(probe, set)?);
            }
            if let Some([(a, x), (b, y)]) = pair.take() {
                let rows = build()?.scan(reader, ScanBounds::Full, None)?;
                pair_keys = Some(([a, b], pair_keys::Probe::new(rows, [x, y], memory)));
            }
            if let Some(([a, b], index)) = &mut pair_keys {
                let x = row.integer(*a)?;
                let y = row.integer(*b)?;
                let any = matches!(test, SubqueryTest::Quantified { any: true, .. });
                let accepted = index.accepts(
                    [x, y], any, !predicates.is_empty(), control, build_rows.as_mut(), |right| {
                        for predicate in predicates {
                            if !row.matches(predicate, right)? {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    },
                )?;
                if let Some(accept) = accepted {
                    return Ok(accept);
                }
                // Do not reuse incomplete keys after a budget failure.
                pair_keys = None;
                report_build(build_rows, None);
            }
            if let Some((outer, inner)) = membership.take() {
                keys = build()?
                    .integer_keys(reader, inner, control, memory, build_rows.as_mut())?
                    .map(|keys| (outer, keys));
                report_build(build_rows, keys.as_ref().map(|(_, set)| set.len()));
            }
            if let Some((slot, set)) = &keys {
                let key = row.integer(*slot)?;
                return Ok(match test {
                    SubqueryTest::Quantified { any: false, .. } => set.excludes(key),
                    _ => key.is_some_and(|key| set.contains(key))
                        != matches!(test, SubqueryTest::Exists { negated: true, .. }),
                });
            }
            if let Some(accept) = decision { return Ok(accept); }
            let fresh;
            let storage = if let Some(storage) = &shared {
                storage
            } else {
                fresh = self.prepare(&context)?;
                &fresh
            };
            let accept = self.scan(&context, storage, &row, probes.as_mut())?;
            if matches!(test, SubqueryTest::Exists { .. }) {
                let mut independent = true;
                for p in predicates {
                    p.visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                }
                if independent {
                    decision = Some(accept);
                }
            }
            Ok(accept)
        }, removed.as_mut());
        // Account for work already done even when the consumer stops early.
        if let Some((_, index)) = &pair_keys {
            report_build(build_rows, Some(index.len()));
        }
        if let (Some(metrics), Some(probes), Some(removed)) = (control.metrics, probes, removed) {
            metrics.record_probes(node, probes);
            metrics.record_filter(node, removed);
        }
        result
    }
}

fn select<E: From<Error>>(
    child: &mut Pull<'_, E>,
    run: &mut Run<'_, E>,
    reusable: bool,
    mut accepts: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
    mut removed: Option<&mut u64>,
) -> Result<(), E> {
    run(&mut |max| {
        collect_rows(max, |request| {
            let request = if reusable { request } else { NonZeroUsize::MIN };
            let Some(batch) = child(request)? else { return Ok(None) };
            let mut selected = Vec::new();
            for left in batch {
                if accepts(&left)? {
                    selected.push(left);
                } else if let Some(count) = &mut removed {
                    **count += 1;
                }
            }
            Ok(Some(selected))
        })
    })
}

struct ProbeRow<'a> {
    left: &'a [ScalarValue],
    params: &'a [ScalarValue],
    eval: EvalContext<'a>,
}

impl ProbeRow<'_> {
    fn integer(&self, slot: InputSlot) -> Result<Option<i64>, Error> {
        Ok(self.left.get(slot.0).ok_or(Error::MissingInput)?.as_i64()?)
    }

    fn matches(&self, expr: &PhysicalExpr, right: &dyn RowAccess) -> Result<bool, Error> {
        let value = expr.evaluate_with_borrowed_input(
            |slot, declaration| {
                if let Some(value) = self.left.get(slot.0) {
                    Ok(value.view(declaration)?)
                } else {
                    Ok(right.value(slot.0 - self.left.len(), declaration)?)
                }
            },
            self.params, self.eval,
        )?;
        Ok(value.truth()? == values::Truth::True)
    }

    // All conjuncts must match the same inner key.
    fn matches_text(&self, probe: &TextProbe, set: &inner::TextKeys) -> Result<bool, Error> {
        if set.keys.is_empty() { return Ok(false); }
        let mut key: Option<ScalarValue> = None;
        for (expr, _) in &probe.keys {
            let value = expr.evaluate_with_values(self.left, self.params, self.eval)?;
            let Some(bytes) = value.as_bytes()? else { return Ok(false); };
            if let Some(first) = &key {
                if first.as_bytes()? != Some(bytes) { return Ok(false); }
            } else if set.keys.contains(bytes) {
                key = Some(value);
            } else {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
