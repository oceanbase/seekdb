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
use physical_plan::{ProbeScope, Projection, ProjectionItem, ScalarApplication, ScalarProbe};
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
        if !probe.fixed_for_scan() || matches!(probe.kind, physical_plan::ProbeKind::StartupFilter) {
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

pub(super) struct Cache {
    filters: physical_expr::ExpressionGroup,
    filter_workspace: physical_expr::ExpressionWorkspace,
    projection_workspace: physical_expr::ExpressionWorkspace,
    live_scan: bool,
    shared: Option<Vec<usize>>,
    memberships: Vec<OnceCell<Option<inner::NumericKeys>>>,
    lookups: Vec<OnceCell<Option<inner::FirstRows>>>,
    buffered_tests: Vec<OnceCell<Option<(Vec<Row>, Reservation)>>>,
    constants: Vec<Slot>,
    rescans: Constants,
    buffered: std::collections::VecDeque<Row>,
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
            Operator::Scan { table, .. } if !ctx.reader.cacheable(table))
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
            if value.truth().map_err(physical_expr::Error::from)?
                != values::Truth::True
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
                        .ok_or(physical_expr::Error::MissingInput)?;
                    if let Some((value, _)) = constants[index].get() {
                        return Ok(value);
                    }
                    let value = cell.get_or_init(|| {
                        let parent = left.as_slice();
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
                                parent.get(outer.0),
                                inner,
                                control,
                                memory,
                            )?;
                            if let Some(metrics) = control.metrics {
                                let matched =
                                    value.truth().map_err(physical_expr::Error::from)?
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
                                    inputs.rescanned(rescans).subquery(),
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
                                        values::Truth::Unknown => {
                                            answer = ScalarValue::NULL
                                        }
                                        t if (t == values::Truth::True) == *any => {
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
                    // Direct subquery outputs are input columns. Resolve them
                    // after filtering, before computed targets, as in the
                    // materialized input. A probe used only inside an expression
                    // stays lazy for CASE and COALESCE. The cell above keeps
                    // each probe single-use, including repeated output columns.
                    if let Some(Projection::Expressions { items, .. }) = &projection {
                        for item in items {
                            if let ProjectionItem::Forward(slot) = item {
                                if slot.0 >= left.len() {
                                    get(slot.0)?;
                                }
                            }
                        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::MemoryLimit;
    use physical_plan::{ProbeKind, ScalarOutput};

    fn scalar(scope: ProbeScope) -> ScalarProbe<(), ()> {
        ScalarProbe {
            input: Operator::OneRow,
            kind: ProbeKind::Scalar(ScalarOutput::Unspecified),
            scope,
        }
    }

    #[test]
    fn consecutive_append_arms_can_reuse_the_same_scalar_budget() {
        let bytes = size_of::<ScalarValue>();
        let memory = MemoryBudget::new(bytes, None);
        let constants = Constants::default();
        let arms = [scalar(ProbeScope::Statement), scalar(ProbeScope::Statement)];
        for probe in &arms {
            let slot = Slot::new();
            for n in 1..=2 {
                let value = constants
                    .get_or_evaluate(probe, Some(&slot), &memory, || {
                        Ok::<_, MemoryLimit>(ScalarValue::bigint(n))
                    })
                    .unwrap();
                assert_eq!(value.as_i64().unwrap(), Some(1));
            }
            assert_eq!(memory.reserve().grow(1), Err(MemoryLimit));
        }
        assert!(memory.reserve().grow(bytes).is_ok());
    }

    #[test]
    fn nested_rescans_share_only_statement_constants() {
        let bytes = 2 * size_of::<ScalarValue>();
        let memory = MemoryBudget::new(bytes, None);
        let statement = scalar(ProbeScope::Statement);
        let scan = scalar(ProbeScope::Scan);
        let outer = Constants::rescans();
        for n in 1..=2 {
            let inner = Constants::rescans();
            let inputs = Inputs {
                worker: None,
                parameters: &[],
                scan_slots: None,
                constants: &outer,
            }
            .rescanned(&inner);
            let local = Slot::new();
            let fixed = Slot::new();
            for (probe, slot, expected) in [(&statement, &fixed, 1), (&scan, &local, n)] {
                let value = inputs
                    .constants
                    .get_or_evaluate(probe, Some(slot), &memory, || {
                        Ok::<_, MemoryLimit>(ScalarValue::bigint(n))
                    })
                    .unwrap();
                assert_eq!(value.as_i64().unwrap(), Some(expected));
            }
            assert_eq!(memory.reserve().grow(1), Err(MemoryLimit));
        }
        drop(outer);
        assert!(memory.reserve().grow(bytes).is_ok());
    }
}
