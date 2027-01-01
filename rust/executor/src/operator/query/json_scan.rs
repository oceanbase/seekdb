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

//! Each unqualified JSON probe retains a single left tuple. Its consumer
//! either counts matches or projects from a batch of contiguous right slots.

use super::function_scan::{LateralFunctions, Probe};
use super::{batch, instantiate, Context, Error, Invocation, Operator, Row, StatementReader};
use crate::operator::projection::{append_projection, project_slots, ProjectionExt};
use physical_plan::{
    Inner, InnerReuse, JoinMethod, JoinOutput, Projection, ProjectionItem, RangeFunction,
};
use std::num::NonZeroUsize;

enum Output<'a> {
    Count,
    Rows(&'a mut Vec<Row>),
    Slots(&'a mut Row),
}

struct ActiveProbe {
    left: Row,
    probe: Probe,
    forward: bool,
}

type Pull<'a, E> = dyn FnMut(NonZeroUsize, Output<'_>) -> Result<Option<NonZeroUsize>, E> + 'a;

/// Recognize exactly the right-hand tuple, in order, with no repeated,
/// omitted, computed or outer columns.
fn forwards_right(project: &Projection, left: usize, right: usize) -> bool {
    match project {
        Projection::Prefix(width) => left == 0 && *width == right,
        Projection::Expressions { items, .. } => {
            items.len() == right
                && items.iter().enumerate().all(
                    |(i, item)| matches!(item, ProjectionItem::Forward(slot) if slot.0 == left + i),
                )
        }
    }
}

/// An unqualified cross join emits exactly one row per function result.
/// No ON test, outer padding or zipped member may change its cardinality.
pub(super) struct Source<'a, T, I> {
    join: &'a Operator<T, I>,
    outer: &'a Operator<T, I>,
    layout: &'a super::RowLayout,
    functions: &'a [RangeFunction],
}

impl<'a, T, I> Source<'a, T, I> {
    pub(super) fn bind(join: &'a Operator<T, I>) -> Option<Self> {
        let Operator::Join {
            outer,
            inner: Inner::Query(plan),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = join
        else {
            return None;
        };
        if condition.output != JoinOutput::Matches
            || condition.left_nulls.is_some()
            || condition.lateral
            || condition.parent_width != 0
            || condition.reuse != InnerReuse::Scan
            || !condition.predicates.is_empty()
            || !condition.on_probes.is_empty()
        {
            return None;
        }
        let (functions, false) = plan.root.parameterized_function()? else {
            return None;
        };
        let [function] = functions else { return None };
        if function.width == 0
            || !function.expression.is_json_row_source()
            || function.width != plan.output.len()
        {
            return None;
        }
        Some(Self {
            join,
            outer,
            layout: &plan.output,
            functions,
        })
    }

    pub(super) fn count<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        consume: &mut impl FnMut(&mut batch::Stream<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error> {
        self.open(ctx, None, &mut |stream| {
            consume(&mut |max, output| {
                if output.is_some() {
                    return Err(Error::InvalidProgram.into());
                }
                stream(max, Output::Count)
            })
        })
    }

    pub(super) fn aggregate<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        node: &Operator<T, I>,
        project: &Projection,
        layout: &super::RowLayout,
        expressions: &[physical_plan::AggregateExpr],
        run: &mut super::Run<'_, R::Error>,
    ) -> Result<(), R::Error> {
        let Context {
            inputs,
            control,
            eval,
            memory,
            ..
        } = ctx;
        let mut sample = control.metrics.map(|m| Invocation::new(m, node));
        self.open(ctx, Some(project), &mut |stream| {
            let mut pending = true;
            run(&mut |_| {
                if !std::mem::take(&mut pending) {
                    return Ok(None);
                }
                let row = crate::operator::groups::aggregate_flat(
                    |slots| {
                        let mut next = || stream(super::INPUT_BATCH, Output::Slots(slots));
                        match &mut sample {
                            Some(sample) => sample.pull(next, |n| n.get()),
                            None => next(),
                        }
                    },
                    layout,
                    expressions,
                    inputs.parameters,
                    eval,
                    &|| control.check().map_err(R::Error::from),
                    memory,
                )?;
                Ok(Some(vec![row]))
            })
        })
    }

    pub(super) fn project<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        node: &Operator<T, I>,
        expressions: &Projection,
        run: &mut super::Run<'_, R::Error>,
    ) -> Result<(), R::Error> {
        let metrics = ctx.control.metrics;
        self.open(ctx, Some(expressions), &mut |stream| {
            let mut next = |max| {
                let mut rows = Vec::new();
                Ok(stream(max, Output::Rows(&mut rows))?.map(|_| rows))
            };
            match metrics {
                Some(metrics) => super::measure(node, metrics, &mut next, run),
                None => run(&mut next),
            }
        })
    }

