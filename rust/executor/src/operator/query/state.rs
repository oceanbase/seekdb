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

//! One execution state per plan node. Only a rescan with a new correlated
//! input reinitializes a subtree. Returning a batch leaves every node live.
use physical_plan::OperatorKind;
use super::*;
use super::batch::{ColumnRun, PullResult};
use crate::operator::merge_join;
use crate::operator::groups::WindowStream;
use crate::operator::memory::Reservation;

// A rescanned subtree owns its measurements until the parent moves to the
// next outer row, reaches EOF, or stops pulling. Scoped nodes use instantiate()
// and already have their own Invocation.
pub(super) struct Measurements<'a, T, I> {
    metrics: &'a crate::operator::PlanMetrics,
    active: std::collections::HashMap<usize, Invocation<'a, T, I>>,
    nested: std::collections::HashMap<usize, Self>,
}

impl<'a, T, I> Measurements<'a, T, I> {
    pub(super) fn new(metrics: &'a crate::operator::PlanMetrics) -> Self {
        Self {
            metrics,
            active: Default::default(),
            nested: Default::default(),
        }
    }

    pub(super) fn restart(&mut self) {
        self.active.clear();
        self.nested.clear();
    }

    // Both sides may advance during a single call. Give the right child an
    // independent set of invocations and restore it on suspension.
    fn with_inner<Output>(
        parent: &mut Option<Self>,
        node: &Operator<T, I>,
        run: impl FnOnce(&mut Option<Self>, &mut Option<Self>) -> Output,
    ) -> Output {
        let key = std::ptr::from_ref(node).addr();
        let mut inner = parent.as_mut().map(|samples| {
            samples.nested.remove(&key).unwrap_or_else(|| Self::new(samples.metrics))
        });
        let result = run(parent, &mut inner);
        if let (Some(samples), Some(inner)) = (parent, inner) {
            samples.nested.insert(key, inner);
        }
        result
    }
}

impl JoinState {
    // A parent may stop after any batch. Record only changes since the
    // previous pull, including inner rows rejected by the join condition.
    pub(super) fn record_pull<T, I>(
        &mut self,
        control: ExecContext<'_>,
        node: &Operator<T, I>,
        probes: Option<crate::operator::ProbeStats>,
    ) {
        if let Some(metrics) = control.metrics {
            if let Some(count) = &mut self.rejected {
                metrics.record_filter(node, std::mem::take(count));
            }
            if let Some(probes) = probes {
                metrics.record_probes(node, probes);
            }
        }
    }
}

pub(super) struct Join<E> {
    active: crate::operator::nested_loop::JoinState<inner::ProbeScan<E>>,
    inner: Option<inner::Suspended>,
    prefiltered: bool,
    replay: Option<Replay<E>>,
    first: Option<DataChunk>,
    tests: Option<JoinState>,
}

// Both forms of an independent nested loop borrow the inner columns.
// Materialization advances a logical window. A rescan opens a fresh
// inner execution per binding and never evaluates past that window.
pub(super) struct Replay<E> {
    matched: bool,
    outer: DataChunk,
    held: Reservation,
    chunk: usize,
    offset: usize,
    scan: Option<Box<OperatorState<E>>>,
}

impl<E> Replay<E> {
    pub(super) fn new<T, I>(
        condition: &physical_plan::JoinCondition<T, I>,
        memory: &MemoryBudget,
    ) -> Option<Self> {
        use physical_plan::JoinOutput;
        (matches!(condition.output, JoinOutput::Matches | JoinOutput::PreserveLeft { .. })
            && condition.left_nulls.is_none()
            && condition.on_probes.is_empty() && condition.parent_width == 0
            && condition.predicates.iter().all(|expr| expr.independent()))
            .then(|| Self {
                matched: false, outer: DataChunk::default(), held: memory.reserve(),
                chunk: 0, offset: 0, scan: None,
            })
    }
}

pub(super) struct HashProbe<E> {
    outer: inner::PayloadCursor,
    inner: Option<inner::JoinInput<E>>,
    state: Option<crate::operator::full_hash::ProbeState>,
    tests: Option<JoinState>,
}

/// Bind once per invocation. A startup predicate can avoid opening the
/// child altogether, including an inner scan with side effects.
pub(super) enum FilterState {
    Pass,
    Reject,
    Check {
        specialized: Option<physical_expr::ExpressionGroup>,
        workspace: physical_expr::ExpressionWorkspace,
        recheck: Option<usize>,
    },
}

impl FilterState {
    pub(super) fn start<T, I, E: From<Error>>(
        node: &Operator<T, I>,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        control: ExecContext<'_>,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<Self, E> {
        let Operator { kind: OperatorKind::Filter { input, predicates }, .. } = node else {
            return Err(Error::InvalidProgram.into());
        };
        let gate = |pass| if pass { Self::Pass } else { Self::Reject };
        if let (Some(slot), Some(row)) = (node.comparison_slot(), eval.outer) {
            if slot.0 < row.len() {
                check()?;
                let value = ColumnEvaluation::borrowed(&|slot, _| row.value(slot.0), params, eval)
                    .value(&predicates[0])?;
                return Ok(gate(
                    value.truth().map_err(Error::from)? == values::Truth::True,
                ));
            }
        }
        if let Some((slot, negated)) = node.outer_null_test() {
            if let Some(row) = eval.outer.filter(|row| slot.0 < row.len()) {
                check()?;
                return Ok(gate(row.value(slot.0)?.is_null() != negated));
            }
        }
        if let [predicate] = predicates.as_slice() {
            if matches!(**input, Operator { kind: OperatorKind::Join { .. }, .. })
                && physical_expr::startup_test(predicate)
            {
                check()?;
                let value = ColumnEvaluation::values(&[], params, eval).value(predicate)?;
                return Ok(gate(
                    value.truth().map_err(Error::from)? == values::Truth::True,
                ));
            }
            if let physical_expr::PhysicalExprKind::Constant(value) = predicate.kind() {
                if value.truth().map_err(Error::from)? != values::Truth::True {
                    return Ok(Self::Reject);
                }
            }
        }
        let mut recheck = control.metrics.and_then(|_| input.bitmap_recheck());
        let mut skip = 0;
        if let (Some(row), Some(last)) = (eval.outer, node.parameter_comparison()) {
            if last.0 < row.len() {
                check()?;
                let value = ColumnEvaluation::borrowed(&|slot, _| row.value(slot.0), params, eval)
                    .value(&predicates[0])?;
                if value.truth().map_err(Error::from)? != values::Truth::True {
                    return Ok(Self::Reject);
                }
                skip = 1;
                recheck = recheck.and_then(|i| i.checked_sub(1));
            }
        }
        let bound = predicates.bind_constants(skip, params, eval)?;
        let workspace = bound.workspace();
        let specialized = match bound {
            std::borrow::Cow::Borrowed(_) => None,
            std::borrow::Cow::Owned(predicates) => Some(predicates),
        };
        Ok(Self::Check {
            specialized,
            workspace,
            recheck,
        })
    }


}

