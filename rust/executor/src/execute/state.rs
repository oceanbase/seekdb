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
use crate::groups::{self, Grouping, PartitionState};
use crate::memory::Reservation;
use crate::nested_loop::{self, JoinState, OuterJoin};
use crate::operators::Sorted;
use crate::plan::{Inner, SubqueryTest};

type FunctionRows = Box<dyn Iterator<Item = Row> + Send>;

pub(super) enum PlanState<E> {
    One(bool),
    Values(usize),
    Function(Option<(FunctionRows, Reservation)>),
    Scan(source::Source<E>),
    Append {
        branches: Vec<Box<Self>>,
        current: usize,
    },
    Bind(Box<Self>),
    Project(Box<Self>),
    Filter(Box<Self>),
    Apply(Box<Self>, Box<apply::Cache>),
    Scalar(Box<Self>, bool),
    Limit {
        child: Box<Self>,
        skip: u64,
        remaining: u64,
    },
    Empty,
    Sort(Box<Self>, Option<Box<Sorted>>),
    Distinct(Box<Self>, Box<PartitionState>),
    Window(Box<Self>, Box<PartitionState>),
    Aggregate(Box<Self>, Box<Grouping>),
    Join(Box<Self>, Box<JoinState>, Box<inner::Input<E>>),
    PreserveRight(Box<Self>, Box<OuterJoin>, Box<inner::Input<E>>),
    IndexJoin(Box<Self>, Box<JoinState>, Option<OwnedScan<E>>),
    Subquery(Box<Self>, Box<Predicate<E>>),
}

pub(super) struct Predicate<E> {
    input: inner::Input<E>,
    membership: Option<(scalar::InputSlot, scalar::InputSlot)>,
    keys: Option<(scalar::InputSlot, inner::IntegerKeys)>,
    decision: Option<bool>,
}

