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

//! Build an independent state tree for every execution of a read-only plan.
mod inner;
mod scan;
mod stream;
mod subquery;

use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::{FilterOperator, LimitOperator, ProjectionOperator, TableScanOperator};
use crate::plan::{IndexSearch, Operator, PhysicalPlan, PrimaryScan, ScanAccess};
use crate::projection::Project;
use crate::state::{Counters, OperatorState, OperatorStatistics, OuterBindings, RowBatch, State};
use crate::{
    BatchSource, Cursor, ExecContext, IndexReader, PartitionReader, ReadInterruption, Scan, ScanBounds,
    StatementReader,
};
use scalar::{Error, EvalContext};
use sql_types::RowLayout;
use std::cell::{Cell, OnceCell};
use std::num::NonZeroUsize;
use stream::*;
use values::{RowAccess, ScalarValue};

#[derive(Clone, Copy)]
struct Evaluation<'a> {
    parameters: &'a [ScalarValue],
    context: EvalContext<'a>,
}
impl Evaluation<'_> {
    fn bind<'row>(&'row self, outer: OuterBindings<'row>) -> EvalContext<'row> {
        EvalContext {
            outer,
            ..self.context
        }
    }
}

/// The result consumer can pull or close. Only a parent operator can rescan.
pub struct QueryBatches<'a, E> {
    layout: &'a RowLayout,
    root: State<'a, E>,
    control: ExecContext<'a>,
    outer: OuterBindings<'a>,
    ordered: bool,
    finished: bool,
}

impl<E: From<ReadInterruption> + From<Error>> QueryBatches<'_, E> {
    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    pub fn close(&mut self) {
        self.finished = true;
        self.root.close();
    }

    /// A failed request never publishes the completed prefix of the batch.
    pub fn read_into(&mut self, output: &mut RowBatch) -> Result<bool, E> {
        output.clear();
        if self.finished {
            return Ok(false);
        }
        let result = self.pull(output);
        if !matches!(result, Ok(true)) {
            output.clear();
            self.close();
        }
        result
    }

    fn pull(&mut self, output: &mut RowBatch) -> Result<bool, E> {
        self.control.check()?;
        if self.ordered && output.required_rows().get() > 1 {
            let mut single = RowBatch::new(NonZeroUsize::MIN);
            while output.len() < output.required_rows().get() {
                self.root.next_batch(&mut single, self.outer)?;
                if single.is_empty() {
                    break;
                }
                output.append(&mut single);
            }
        } else {
            self.root.next_batch(output, self.outer)?;
        }
        self.control.check()?;
        Ok(!output.is_empty())
    }

    pub fn next_batch(&mut self, demand: NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        let mut batch = RowBatch::new(demand);
        Ok(self.read_into(&mut batch)?.then(|| batch.take_rows()))
    }
}

pub fn execute<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    consume: impl FnOnce(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    run_query(
        plan,
        Evaluation {
            parameters,
            context: eval,
        },
        reader,
        control,
        &memory,
        None,
        consume,
    )
}

/// Statistics follow the activation tree in pre-order. Fused expression
/// groups report through the operator driving them. Failed attempts are visible.
pub fn execute_with_statistics<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    statistics: &mut Vec<OperatorStatistics>,
    consume: impl FnOnce(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    let cells = vec![Cell::new(OperatorStatistics::default()); plan.operator_count];
    let result = run_query(
        plan,
        Evaluation {
            parameters,
            context: eval,
        },
        reader,
        control,
        &memory,
        Some(&cells),
        consume,
    );
    statistics.clear();
    statistics.extend(
        cells
            .into_iter()
            .map(Cell::into_inner)
            .filter(|s| !s.operator.is_empty()),
    );
    result
}

// The thread scope owns an allocation. Serial plans never need it.
fn with_workers<'env, T>(
    parallel: bool,
    run: impl for<'scope> FnOnce(Option<&'scope std::thread::Scope<'scope, 'env>>) -> T,
) -> T {
    if parallel {
        std::thread::scope(|scope| run(Some(scope)))
    } else {
        run(None)
    }
}

