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

//! Per-execution scalar subquery slots, shared by scoped and suspended pulls.
use super::*;
use crate::operator::projection::ProjectionExt;
use crate::operator::Reservation;
use physical_plan::OperatorKind;
use physical_plan::{ProbeScope, ScalarApplication, ScalarProbe};
use std::cell::{OnceCell, RefCell};

type Retained = (ScalarValue, Reservation);
pub(super) type Slot = OnceCell<Retained>;

// A single-pass operator owns its initplans in its ordinary scan slots.
// Only an enclosing rescan needs a map that outlives those slots. The plan
// owns the probes, so their addresses are stable across every reopening.
#[derive(Default)]
pub(super) enum Constants {
    #[default]
    SinglePass,
    Rescan(RefCell<std::collections::HashMap<usize, Retained>>),
}

impl<'a> Inputs<'a> {
    // Nested rescans share the outermost owner. Closing it frees every
    // initplan, including those reached only in a short-circuited subquery.
    pub(super) fn rescanned(self, owner: &'a Constants) -> Self {
        match self.constants {
            Constants::SinglePass => Self {
                constants: owner,
                ..self
            },
            Constants::Rescan(_) => self,
        }
    }
}

impl Constants {
    pub(super) fn rescans() -> Self {
        Self::Rescan(RefCell::default())
    }

    pub(super) fn get_or_evaluate<T, I, E: From<crate::operator::MemoryLimit>>(
        &self,
        probe: &ScalarProbe<T, I>,
        local: Option<&Slot>,
        memory: &MemoryBudget,
        evaluate: impl FnOnce() -> Result<ScalarValue, E>,
    ) -> Result<ScalarValue, E> {
        if !probe.fixed_for_scan() || matches!(probe.kind, physical_plan::ProbeKind::StartupFilter)
        {
            return evaluate();
        }
        let shared = match (self, probe.scope) {
            (Self::Rescan(cache), ProbeScope::Statement) => Some(cache),
            _ => None,
        };
        let key = std::ptr::from_ref(probe).addr();
        if let Some(cache) = shared {
            if let Some((value, _)) = cache.borrow().get(&key) {
                return Ok(value.clone());
            }
        } else if let Some(slot) = local {
            if let Some((value, _)) = slot.get() {
                return Ok(value.clone());
            }
        } else {
            return evaluate();
        }
        // Never hold a map borrow while evaluating another subquery.
        let value = evaluate()?;
        let mut held = memory.reserve();
        held.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
        if let Some(cache) = shared {
            cache.borrow_mut().insert(key, (value.clone(), held));
        } else if let Some(slot) = local {
            slot.get_or_init(|| (value.clone(), held));
        }
        Ok(value)
    }
}

/// Only complete results can be replayed. The column buffers own their
/// storage charges, while this directory owns the extra chunk metadata.
struct TestRows {
    chunks: Vec<DataChunk>,
    held: Reservation,
}

impl TestRows {
    fn build<R: StatementReader>(
        input: &Operator<R::Table, R::Index>,
        inputs: Inputs<'_>,
        ctx: &Context<'_, R>,
    ) -> Result<Option<Self>, R::Error> {
        // The planner also materializes a single projected row with
        // potentially volatile expressions. Never re-execute that case.
        let can_rescan = matches!(&input.kind, OperatorKind::Projection { input, .. }
            if matches!(input.kind, OperatorKind::Scan { .. }));
        let request = inner::build_request(input, NonZeroUsize::new(64).unwrap());
        let mut rows = Self { chunks: Vec::new(), held: ctx.memory.reserve() };
        let mut occupied = 0usize;
        let mut read = 0usize;
        let mut complete = false;
        instantiate(input, inputs.subquery(), ctx.reader, ctx.control, ctx.eval, ctx.memory, &mut |pull| {
            loop {
                let mut batch = DataChunk::default();
                if pull(request, &mut batch)? == PullResult::End {
                    complete = true;
                    return Ok(());
                }
                ctx.control.check()?;
                read += batch.logical_len();
                let metadata = batch.retained_metadata_bytes(rows.chunks.last());
                if can_rescan {
                    if let Some(limit) = ctx.memory.sort_target {
                        occupied = occupied.saturating_add(size_of::<DataChunk>())
                            .saturating_add(metadata).saturating_add(batch.array_bytes());
                        if occupied > limit { return Ok(()); }
                    }
                }
                if let Err(error) = rows.held.reserve_slot(&mut rows.chunks)
                    .and_then(|_| rows.held.grow(metadata))
                {
                    if !can_rescan { return Err(error.into()); }
                    return Ok(());
                }
                rows.chunks.push(batch);
            }
        })?;
        if let Some(metrics) = ctx.control.metrics {
            metrics.record_build(input, read as u64, complete.then_some(read));
        }
        Ok(complete.then_some(rows))
    }
}

