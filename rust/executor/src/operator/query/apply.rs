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
use crate::plan::{ProbeScope, ScalarApplication, ScalarProbe};
use std::cell::{OnceCell, RefCell};

// An independent probe can be nested inside a correlated subtree. Reopening
// that subtree must not repeat a volatile expression in its initplan. Probes
// live in the plan's vectors and their addresses stay stable for this run.
#[derive(Default)]
pub(super) struct Constants(RefCell<std::collections::HashMap<usize, (ScalarValue, Reservation)>>);

impl Constants {
    pub(super) fn get_or_evaluate<T, I, E: From<crate::operator::MemoryLimit>>(
        &self,
        probe: &ScalarProbe<T, I>,
        memory: &MemoryBudget,
        evaluate: impl FnOnce() -> Result<ScalarValue, E>,
    ) -> Result<ScalarValue, E> {
        if probe.scope != ProbeScope::Statement
            || matches!(probe.kind, crate::plan::ProbeKind::StartupFilter)
        {
            return evaluate();
        }
        let key = std::ptr::from_ref(probe).addr();
        if let Some((value, _)) = self.0.borrow().get(&key) {
            return Ok(value.clone());
        }
        // Nested probes may consult this cache while evaluating the value.
        let value = evaluate()?;
        let mut reservation = memory.reserve();
        reservation.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
        self.0
            .borrow_mut()
            .insert(key, (value.clone(), reservation));
        Ok(value)
    }
}

pub(super) struct Cache {
    filters: crate::plan::ExpressionGroup,
    filter_workspace: crate::expression::ExpressionWorkspace,
    projection_workspace: crate::expression::ExpressionWorkspace,
    live_scan: bool,
    shared: Option<Vec<usize>>,
    memberships: Vec<OnceCell<Option<inner::NumericKeys>>>,
    lookups: Vec<OnceCell<Option<inner::FirstRows>>>,
    buffered_tests: Vec<OnceCell<Option<(Vec<Row>, Reservation)>>>,
    constants: Vec<OnceCell<(ScalarValue, Reservation)>>,
    buffered: std::collections::VecDeque<Row>,
    joined: Option<usize>,
    reservation: Reservation,
    build: Option<(usize, crate::plan::InputSlot, crate::plan::InputSlot)>,
}

