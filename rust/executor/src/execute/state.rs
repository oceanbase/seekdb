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
use crate::projection::ProjectionExt;
use super::*;
use crate::groups::StreamingRows;
use crate::memory::Reservation;

impl<E> BatchSource for OwnedScan<E> {
    type Row = Row;
    type Error = E;

    fn next_batch(&mut self, max: NonZeroUsize) -> Batch<E> {
        Scan(|| self.next().transpose()).next_batch(max)
    }
}

pub(super) struct Join<E> {
    active: crate::nested_loop::JoinState<OwnedScan<E>>,
    inner: Option<inner::Suspended>,
    tests: Option<JoinState>,
}

pub(super) struct HashProbe<E> {
    inner: Option<OwnedScan<E>>,
    state: Option<crate::full_hash::ProbeState>,
    tests: Option<JoinState>,
}

pub(super) enum PlanState<E> {
    Hash(Box<Self>, Box<HashProbe<E>>),
    Exists(Box<Self>, Option<Box<inner::Suspended>>, Option<bool>),
    Join(Box<Self>, Box<Join<E>>),
    One(bool),
    Values(usize),
    Function(Option<(scalar::SetRows, Reservation)>),
    Scan(source::Source<E>),
    Append {
        branches: Vec<Box<Self>>,
        current: usize,
    },
    Bind(Box<Self>),
    Apply(Box<Self>, Option<Box<apply::Cache>>),
    Project(Box<Self>),
    Filter(Box<Self>),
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

impl<E: Send + From<ReadInterruption> + From<Error> + From<crate::MemoryLimit> + 'static>
    PlanState<E>
{
    pub fn start<T, I>(node: &PhysicalNode<T, I>, memory: &MemoryBudget) -> Box<Self> {
        use PhysicalNode as N;
        let child = |input: &PhysicalNode<T, I>| Self::start(input, memory);
        if let Some(application) = node.scalar_application() {
            return Box::new(Self::Apply(child(application.outer), None));
        }
        Box::new(match node {
            N::IndexNestedLoopJoin(crate::plan::IndexNestedLoopJoin {
                outer,
                suffix: None,
                ..
            })
            | N::Join {
                outer,
                method:
                    crate::plan::JoinMethod::NestedLoop { .. } | crate::plan::JoinMethod::Hash { .. },
                inner: crate::plan::Inner::Table(_),
                condition:
                    crate::plan::JoinCondition {
                        lateral: false,
                        left_nulls: None,
                        reuse: crate::plan::InnerReuse::Scan | crate::plan::InnerReuse::Materialize,
                        ..
                    },
            } => Self::Join(
                child(outer),
                Box::new(Join {
                    active: crate::nested_loop::JoinState::new(memory),
                    inner: None,
                    tests: None,
                }),
            ),
            N::Join {
                outer,
                method: crate::plan::JoinMethod::HashPairs { .. },
                inner: crate::plan::Inner::Table(_),
                condition:
                    crate::plan::JoinCondition {
                        lateral: false,
                        reuse: crate::plan::InnerReuse::Scan,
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
                inner: crate::plan::Inner::Table(_),
                test:
                    crate::plan::SubqueryTest::Exists {
                        membership: None,
                        local,
                        ..
                    },
                ..
            } if local.is_empty() => Self::Exists(child(outer), None, None),
            N::OneRow => Self::One(true),
            N::Values { .. } => Self::Values(0),
            N::FunctionScan { input: None, .. } => Self::Function(None),
            N::Scan {
                access:
                    ScanAccess::Table(_)
                    | ScanAccess::Secondary {
                        key:
                            IndexSearch::Point(_)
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
            N::Filter { input, .. } => Self::Filter(child(input)),
            N::Projection { input, .. } => Self::Project(child(input)),

            N::ScalarSubquery { input, .. } => Self::Scalar(child(input), true),
            N::Limit { count: 0, .. } => Self::Empty,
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
                        crate::plan::WindowValue::RowNumber | crate::plan::WindowValue::Lag(_)
                    )
                }) =>
            {
                Self::Window(child(input), None)
            }
            _ => Self::Scoped(None),
        })
    }

    fn has_scoped_input(&self) -> bool {
        match self {
            Self::Scoped(_) => true,
            Self::Hash(child, _) | Self::Exists(child, ..) => child.has_scoped_input(),
            Self::Project(child)
            | Self::Filter(child)
            | Self::Bind(child)
            | Self::Apply(child, _)
            | Self::Window(child, _) => child.has_scoped_input(),
            _ => false,
        }
    }

    pub fn next<R: ResumableReader + StatementReader<Error = E>>(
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
            (
                Self::Hash(child, hash),
                N::Join {
                    outer,
                    inner: crate::plan::Inner::Table(table),
                    method:
                        crate::plan::JoinMethod::HashPairs {
                            keys,
                            widths,
                            build_left,
                        },
                    condition,
                },
            ) => {
                if hash.inner.is_none() {
                    hash.inner = Some(reader.resume_scan(memory, table, None, ScanBounds::Full)?);
                }
                let inner = hash.inner.as_mut().ok_or_else(R::invalid_row)?;
                let mut next = |left: bool| {
                    check()?;
                    if left {
                        match child.next(outer, ctx, stream, NonZeroUsize::MIN)? {
                            Some(mut rows) if rows.len() == 1 => Ok(rows.pop()),
                            None => Ok(None),
                            _ => Err(R::invalid_row()),
                        }
                    } else {
                        inner.next().transpose()
                    }
                };
                if hash.state.is_none() {
                    hash.state = Some(crate::full_hash::ProbeState::build(
                        || next(*build_left),
                        keys,
                        *build_left,
                        control,
                        memory,
                    )?);
                }
                let tests = hash
                    .tests
                    .get_or_insert_with(|| JoinState::new(condition, control));
                hash.state.as_mut().ok_or_else(R::invalid_row)?.pull(
                    || next(!*build_left),
                    keys,
                    *widths,
                    *build_left,
                    condition.output,
                    condition.left_nulls.is_some(),
                    *build_left && condition.output == crate::plan::JoinOutput::Semi,
                    control,
                    max,
                    |row| qualify(row, condition, params, eval, reader, control, memory, tests),
                )
            }
            (Self::Join(child, state), N::IndexNestedLoopJoin(join)) => {
                let tests = state
                    .tests
                    .get_or_insert_with(|| JoinState::new(&join.condition, control));
                state.active.pull(
                    pull!(child, &join.outer),
                    Some(join.outer_slot),
                    None,
                    |_, key| {
                        check()?;
                        let base = reader.prepare(&join.inner.table)?;
                        let probe = reader.prepare_index(&base, &join.inner.index)?;
                        let search = IndexSearch::Point(key.ok_or_else(R::invalid_row)?.clone());
                        reader.resume_index(memory, &base, &probe, &search, &mut || check())
                    },
                    join.condition.output,
                    |row| {
                        qualify(
                            row,
                            &join.condition,
                            params,
                            eval,
                            reader,
                            control,
                            memory,
                            tests,
                        )
                    },
                    max,
                )
            }
            (
                Self::Join(child, state),
                N::Join {
                    outer,
                    condition,
                    inner: crate::plan::Inner::Table(table),
                    method,
                },
            ) => {
                use crate::plan::JoinMethod;
                let (probe, slots) = match method {
                    JoinMethod::NestedLoop { probe } => (*probe, &[][..]),
                    JoinMethod::Hash { outer, .. } => (None, outer.as_slice()),
                    _ => return Err(R::invalid_row()),
                };
                if state.inner.is_none() {
                    use inner::{Prepared, Suspended};
                    state.inner = Some(
                        if matches!(method, JoinMethod::NestedLoop { .. })
                            && condition.reuse == crate::plan::InnerReuse::Scan
                        {
                            Suspended::Rescan
                        } else {
                            let base = Prepared::Table(reader.prepare(table)?, None);
                            let storage =
                                base.reuse(reader, condition.reuse, control, memory, |_| Ok(true))?;
                            let storage = match method {
                                JoinMethod::Hash { outer, inner } => storage
                                    .with_lookup(reader, outer, *inner, control, memory, node)?,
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
                }
                let inner = state.inner.as_ref().ok_or_else(R::invalid_row)?;
                let tests = state
                    .tests
                    .get_or_insert_with(|| JoinState::new(condition, control));
                state.active.pull(
                    pull!(child, outer),
                    probe,
                    None,
                    |left, key| {
                        check()?;
                        let bounds = match key {
                            None => ScanBounds::Full,
                            Some(value) => ScanBounds::PrimaryKey(
                                value.as_i64().ok().flatten().ok_or_else(R::invalid_row)?,
                            ),
                        };
                        inner.probe(reader, table, bounds, memory, left, slots)
                    },
                    condition.output,
                    |row| qualify(row, condition, params, eval, reader, control, memory, tests),
                    max,
                )
            }
            (
                Self::Exists(child, storage, decision),
                N::SubqueryFilter {
                    outer,
                    inner: crate::plan::Inner::Table(table),
                    predicates,
                    test: test @ crate::plan::SubqueryTest::Exists { negated, .. },
                },
            ) => {
                use inner::{Prepared, Suspended};
                if storage.is_none() {
                    let mut base = Prepared::Table(reader.prepare(table)?, None);
                    if test.materializes(predicates.len()) {
                        base = base.reuse(
                            reader,
                            crate::plan::InnerReuse::Materialize,
                            control,
                            memory,
                            |_| Ok(true),
                        )?;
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
                collect_rows(max, |request| {
                    let Some(batch) = child.next(outer, ctx, stream, request)? else {
                        return Ok(None);
                    };
                    let mut selected = Vec::new();
                    for left in batch {
                        let accept = if let Some(accept) = *decision {
                            accept
                        } else {
                            let mut rows =
                                input.probe(reader, table, ScanBounds::Full, memory, &left, &[])?;
                            let pass = 'probe: loop {
                                check()?;
                                let Some(right) = rows.next().transpose()? else {
                                    break *negated;
                                };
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
                                    if value.truth().map_err(Error::from)? != scalar::Truth::True {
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
                        }
                    }
                    Ok(Some(selected))
                })
            }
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
            (
                Self::Function(source),
                N::FunctionScan {
                    function,
                    ordinality,
                    ..
                },
            ) => {
                if source.is_none() {
                    let mut charge = memory.reserve();
                    let rows = function_rows(function, *ordinality, params, eval, &mut charge)?;
                    *source = Some((rows, charge));
                }
                let (rows, _) = source.as_mut().unwrap();
                Scan(|| {
                    check()?;
                    Ok(rows.next().transpose()?)
                })
                .next_batch(max)
            }
            (Self::Scan(source), N::Scan { table, access }) => match stream {
                Some(pull) => pull(max),
                None => source.read(table, access, ctx, max),
            },
            (
                Self::Append { branches, current },
                N::Append { children } | N::ValueRows { children },
            ) => collect_rows(max, |request| loop {
                let Some(branch) = branches.get_mut(*current) else {
                    return Ok(None);
                };
                check()?;
                if let Some(batch) = branch.next(&children[*current], ctx, &mut None, request)? {
                    return Ok(Some(batch));
                }
                **branch = Self::Empty;
                *current += 1;
            }),
            (Self::Apply(child, cache), _) => {
                let application = node.scalar_application().ok_or_else(R::invalid_row)?;
                if cache.is_none() {
                    let state = apply::Cache::new(application.probes, memory);
                    if !state.startup(application.probes, ctx)? {
                        return Ok(None);
                    }
                    *cache = Some(Box::new(state));
                }
                let filters = scalar::bind_filter_constants(application.filters, params, eval)?;
                cache.as_mut().unwrap().pull(
                    node,
                    &application,
                    ctx,
                    &filters,
                    pull!(child, application.outer),
                    max,
                    &mut None,
                )
            }
            (Self::Bind(child), N::BindOuter { input }) => {
                let outer = eval.outer.ok_or(Error::MissingInput)?;
                Ok(child
                    .next(input, ctx, stream, max)?
                    .map(|rows| rows.into_iter().map(|r| [outer, &r].concat()).collect()))
            }
            (Self::Filter(child), N::Filter { input, predicates }) => {
                collect_rows(max, |request| {
                    check()?;
                    child
                        .next(input, ctx, stream, request)?
                        .map(|b| filter(b, predicates, params, eval, |_| {}))
                        .transpose()
                        .map_err(E::from)
                })
            }
            (Self::Project(child), N::Projection { input, expressions }) => child
                .next(input, ctx, stream, max)?
                .map(|rows| expressions.apply(rows, params, eval))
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
                let Some(result) = child.next(input, ctx, stream, NonZeroUsize::MIN)? else {
                    return Ok(Some(vec![vec![ScalarValue::NULL]]));
                };
                if result.first().is_none_or(|row| row.len() != 1) {
                    return Err(Error::InvalidRow.into());
                }
                if result.len() != 1 || child.next(input, ctx, stream, NonZeroUsize::MIN)?.is_some()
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
            (
                Self::Limit {
                    child,
                    skip,
                    remaining,
                },
                N::Limit { input, .. },
            ) => page(pull!(child, input), skip, remaining, max),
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
                let layout = crate::groups::comparison_layout(input_layout, partition, eval)?;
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