pub(super) enum OperatorState<E> {
    Gather(Box<partitions::Gather<E>>),
    Recursive(Box<Self>, Box<recursive::Recursive<E>>),
    Counts(Box<Self>, Option<Box<crate::operator::full_hash::Counts>>),
    Hash(Box<Self>, Box<HashProbe<E>>),
    Preserve(Box<Self>, Option<Box<(crate::operator::nested_loop::Preserved, JoinState)>>),
    MergeJoin(Box<Self>, Option<Box<(merge_join::Merge, JoinState)>>),
    RightAnti(Box<Self>, Option<Box<(inner::JoinInput<E>, merge_join::RightAnti)>>),
    ConstantFull(Box<Self>, Option<Box<crate::operator::merge_join::ConstantFull>>),
    Lateral(Box<Self>, Option<Box<memoize::Lateral<E>>>),
    Subquery(Box<Self>, Option<Box<subquery::Filter<E>>>),
    Join(Box<Self>, Box<Join<E>>),
    One(bool),
    Images(usize),
    Expand {
        child: Box<Self>,
        input: DataChunk,
        active: Option<(project_set::Expansion, Reservation)>,
    },
    Values(usize, physical_expr::ExpressionWorkspace),
    Function(Option<Box<Self>>, Option<physical_expr::SetRows>),
    Merge([Box<Self>; 2], Box<crate::operator::sort::Merge>),
    Group(Box<Self>, Option<Box<crate::operator::groups::GroupStream>>),
    Distinct(Box<Self>, Box<crate::operator::groups::Distinct>),
    Scan {
        source: source::Source<E>,
        target_rows: usize,
        slots: Option<Vec<usize>>,
    },
    Append {
        active: Option<Box<Self>>,
        current: usize,
    },
    Bind(Box<Self>, DataChunk, Option<Vec<usize>>),
    Apply(Box<Self>, Option<Box<apply::Cache>>),
    Project(Box<Self>, Box<project::Project>),
    Sample(Box<Self>, Option<sample::Sample>),
    Lock(Box<Self>, bool),
    Filter(Box<Self>, Option<Box<FilterState>>, DataChunk),
    Input,
    Scalar(Box<Self>, bool),
    Page {
        child: Box<Self>,
        state: Option<Box<pagination::Page>>,
    },
    Empty,
    Sort(Box<Self>, Box<Sort>),
    Window(Box<Self>, Option<Box<WindowStream>>),
}