    fn outer_slots<R: StatementReader<Table = T, Index = I>>(
        &self,
        reader: &R,
        projection: Option<&Projection>,
    ) -> Result<Option<Vec<usize>>, R::Error> {
        // A filter preserves positions. Stop at any layout change, join or
        // index access that might require additional columns for rechecks.
        let mut outer = self.outer;
        let mut slots = projection.map(Projection::input_slots).unwrap_or_default();
        while let Operator::Filter { predicates, input } = outer {
            for predicate in predicates {
                predicate.visit_inputs(&mut |slot| slots.push(slot.0));
            }
            outer = input;
        }
        let Operator::Scan { table, access: physical_plan::ScanAccess::Table(_) } = outer else {
            return Ok(None);
        };
        for function in self.functions {
            function.expression.visit_lateral_inputs(&mut |slot| slots.push(slot.0));
        }
        reader.join_scan_slots(table, slots)
    }

    fn open<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        projection: Option<&Projection>,
        consume: &mut impl FnMut(&mut Pull<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error> {
        let Context {
            inputs,
            reader,
            control,
            eval,
            memory,
        } = ctx;
        let params = inputs.parameters;
        let control = control.with_sort_bound(None);
        let workspace = projection.map(ProjectionExt::workspace);
        // A correlated parent prefixes the binding row with its own slots.
        let selected = if eval.outer.is_none() && inputs.scan_slots.is_none() {
            self.outer_slots(reader, projection)?
        } else {
            None
        };
        let inputs = super::Inputs { scan_slots: selected.as_deref().or(inputs.scan_slots), ..inputs };
        instantiate(
            self.outer,
            inputs,
            reader,
            control,
            eval,
            memory,
            &mut |outer| {
                let functions = LateralFunctions::new(self.layout, self.functions, false, memory);
                let mut charge = memory.reserve();
                let mut current: Option<ActiveProbe> = None;
                let mut stats = crate::operator::ProbeStats::default();
                let mut sample = control
                    .metrics
                    .map(|metrics| Invocation::new(metrics, self.join));
                let mut slots = Row::new();
                let mut scratch = memory.reserve();
                let result = consume(&mut |limit, mut output| {
                    let project_rows = !matches!(output, Output::Count);
                    let limit = if project_rows {
                        limit.min(super::INPUT_BATCH)
                    } else {
                        limit
                    };
                    let mut next = || loop {
                        control.check()?;
                        if let Some(active) = &mut current {
                            let destination = match &mut output {
                                Output::Count => None,
                                Output::Slots(out) if active.forward => Some(&mut **out),
                                _ => Some(&mut slots),
                            };
                            let count = functions.read_batch(
                                &mut active.probe,
                                &active.left,
                                params,
                                eval,
                                limit,
                                destination,
                            )?;
                            if let Some(size) = NonZeroUsize::new(count) {
                                stats.rows += count as u64;
                                return Ok::<_, R::Error>(Some(size));
                            }
                            current = None;
                            charge.resize(0)?;
                        }
                        let Some(mut batch) = outer(NonZeroUsize::MIN)? else {
                            return Ok(None);
                        };
                        if batch.len() != 1 {
                            return Err(Error::InvalidRow.into());
                        }
                        let left = batch.pop().ok_or(Error::InvalidRow)?;
                        charge.resize(super::row_bytes(&left))?;
                        let probe = functions.open(&left, params, eval)?;
                        let forward = matches!(output, Output::Slots(_))
                            && projection
                                .is_some_and(|p| forwards_right(p, left.len(), self.layout.len()));
                        current = Some(ActiveProbe {
                            left,
                            probe,
                            forward,
                        });
                        stats.loops += 1;
                    };
                    let size = match &mut sample {
                        Some(sample) => sample.pull(next, |n| n.get()),
                        None => next(),
                    }?;
                    // Keep producer diagnostics ahead of projection diagnostics
                    // for this batch, including when a column can fail.
                    if size.is_some() && project_rows {
                        let (Some(active), Some(project), Some(workspace)) =
                            (&current, projection, &workspace)
                        else {
                            return Err(Error::InvalidProgram.into());
                        };
                        if active.forward {
                            eval.check_iteration(0)?;
                            return Ok(size);
                        }
                        let left = &active.left;
                        for (index, right) in slots.chunks_exact(self.layout.len()).enumerate() {
                            eval.check_iteration(index)?;
                            let get = |slot: usize| {
                                left.get(slot)
                                    .or_else(|| right.get(slot - left.len()))
                                    .ok_or(Error::MissingInput)
                            };
                            match &mut output {
                                Output::Slots(out) => {
                                    append_projection(project, get, params, eval, workspace, out)?
                                }
                                Output::Rows(out) => {
                                    out.push(project_slots(project, get, params, eval, workspace)?)
                                }
                                Output::Count => return Err(Error::InvalidProgram.into()),
                            }
                        }
                        scratch.recycle(&mut slots)?;
                    }
                    Ok(size)
                });
                if let Some(metrics) = control.metrics {
                    metrics.record_probes(self.join, stats);
                }
                result
            },
        )
    }
}