fn run_query<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    evaluation: Evaluation<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    statistics: Option<&[Cell<OperatorStatistics>]>,
    consume: impl FnOnce(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let execution = control.execution();
    let context = evaluation.context.with_control(&execution);
    let parameters = evaluation.parameters;
    // A single point or range scan needs one stable handle, no heap array.
    let single;
    let multiple;
    let resources: &[_] = match plan.resources {
        0 => &[],
        1 => {
            single = scan::Resources::new();
            std::slice::from_ref(&single)
        }
        count => {
            multiple = (0..count).map(|_| scan::Resources::new()).collect::<Vec<_>>();
            &multiple
        }
    };
    // Even on error, cursors drop before prepared handles. A parallel scan's
    // workers finish before the handles or the statement snapshot go away.
    with_workers(plan.parallel, |scope| {
        let mut factory = StateFactory {
            evaluation: Evaluation { parameters, context },
            reader,
            control,
            memory,
            scope,
            resources: resources.iter(),
            statistics: statistics.unwrap_or_default().iter().enumerate(),
            current: Counters::default(),
        };
        let root = factory.build(plan.root(), plan.scan_slots.as_deref())?;
        consume(QueryBatches {
            layout: plan.output(),
            root,
            control,
            outer: context.outer,
            ordered: plan.ordered,
            finished: false,
        })
    })
}

struct StateFactory<'a, 'env, 'plan: 'env, R: StatementReader> {
    evaluation: Evaluation<'plan>,
    reader: &'plan R,
    control: ExecContext<'plan>,
    memory: &'plan MemoryBudget,
    scope: Option<&'a std::thread::Scope<'a, 'env>>,
    resources: std::slice::Iter<'a, scan::Resources<R>>,
    statistics: std::iter::Enumerate<std::slice::Iter<'a, Cell<OperatorStatistics>>>,
    current: Counters<'a>,
}

