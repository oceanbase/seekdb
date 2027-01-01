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
use physical_plan::{Inner, InnerReuse, JoinMethod, JoinOutput, Projection, RangeFunction};
use std::num::NonZeroUsize;

enum Output<'a> {
    Count,
    Rows(&'a mut Vec<Row>),
    Slots(&'a mut Row),
}

type Pull<'a, E> = dyn FnMut(NonZeroUsize, Output<'_>) -> Result<Option<NonZeroUsize>, E> + 'a;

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
            consume(&mut |max, _| stream(max, Output::Count))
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
            crate::operator::groups::aggregate_flat(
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
                run,
            )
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
                let mut current: Option<(Row, Probe)> = None;
                let mut stats = crate::operator::ProbeStats::default();
                let mut sample = control
                    .metrics
                    .map(|metrics| Invocation::new(metrics, self.join));
                let mut slots = Row::new();
                let result = consume(&mut |limit, mut output| {
                    let project_rows = !matches!(output, Output::Count);
                    let limit = if project_rows {
                        limit.min(super::INPUT_BATCH)
                    } else {
                        limit
                    };
                    let mut next = || loop {
                        control.check()?;
                        if let Some((left, probe)) = &mut current {
                            let count = functions.read_batch(
                                probe,
                                left,
                                params,
                                eval,
                                limit,
                                project_rows.then_some(&mut slots),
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
                        current = Some((left, probe));
                        stats.loops += 1;
                    };
                    let size = match &mut sample {
                        Some(sample) => sample.pull(next, |n| n.get()),
                        None => next(),
                    }?;
                    // Keep producer diagnostics ahead of projection diagnostics
                    // for this batch, including when a column can fail.
                    if size.is_some() && project_rows {
                        let (Some((left, _)), Some(project), Some(workspace)) =
                            (&current, projection, &workspace)
                        else {
                            return Err(Error::InvalidProgram.into());
                        };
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
                        slots.clear();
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