pub(super) struct Cache {
    filters: physical_expr::ExpressionGroup,
    filter_workspace: physical_expr::ExpressionWorkspace,
    projection_workspace: physical_expr::ExpressionWorkspace,
    live_scan: bool,
    input: DataChunk,
    position: usize,
    shared: Option<Vec<usize>>,
    memberships: Vec<OnceCell<Option<inner::NumericKeys>>>,
    lookups: Vec<OnceCell<Option<inner::FirstRows>>>,
    buffered_tests: Vec<OnceCell<Option<TestRows>>>,
    constants: Vec<Slot>,
    rescans: Constants,
    buffered: inner::SemiReplay,
    joined: Option<usize>,
    reservation: Reservation,
    build: Option<(usize, physical_expr::InputSlot, physical_expr::InputSlot)>,
}

impl Cache {
    pub fn start<R: StatementReader>(
        application: &ScalarApplication<'_, R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<Option<Box<Self>>, R::Error> {
        let probes = application.probes;
        let memory = ctx.memory;
        let filters = physical_expr::ExpressionGroup::predicates(
            physical_expr::bind_filter_constants(
                application.filters,
                ctx.inputs.parameters,
                ctx.eval,
            )?
            .into_owned(),
        );
        let live_scan = probes.iter().any(|probe| {
            matches!(&probe.input,
            Operator { kind: OperatorKind::Scan { table, .. }, .. } if !ctx.reader.cacheable(table))
        });

        let build = probes.iter().enumerate().find_map(|(i, probe)| {
            let physical_plan::ProbeKind::IntegerExists {
                outer,
                inner,
                strategy: physical_plan::ExistsStrategy::HashOuter,
            } = probe.kind
            else {
                return None;
            };
            let Operator {
                kind: OperatorKind::Scan { .. },
                ..
            } = &probe.input
            else {
                return None;
            };
            Some((i, outer, inner))
        });

        let state = Box::new(Self {
            filter_workspace: filters.workspace(),
            filters,
            projection_workspace: application
                .projection
                .map(ProjectionExt::workspace)
                .unwrap_or_default(),
            live_scan,
            input: DataChunk::default(),
            position: 0,
            shared: ScalarProbe::shared_slots(probes),
            memberships: probes.iter().map(|_| OnceCell::new()).collect(),
            lookups: probes.iter().map(|_| OnceCell::new()).collect(),
            buffered_tests: probes.iter().map(|_| OnceCell::new()).collect(),
            constants: probes.iter().map(|_| OnceCell::new()).collect(),
            rescans: Constants::rescans(),
            buffered: Default::default(),
            joined: None,
            reservation: memory.reserve(),
            build,
        });
        let Context {
            reader,
            control,
            eval,
            memory,
            ..
        } = *ctx;
        // This test reads only ancestor slots. Run it before opening the
        // local scan, with a new value for each enclosing invocation.
        for (probe, cell) in probes.iter().zip(&state.constants) {
            if !matches!(probe.kind, physical_plan::ProbeKind::StartupFilter) {
                continue;
            }
            control.check()?;
            let value = execute_probe(probe, ctx.inputs, reader, control, eval, memory)?;
            if value.truth().map_err(physical_expr::Error::from)? != values::Truth::True {
                return Ok(None);
            }
            let mut held = memory.reserve();
            held.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
            cell.get_or_init(|| (value, held));
        }

        Ok(Some(state))
    }