impl<'a, 'plan, R: StatementReader> StateFactory<'a, '_, 'plan, R> {
    fn counters(&mut self, name: &'static str) -> Counters<'a> {
        let Some((node_id, cell)) = self.statistics.next() else {
            return Counters::default();
        };
        cell.set(OperatorStatistics {
            node_id,
            parent_id: self.current.0.map(|parent| parent.get().node_id),
            operator: name,
            ..Default::default()
        });
        Counters(Some(cell))
    }

    fn build(
        &mut self,
        node: &'plan Operator<R::Table, R::Index>,
        slots: Option<&'plan [usize]>,
    ) -> Result<State<'a, R::Error>, R::Error> {
        let evaluation = self.evaluation;
        let control = self.control;
        let memory = self.memory;
        let parent = self.current;
        let statistics = self.counters(node.name());
        self.current = statistics;

        // A scalar probe is lazy. Evaluate its enclosing projection and predicate
        // with the same per-row input accessor so CASE can skip an unused branch.
        let (applied, projection) = match node {
            Operator::Projection(ProjectionOperator { input, expressions }) => (&**input, Some(expressions)),
            _ => (node, None),
        };
        let (applied, filters) = match applied {
            Operator::Filter(FilterOperator { input, predicates }) => (&**input, Some(predicates)),
            _ => (applied, None),
        };
        let state = if let Operator::ScalarApply { outer, probes } = applied {
            statistics.record(|stats| stats.operator = "ScalarApply");
            self.apply(outer, probes, projection, filters, slots)?
        } else {
            match node {
                Operator::OneRow => State::new(ValuesState {
                    rows: None,
                    position: 0,
                    workspace: Default::default(),
                    evaluation,
                }),
                Operator::Values { rows } => State::new(ValuesState {
                    rows: Some(rows),
                    position: 0,
                    workspace: scalar::ExpressionWorkspace::for_groups(rows.iter()),
                    evaluation,
                }),
                Operator::TableScan(TableScanOperator { table, access }) => {
                    self.scan(table, access, slots)?
                }
                Operator::Projection(ProjectionOperator { input, expressions }) => {
                    let input = self.build(input, slots)?;
                    if let Some(width) = expressions.prefix_width() {
                        State::new(PrefixState { input, width })
                    } else {
                        State::new(ProjectionState {
                            input,
                            pending: RowBatch::new(NonZeroUsize::MIN),
                            project: Project::new(expressions),
                            evaluation,
                        })
                    }
                }
                Operator::Filter(FilterOperator { input, predicates }) => State::new(FilterState {
                    counters: statistics,
                    pending: RowBatch::new(NonZeroUsize::MIN),
                    input: self.build(input, slots)?,
                    predicates,
                    workspace: predicates.workspace(),
                    evaluation,
                }),
                Operator::Limit(LimitOperator { input, count: 0, .. }) => State::new(scan::ValidateState {
                    input,
                    reader: self.reader,
                }),
                Operator::Limit(LimitOperator { input, count, offset }) => State::new(LimitState {
                    input: self.build(input, slots)?,
                    count: *count,
                    offset: *offset,
                    remaining: *count,
                    skip: *offset,
                }),
                Operator::BindOuter { input } => State::new(BindOuterState(self.build(input, slots)?)),
                Operator::FunctionScan { function, ordinality } => State::new(FunctionScanState {
                    function,
                    ordinality: *ordinality,
                    evaluation,
                    rows: None,
                }),
                Operator::Append { children } => State::new(AppendState {
                    inputs: children
                        .iter()
                        .map(|node| self.build(node, None))
                        .collect::<Result<_, _>>()?,
                    current: 0,
                }),
                Operator::ScalarApply { .. } => unreachable!(),
                Operator::ScalarSubquery { input, result_type } => State::new(ScalarSubqueryState {
                    input: self.build(input, slots)?,
                    result_type,
                    delivered: false,
                }),
                Operator::Sort {
                    input,
                    input_layout,
                    keys,
                } => State::new(crate::operators::SortState::new(
                    self.build(input, slots)?,
                    keys,
                    input_layout,
                    control,
                    memory,
                )?),
                Operator::Distinct {
                    input,
                    input_layout,
                    keys,
                } => State::new(crate::groups::DistinctState::new(
                    self.build(input, slots)?,
                    keys,
                    input_layout,
                    memory,
                )?),
                Operator::Aggregate {
                    input,
                    input_layout,
                    keys,
                    expressions,
                } => State::new(crate::groups::AggregateState::new(
                    self.build(input, slots)?,
                    keys,
                    input_layout,
                    expressions,
                    control,
                    memory,
                )?),
                Operator::RowNumber {
                    input,
                    input_layout,
                    function,
                    partition,
                    output,
                } => State::new(crate::groups::RowNumberState::new(
                    self.build(input, slots)?,
                    partition,
                    input_layout,
                    *output,
                    *function,
                    memory,
                )?),
                Operator::NestedLoop {
                    outer,
                    inner,
                    probe,
                    condition,
                } => {
                    let left = self.build(outer, slots)?;
                    let right = if condition.lateral {
                        let crate::plan::Inner::Query(plan) = inner else {
                            return Err(R::invalid_row());
                        };
                        self.build(plan.root(), plan.scan_slots.as_deref())?
                    } else {
                        let probe = self.join_scan(inner, *probe, condition)?;
                        probe.track(self.counters("InnerScan"))
                    };
                    State::new(
                        crate::nested_loop::NestedLoopJoinState::new(
                            left,
                            right,
                            condition,
                            evaluation.parameters,
                            evaluation.context,
                            memory,
                        )
                        .with_counters(statistics),
                    )
                }
                Operator::IndexNestedLoopJoin(join) => {
                    let left = self.build(&join.outer, slots)?;
                    let right = self.index_probe(join)?;
                    let right = right.track(self.counters("IndexProbe"));
                    State::new(
                        crate::nested_loop::NestedLoopJoinState::new(
                            left,
                            right,
                            &join.condition,
                            evaluation.parameters,
                            evaluation.context,
                            memory,
                        )
                        .with_counters(statistics),
                    )
                }
                Operator::SubqueryFilter {
                    outer,
                    inner,
                    predicates,
                    test,
                } => {
                    let child = self.build(outer, slots)?;
                    self.subquery_filter(child, inner, predicates, test)
                }
            }
        };
        self.current = parent;
        Ok(state.track(statistics))
    }
}
fn function_rows(
    function: &scalar::PhysicalExpr,
    ordinality: bool,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>>>, scalar::Error> {
    let rows = function.evaluate_set(parameters, eval)?;
    if !ordinality {
        return Ok(rows);
    }
    Ok(Box::new((1_i64..).zip(rows).map(|(number, mut row)| {
        row.push(ScalarValue::bigint(number));
        row
    })))
}