impl<E: Send + From<ReadInterruption> + From<Error> + From<crate::MemoryLimit> + 'static> PlanState<E> {
    pub fn start<T, I>(node: &PhysicalNode<T, I>, memory: &MemoryBudget) -> Box<Self> {
        use PhysicalNode as N;
        let child = |input: &PhysicalNode<T, I>| Self::start(input, memory);
        if let Some(apply) = apply::Apply::new(node, memory) {
            return Box::new(Self::Apply(child(apply.outer), apply.cache()));
        }
        Box::new(match node {
            N::OneRow => Self::One(true),
            N::Values { .. } => Self::Values(0),
            N::FunctionScan { .. } => Self::Function(None),
            N::Scan { .. } => Self::Scan(source::Source::new()),
            N::Append { children } => Self::Append {
                branches: children.iter().map(child).collect(),
                current: 0,
            },
            N::BindOuter { input } => Self::Bind(child(input)),
            N::Filter { input, .. } => Self::Filter(child(input)),
            N::Projection { input, .. } => Self::Project(child(input)),
            N::ScalarApply { .. } => unreachable!("scalar apply was bound above"),
            N::ScalarSubquery { input, .. } => Self::Scalar(child(input), true),
            N::Limit { count: 0, .. } => Self::Empty,
            N::Limit { input, offset, count } => Self::Limit {
                child: child(input),
                skip: *offset,
                remaining: *count,
            },
            N::Sort { input, .. } => Self::Sort(child(input), None),
            N::Distinct { input, .. } => Self::Distinct(child(input), Box::default()),
            N::RowNumber { input, .. } => Self::Window(child(input), Box::default()),
            N::Aggregate { input, .. } => Self::Aggregate(child(input), Box::default()),
            N::NestedLoop {
                outer,
                inner,
                condition,
                ..
            } => {
                let right = |mode| Box::new(inner::Input::new(inner, mode, memory));
                if condition.left_nulls.is_some() {
                    Self::PreserveRight(child(outer), Box::default(), right(inner::Rescan::Once))
                } else {
                    let mode = if condition.lateral {
                        inner::Rescan::Correlated
                    } else {
                        inner::Rescan::Replay
                    };
                    Self::Join(child(outer), Box::default(), right(mode))
                }
            }
            N::IndexNestedLoopJoin(join) => Self::IndexJoin(child(&join.outer), Box::default(), None),
            N::SubqueryFilter {
                outer, inner, test, ..
            } => {
                let membership = match test {
                    SubqueryTest::Exists { membership, .. } | SubqueryTest::Quantified { membership, .. } => {
                        *membership
                    }
                };
                Self::Subquery(
                    child(outer),
                    Box::new(Predicate {
                        input: inner::Input::new(inner, inner::Rescan::Replay, memory),
                        membership,
                        keys: None,
                        decision: None,
                    }),
                )
            }
        })
    }

    pub fn next<R: StatementReader<Error = E>>(
        &mut self,
        node: &PhysicalNode<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        stream: &mut Option<&mut Pull<'_, E>>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        use PhysicalNode as N;
        let params = ctx.inputs.parameters;
        let reader = ctx.reader;
        let control = ctx.control;
        let memory = ctx.memory;
        let eval = ctx.eval;
        let check = || control.check().map_err(E::from);
        macro_rules! pull {
            ($child:expr, $plan:expr) => {
                &mut |n| $child.next($plan, ctx, stream, n)
            };
        }
        match (self, node) {
            (Self::One(pending), _) => Ok(std::mem::take(pending).then(|| vec![Vec::new()])),
            (Self::Values(pos), N::Values { rows }) => Scan(|| {
                check()?;
                let Some(row) = rows.get(*pos) else {
                    return Ok(None);
                };
                *pos += 1;
                let values = row
                    .iter()
                    .map(|e| e.evaluate_without_row(params, eval))
                    .collect::<Result<_, _>>()?;
                Ok(Some(values))
            })
            .next_batch(max),
            (Self::Function(source), N::FunctionScan { function, ordinality }) => {
                if source.is_none() {
                    let mut charge = memory.reserve();
                    let rows = function_rows(function, *ordinality, params, eval, &mut charge)?;
                    *source = Some((rows, charge));
                }
                let (rows, _) = source.as_mut().unwrap();
                Scan(|| {
                    check()?;
                    Ok(rows.next())
                })
                .next_batch(max)
            }
            (Self::Scan(source), N::Scan { table, access }) => match stream {
                Some(pull) => pull(max),
                None => source.read(table, access, ctx, max),
            },
            (Self::Append { branches, current }, N::Append { children }) => {
                collect_rows(max, |request| loop {
                    let Some(branch) = branches.get_mut(*current) else {
                        return Ok(None);
                    };
                    check()?;
                    if let Some(batch) = branch.next(&children[*current], ctx, &mut None, request)? {
                        return Ok(Some(batch));
                    }
                    **branch = Self::Empty;
                    *current += 1;
                })
            }
            (Self::Bind(child), N::BindOuter { input }) => {
                let outer = eval.outer.ok_or(Error::MissingInput)?;
                Ok(child
                    .next(input, ctx, stream, max)?
                    .map(|rows| rows.into_iter().map(|r| [outer, &r].concat()).collect()))
            }
            (Self::Filter(child), N::Filter { input, predicates }) => collect_rows(max, |request| {
                check()?;
                child
                    .next(input, ctx, stream, request)?
                    .map(|b| filter(b, predicates, params, eval))
                    .transpose()
                    .map_err(E::from)
            }),
            (Self::Project(child), N::Projection { input, expressions }) => child
                .next(input, ctx, stream, max)?
                .map(|rows| Project::new(expressions).apply(rows, params, eval))
                .transpose()
                .map_err(E::from),
            (Self::Apply(child, cache), _) => {
                let apply = apply::Apply::new(node, memory).ok_or_else(R::invalid_row)?;
                collect_rows(max, |request| {
                    let Some(batch) = child.next(apply.outer, ctx, stream, request)? else {
                        return Ok(None);
                    };
                    let mut output = Vec::new();
                    for left in batch {
                        if let Some(row) = apply.evaluate(&left, cache, params, reader, control, eval)? {
                            output.push(row);
                        }
                    }
                    Ok(Some(output))
                })
            }
            (Self::Scalar(child, pending), N::ScalarSubquery { input, result_type }) => {
                if !std::mem::take(pending) {
                    return Ok(None);
                }
                check()?;
                let Some(result) = child.next(input, ctx, stream, NonZeroUsize::MIN)? else {
                    return Ok(Some(vec![vec![ScalarValue::NULL]]));
                };
                if result.first().is_none_or(|row| row.len() != 1) {
                    return Err(Error::InvalidRow.into());
                }
                if result.len() != 1 || child.next(input, ctx, stream, NonZeroUsize::MIN)?.is_some() {
                    return Err(Error::SubqueryCardinality.into());
                }
                result[0][0].validate_type(result_type).map_err(Error::from)?;
                Ok(Some(result))
            }
            (Self::Empty, N::Limit { input, .. }) => {
                validate_tables(input, reader)?;
                Ok(None)
            }
            (
                Self::Limit {
                    child,
                    skip,
                    remaining,
                },
                N::Limit { input, .. },
            ) => page(pull!(child, input), skip, remaining, max),
            (
                Self::Sort(child, output),
                N::Sort {
                    input,
                    input_layout,
                    keys,
                },
            ) => {
                if let Some(sorted) = output {
                    return sorted.next(input_layout, &check, max);
                }
                let mut sort = Sort::new(keys, input_layout, &check, memory)?;
                let batch = sort.next_batch(pull!(child, input), max)?;
                **child = Self::Empty;
                *output = Some(Box::new(sort.output));
                Ok(batch)
            }
            (
                Self::Distinct(child, state),
                N::Distinct {
                    input,
                    input_layout,
                    keys,
                },
            ) => groups::distinct(state, pull!(child, input), keys, input_layout, memory, max),
            (
                Self::Window(child, state),
                N::RowNumber {
                    input,
                    input_layout,
                    partition,
                    output,
                    function,
                },
            ) => groups::row_number(
                state,
                pull!(child, input),
                partition,
                input_layout,
                *output,
                *function,
                memory,
                max,
            ),
            (
                Self::Aggregate(child, state),
                N::Aggregate {
                    input,
                    input_layout,
                    keys,
                    expressions,
                },
            ) => groups::aggregate(
                state,
                pull!(child, input),
                keys,
                input_layout,
                expressions,
                &check,
                memory,
                max,
            ),
            (
                Self::PreserveRight(child, state, right),
                N::NestedLoop {
                    outer,
                    inner,
                    condition,
                    ..
                },
            ) => nested_loop::preserve_right(
                state,
                pull!(child, outer),
                || {
                    check()?;
                    right.one(inner, ctx)
                },
                memory,
                max,
                condition,
                |row| {
                    check()?;
                    Ok(qualify(row, condition, params, eval)?)
                },
            ),
            (
                Self::Join(child, state, right),
                N::NestedLoop {
                    outer,
                    inner,
                    probe,
                    condition,
                },
            ) => state.pull(
                max,
                pull!(child, outer),
                *probe,
                |left, key, restart, request| {
                    right.read(inner, ctx, left, key, condition.lookup.as_ref(), restart, request)
                },
                memory,
                condition.output,
                |row| qualify(row, condition, params, eval),
            ),
            (Self::IndexJoin(child, state, rows), N::IndexNestedLoopJoin(join)) => state.pull(
                max,
                pull!(child, &join.outer),
                Some(join.outer_slot),
                |_, key, restart, request| {
                    if restart {
                        let base = reader.prepare(&join.inner.table)?;
                        let index = reader.prepare_index(&base, &join.inner.index)?;
                        let key = IndexSearch::Point(key.ok_or_else(R::invalid_row)?.clone());
                        *rows = Some(reader.resume_index(&base, &index, &key, &mut || check())?);
                    }
                    let rows = rows.as_mut().ok_or_else(R::invalid_row)?;
                    Scan(|| {
                        check()?;
                        rows.next().transpose()
                    })
                    .next_batch(request)
                },
                memory,
                join.condition.output,
                |row| qualify(row, &join.condition, params, eval),
            ),
            (
                Self::Subquery(child, state),
                N::SubqueryFilter {
                    outer,
                    inner,
                    predicates,
                    test,
                },
            ) => collect_rows(max, |request| {
                let Some(batch) = child.next(outer, ctx, stream, request)? else {
                    return Ok(None);
                };
                let mut selected = Vec::new();
                for left in batch {
                    if let (Some((slot, key)), Inner::Table(table)) = (state.membership.take(), inner) {
                        state.keys = inner::integer_keys(reader, table, key, control, memory)?
                            .map(|keys| (slot, keys));
                    }
                    let accept = if let Some((slot, set)) = &state.keys {
                        let found = left
                            .get(slot.0)
                            .ok_or(Error::MissingInput)?
                            .as_i64()
                            .map_err(Error::from)?
                            .is_some_and(|key| set.contains(key));
                        found != matches!(test, SubqueryTest::Exists { negated: true, .. })
                    } else if let Some(accept) = state.decision {
                        accept
                    } else {
                        state.input.rewind();
                        let accept = probe_matches(
                            || state.input.one(inner, ctx),
                            &left,
                            predicates,
                            test,
                            params,
                            eval,
                            control,
                        )?;
                        if matches!(test, SubqueryTest::Exists { .. }) {
                            let mut independent = true;
                            for p in predicates {
                                p.visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                            }
                            if independent {
                                state.decision = Some(accept);
                            }
                        }
                        accept
                    };
                    if accept {
                        selected.push(left);
                    }
                }
                Ok(Some(selected))
            }),
            _ => Err(R::invalid_row()),
        }
    }
}