    pub fn pull<R: StatementReader>(
        &mut self,
        node: &Operator<R::Table, R::Index>,
        application: &ScalarApplication<'_, R::Table, R::Index>,
        ctx: &Context<'_, R>,
        child: &mut ColumnPull<'_, R::Error>,
        max: NonZeroUsize,
        output: &mut DataChunk,
        rejected: &mut Option<u64>,
    ) -> Result<bool, R::Error> {
        let Self {
            filters,
            filter_workspace,
            projection_workspace,
            live_scan,
            input,
            position,
            shared,
            memberships,
            lookups,
            buffered_tests,
            constants,
            rescans,
            buffered,
            joined,
            reservation,
            build,
        } = self;
        let Context {
            reader,
            inputs,
            control,
            eval,
            memory,
        } = *ctx;
        let params = inputs.parameters;
        let probes = application.probes;
        let projection = application.projection;
        if let Some((i, outer, inner)) = build.take() {
            let (rows, complete) = inner::right_semi_join(
                child,
                application.outer,
                input,
                reader,
                &probes[i].input,
                node,
                outer,
                inner,
                control,
                reservation,
                inputs.cache,
            )?;
            *buffered = rows;
            if complete {
                *joined = Some(i);
            }
        }
        // Keep the outer batch through the last lazy slot and output write.
        // Evaluate a potentially expanding target before pulling its next
        // input. Two wide values on different rows need not coexist, and
        // a one-row result must not reserve a full set of offset buffers.
        let expands = matches!(projection, Some(physical_plan::Projection::Expressions { items, .. })
            if items.iter().any(|item| matches!(item,
                physical_plan::ProjectionItem::Compute { expr, .. } if expr.produces_payload())));
        let max = if expands { NonZeroUsize::MIN } else { max };
        let mut columns = columnar::Columns::new(&node.output, inputs.cache, max.get());
        let layout = &application.outer.output;
        let prefix = physical_plan::Projection::Prefix(layout.len() + probes.len());
        let project = projection.unwrap_or(&prefix);
        let mut remaining = max.get();
        while let Some(demand) = NonZeroUsize::new(remaining) {
            control.check()?;
            let replay = buffered.current();
            let (batch, physical) = if let Some(row) = replay {
                row
            } else if joined.is_some() {
                break;
            } else {
                if input.logical_len() == 0 {
                    let demand = if *live_scan {
                        NonZeroUsize::MIN
                    } else {
                        demand
                    };
                    if child(demand, input)? == PullResult::End {
                        break;
                    }
                }
                let physical = input
                    .rows()
                    .position(*position, input.physical_len())
                    .ok_or(Error::InvalidRow)?;
                (&*input, physical)
            };
            let eval = eval.at(physical, inputs.cache);
            let read = |slot| Ok(batch.value(layout, physical, slot)?);
            let parent = physical_expr::OuterBindings::new(layout.len(), &read);
            // Treat each subquery as a lazy slot. CASE and COALESCE
            // must not evaluate a branch the expression never reads.
            let slots: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
            let get = |slot: usize| -> Result<ScalarValue, Error> {
                if slot < parent.len() {
                    return parent.value(slot);
                }
                let index = slot - parent.len();
                let index = shared
                    .as_ref()
                    .and_then(|map| map.get(index))
                    .copied()
                    .unwrap_or(index);
                let cell = slots.get(index).ok_or(physical_expr::Error::MissingInput)?;
                if let Some((value, _)) = constants[index].get() {
                    return Ok(value.clone());
                }
                let value = cell.get_or_init(|| {
                    if let physical_plan::ProbeKind::IntegerLookup {
                        key,
                        inner,
                        output,
                        first_only,
                    } = &probes[index].kind
                    {
                        let scan = &probes[index].input;
                        let previous = control
                            .metrics
                            .map(|_| lookups[index].get().map(Option::is_some));
                        let result = inner::integer_lookup(
                            &lookups[index],
                            reader,
                            scan,
                            || {
                                ColumnEvaluation::borrowed(&|slot, _| parent.value(slot.0), params, eval)
                                    .value(key)
                            },
                            *inner,
                            *output,
                            *first_only,
                            control,
                            memory,
                        )?;
                        if let (Some(metrics), Some(previous)) = (control.metrics, previous) {
                            let hit = previous == Some(true);
                            metrics.record_probes(
                                scan,
                                crate::operator::ProbeStats {
                                    loops: 1,
                                    rows: result.is_some().into(),
                                },
                            );
                            metrics.record_cache(
                                scan,
                                crate::operator::CacheStats {
                                    hits: hit.into(),
                                    misses: (!hit).into(),
                                    overflows: (previous.is_none()
                                        && lookups[index].get().is_some_and(Option::is_none))
                                    .into(),
                                },
                            );
                        }
                        return Ok(result.unwrap_or(ScalarValue::NULL));
                    }
                    if *joined == Some(index) {
                        return Ok(ScalarValue::bigint(1));
                    }
                    if let physical_plan::ProbeKind::IntegerExists {
                        outer,
                        inner,
                        strategy,
                    } = probes[index].kind
                    {
                        let value = inner::exists(
                            (strategy != physical_plan::ExistsStrategy::Rescan)
                                .then_some(&memberships[index]),
                            reader,
                            &probes[index].input,
                            inputs,
                            &parent.value(outer.0)?,
                            inner,
                            control,
                            eval,
                            memory,
                        )?;
                        if let Some(metrics) = control.metrics {
                            let matched = value.truth().map_err(physical_expr::Error::from)?
                                == values::Truth::True;
                            metrics.record_probes(
                                &probes[index].input,
                                crate::operator::ProbeStats {
                                    loops: 1,
                                    rows: matched.into(),
                                },
                            );
                        }
                        return Ok(value);
                    }
                    let context = EvalContext {
                        outer: Some(parent),
                        ..eval
                    };
                    if let physical_plan::ProbeKind::RowTest {
                        any,
                        materialize: true,
                        ..
                    } = &probes[index].kind
                    {
                        let cache = &buffered_tests[index];
                        if cache.get().is_none() {
                            let rows = TestRows::build(
                                &probes[index].input,
                                inputs.rescanned(rescans),
                                ctx,
                            )?;
                            cache.get_or_init(|| rows);
                        }
                        if let Some(Some(rows)) = cache.get() {
                            let mut answer = None;
                            let mut read = 0;
                            let probe = &probes[index];
                            'compare: for right in &rows.chunks {
                                for position in right.rows().iter(right.physical_len()) {
                                    control.check()?;
                                    read += 1;
                                    if compare_probe_row(&probe.kind, right, &probe.input.output,
                                        position, params, context, &mut answer)?
                                    {
                                        break 'compare;
                                    }
                                }
                            }
                            if let Some(metrics) = control.metrics {
                                metrics.record_probes(
                                    &probes[index].input,
                                    crate::operator::ProbeStats {
                                        loops: 1,
                                        rows: read,
                                    },
                                );
                            }
                            return Ok(answer.unwrap_or_else(|| ScalarValue::bigint(i64::from(!*any))));
                        }
                    }
                    let probe = &probes[index];
                    let inputs = if probe.scope == ProbeScope::Row {
                        inputs.rescanned(rescans)
                    } else {
                        inputs
                    };
                    evaluate_probe(
                        probe,
                        inputs,
                        Some(&constants[index]),
                        reader,
                        control,
                        context,
                        memory,
                    )
                });
                value.as_ref().cloned().map_err(|_| Error::InvalidRow)
            };
            let row = (|| -> Result<_, Error> {
                if !filter_workspace
                    .borrowed(&|slot, _| get(slot.0), params, eval)?
                    .matches(filters, |_| {})?
                {
                    if let Some(count) = rejected {
                        *count += 1;
                    }
                    return Ok(None);
                }
                crate::operator::projection::project_slots(
                    project, batch, physical, get, params, eval, projection_workspace, &mut columns,
                ).map(Some)
            })();
            // The borrowed input interface can only carry scalar errors.
            // Return the original storage or SQL error at this boundary.
            if row.is_err() {
                for slot in slots {
                    if let Some(Err(error)) = slot.into_inner() {
                        return Err(error);
                    }
                }
            }
            let more = row?;
            if replay.is_some() {
                buffered.consume(reservation);
            } else {
                *position += 1;
                if *position == input.logical_len() {
                    *position = 0;
                    input.clear();
                }
            }
            if let Some(more) = more {
                remaining -= 1;
                if !more {
                    break;
                }
            }
        }
        Ok(columns.finish(output)?)
    }
}