impl Cache {
    pub fn start<R: StatementReader>(
        application: &ScalarApplication<'_, R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<Option<Box<Self>>, R::Error> {
        let probes = application.probes;
        let memory = ctx.memory;
        let filters = crate::plan::ExpressionGroup::predicates(
            crate::expression::bind_filter_constants(
                application.filters,
                ctx.inputs.parameters,
                ctx.eval,
            )?
            .into_owned(),
        );
        let live_scan = probes.iter().any(|probe| {
            matches!(&probe.input,
            Operator::Scan { table, .. } if !ctx.reader.cacheable(table))
        });

        let build = probes.iter().enumerate().find_map(|(i, probe)| {
            let crate::plan::ProbeKind::IntegerExists {
                outer,
                inner,
                strategy: crate::plan::ExistsStrategy::HashOuter,
            } = probe.kind
            else {
                return None;
            };
            let Operator::Scan { .. } = &probe.input else {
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
            shared: ScalarProbe::shared_slots(probes),
            memberships: probes.iter().map(|_| OnceCell::new()).collect(),
            lookups: probes.iter().map(|_| OnceCell::new()).collect(),
            buffered_tests: probes.iter().map(|_| OnceCell::new()).collect(),
            constants: probes.iter().map(|_| OnceCell::new()).collect(),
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
            if !matches!(probe.kind, crate::plan::ProbeKind::StartupFilter) {
                continue;
            }
            control.check()?;
            let value = evaluate_probe(probe, ctx.inputs, reader, control, eval, memory)?;
            if value.truth().map_err(crate::expression::Error::from)?
                != crate::expression::Truth::True
            {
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
        child: &mut Pull<'_, R::Error>,
        max: NonZeroUsize,
        rejected: &mut Option<u64>,
    ) -> Batch<R::Error> {
        let Self {
            filters,
            filter_workspace,
            projection_workspace,
            live_scan,
            shared,
            memberships,
            lookups,
            buffered_tests,
            constants,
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
                reader,
                &probes[i].input,
                node,
                outer,
                inner,
                control,
                reservation,
            )?;
            *buffered = rows;
            if complete {
                *joined = Some(i);
            }
        }
        collect_rows(max, |request| {
            let batch = if !buffered.is_empty() {
                buffered
                    .drain(..request.get().min(buffered.len()))
                    .collect()
            } else if joined.is_some() {
                return Ok(None);
            } else if let Some(rows) = child(if *live_scan {
                NonZeroUsize::MIN
            } else {
                request
            })? {
                rows
            } else {
                return Ok(None);
            };
            let mut output = Vec::new();
            for left in batch {
                // Treat each subquery as a lazy slot. CASE and COALESCE
                // must not evaluate a branch the expression never reads.
                let slots: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
                let get = |slot: usize| -> Result<&ScalarValue, Error> {
                    if let Some(value) = left.get(slot) {
                        return Ok(value);
                    }
                    let index = slot - left.len();
                    let index = shared
                        .as_ref()
                        .and_then(|map| map.get(index))
                        .copied()
                        .unwrap_or(index);
                    let cell = slots
                        .get(index)
                        .ok_or(crate::expression::Error::MissingInput)?;
                    if let Some((value, _)) = constants[index].get() {
                        return Ok(value);
                    }
                    let value = cell.get_or_init(|| {
                        let parent = left.as_slice();
                        if let crate::plan::ProbeKind::IntegerLookup {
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
                                || key.evaluate_with_values(parent, params, eval),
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
                        if let crate::plan::ProbeKind::IntegerExists {
                            outer,
                            inner,
                            strategy,
                        } = probes[index].kind
                        {
                            let value = inner::exists(
                                (strategy != crate::plan::ExistsStrategy::Rescan)
                                    .then_some(&memberships[index]),
                                reader,
                                &probes[index].input,
                                inputs,
                                parent.get(outer.0),
                                inner,
                                control,
                                memory,
                            )?;
                            if let Some(metrics) = control.metrics {
                                let matched =
                                    value.truth().map_err(crate::expression::Error::from)?
                                        == crate::expression::Truth::True;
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
                        if let crate::plan::ProbeKind::RowTest {
                            comparison,
                            any,
                            materialize: true,
                            ..
                        } = &probes[index].kind
                        {
                            let cache = &buffered_tests[index];
                            if cache.get().is_none() {
                                let mut rows = Vec::new();
                                let mut held = memory.reserve();
                                let mut complete = true;
                                instantiate(
                                    &probes[index].input,
                                    inputs.subquery(),
                                    reader,
                                    control,
                                    eval,
                                    memory,
                                    &mut |pull| {
                                        while let Some(batch) = pull(NonZeroUsize::MIN)? {
                                            for row in batch {
                                                let size =
                                                    row_bytes(&row) + size_of::<Vec<ScalarValue>>();
                                                if held.exceeds_sort_target(size)
                                                    || held.grow(size).is_err()
                                                {
                                                    complete = false;
                                                    return Ok(());
                                                }
                                                rows.push(row);
                                            }
                                        }
                                        Ok(())
                                    },
                                )?;
                                // If it does not fit, discard the prefix and stream
                                // on demand for this and all following outer rows.
                                if let Some(metrics) = control.metrics {
                                    // A rejected row has already been read from the producer.
                                    let read = rows.len() as u64 + u64::from(!complete);
                                    metrics.record_build(
                                        &probes[index].input,
                                        read,
                                        complete.then_some(rows.len()),
                                    );
                                }
                                cache.get_or_init(|| complete.then_some((rows, held)));
                            }
                            if let Some(Some((rows, _))) = cache.get() {
                                let mut answer = ScalarValue::bigint(i64::from(!*any));
                                let mut remaining = rows.iter();
                                for row in remaining.by_ref() {
                                    control.check()?;
                                    let truth =
                                        compare_probe_row(comparison, row, params, context)?
                                            .truth()
                                            .map_err(Error::from)?;
                                    match truth {
                                        crate::expression::Truth::Unknown => {
                                            answer = ScalarValue::NULL
                                        }
                                        t if (t == crate::expression::Truth::True) == *any => {
                                            answer = ScalarValue::bigint(i64::from(*any));
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(metrics) = control.metrics {
                                    metrics.record_probes(
                                        &probes[index].input,
                                        crate::operator::ProbeStats {
                                            loops: 1,
                                            rows: (rows.len() - remaining.len()) as u64,
                                        },
                                    );
                                }
                                return Ok(answer);
                            }
                        }
                        let probe = &probes[index];
                        let value =
                            evaluate_probe(probe, inputs, reader, control, context, memory)?;
                        if probe.scope == ProbeScope::Scan {
                            // Reopening the enclosing subtree discards this value.
                            let mut held = memory.reserve();
                            held.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
                            constants[index].get_or_init(|| (value.clone(), held));
                        }
                        Ok(value)
                    });
                    value.as_ref().map_err(|_| Error::InvalidRow)
                };
                let row = (|| -> Result<_, Error> {
                    if !filters.matches_with_input(
                        |slot, ty| Ok(get(slot.0)?.view(ty)?),
                        params,
                        eval,
                        filter_workspace,
                    )? {
                        if let Some(count) = rejected {
                            *count += 1;
                        }
                        return Ok(None);
                    }
                    match &projection {
                        Some(project) => crate::operator::projection::project_slots(
                            project,
                            get,
                            params,
                            eval,
                            projection_workspace,
                        )
                        .map(Some),
                        None => (0..left.len() + probes.len())
                            .map(|slot| get(slot).cloned())
                            .collect::<Result<Vec<_>, _>>()
                            .map(Some),
                    }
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
                if let Some(row) = row? {
                    output.push(row);
                }
            }
            Ok(Some(output))
        })
    }
}
