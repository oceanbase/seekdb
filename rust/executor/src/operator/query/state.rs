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
use super::*;
use crate::operator::groups::StreamingRows;
use crate::operator::memory::Reservation;
use crate::operator::projection::ProjectionExt;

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

    pub(super) fn take(&mut self, node: &'a Operator<T, I>) -> Invocation<'a, T, I> {
        self.active.remove(&std::ptr::from_ref(node).addr())
            .unwrap_or_else(|| Invocation::new(self.metrics, node))
    }

    pub(super) fn put(&mut self, node: &'a Operator<T, I>, sample: Invocation<'a, T, I>) {
        self.active.insert(std::ptr::from_ref(node).addr(), sample);
    }

    pub(super) fn restart(&mut self) {
        self.active.clear();
        self.nested.clear();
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
    active: crate::operator::nested_loop::JoinState<ScanRows<E>>,
    inner: Option<inner::Suspended>,
    tests: Option<JoinState>,
}

pub(super) struct HashProbe<E> {
    inner: Option<OwnedScan<E>>,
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
        let Operator::Filter { input, predicates } = node else {
            return Err(Error::InvalidProgram.into());
        };
        let gate = |pass| if pass { Self::Pass } else { Self::Reject };
        if let (Some(slot), Some(row)) = (node.comparison_slot(), eval.outer) {
            if slot.0 < row.len() {
                check()?;
                let value = predicates[0].evaluate_with_values(row, params, eval)?;
                return Ok(gate(
                    value.truth().map_err(Error::from)? == values::Truth::True,
                ));
            }
        }
        if let Some((slot, negated)) = node.outer_null_test() {
            if let Some(value) = eval.outer.and_then(|row| row.get(slot.0)) {
                check()?;
                return Ok(gate(value.is_null() != negated));
            }
        }
        if let [predicate] = predicates.as_slice() {
            if matches!(**input, Operator::Join { .. })
                && physical_expr::startup_test(predicate)
            {
                check()?;
                let value = predicate.evaluate_without_row(params, eval)?;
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
                let value = predicates[0].evaluate_with_values(row, params, eval)?;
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

    pub(super) fn pull<T, I, E: From<Error>>(
        &self,
        node: &Operator<T, I>,
        predicates: &physical_expr::ExpressionGroup,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        control: ExecContext<'_>,
        check: impl Fn() -> Result<(), E>,
        child: &mut Pull<'_, E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let (predicates, workspace, recheck) = match self {
            Self::Pass => return child(max),
            Self::Reject => return Ok(None),
            Self::Check {
                specialized,
                workspace,
                recheck,
            } => (
                specialized.as_ref().unwrap_or(predicates),
                workspace,
                *recheck,
            ),
        };
        let mut removed = 0;
        let mut rechecked = 0;
        let rows = collect_rows::<E>(max, |request| {
            check()?;
            let Some(batch) = child(request)? else {
                return Ok(None);
            };
            let before = batch.len();
            let passed = match recheck {
                Some(slot) => filter(batch, predicates, params, eval, workspace, |i| {
                    rechecked += u64::from(i == slot);
                })?,
                None => filter(batch, predicates, params, eval, workspace, |_| {})?,
            };
            removed += (before - passed.len()) as u64;
            Ok(Some(passed))
        })?;
        if let Some(metrics) = control.metrics {
            metrics.record_filter(node, removed);
            if recheck.is_some() {
                metrics.record_recheck(node, rechecked);
            }
        }
        Ok(rows)
    }
}

pub(super) enum OperatorState<E> {
    Hash(Box<Self>, Box<HashProbe<E>>),
    LeftMembership(Option<left_membership::State<E>>),
    Lateral(Box<Self>, Option<Box<memoize::Lateral<E>>>),
    Exists(Box<Self>, Option<Box<inner::Suspended>>, Option<bool>),
    Join(Box<Self>, Box<Join<E>>),
    One(bool),
    Values(usize, physical_expr::ExpressionWorkspace),
    Function(Option<(physical_expr::SetRows, Reservation)>),
    Scan(source::Source<E>),
    Append {
        branches: Vec<Box<Self>>,
        current: usize,
    },
    Bind(Box<Self>),
    Apply(Box<Self>, Option<Box<apply::Cache>>),
    Project(Box<Self>, physical_expr::ExpressionWorkspace),
    Filter(Box<Self>, Option<Box<FilterState>>),
    Input,
    Scalar(Box<Self>, bool),
    Limit {
        child: Box<Self>,
        skip: u64,
        remaining: u64,
    },
    Empty,
    Window(Box<Self>, Option<Box<StreamingRows>>),
    // SQL operators with a scoped reader, such as parallel gathers,
    // must finish consuming it before the snapshot borrow ends.
    Scoped(Option<(std::vec::IntoIter<Row>, Reservation)>),
}

impl<
        E: Send + From<ReadInterruption> + From<Error> + From<crate::operator::MemoryLimit> + 'static,
    > OperatorState<E>
{
    /// Build only the streaming prefix. The first scoped operator keeps its
    /// own borrowed cursors, worker scope and sort bounds; its output feeds
    /// the Input state directly, without collecting a temporary relation.
    pub(super) fn run<R: StatementReader<Error = E>>(
        node: &Operator<R::Table, R::Index>,
        mut ctx: Context<'_, R>,
        run: &mut Run<'_, E>,
    ) -> Result<(), E> {
        let mut tail = None;
        let root = Self::prefix(node, &mut ctx, &mut tail)?;
        let Context {
            inputs,
            reader,
            control,
            eval,
            memory,
        } = ctx;
        let Some(mut root) = root else {
            return instantiate_scoped(node, inputs, reader, control, eval, memory, run);
        };
        // The bound accumulated while descending the prefix belongs only to
        // its scoped input. Lateral and scalar subplans have their own limits.
        ctx.control = control.with_sort_bound(None);
        let mut measurements = control.metrics.map(Measurements::new);
        if let Some(input) = tail {
            instantiate_scoped(
                input,
                inputs,
                reader,
                control,
                eval,
                memory,
                &mut |source| {
                    let mut stream = Some(source);
                    run(&mut |max| root.next(node, &ctx, &mut measurements, &mut stream, max))
                },
            )
        } else {
            run(&mut |max| root.next(node, &ctx, &mut measurements, &mut None, max))
        }
    }

    fn prefix<'a, R: StatementReader<Error = E>>(
        node: &'a Operator<R::Table, R::Index>,
        ctx: &mut Context<'_, R>,
        tail: &mut Option<&'a Operator<R::Table, R::Index>>,
    ) -> Result<Option<Box<Self>>, E> {
        use Operator as N;
        let mut child = |input: &'a Operator<R::Table, R::Index>, ctx: &mut Context<'_, R>| {
            Ok::<_, E>(Self::prefix(input, ctx, tail)?.unwrap_or_else(|| {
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
            N::Projection { input, expressions } => {
                Self::Project(child(input, ctx)?, expressions.workspace())
            }
            N::Filter { input, .. } => {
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
                Self::Filter(input, Some(Box::new(filter)))
            }
            N::Limit {
                input, count: 0, ..
            } => {
                validate_tables(input, ctx.reader)?;
                Self::Limit {
                    child: Box::new(Self::Empty),
                    skip: 0,
                    remaining: 0,
                }
            }
            // The fused Append path skips branches before opening their cursors.
            N::Limit {
                input,
                count,
                offset,
            } if !matches!(**input, N::Append { .. } | N::ValueRows { .. }) => {
                ctx.control = ctx
                    .control
                    .with_sort_bound(count.checked_add(*offset).and_then(|n| n.try_into().ok()));
                Self::Limit {
                    child: child(input, ctx)?,
                    skip: *offset,
                    remaining: *count,
                }
            }
            N::BindOuter { input } => {
                ctx.eval.outer.ok_or(Error::MissingInput)?;
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Bind(child(input, ctx)?)
            }
            N::ScalarSubquery { input, .. } => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Scalar(child(input, ctx)?, true)
            }
            N::Join { outer, condition, .. } if condition.reuse == physical_plan::InnerReuse::LeftMembership => {
                // Normal execution can borrow the candidate scan for the
                // whole statement. Only suspended portals need an owned scan.
                let N::Join { outer: candidates, .. } = outer.as_ref() else {
                    return Err(Error::InvalidProgram.into());
                };
                *tail = Some(candidates);
                Self::LeftMembership(None)
            }
            N::Join {
                outer, condition, ..
            } if condition.lateral || condition.reuse == physical_plan::InnerReuse::Rescan => {
                ctx.control = ctx.control.with_sort_bound(None);
                Self::Lateral(child(outer, ctx)?, None)
            }
            N::OneRow | N::Values { .. } => return Ok(Some(Self::start(node, ctx.memory))),
            _ => return Ok(None),
        };
        Ok(Some(Box::new(state)))
    }

    pub fn start<T, I>(node: &Operator<T, I>, memory: &MemoryBudget) -> Box<Self> {
        use Operator as N;
        let child = |input: &Operator<T, I>| Self::start(input, memory);
        if let Some(application) = node.scalar_application() {
            return Box::new(Self::Apply(child(application.outer), None));
        }
        Box::new(match node {
            N::Join { condition, .. } if condition.reuse == physical_plan::InnerReuse::LeftMembership => {
                Self::LeftMembership(None)
            }
            N::Join {
                outer, condition, ..
            } if condition.lateral || condition.reuse == physical_plan::InnerReuse::Rescan => Self::Lateral(child(outer), None),
            N::IndexNestedLoopJoin(physical_plan::IndexNestedLoopJoin {
                outer,
                suffix: None,
                ..
            })
            | N::Join {
                outer,
                method:
                    physical_plan::JoinMethod::NestedLoop { .. }
                    | physical_plan::JoinMethod::PartitionLoop { .. }
                    | physical_plan::JoinMethod::Hash { .. }
                    | physical_plan::JoinMethod::ParameterizedHash { .. },
                inner: physical_plan::Inner::Table(_),
                condition:
                    physical_plan::JoinCondition {
                        lateral: false,
                        left_nulls: None,
                        reuse: physical_plan::InnerReuse::Scan | physical_plan::InnerReuse::Materialize,
                        ..
                    },
            } => Self::Join(
                child(outer),
                Box::new(Join {
                    active: crate::operator::nested_loop::JoinState::new(memory),
                    inner: None,
                    tests: None,
                }),
            ),
            N::Join {
                outer,
                method: physical_plan::JoinMethod::HashPairs { .. },
                inner: physical_plan::Inner::Table(_),
                condition:
                    physical_plan::JoinCondition {
                        lateral: false,
                        reuse: physical_plan::InnerReuse::Scan,
                        ..
                    },
            } => Self::Hash(
                child(outer),
                Box::new(HashProbe {
                    inner: None,
                    state: None,
                    tests: None,
                }),
            ),
            N::SubqueryFilter {
                outer,
                inner: physical_plan::Inner::Table(_),
                test:
                    physical_plan::SubqueryTest::Exists {
                        membership: None,
                        local,
                        ..
                    },
                ..
            } if local.is_empty() => Self::Exists(child(outer), None, None),
            N::OneRow => Self::One(true),
            N::Values { rows } => Self::Values(
                0,
                physical_expr::ExpressionWorkspace::for_groups(rows.iter()),
            ),
            N::FunctionScan { input: None, .. } => Self::Function(None),
            N::Scan {
                access:
                    ScanAccess::Table(_)
                    | ScanAccess::Secondary {
                        key:
                            IndexSearch::Point(_)
                            | IndexSearch::ParameterPrefix { .. }
                            | IndexSearch::SignedRange { .. }
                            | IndexSearch::Tuple(_),
                        ..
                    },
                ..
            } => Self::Scan(source::Source::new()),
            N::Append { children } | N::ValueRows { children } => Self::Append {
                branches: children.iter().map(child).collect(),
                current: 0,
            },
            N::BindOuter { input } => Self::Bind(child(input)),
            N::Filter { input, .. } => Self::Filter(child(input), None),
            N::Projection { input, expressions } => {
                Self::Project(child(input), expressions.workspace())
            }

            N::ScalarSubquery { input, .. } => Self::Scalar(child(input), true),
            // The scoped path validates access even when no row is requested.
            N::Limit { count: 0, .. } => Self::Scoped(None),
            N::Limit {
                input,
                offset,
                count,
            } => {
                let child = child(input);
                if child.has_scoped_input() {
                    Self::Scoped(None)
                } else {
                    Self::Limit {
                        child,
                        skip: *offset,
                        remaining: *count,
                    }
                }
            }
            N::WindowRows {
                input,
                conditions,
                outputs,
                frame: None,
                ..
            } if conditions.stop.is_empty()
                && conditions.recheck.is_empty()
                && outputs.iter().all(|(_, f)| {
                    matches!(
                        f,
                        physical_plan::WindowValue::RowNumber | physical_plan::WindowValue::Lag(_)
                    )
                }) =>
            {
                Self::Window(child(input), None)
            }
            _ => Self::Scoped(None),
        })
    }

    pub(super) fn has_scoped_input(&self) -> bool {
        match self {
            Self::Scoped(_) => true,
            Self::Append { branches, .. } => {
                branches.iter().any(|branch| branch.has_scoped_input())
            }
            Self::Join(child, _) | Self::Limit { child, .. } | Self::Scalar(child, _) => {
                child.has_scoped_input()
            }
            Self::Hash(child, _) | Self::Exists(child, ..) | Self::Lateral(child, _) => {
                child.has_scoped_input()
            }
            Self::Project(child, _)
            | Self::Filter(child, _)
            | Self::Bind(child)
            | Self::Apply(child, _)
            | Self::Window(child, _) => child.has_scoped_input(),
            _ => false,
        }
    }

    pub fn next<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut Pull<'_, E>>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        if matches!(self, Self::Input) {
            return stream.as_mut().ok_or_else(R::invalid_row)?(max);
        }
        let result = if measurements.is_none() || matches!(self, Self::Scoped(_)) {
            self.pull(node, ctx, measurements, stream, max)
        } else {
            let mut sample = measurements.as_mut().unwrap().take(node);
            let result = sample.pull(|| self.pull(node, ctx, measurements, stream, max), Vec::len);
            measurements.as_mut().unwrap().put(node, sample);
            result
        };
        // A parent may continue consuming another input after this one ends.
        // Release local slots and any completed rescan owner at that boundary.
        if !matches!(result, Ok(Some(_)))
            && matches!(
                self,
                Self::Apply(..) | Self::Join(..) | Self::Hash(..) | Self::Lateral(..) | Self::LeftMembership(..)
            )
        {
            *self = Self::Empty;
        }
        result
    }

    pub(super) fn pull<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut Pull<'_, E>>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        use Operator as N;
        let params = ctx.inputs.parameters;
        let reader = ctx.reader;
        let control = ctx.control;
        let memory = ctx.memory;
        let eval = ctx.eval;
        let check = || control.check().map_err(E::from);
        macro_rules! pull {
            ($child:expr, $plan:expr) => {
                &mut |n| $child.next($plan, ctx, measurements, stream, n)
            };
        }
        match (self, node) {
            (Self::LeftMembership(state), _) => {
                left_membership::pull(state, node, ctx, measurements, stream, max)
            }
            (
                Self::Lateral(child, join),
                N::Join {
                    outer, condition, ..
                },
            ) => {
                let join = join.get_or_insert_with(|| {
                    Box::new(memoize::Lateral::new(condition, control, memory))
                });
                let key = std::ptr::from_ref(node).addr();
                let mut inner = measurements.as_mut().map(|samples| {
                    samples
                        .nested
                        .remove(&key)
                        .unwrap_or_else(|| Measurements::new(samples.metrics))
                });
                let result = join.pull(node, ctx, pull!(child, outer), &mut inner);
                if let (Some(samples), Some(inner)) = (measurements, inner) {
                    samples.nested.insert(key, inner);
                }
                result
            }
            (
                Self::Hash(child, hash),
                N::Join {
                    outer,
                    inner: physical_plan::Inner::Table(table),
                    method:
                        physical_plan::JoinMethod::HashPairs {
                            keys,
                            widths,
                            build_left,
                        },
                    condition,
                },
            ) => {
                let mut probes =
                    control
                        .metrics
                        .filter(|_| *build_left)
                        .map(|_| crate::operator::ProbeStats {
                            loops: u64::from(hash.inner.is_none()),
                            rows: 0,
                        });
                if hash.inner.is_none() {
                    hash.inner = Some(reader.resume_scan(memory, table, None, ScanBounds::Full)?);
                }
                let inner = hash.inner.as_mut().ok_or_else(R::invalid_row)?;
                let mut next = |left: bool| {
                    check()?;
                    if left {
                        match child.next(outer, ctx, measurements, stream, NonZeroUsize::MIN)? {
                            Some(mut rows) if rows.len() == 1 => Ok(rows.pop()),
                            None => Ok(None),
                            _ => Err(R::invalid_row()),
                        }
                    } else {
                        let row = inner.next().transpose()?;
                        if let Some(sample) = &mut probes {
                            sample.rows += u64::from(row.is_some());
                        }
                        Ok(row)
                    }
                };
                if hash.state.is_none() {
                    let mut stored = 0;
                    hash.state = Some(crate::operator::full_hash::ProbeState::build(
                        || {
                            let row = next(*build_left)?;
                            stored += usize::from(row.is_some());
                            Ok::<_, E>(row)
                        },
                        keys,
                        *build_left,
                        control,
                        memory,
                    )?);
                    if let Some(metrics) = control.metrics {
                        metrics.record_build(node, stored as u64, Some(stored));
                    }
                }
                let tests = hash
                    .tests
                    .get_or_insert_with(|| JoinState::new(condition, control));
                let result = hash.state.as_mut().ok_or_else(R::invalid_row)?.pull(
                    || next(!*build_left),
                    keys,
                    *widths,
                    *build_left,
                    condition.output,
                    condition.left_nulls.is_some(),
                    *build_left && condition.output == physical_plan::JoinOutput::Semi,
                    control,
                    max,
                    |row| {
                        qualify(
                            row, condition, ctx.inputs, eval, reader, control, memory, tests,
                        )
                    },
                );
                tests.record_pull(control, node, probes);
                result
            }
            (Self::Join(child, state), N::IndexNestedLoopJoin(join)) => {
                if state.tests.is_none()
                    && join.condition.reuse == physical_plan::InnerReuse::CheckNonEmpty
                    && empty_index_input(reader, &reader.prepare(&join.inner.table)?, control)?
                {
                    return Ok(None);
                }
                let tests = state
                    .tests
                    .get_or_insert_with(|| JoinState::new(&join.condition, control));
                let mut probes = control
                    .metrics
                    .map(|_| crate::operator::ProbeStats::default());
                let result = state.active.pull_with(
                    pull!(child, &join.outer),
                    Some(join.outer_slot),
                    probes.as_mut(),
                    |_, key| {
                        check()?;
                        let base = reader.prepare(&join.inner.table)?;
                        let probe = reader.prepare_index(&base, &join.inner.index)?;
                        let search = IndexSearch::Point(key.ok_or_else(R::invalid_row)?.clone());
                        reader.resume_index(memory, &base, &probe, &search, &mut || check())
                    },
                    |rows, _, max| rows.read(control, max),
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
                    max,
                );
                tests.record_pull(control, node, probes);
                result
            }
            (
                Self::Join(child, state),
                N::Join {
                    outer,
                    condition,
                    inner: physical_plan::Inner::Table(table),
                    method,
                },
            ) => {
                use physical_plan::JoinMethod;
                let (probe, slots) = match method {
                    JoinMethod::NestedLoop { probe } => (*probe, &[][..]),
                    JoinMethod::PartitionLoop { .. } => (None, &[][..]),
                    JoinMethod::Hash { outer, .. } => (None, outer.as_slice()),
                    JoinMethod::ParameterizedHash { outer, .. } => (None, std::slice::from_ref(outer)),
                    _ => return Err(R::invalid_row()),
                };
                let next_outer = pull!(child, outer);
                let mut first = None;
                if state.inner.is_none() {
                    use inner::{Prepared, Suspended};
                    state.inner = Some(
                        if !reader.cacheable(table) {
                            // An empty outer input never opens the first live probe.
                            reader.validate(table)?;
                            Suspended::Rescan
                        } else if matches!(method, JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. })
                            && condition.reuse == physical_plan::InnerReuse::Scan
                        {
                            Suspended::Rescan
                        } else {
                            let base = Prepared::Table(reader.prepare(table)?, None);
                            // A binding with no probe rows needs no lookup. Replay the
                            // first row through the normal join state after the build.
                            if matches!(method, JoinMethod::ParameterizedHash { .. }) {
                                first = next_outer(NonZeroUsize::MIN)?;
                                if first.is_none() {
                                    if let Some(metrics) = control.metrics {
                                        metrics.record_probes(node, crate::operator::ProbeStats::default());
                                    }
                                    return Ok(None);
                                }
                            }
                            let storage =
                                base.reuse(reader, condition.reuse, control, memory, |_| Ok(true))?;
                            let storage = match method {
                                JoinMethod::Hash { inner, .. } => storage.with_lookup(
                                    reader, slots, inner::LookupKey::Column(*inner), control, memory, node,
                                )?,
                                JoinMethod::ParameterizedHash { inner, .. } => storage.with_lookup(
                                    reader, slots, inner::LookupKey::Expression(inner, eval), control, memory, node,
                                )?,
                                _ => storage,
                            };
                            match storage {
                                Prepared::Table(..) => Suspended::Rescan,
                                Prepared::Buffered {
                                    values, _memory, ..
                                } => Suspended::Buffer(std::sync::Arc::new(values), _memory),
                                Prepared::Lookup {
                                    entries,
                                    buckets,
                                    _memory,
                                    ..
                                } => Suspended::Lookup {
                                    entries: std::sync::Arc::new(entries),
                                    buckets,
                                    _memory,
                                },
                                _ => return Err(R::invalid_row()),
                            }
                        },
                    );
                    if let Some(metrics) = control.metrics.filter(|_| {
                        matches!(method, JoinMethod::NestedLoop { .. })
                            && condition.reuse == physical_plan::InnerReuse::Materialize
                    }) {
                        let stored = match state.inner.as_ref() {
                            Some(Suspended::Buffer(values, _)) => Some(values.len()),
                            _ => None,
                        };
                        metrics.record_build(node, stored.unwrap_or_default() as u64, stored);
                    }
                }
                let inner = state.inner.as_ref().ok_or_else(R::invalid_row)?;
                let tests = state
                    .tests
                    .get_or_insert_with(|| JoinState::new(condition, control));
                let mut probes = control
                    .metrics
                    .filter(|_| matches!(method, JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. }))
                    .map(|_| crate::operator::ProbeStats::default());
                let result = state.active.pull_with(
                    &mut |limit| match first.take() {
                        Some(batch) => Ok(Some(batch)),
                        None => next_outer(limit),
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
                        inner.probe(reader, table, bounds, memory, left, slots)
                            .map(ScanRows::Visible)
                    },
                    |rows, _, max| rows.read(control, max),
                    condition.output,
                    |row| {
                        qualify(
                            row, condition, ctx.inputs, eval, reader, control, memory, tests,
                        )
                    },
                    max,
                );
                tests.record_pull(control, node, probes);
                result
            }
            (
                Self::Exists(child, storage, decision),
                N::SubqueryFilter {
                    outer,
                    inner: physical_plan::Inner::Table(table),
                    predicates,
                    test: physical_plan::SubqueryTest::Exists { negated, .. },
                    materialize,
                },
            ) => {
                use inner::{Prepared, Suspended};
                if storage.is_none() {
                    let mut base = Prepared::Table(reader.prepare(table)?, None);
                    if reader.cacheable(table) && *materialize {
                        let mut read = 0;
                        base = base.reuse(
                            reader,
                            physical_plan::InnerReuse::Materialize,
                            control,
                            memory,
                            |_| {
                                read += 1;
                                Ok(true)
                            },
                        )?;
                        if let Some(metrics) = control.metrics {
                            let kept = match &base {
                                Prepared::Buffered { values, .. } => Some(values.len()),
                                _ => None,
                            };
                            metrics.record_build(node, read, kept);
                        }
                    }
                    *storage = Some(Box::new(match base {
                        Prepared::Table(..) => Suspended::Rescan,
                        Prepared::Buffered {
                            values, _memory, ..
                        } => Suspended::Buffer(std::sync::Arc::new(values), _memory),
                        _ => return Err(R::invalid_row()),
                    }));
                }
                let input = storage.as_ref().ok_or_else(R::invalid_row)?;
                let mut probes = control
                    .metrics
                    .map(|_| crate::operator::ProbeStats::default());
                let mut removed = 0;
                let result = collect_rows::<E>(max, |request| {
                    let Some(batch) = child.next(outer, ctx, measurements, stream, request)? else {
                        return Ok(None);
                    };
                    let mut selected = Vec::new();
                    for left in batch {
                        let accept = if let Some(accept) = *decision {
                            accept
                        } else {
                            if let Some(sample) = &mut probes {
                                sample.loops += 1;
                            }
                            let mut rows = input.probe(reader, table, ScanBounds::Full, memory, &left, &[])?;
                            let pass = 'probe: loop {
                                check()?;
                                let Some(right) = rows.next().transpose()? else {
                                    break *negated;
                                };
                                if let Some(sample) = &mut probes {
                                    sample.rows += 1;
                                }
                                for predicate in predicates {
                                    let value = predicate.evaluate_with_borrowed_input(
                                        |slot, ty| {
                                            let value = if slot.0 < left.len() {
                                                &left[slot.0]
                                            } else {
                                                right
                                                    .get(slot.0 - left.len())
                                                    .ok_or(Error::MissingInput)?
                                            };
                                            Ok(value.view(ty)?)
                                        },
                                        params,
                                        eval,
                                    )?;
                                    if value.truth().map_err(Error::from)?
                                        != values::Truth::True
                                    {
                                        continue 'probe;
                                    }
                                }
                                break !*negated;
                            };
                            let mut independent = true;
                            for predicate in predicates {
                                predicate
                                    .visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                            }
                            if independent {
                                *decision = Some(pass);
                            }
                            pass
                        };
                        if accept {
                            selected.push(left);
                        } else {
                            removed += 1;
                        }
                    }
                    Ok(Some(selected))
                });
                if let (Some(metrics), Some(probes)) = (control.metrics, probes) {
                    metrics.record_probes(node, probes);
                    metrics.record_filter(node, removed);
                }
                result
            }
            (Self::One(pending), _) => Ok(std::mem::take(pending).then(|| vec![Vec::new()])),
            (Self::Values(pos, workspace), N::Values { rows }) => Scan(|| {
                check()?;
                let Some(row) = rows.get(*pos) else {
                    return Ok(None);
                };
                *pos += 1;
                let values = row.evaluate_values(params, eval, workspace)?;
                Ok(Some(values))
            })
            .next_batch(max),
            (
                Self::Function(source),
                N::FunctionScan {
                    functions,
                    ordinality,
                    ..
                },
            ) => {
                if source.is_none() {
                    let mut charge = memory.reserve();
                    let rows = function_rows(functions, *ordinality, params, eval, &mut charge)?;
                    *source = Some((rows, charge));
                }
                let (rows, _) = source.as_mut().unwrap();
                Scan(|| {
                    check()?;
                    Ok(rows.next().transpose()?)
                })
                .next_batch(max)
            }
            (Self::Scan(source), N::Scan { table, access }) => source.read(table, access, ctx, max),
            (
                Self::Append { branches, current },
                N::Append { children } | N::ValueRows { children },
            ) => loop {
                let Some(branch) = branches.get_mut(*current) else {
                    return Ok(None);
                };
                check()?;
                let child = &children[*current];
                let request = if crate::operator::projection::needs_row_order(child) {
                    NonZeroUsize::MIN
                } else {
                    max
                };
                // Parent slots refer to the Append output. Only a direct table
                // scan is guaranteed to use that same layout.
                let selected;
                let mut inputs = ctx.inputs;
                if !matches!(
                    child,
                    N::Scan {
                        access: ScanAccess::Table(_),
                        ..
                    }
                ) {
                    selected = crate::operator::projection::scan_slots(child);
                    inputs.scan_slots = selected.as_deref();
                }
                let branch_ctx = Context { inputs, ..*ctx };
                if let Some(batch) =
                    branch.next(child, &branch_ctx, measurements, stream, request)?
                {
                    return Ok(Some(batch));
                }
                **branch = Self::Empty;
                *current += 1;
            },
            (Self::Apply(child, cache), _) => {
                let application = node.scalar_application().ok_or_else(R::invalid_row)?;
                if cache.is_none() {
                    *cache = apply::Cache::start(&application, ctx)?;
                    if cache.is_none() {
                        return Ok(None);
                    }
                }
                let mut rejected = control
                    .metrics
                    .filter(|_| !application.filters.is_empty())
                    .map(|_| 0);
                let result = cache.as_mut().unwrap().pull(
                    node,
                    &application,
                    ctx,
                    pull!(child, application.outer),
                    max,
                    &mut rejected,
                );
                if let (Some(metrics), Some(count)) = (control.metrics, rejected) {
                    metrics.record_filter(node, count);
                }
                result
            }
            (Self::Bind(child), N::BindOuter { input }) => {
                let outer = eval.outer.ok_or(Error::MissingInput)?;
                Ok(child
                    .next(input, ctx, measurements, stream, max)?
                    .map(|rows| rows.into_iter().map(|r| [outer, &r].concat()).collect()))
            }
            (Self::Filter(child, state), N::Filter { input, predicates }) => {
                if state.is_none() {
                    *state = Some(Box::new(FilterState::start(
                        node, params, eval, control, check,
                    )?));
                }
                state.as_ref().unwrap().pull(
                    node,
                    predicates,
                    params,
                    eval,
                    control,
                    check,
                    pull!(child, input),
                    max,
                )
            }
            (Self::Project(child, workspace), N::Projection { input, expressions }) => child
                .next(input, ctx, measurements, stream, max)?
                .map(|rows| expressions.project(rows, params, eval, workspace))
                .transpose()
                .map_err(E::from),
            (
                Self::Scalar(child, pending),
                N::ScalarSubquery {
                    input, result_type, ..
                },
            ) => {
                if !std::mem::take(pending) {
                    return Ok(None);
                }
                check()?;
                let Some(result) =
                    child.next(input, ctx, measurements, stream, NonZeroUsize::MIN)?
                else {
                    return Ok(Some(vec![vec![ScalarValue::NULL]]));
                };
                if result.first().is_none_or(|row| row.len() != 1) {
                    return Err(Error::InvalidRow.into());
                }
                if result.len() != 1
                    || child
                        .next(input, ctx, measurements, stream, NonZeroUsize::MIN)?
                        .is_some()
                {
                    return Err(Error::SubqueryCardinality.into());
                }
                result[0][0]
                    .validate_type(result_type)
                    .map_err(Error::from)?;
                Ok(Some(result))
            }
            (Self::Empty, N::Limit { input, .. }) => {
                validate_tables(input, reader)?;
                Ok(None)
            }
            (Self::Empty, _) => Ok(None),
            (
                Self::Limit {
                    child,
                    skip,
                    remaining,
                },
                N::Limit { input, .. },
            ) => {
                let batch = page(pull!(child, input), skip, remaining, max)?;
                // A LIMIT can stop a live probe without asking it for EOF.
                if *remaining == 0 {
                    **child = Self::Empty;
                }
                Ok(batch)
            }
            (
                Self::Window(child, state),
                N::WindowRows {
                    input,
                    partition,
                    input_layout,
                    outputs,
                    ..
                },
            ) => {
                if state.is_none() {
                    *state = Some(Box::new(StreamingRows::new(outputs.len(), memory)?));
                }
                let layout =
                    crate::operator::groups::comparison_layout(input_layout, partition, eval)?;
                state.as_mut().unwrap().next(
                    pull!(child, input),
                    partition,
                    &layout,
                    outputs,
                    &[],
                    max,
                )
            }
            (Self::Scoped(cache), _) => {
                if cache.is_none() {
                    let mut charge = memory.reserve();
                    let mut result = Vec::new();
                    instantiate(
                        node,
                        ctx.inputs,
                        reader,
                        control,
                        eval,
                        memory,
                        &mut |pull| {
                            while let Some(batch) = pull(NonZeroUsize::MIN)? {
                                for row in batch {
                                    charge.reserve_slot(&mut result)?;
                                    charge.grow(row_bytes(&row))?;
                                    result.push(row);
                                }
                            }
                            Ok(())
                        },
                    )?;
                    *cache = Some((result.into_iter(), charge));
                }
                let (rows, charge) = cache.as_mut().unwrap();
                Scan(|| {
                    let Some(row) = rows.next() else {
                        return Ok(None);
                    };
                    charge.release(row_bytes(&row));
                    Ok(Some(row))
                })
                .next_batch(max)
            }
            _ => Err(R::invalid_row()),
        }
    }
}