impl<
        E: Send + From<ReadInterruption> + From<Error> + From<crate::operator::MemoryLimit> + 'static,
    > OperatorState<E>
{
    /// A worker scope must enclose the consumer. Stream its chunks into the
    /// same state tree used by suspended queries.
    pub(super) fn run<R: StatementReader<Error = E>>(
        node: &Operator<R::Table, R::Index>,
        mut ctx: Context<'_, R>,
        run: &mut ColumnRun<'_, E>,
    ) -> Result<(), E> {
        let mut tail = None;
        let mut measurements = ctx.control.metrics.map(Measurements::new);
        let root = Self::prefix(node, &mut ctx, &mut tail, &mut measurements)?;
        let Context {
            inputs,
            reader,
            control,
            memory,
            ..
        } = ctx;
        let mut root = root.unwrap_or_else(|| {
            tail = Some(node);
            Box::new(Self::Input)
        });
        // The bound accumulated while descending the prefix belongs only to
        // its scoped input. Lateral and scalar subplans have their own limits.
        ctx.control = control.with_sort_bound(None);
        if let Some(input) = tail {
            instantiate_scoped(
                input,
                ctx.eval,
                inputs,
                reader,
                control,
                memory,
                &mut |source| {
                    let mut stream = Some(source);
                    run(&mut |max, output| root.next(node, &ctx, &mut measurements, &mut stream, max, output))
                },
            )
        } else {
            run(&mut |max, output| root.next(node, &ctx, &mut measurements, &mut None, max, output))
        }
    }

    fn prefix<'a, R: StatementReader<Error = E>>(
        node: &'a Operator<R::Table, R::Index>,
        ctx: &mut Context<'_, R>,
        tail: &mut Option<&'a Operator<R::Table, R::Index>>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
    ) -> Result<Option<Box<Self>>, E> {
        let Some(samples) = measurements else {
            return Self::open_prefix(node, ctx, tail, measurements);
        };
        let mut sample = Invocation::new(samples.metrics, node);
        let opening = sample.start_open();
        let state = Self::open_prefix(node, ctx, tail, measurements)?;
        sample.finish_open(opening);
        if let (Some(_), Some(samples)) = (&state, measurements) {
            samples.active.insert(std::ptr::from_ref(node).addr(), sample);
        }
        Ok(state)
    }

    fn open_prefix<'a, R: StatementReader<Error = E>>(
        node: &'a Operator<R::Table, R::Index>,
        ctx: &mut Context<'_, R>,
        tail: &mut Option<&'a Operator<R::Table, R::Index>>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
    ) -> Result<Option<Box<Self>>, E> {
        use Operator as N;
        let mut child = |input: &'a Operator<R::Table, R::Index>, ctx: &mut Context<'_, R>| {
            Ok::<_, E>(Self::prefix(input, ctx, tail, measurements)?.unwrap_or_else(|| {
                *tail = Some(input);
                Box::new(Self::Input)
            }))
        };
        if let Some(application) = node.scalar_application() {
            ctx.control = ctx.control.with_sort_bound(None);
            let state = match apply::Cache::start(&application, ctx)? {
                Some(cache) => Self::Apply(child(application.outer, ctx)?, Some(cache)),
                None => Self::Empty,
            };
            return Ok(Some(Box::new(state)));
        }
        let state = match node {
            N { kind: OperatorKind::Recursive { input, parent_width, .. }, .. } => {
                if ctx.eval.outer.unwrap_or_default().len() != *parent_width {
                    return Err(Error::MissingInput.into());
                }
                ctx.control = ctx.control.with_sort_bound(None);
                ctx.inputs = ctx.inputs.subquery();
                Self::Recursive(child(input, ctx)?, Box::new(recursive::Recursive::new(ctx.memory)))
            }
            N { kind: OperatorKind::WindowAggregates { input, .. } | OperatorKind::WindowRows { input, .. }, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Window(child(input, ctx)?, None)
            }
            N { kind: OperatorKind::ProjectSet { input, .. }, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Expand { child: child(input, ctx)?, input: DataChunk::default(), active: None }
            }
            N { kind: OperatorKind::Images { .. }, .. } => Self::Images(0),
            N { kind: OperatorKind::Sample { input, block, percent, seed }, .. } => {
                let sample = sample::Sample::new(*block, percent, seed.as_deref(), ctx.inputs.parameters, ctx.eval)?;
                if sample.empty() { return Ok(Some(Box::new(Self::Sample(Box::new(Self::Empty), Some(sample))))); }
                ctx.inputs = ctx.inputs.subquery();
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Sample(child(input, ctx)?, Some(sample))
            }
            N { kind: OperatorKind::LockRows { input, .. }, .. } => {
                columnar::prepare_locks(node, ctx.reader)?;
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Lock(child(input, ctx)?, true)
            }
            N { kind: OperatorKind::Projection { input, expressions }, .. } => {
                Self::project(node, child(input, ctx)?, expressions)
            }
            N { kind: OperatorKind::Filter { input, .. }, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                let filter =
                    FilterState::start(node, ctx.inputs.parameters, ctx.eval, ctx.control, || {
                        ctx.control.check().map_err(E::from)
                    })?;
                let input = if matches!(filter, FilterState::Reject) {
                    Box::new(Self::Empty)
                } else {
                    child(input, ctx)?
                };
                Self::Filter(input, Some(Box::new(filter)), DataChunk::default())
            }
            N { kind: OperatorKind::Page { input, .. } | OperatorKind::Limit { input, .. }, .. } => {
                let page = pagination::Page::open(node, ctx)?;
                let tied = matches!(&node.kind, OperatorKind::Page { ties: Some(_), .. });
                ctx.control = ctx.control.with_sort_bound(page.bound().filter(|_| !tied));
                let child = if page.done() { Box::new(Self::Empty) } else { child(input, ctx)? };
                Self::Page { child, state: Some(Box::new(page)) }
            }
            N { kind: OperatorKind::BindOuter { input }, .. } => {
                ctx.eval.outer.ok_or(Error::MissingInput)?;
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Bind(child(input, ctx)?, DataChunk::default(), None)
            }
            N { kind: OperatorKind::ScalarSubquery { input, .. }, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Scalar(child(input, ctx)?, true)
            }
            N { kind: OperatorKind::Join {
                outer, condition, ..
            }, .. } if condition.lateral || condition.reuse == physical_plan::InnerReuse::Rescan => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Lateral(child(outer, ctx)?, None)
            }
            N { kind: OperatorKind::Sort { input, presorted, window_order, .. }, .. } => {
                let bound = ctx.control.sort_bound;
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Sort(child(input, ctx)?, Box::new(Sort::new(ctx.memory, *presorted, *window_order,
                    bound, crate::operator::order::needs_row_order(input))))
            }
            N { kind: OperatorKind::Aggregate { input, .. } | OperatorKind::SetOp { input, .. }, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Group(child(input, ctx)?, None)
            }
            N { kind: OperatorKind::Distinct { input, .. }, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Distinct(child(input, ctx)?, Box::new(crate::operator::groups::Distinct::new(ctx.memory)))
            }
            N { kind: OperatorKind::Gather { .. }, .. } => return Ok(None),
            N { kind: OperatorKind::Scan {
                access: ScanAccess::Table(PrimaryScan::ParallelRanges(_)), ..
            }, .. } if ctx.inputs.worker.is_none() => return Ok(None),
            N { kind: OperatorKind::FunctionScan { input: None, functions, ordinality }, .. } => {
                Self::Function(None, Some(super::function_rows(
                    functions, *ordinality, ctx.inputs.parameters, ctx.eval, ctx.memory,
                )?))
            }
            _ => return Ok(Some(Self::start(node, ctx.memory))),
        };
        Ok(Some(Box::new(state)))
    }

    /// Match the ordinary join's startup order. In particular a LIMIT or
    /// one-time predicate on the outer side runs before the right build.
    /// Opening a streaming prefix does not consume the first outer row.
    pub(super) fn open_outer<'a, R: StatementReader<Error = E>>(
        &mut self, node: &'a Operator<R::Table, R::Index>, ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut ColumnPull<'_, E>>,
    ) -> Result<(), E> {
        let Context { reader, control, memory, eval, .. } = *ctx;
        use physical_plan::JoinMethod;
        use OperatorKind::*;
        if let Self::Apply(child, cache) = self {
            let application = node.scalar_application().ok_or_else(R::invalid_row)?;
            if cache.is_none() {
                *cache = apply::Cache::start(&application, ctx)?;
                if cache.is_none() {
                    *self = Self::Empty;
                    return Ok(());
                }
            }
            return child.open_outer(application.outer, ctx, measurements, stream);
        }
        if let Self::Function(child, source) = self {
            if source.is_none() {
                *source = Some(Self::open_function(child, node, ctx, measurements, stream)?);
            }
            return Ok(());
        }
        match (&mut *self, &node.kind) {
            (Self::Join(child, state), Join { outer, inner: source, condition, method }) => {
                let table = match source {
                    physical_plan::Inner::Table(table) => Some(table),
                    physical_plan::Inner::Query(_) => None,
                };
                if state.inner.is_none() {
                    use inner::{Prepared, Suspended};
                    child.open_outer(outer, ctx, measurements, stream)?;
                    if matches!(method, JoinMethod::ParameterizedHash { .. })
                        || matches!(condition.reuse, physical_plan::InnerReuse::Filtered { .. })
                    {
                        let mut first = DataChunk::default();
                        if child.next(outer, ctx, measurements, stream, NonZeroUsize::MIN, &mut first)? == PullResult::End {
                            if let Some(metrics) = control.metrics {
                                metrics.record_probes(node, crate::operator::ProbeStats::default());
                            }
                            *self = Self::Empty;
                            return Ok(());
                        }
                        state.first = Some(first);
                    }
                    let mut rejected = control.metrics.map(|_| 0);
                    state.inner = Some(
                        if condition.reuse == physical_plan::InnerReuse::Empty {
                            if let Some(table) = table { reader.validate(table)?; }
                            Suspended::Empty
                        } else if let Some(table) = table.filter(|table| !reader.cacheable(table)) {
                            // An empty outer input never opens the first live probe.
                            reader.validate(table)?;
                            Suspended::Rescan
                        } else if table.is_some() && matches!(method, JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. })
                            && condition.reuse == physical_plan::InnerReuse::Scan
                        {
                            Suspended::Rescan
                        } else {
                            let base = if condition.reuse == physical_plan::InnerReuse::EagerAggregate {
                                let (build, exhausted) = memory.for_inner_build();
                                match inner::prepare(source, ctx.inputs, reader, control, eval, &build, node) {
                                    Ok(prepared) => prepared,
                                    Err(_) if exhausted.load(Ordering::Relaxed) => {
                                        control.check()?;
                                        state.inner = Some(Suspended::Eager);
                                        return Ok(());
                                    }
                                    Err(error) => return Err(error),
                                }
                            } else {
                                inner::prepare(source, ctx.inputs, reader, control, eval, memory, node)?
                            };
                            let (storage, _) = reuse_inner::<R>(
                                base, source, condition, ctx.inputs, reader, control, eval, memory, &mut rejected,
                            )?;
                            state.prefiltered = matches!(condition.reuse, physical_plan::InnerReuse::Filtered { .. })
                                && matches!(storage, Prepared::Buffered(_));
                            let key = match method {
                                JoinMethod::Hash { inner, .. } => Some(inner::LookupKey::Column(*inner)),
                                JoinMethod::ParameterizedHash { inner, .. } => Some(inner::LookupKey::Expression(inner, eval)),
                                JoinMethod::RecordHash { outer, inner } =>
                                    Some(inner::LookupKey::Record { outer: *outer, inner: *inner }),
                                _ => None,
                            };
                            match key {
                                Some(key) => storage.with_lookup(reader, key, control, memory, node)?,
                                None => storage.suspend(),
                            }
                        },
                    );
                    if matches!(state.inner, Some(Suspended::Buffer(_)))
                        && matches!(method, JoinMethod::NestedLoop { probe: None })
                        && matches!(condition.reuse, physical_plan::InnerReuse::Materialize
                            | physical_plan::InnerReuse::Scan)
                    {
                        state.replay = Replay::new(condition, memory);
                    }
                    if let Some(metrics) = control.metrics.filter(|_| {
                        matches!(method, JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. })
                            && table.is_some()
                            && matches!(condition.reuse, physical_plan::InnerReuse::Materialize
                                | physical_plan::InnerReuse::Filtered { .. })
                    }) {
                        let stored = match state.inner.as_ref() {
                            Some(Suspended::Buffer(values)) => Some(values.len()),
                            _ => None,
                        };
                        let read = stored.map_or(0, |rows| rows as u64 + rejected.unwrap_or(0));
                        metrics.record_build(node, read, stored);
                    }
                }
            }
            (Self::Preserve(child, state), Join { outer, inner, condition, .. }) => {
                if state.is_none() {
                    child.open_outer(outer, ctx, measurements, stream)?;
                    let mut input = inner::join_input(inner, ctx, node, measurements)?;
                    let join = crate::operator::nested_loop::Preserved::build(|| {
                        control.check()?;
                        input.next(inner, ctx, measurements)
                    }, memory)?;
                    if let Some(metrics) = control.metrics {
                        metrics.record_build(node, join.len() as u64, Some(join.len()));
                    }
                    *state = Some(Box::new((join, JoinState::new(condition, control))));
                }
            }
            (Self::MergeJoin(child, state), Join { outer, inner, method, condition }) => {
                if state.is_none() {
                    child.open_outer(outer, ctx, measurements, stream)?;
                    // Merge consumes both sides in this call. No measurement
                    // state needs to escape the lifetime of its right input.
                    let mut right = measurements.as_ref().map(|m| Measurements::new(m.metrics));
                    let mut input = inner::join_input(inner, ctx, node, &mut right)?;
                    let mut reads = crate::operator::ProbeStats::default();
                    let mut samples = control.metrics.map(|_| Default::default());
                    let request = inner::build_request(outer, NonZeroUsize::new(64).unwrap());
                    let mut cursor = inner::PayloadCursor::default();
                    let join = merge_join::Merge::build(
                        || cursor.next(
                            &mut |max, batch| child.next(outer, ctx, measurements, stream, max, batch),
                            outer, request, ctx,
                        ),
                        || {
                            let row = input.next(inner, ctx, &mut right)?;
                            reads.loops = 1;
                            reads.rows += u64::from(row.is_some());
                            Ok::<_, E>(row)
                        },
                        method, samples.as_mut(), control, memory, condition.output, condition.left_nulls,
                    )?;
                    if let (Some(metrics), Some(samples)) = (control.metrics, samples) {
                        metrics.record_probes(node, reads);
                        metrics.record_merge(node, samples);
                    }
                    *state = Some(Box::new((join, JoinState::new(condition, control))));
                }
            }
            (Self::RightAnti(child, state), Join { outer, inner, .. }) => {
                if state.is_none() {
                    child.open_outer(outer, ctx, measurements, stream)?;
                    let input = Measurements::with_inner(measurements, node, |_, right| {
                        inner::join_input(inner, ctx, node, right)
                    })?;
                    *state = Some(Box::new((input, merge_join::RightAnti::default())));
                    if let Some(metrics) = control.metrics {
                        metrics.record_probes(node, crate::operator::ProbeStats { loops: 1, rows: 0 });
                    }
                }
            }
            (Self::ConstantFull(child, state), Join {
                outer, inner, method: JoinMethod::ConstantFull { matches }, ..
            }) => {
                if state.is_none() {
                    child.open_outer(outer, ctx, measurements, stream)?;
                    let mut input = inner::join_input(inner, ctx, node, measurements)?;
                    let mut probes = crate::operator::ProbeStats { loops: 1, rows: 0 };
                    let join = crate::operator::merge_join::ConstantFull::build(|| {
                        let row = input.next(inner, ctx, measurements)?;
                        probes.rows += u64::from(row.is_some());
                        Ok::<_, E>(row)
                    }, *matches, control, memory)?;
                    if let Some(metrics) = control.metrics { metrics.record_probes(node, probes); }
                    *state = Some(Box::new(join));
                }
            }
            (Self::Counts(child, counts), Join { outer, inner: physical_plan::Inner::Query(build), .. }) => {
                if counts.is_none() && ctx.inputs.counts.is_some() {
                    *counts = Some(Box::new(crate::operator::full_hash::Counts::shared(memory)));
                    child.open_outer(outer, ctx, measurements, stream)?;
                } else if counts.is_none() {
                    let request = inner::build_request(&build.root, NonZeroUsize::new(64).unwrap());
                    instantiate(&build.root, ctx.inputs.subquery(), reader, control, eval, memory, &mut |keys| {
                        *counts = Some(Box::new(crate::operator::full_hash::Counts::build(
                            &mut |max, chunk| keys(max.min(request), chunk),
                            &build.root.output, control, memory, node,
                        )?));
                        Ok(())
                    })?;
                    child.open_outer(outer, ctx, measurements, stream)?;
                }
            }
            (Self::Hash(child, state), Join {
                outer, inner, method: method @ (JoinMethod::HashPairs { keys, .. }
                    | JoinMethod::HashRightSemi { keys, .. }), condition,
            }) => {
                let build_left = matches!(method, JoinMethod::HashPairs { build_left: true, .. });
                if state.state.is_none() {
                    child.open_outer(outer, ctx, measurements, stream)?;
                    if condition.reuse == physical_plan::InnerReuse::ScalarHash {
                        let physical_plan::Inner::Query(plan) = inner else { return Err(R::invalid_row()) };
                        if build_left { return Err(R::invalid_row()); }
                        // No probe has been consumed. Only failure of this
                        // speculative reservation permits a rescan.
                        let (build, exhausted) = memory.for_inner_build();
                        let result = instantiate(&plan.root, ctx.inputs.subquery(), reader, control, eval, &build, &mut |right| {
                            let mut cursor = inner::PayloadCursor::default();
                            let build_ctx = Context { memory: &build, ..*ctx };
                            let request = inner::build_request(&plan.root, NonZeroUsize::new(64).unwrap());
                            state.state = Some(crate::operator::full_hash::ProbeState::build(
                                || cursor.next(right, &plan.root, request, &build_ctx),
                                keys, false, control, &build,
                            )?);
                            Ok(())
                        });
                        let stored = match result {
                            Ok(()) => state.state.as_mut().ok_or_else(R::invalid_row)?.start_probing(memory),
                            Err(_) if exhausted.load(Ordering::Relaxed) => {
                                control.check()?;
                                *self = Self::Lateral(std::mem::replace(child, Box::new(Self::Empty)), None);
                                0
                            }
                            Err(error) => return Err(error),
                        };
                        if let Some(metrics) = control.metrics { metrics.record_build(node, stored as u64, Some(stored)); }
                        return Ok(());
                    }
                    let mut input = inner::join_input(inner, ctx, node, measurements)?;
                    let mut stored = 0;
                    let request = inner::build_request(outer, NonZeroUsize::new(column_batch::MAX_ROWS).unwrap());
                    let table = crate::operator::full_hash::ProbeState::build(
                        || {
                            control.check()?;
                            let row = if build_left {
                                state.outer.next(
                                    &mut |max, batch| child.next(outer, ctx, measurements, stream, max, batch),
                                    outer, request, ctx,
                                )?
                            } else {
                                input.next(inner, ctx, measurements)?
                            };
                            stored += usize::from(row.is_some());
                            Ok::<_, E>(row)
                        }, keys, build_left, control, memory,
                    )?;
                    if let Some(metrics) = control.metrics {
                        metrics.record_build(node, stored as u64, Some(stored));
                    }
                    state.state = Some(table);
                    if build_left { state.inner = Some(input); }
                }
            }
            (Self::Join(child, _), IndexNestedLoopJoin(join)) => child.open_outer(&join.outer, ctx, measurements, stream)?,
            (Self::Lateral(child, _), Join { outer, .. }) => child.open_outer(outer, ctx, measurements, stream)?,
            (Self::Subquery(child, state), SubqueryFilter { outer, .. }) => {
                if state.is_none() {
                    child.open_outer(outer, ctx, measurements, stream)?;
                    *state = Some(Box::new(subquery::Filter::open(node, ctx)?));
                }
            }
            (Self::Sort(child, _), Sort { input, .. })
            | (Self::Distinct(child, _), Distinct { input, .. })
            | (Self::Window(child, _), WindowRows { input, .. } | WindowAggregates { input, .. })
            | (Self::Group(child, _), Aggregate { input, .. } | SetOp { input, .. }) =>
                child.open_outer(input, ctx, measurements, stream)?,
            (Self::Page { child, state }, Page { input, .. } | Limit { input, .. }) => {
                if state.is_none() {
                    *state = Some(Self::open_page(child, node, ctx)?);
                }
                if !state.as_ref().unwrap().done() {
                    child.open_outer(input, ctx, measurements, stream)?;
                }
            }
            (Self::Filter(child, state, _), Filter { input, .. }) => {
                if state.is_none() {
                    *state = Some(Box::new(FilterState::start(
                        node, ctx.inputs.parameters, ctx.eval, ctx.control, || ctx.control.check().map_err(E::from),
                    )?));
                }
                if !matches!(state.as_deref(), Some(FilterState::Reject)) {
                    child.open_outer(input, ctx, measurements, stream)?;
                }
            }
            (Self::Sample(child, state), Sample { input, block, percent, seed }) => {
                if state.is_none() {
                    *state = Some(sample::Sample::new(*block, percent, seed.as_deref(), ctx.inputs.parameters, ctx.eval)?);
                }
                if !state.as_ref().unwrap().empty() { child.open_outer(input, ctx, measurements, stream)?; }
            }
            (Self::Project(child, _), Projection { input, .. })
            | (Self::Bind(child, ..), BindOuter { input })
            | (Self::Scalar(child, _), ScalarSubquery { input, .. })
            | (Self::Expand { child, .. }, ProjectSet { input, .. }) => child.open_outer(input, ctx, measurements, stream)?,
            _ => {}
        }
        Ok(())
    }

    pub(super) fn open_page<R: StatementReader<Error = E>>(
        child: &mut Self, node: &Operator<R::Table, R::Index>, ctx: &Context<'_, R>,
    ) -> Result<Box<pagination::Page>, E> {
        let page = pagination::Page::open(node, ctx)?;
        // Only projections preserve the demand of a bounded page through
        // to its sort. WITH TIES may require additional rows.
        if !matches!(node.kind, OperatorKind::Page { ties: Some(_), .. }) {
            let mut source = child;
            while let Self::Project(inner, _) = source { source = inner.as_mut(); }
            if let Self::Sort(_, sort) = source { sort.set_bound(page.bound()); }
        }
        Ok(Box::new(page))
    }

    fn new_join(child: Box<Self>, memory: &MemoryBudget) -> Self {
        Self::Join(child, Box::new(Join {
            active: crate::operator::nested_loop::JoinState::new(memory),
            inner: None, prefiltered: false, first: None, replay: None,
            tests: None,
        }))
    }

    fn project<T, I>(
        node: &Operator<T, I>, mut child: Box<Self>, projection: &physical_plan::Projection,
    ) -> Self {
        // Only the projection directly above filters and bindings owns
        // the table slot mapping. Other operators may need the full row.
        let mut input = child.as_mut();
        while let Self::Filter(inner, ..) = input {
            input = inner.as_mut();
        }
        if let Self::Bind(inner, _, slots) = input {
            *slots = physical_plan::projected_outer_columns(node);
            input = inner.as_mut();
        }
        while let Self::Filter(inner, ..) | Self::Bind(inner, ..) = input {
            input = inner.as_mut();
        }
        if let Self::Scan { slots, .. } = input {
            *slots = physical_plan::projected_columns(node);
        }
        Self::Project(child, project::Project::new(projection))
    }

    pub fn start<T, I>(node: &Operator<T, I>, memory: &MemoryBudget) -> Box<Self> {
        use Operator as N;
        let child = |input: &Operator<T, I>| Self::start(input, memory);
        if let Some(application) = node.scalar_application() {
            return Box::new(Self::Apply(child(application.outer), None));
        }
        Box::new(match node {
            N { kind: OperatorKind::Gather { input, .. }, .. } =>
                Self::Gather(Box::new(partitions::Gather::new(child(input)))),
            N { kind: OperatorKind::Recursive { input, .. }, .. } =>
                Self::Recursive(child(input), Box::new(recursive::Recursive::new(memory))),
            N { kind: OperatorKind::Join {
                outer, condition, ..
            }, .. } if condition.lateral || condition.reuse == physical_plan::InnerReuse::Rescan => Self::Lateral(child(outer), None),
            N { kind: OperatorKind::IndexNestedLoopJoin(physical_plan::IndexNestedLoopJoin {
                outer,
                ..
            }), .. }
            => Self::new_join(child(outer), memory),
            N { kind: OperatorKind::Join {
                outer, method: physical_plan::JoinMethod::NestedLoop { .. }
                    | physical_plan::JoinMethod::PartitionLoop { .. }
                    | physical_plan::JoinMethod::ParameterizedHash { .. }
                    | physical_plan::JoinMethod::Hash { .. } | physical_plan::JoinMethod::RecordHash { .. },
                condition, ..
            }, .. } => {
                if condition.left_nulls.is_some() {
                    Self::Preserve(child(outer), None)
                } else {
                    Self::new_join(child(outer), memory)
                }
            }
            N { kind: OperatorKind::Join {
                outer, method: physical_plan::JoinMethod::MergeRightAnti { .. }, ..
            }, .. } => Self::RightAnti(child(outer), None),
            N { kind: OperatorKind::Join {
                outer, method: physical_plan::JoinMethod::Merge { .. }
                    | physical_plan::JoinMethod::MergeDescending { .. }
                    | physical_plan::JoinMethod::MergeFromRight { .. }
                    | physical_plan::JoinMethod::MergeUsing { .. }
                    | physical_plan::JoinMethod::RecordMerge { .. }
                    | physical_plan::JoinMethod::OrderedFull { .. }, ..
            }, .. } => Self::MergeJoin(child(outer), None),
            N { kind: OperatorKind::Join {
                outer, method: physical_plan::JoinMethod::ConstantFull { .. }, ..
            }, .. } => Self::ConstantFull(child(outer), None),
            N { kind: OperatorKind::Join {
                outer, method: physical_plan::JoinMethod::CountedHash { .. }, ..
            }, .. } => Self::Counts(child(outer), None),
            N { kind: OperatorKind::Join {
                outer, method: physical_plan::JoinMethod::HashPairs { .. }
                    | physical_plan::JoinMethod::HashRightSemi { .. }, ..
            }, .. } => Self::Hash(
                child(outer),
                Box::new(HashProbe {
                    outer: inner::PayloadCursor::default(),
                    inner: None,
                    state: None,
                    tests: None,
                }),
            ),
            N { kind: OperatorKind::SubqueryFilter { outer, .. }, .. } => Self::Subquery(child(outer), None),
            N { kind: OperatorKind::OneRow, .. } => Self::One(true),
            N { kind: OperatorKind::Images { .. }, .. } => Self::Images(0),
            N { kind: OperatorKind::ProjectSet { input, .. }, .. } => Self::Expand {
                child: child(input), input: DataChunk::default(), active: None,
            },
            N { kind: OperatorKind::Values { rows }, .. } => Self::Values(
                0,
                physical_expr::ExpressionWorkspace::for_groups(rows.iter()),
            ),
            N { kind: OperatorKind::FunctionScan { input, .. }, .. } => Self::Function(input.as_deref().map(child), None),
            N { kind: OperatorKind::MergeAppend { children, .. }, .. } => Self::Merge(
                [child(&children[0]), child(&children[1])],
                Box::new(crate::operator::sort::Merge::new(memory)),
            ),
            N { kind: OperatorKind::Aggregate { input, .. } | OperatorKind::SetOp { input, .. }, .. } => Self::Group(child(input), None),
            N { kind: OperatorKind::Distinct { input, .. }, .. } => Self::Distinct(
                child(input), Box::new(crate::operator::groups::Distinct::new(memory)),
            ),
            N { kind: OperatorKind::Scan { .. }, .. } => Self::Scan {
                source: source::Source::new(),
                target_rows: columnar::initial_rows(node),
                slots: None,
            },
            N { kind: OperatorKind::Append { .. } | OperatorKind::ValueRows { .. }, .. } => Self::Append {
                active: None,
                current: 0,
            },
            N { kind: OperatorKind::BindOuter { input }, .. } => Self::Bind(child(input), DataChunk::default(), None),
            N { kind: OperatorKind::Filter { input, .. }, .. } => Self::Filter(child(input), None, DataChunk::default()),
            N { kind: OperatorKind::Sample { input, .. }, .. } => Self::Sample(child(input), None),
            N { kind: OperatorKind::LockRows { input, .. }, .. } => Self::Lock(child(input), false),
            N { kind: OperatorKind::Projection { input, expressions }, .. } => {
                Self::project(node, child(input), expressions)
            }

            N { kind: OperatorKind::ScalarSubquery { input, .. }, .. } => Self::Scalar(child(input), true),
            N { kind: OperatorKind::Page { input, .. } | OperatorKind::Limit { input, .. }, .. } => {
                Self::Page { child: child(input), state: None }
            }
            N { kind: OperatorKind::Sort { input, presorted, window_order, .. }, .. } => {
                Self::Sort(child(input), Box::new(Sort::new(memory, *presorted, *window_order, None, crate::operator::order::needs_row_order(input))))
            }
            N { kind: OperatorKind::WindowRows { input, .. }
                | OperatorKind::WindowAggregates { input, .. }, .. } => Self::Window(child(input), None),
            N { kind: OperatorKind::ScalarApply { .. }, .. } => unreachable!("scalar application handled above"),
        })
    }

    /// The caller owns the receiving chunk. A failed pull is terminal and
    /// releases all unconsumed inputs, including a partially probed join.
    pub(super) fn next<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut ColumnPull<'_, E>>,
        max: NonZeroUsize,
        output: &mut DataChunk,
    ) -> Result<PullResult, E> {
        output.clear();
        let max = max.min(NonZeroUsize::new(column_batch::MAX_ROWS).unwrap());
        let measured = !matches!(self, Self::Input | Self::Empty);
        let mut sample = measurements.as_mut().filter(|_| measured).map(|samples| {
            let key = std::ptr::from_ref(node).addr();
            samples.active.remove(&key).unwrap_or_else(|| Invocation::new(samples.metrics, node))
        });
        let mut pull = || {
            ctx.control.check()?;
            if !self.produce(node, ctx, measurements, stream, max, output)? {
                return Ok(None);
            }
            let count = output.logical_len();
            if count == 0 || count > max.get() {
                return Err(Error::InvalidRow.into());
            }
            Ok(Some(count))
        };
        let result = match &mut sample {
            Some(sample) => sample.pull(pull, |count| *count),
            None => pull(),
        };
        // A suspended execution borrows metrics for this pull only.
        // Counting its batch does not require a live timing invocation.
        if let (Some(metrics), Ok(count)) = (ctx.control.metrics.filter(|_| measured), &result) {
            metrics.record_batch(node, max, count.map(|_| &*output));
        }
        if let (Some(sample), Some(samples)) = (sample, measurements) {
            samples.active.insert(std::ptr::from_ref(node).addr(), sample);
        }
        match self {
            Self::Bind(_, input, _) | Self::Filter(_, _, input) => input.clear(),
            _ => (),
        }
        if !matches!(result, Ok(Some(_))) {
            output.clear();
            *self = Self::Empty;
        }
        result.map(|n| if n.is_some() { PullResult::Data } else { PullResult::End })
    }

    // None leaves delivery to the regular probe cursor. Switching to that
    // cursor consumes the binding we already fetched, never a second pull.
    pub(super) fn try_replay<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut ColumnPull<'_, E>>,
        max: usize,
        output: &mut DataChunk,
    ) -> Result<Option<PullResult>, E> {
        let OperatorKind::Join { outer, condition, inner, .. } = &node.kind else { return Ok(None) };
        let (child, replay_slot, first, tests, buffer) = match self {
            Self::Join(child, state) => {
                let Some(inner::Suspended::Buffer(buffer)) = &state.inner else { return Ok(None) };
                let tests = state.tests.get_or_insert_with(|| JoinState::new(condition, ctx.control));
                (child, &mut state.replay, &mut state.first, tests, Some(buffer))
            }
            Self::Lateral(child, join) if condition.reuse == physical_plan::InnerReuse::Rescan => {
                let state = join.get_or_insert_with(|| {
                    Box::new(memoize::Lateral::new(condition, ctx.control, ctx.memory))
                });
                (child, &mut state.replay, &mut state.first, &mut state.tests, None)
            }
            _ => return Ok(None),
        };
        let Some(replay) = replay_slot else { return Ok(None) };
        let mut fresh = DataChunk::default();
        let mut probes = crate::operator::ProbeStats::default();
        let result = loop {
            ctx.control.check()?;
            if replay.outer.logical_len() == 0 {
                if child.next(outer, ctx, measurements, stream, NonZeroUsize::MIN, &mut replay.outer)?
                    == PullResult::End
                {
                    break Some(PullResult::End);
                }
                // Forward a wide Arrow position unchanged. Broadcasting it as a
                // scalar would copy the bytes and charge every retaining parent.
                let position = replay.outer.rows().position(0, replay.outer.physical_len())
                    .ok_or_else(R::invalid_row)?;
                if columnar::Columns::wide_position(&replay.outer, position) {
                    *first = Some(std::mem::take(&mut replay.outer));
                    *replay_slot = None;
                    break None;
                }
                replay.outer.broadcast(&outer.output).map_err(Error::from)?;
                replay.held.resize(replay.outer.retained_metadata_bytes(None))?;
                probes.loops += 1;
            }
            let batch = if let Some(inner) = buffer {
                inner.chunk(replay.chunk)
            } else {
                let physical_plan::Inner::Query(plan) = inner else { return Err(R::invalid_row()) };
                let request = inner::probe_request(&plan.root, NonZeroUsize::new(max).unwrap());
                let context = Context {
                    inputs: ctx.inputs.rescanned(&tests.rescans).subquery(), ..*ctx
                };
                let found = Measurements::with_inner(measurements, node, |_, samples| {
                    let scan = replay.scan.get_or_insert_with(|| {
                        if let Some(samples) = samples { samples.restart(); }
                        Self::start(&plan.root, ctx.memory)
                    });
                    scan.next(&plan.root, &context, samples, &mut None, request, &mut fresh)
                })?;
                (found == PullResult::Data).then_some(&fresh)
            };
            let Some(batch) = batch else {
                replay.scan = None;
                let unmatched = !std::mem::take(&mut replay.matched);
                if let (physical_plan::JoinOutput::PreserveLeft { null_width }, true) =
                    (condition.output, unmatched)
                {
                    let nulls = std::iter::repeat_n(
                        column_batch::Vector::Constant(ScalarValue::NULL), null_width,
                    );
                    output.replace(&node.output, 1, replay.outer.columns().iter().cloned().chain(nulls),
                        column_batch::RowSet::All).map_err(Error::from)?;
                }
                replay.outer.clear();
                replay.held.release(replay.held.bytes());
                replay.chunk = 0;
                if output.logical_len() > 0 {
                    break Some(PullResult::Data);
                }
                continue;
            };
            // A selection stores physical indices. Bound the logical window
            // before evaluating ON, including when a portal asks for one row.
            let end = (replay.offset + max).min(batch.logical_len());
            let length = batch.physical_len();
            let rows = batch.rows().window(length, replay.offset..end).map_err(Error::from)?;
            let columns = replay.outer.columns().iter().chain(batch.columns()).cloned();
            output.replace(&node.output, length, columns, rows).map_err(Error::from)?;
            let selected = tests.workspace.batch(output, ctx.inputs.parameters, ctx.eval, ctx.inputs.cache)?
                .select(condition.predicates.as_slice(), |_, _| {})?;
            let count = end - replay.offset;
            probes.rows += count as u64;
            if let Some(rejected) = &mut tests.rejected {
                *rejected += (count - selected.len(length)) as u64;
            }
            if end == batch.logical_len() {
                replay.chunk += 1;
                replay.offset = 0;
            } else {
                replay.offset = end;
            }
            if selected.len(length) > 0 {
                replay.matched = true;
                output.select(selected).map_err(Error::from)?;
                break Some(PullResult::Data);
            }
            output.clear();
        };
        tests.record_pull(ctx.control, node, Some(probes));
        Ok(result)
    }

    pub(super) fn write_columns<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut ColumnPull<'_, E>>,
        max: NonZeroUsize,
        columns: &mut columnar::Columns<'_>,
    ) -> Result<(), E> {
        use Operator as N;
        let params = ctx.inputs.parameters;
        let reader = ctx.reader;
        let control = ctx.control;
        let memory = ctx.memory;
        let eval = ctx.eval;
        let check = || control.check().map_err(E::from);
        macro_rules! pull {
            ($child:expr, $plan:expr) => {
                &mut |n, batch| $child.next($plan, ctx, measurements, stream, n, batch)
            };
        }
        match (self, node) {
            (Self::Recursive(child, state), N { kind: OperatorKind::Recursive {
                input, lookup, traversal, joined, distinct, predicates, expressions, parent_width
            }, .. }) => {
                if eval.outer.unwrap_or_default().len() != *parent_width {
                    return Err(Error::MissingInput.into());
                }
                let anchor = Context {
                    inputs: ctx.inputs.subquery(), reader, control: control.with_sort_bound(None), eval, memory,
                };
                let mut stats = control.metrics.map(|_| crate::operator::RecursiveStats::default());
                let result = state.next(
                    &mut |max, batch| child.next(input, &anchor, measurements, stream, max, batch),
                    &input.output,
                    reader, *lookup, traversal.as_deref(), joined.as_ref(), *distinct,
                    predicates, expressions, params, eval, memory, &check, stats.as_mut(), max, columns,
                );
                if let (Some(metrics), Some(sample)) = (control.metrics, stats) {
                    metrics.record_recursive(node, sample);
                }
                result
            }
            (
                Self::Lateral(child, join),
                N { kind: OperatorKind::Join {
                    outer, condition, ..
                }, .. },
            ) => {
                let join = join.get_or_insert_with(|| {
                    Box::new(memoize::Lateral::new(condition, control, memory))
                });
                Measurements::with_inner(measurements, node, |left, right| {
                    join.pull(
                        node, ctx,
                        &mut |max, batch| child.next(outer, ctx, left, stream, max, batch),
                        &outer.output, right, columns,
                    )
                })
            }
            (
                Self::Preserve(child, Some(state)),
                N { kind: OperatorKind::Join { outer, condition, .. }, .. },
            ) => {
                let (join, tests) = state.as_mut();
                let mut probes = control.metrics.map(|_| Default::default());
                let result = join.next(
                    pull!(child, outer), &outer.output, probes.as_mut(),
                    condition.left_nulls.ok_or_else(R::invalid_row)?, condition.output, max,
                    |row| {
                        check()?;
                        qualify(row, condition, ctx.inputs, eval, reader, control, memory, tests)
                    }, columns,
                );
                tests.record_pull(control, node, probes);
                result
            }
            (
                Self::MergeJoin(_, state),
                N { kind: OperatorKind::Join { method, condition, .. }, .. },
            ) => {
                let (join, tests) = state.as_deref_mut().ok_or_else(R::invalid_row)?;
                let result = join.next(method, control, condition.output, |row| {
                    qualify(row, condition, ctx.inputs, eval, reader, control, memory, tests)
                }, max, columns);
                tests.record_pull(control, node, None);
                result
            }
            (
                Self::RightAnti(child, state),
                N { kind: OperatorKind::Join {
                    outer, inner, method: physical_plan::JoinMethod::MergeRightAnti { exclusion, candidate }, ..
                }, .. },
            ) => {
                let (input, join) = state.as_deref_mut().ok_or_else(R::invalid_row)?;
                let mut reads = crate::operator::ProbeStats::default();
                let result = Measurements::with_inner(measurements, node, |left, right| {
                    join.next(
                        &mut |limit, batch| child.next(outer, ctx, left, stream, limit, batch),
                        &outer.output,
                        || {
                            let row = input.next(inner, ctx, right)?;
                            reads.rows += u64::from(row.is_some());
                            Ok::<_, E>(row)
                        },
                        *exclusion, *candidate, control, max, columns,
                    )
                });
                if let Some(metrics) = control.metrics { metrics.record_probes(node, reads); }
                result
            }
            (
                Self::ConstantFull(child, state),
                N { kind: OperatorKind::Join {
                    outer, method: physical_plan::JoinMethod::ConstantFull { matches }, condition, ..
                }, .. },
            ) => {
                let (Some(left), physical_plan::JoinOutput::PreserveLeft { null_width: right }) =
                    (condition.left_nulls, condition.output) else { return Err(R::invalid_row()) };
                let mut replay = control.metrics.map(|_| crate::operator::MergeInputStats::default());
                let result = state.as_mut().unwrap().next(
                    pull!(child, outer), &outer.output, *matches, (left, right), replay.as_mut(), control, max, columns,
                );
                if let (Some(metrics), Some(replay)) = (control.metrics, replay) {
                    metrics.record_merge(node, [Default::default(), replay]);
                }
                result
            }
            (
                Self::Counts(child, Some(counts)),
                N { kind: OperatorKind::Join {
                    outer, method: physical_plan::JoinMethod::CountedHash { probe }, ..
                }, .. },
            ) => counts.next(pull!(child, outer), &outer.output, *probe, ctx.inputs.counts, control, max, columns),
            (
                Self::Hash(child, hash),
                N { kind: OperatorKind::Join {
                    outer, inner, method: method @ (physical_plan::JoinMethod::HashPairs { keys, widths, .. }
                        | physical_plan::JoinMethod::HashRightSemi { keys, widths }), condition, ..
                }, .. },
            ) => {
                use physical_plan::JoinMethod;
                let build_left = matches!(method, JoinMethod::HashPairs { build_left: true, .. });
                let semi = matches!(method, JoinMethod::HashRightSemi { .. })
                    || build_left && condition.output == physical_plan::JoinOutput::Semi;
                let mut probes =
                    control
                        .metrics
                        .filter(|_| build_left)
                        .map(|_| crate::operator::ProbeStats {
                            loops: u64::from(hash.tests.is_none()),
                            rows: 0,
                        });
                let request = inner::probe_request(outer, max);
                let mut next = || {
                    check()?;
                    if !build_left {
                        hash.outer.next(pull!(child, outer), outer, request, ctx)
                    } else {
                        let row = hash.inner.as_mut().ok_or_else(R::invalid_row)?.next(inner, ctx, measurements)?;
                        if let Some(sample) = &mut probes {
                            sample.rows += u64::from(row.is_some());
                        }
                        Ok(row)
                    }
                };
                let tests = hash
                    .tests
                    .get_or_insert_with(|| JoinState::new(condition, control));
                let result = hash.state.as_mut().ok_or_else(R::invalid_row)?.pull(
                    &mut next,
                    keys,
                    *widths,
                    build_left,
                    condition.output,
                    condition.left_nulls.is_some(),
                    semi,
                    control,
                    max,
                    |row| {
                        qualify(
                            row, condition, ctx.inputs, eval, reader, control, memory, tests,
                        )
                    }, columns,
                );
                tests.record_pull(control, node, probes);
                result
            }
            (Self::Join(child, state), N { kind: OperatorKind::IndexNestedLoopJoin(join), .. }) => {
                if state.tests.is_none() && join.condition.reuse == physical_plan::InnerReuse::CheckNonEmpty {
                    control.check()?;
                    let storage = reader.prepare(&join.inner.table)?;
                    if reader.scan(&storage, ScanBounds::Full)?.advance()?.is_none() {
                        return Ok(());
                    }
                }
                let tests = state
                    .tests
                    .get_or_insert_with(|| JoinState::new(&join.condition, control));
                let mut probes = control
                    .metrics
                    .map(|_| crate::operator::ProbeStats::default());
                // Prepared storage belongs to the current reader. The owned
                // index cursor alone may be resumed by a later FETCH.
                let mut prepared = None;
                let result = state.active.pull_with(
                    pull!(child, &join.outer), &join.outer.output,
                    binding_request(node, join.condition.output, max),
                    Some(join.outer_slot),
                    probes.as_mut(),
                    |_, key| {
                        check()?;
                        let search = search::nested(join, key.ok_or_else(R::invalid_row)?);
                        let (base, probe) = match &mut prepared {
                            Some(pair) => pair,
                            None => {
                                let base = reader.prepare(&join.inner.table)?;
                                let probe = reader.prepare_index(&base, &join.inner.index)?;
                                prepared.insert((base, probe))
                            }
                        };
                        reader.resume_index(memory, base, probe, &search, None, None, &mut || check())
                            .map(inner::ProbeScan::Storage)
                    },
                    |rows, _, visit| rows.visit(control, visit),
                    join.condition.output,
                    |row| {
                        qualify(
                            row,
                            &join.condition,
                            ctx.inputs,
                            eval,
                            reader,
                            control,
                            memory,
                            tests,
                        )
                    },
                    max, columns,
                );
                tests.record_pull(control, node, probes);
                result
            }
            (
                Self::Join(child, state),
                N { kind: OperatorKind::Join {
                    outer,
                    condition,
                    inner: source,
                    method,
                }, .. },
            ) => {
                use physical_plan::JoinMethod;
                let (probe, slots) = match method {
                    JoinMethod::NestedLoop { probe } => (*probe, &[][..]),
                    JoinMethod::PartitionLoop { .. } => (None, &[][..]),
                    JoinMethod::ParameterizedHash { outer, .. } => (None, std::slice::from_ref(outer)),
                    JoinMethod::Hash { outer, .. } => (None, outer.as_slice()),
                    JoinMethod::RecordHash { outer, .. } => (None, std::slice::from_ref(&outer.input)),
                    _ => return Err(R::invalid_row()),
                };
                let table = match source {
                    physical_plan::Inner::Table(table) => Some(table),
                    physical_plan::Inner::Query(_) => None,
                };
                let inner = state.inner.as_ref().ok_or_else(R::invalid_row)?;
                if matches!(inner, inner::Suspended::Eager) {
                    let (physical_plan::Inner::Query(plan), [key]) = (source, slots) else { return Err(R::invalid_row()) };
                    return eager::rescan(plan, *key, pull!(child, outer), &outer.output, &mut state.active, ctx, max, columns);
                }
                let tests = state
                    .tests
                    .get_or_insert_with(|| JoinState::new(condition, control));
                let mut probes = control
                    .metrics
                    .filter(|_| matches!(method, JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. }))
                    .map(|_| crate::operator::ProbeStats::default());
                let result = state.active.pull_with(
                    &mut |max, batch| match state.first.take() {
                        Some(first) => { *batch = first; Ok(PullResult::Data) }
                        None => child.next(outer, ctx, measurements, stream, max, batch),
                    },
                    &outer.output,
                    // An unkeyed nested loop may satisfy the entire LIMIT
                    // with the first binding. Only prefetch keyed probes.
                    match inner {
                        inner::Suspended::Lookup { narrow: true, .. }
                            if matches!(condition.output, physical_plan::JoinOutput::Matches) =>
                                inner::probe_request(node, max),
                        _ if probe.is_some() => binding_request(node, condition.output, max),
                        _ => NonZeroUsize::MIN,
                    },
                    probe,
                    probes.as_mut(),
                    |left, key| {
                        check()?;
                        let bounds = match key {
                            None => inner::partition_bounds(method, left)?,
                            Some(value) => ScanBounds::PrimaryKey(
                                value.as_i64().ok().flatten().ok_or_else(R::invalid_row)?,
                            ),
                        };
                        if let inner::Suspended::Function(saved) = inner {
                            let physical_plan::Inner::Query(plan) = source else { return Err(R::invalid_row()) };
                            let (functions, ordinality) = plan.root.parameterized_function().ok_or_else(R::invalid_row)?;
                            let rows = inner::generated(functions, ordinality, memory, saved, left, ctx.inputs.parameters, eval)?;
                            return Ok(inner::ProbeScan::Storage(ScanRows::Visible(Box::new(rows.map(|row| row.map_err(E::from))))));
                        }
                        let owner = control.metrics.map(|metrics| metrics.scan_owner(node));
                        inner.probe(reader, table, bounds, memory, left, slots, owner)
                    },
                    |rows, _, visit| rows.visit(control, visit),
                    condition.output,
                    |row| {
                        if state.prefiltered { return Ok(true); }
                        // A parallel semi-join can carry its only equality
                        // in the hash keys. A bounded build may have fallen
                        // back to a scan, which still has to test that key.
                        if let JoinMethod::Hash { outer: keys, inner: key } = method {
                            if condition.predicates.is_empty() && !matches!(inner, inner::Suspended::Lookup { .. }) {
                                let value = |index: usize| -> Result<Option<i64>, E> {
                                    Ok(row.value(index)?.as_i64().map_err(Error::from)?)
                                };
                                let Some(right) = value(outer.output.len() + key.0)? else { return Ok(false) };
                                let mut matched = false;
                                for slot in keys {
                                    matched |= value(slot.0)? == Some(right);
                                }
                                if !matched { return Ok(false); }
                            }
                        }
                        qualify(
                            row, condition, ctx.inputs, eval, reader, control, memory, tests,
                        )
                    },
                    max, columns,
                );
                tests.record_pull(control, node, probes);
                result
            }
            (Self::Merge(branches, state), N { kind: OperatorKind::MergeAppend { children, keys, input_layout }, .. }) => {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                let order = physical_plan::SortKey::bind_all(keys, &layout)?;
                state.next(&order, max, &check, |side, output| {
                    let input = &children[side];
                    let slots = crate::operator::projection::scan_slots(input);
                    let inputs = Inputs { scan_slots: slots.as_deref(), ..ctx.inputs.subquery() };
                    let child = Context { inputs, reader, control, eval, memory };
                    branches[side].next(input, &child, measurements, stream, NonZeroUsize::MIN, output)
                }, [&children[0].output, &children[1].output], columns)
            }
            (Self::Group(child, state), N { kind: OperatorKind::Aggregate { input, .. } | OperatorKind::SetOp { input, .. }, .. }) => {
                if state.is_none() {
                    *state = Some(Box::new(crate::operator::groups::GroupStream::open(&node.kind, memory, eval)?));
                }
                state.as_mut().unwrap().next(&node.kind, pull!(child, input), params, eval, memory, &check, max, columns)
            }
            (Self::Sort(child, sort), N { kind: OperatorKind::Sort { input, input_layout, keys, .. }, .. }) => {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                let order = SortContext::bind(keys, &layout, &check, memory)?;
                sort.next(&order, pull!(child, input), &input.output, max, columns)?;
                if let Some(metrics) = control.metrics {
                    metrics.record_sort(node, sort.stats);
                }
                Ok(())
            }
            (Self::Empty, _) => Ok(()),
            _ => Err(R::invalid_row()),
        }
    }
}

// Only combine matches when an inner value cannot require forwarding
// a wide alias. Other joins finish one binding at a time.
fn binding_request<T, I>(
    node: &Operator<T, I>,
    output: physical_plan::JoinOutput,
    max: NonZeroUsize,
) -> NonZeroUsize {
    if matches!(output, physical_plan::JoinOutput::Matches)
        && node.output.columns().iter().all(|column| column.sql_type.oid().len_bytes() > 0)
    {
        inner::probe_request(node, max)
    } else {
        NonZeroUsize::MIN
    }
}
