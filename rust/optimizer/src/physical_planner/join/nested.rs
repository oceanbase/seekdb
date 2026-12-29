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

//! Estimate each prefix once, carrying the unfiltered distinct counts and
//! the changing cardinality separately. The chosen loop owns the rescan mode.
use super::{JoinStrategy, Rescan, Side, placement::JoinPrefix};
use crate::physical_planner::{cost, scan::choose::Demand};
use crate::{LogicalOperator, Statistics, access};
use query::{Expr, JoinKind, Predicate};

#[derive(Clone, Copy, Default)]
pub struct Probe {
    pub sample_cache: bool,
    pub endpoint:Option<[super::sequence::bitmap::Range;2]>,
    pub coalesced: Option<sql_types::Oid>,
    pub retained: Option<super::extension::Retained>,
    pub single_group_driver: bool,
    pub split: Option<super::super::subquery::semi::Split>,
    pub unmatched: Option<super::preserve::Unmatched>,
    pub(crate) repeated: bool,
    pub product:Option<super::inputs::Product>,
    pub edge:super::inputs::Edge,
    pub push_right: bool,
    pub restricted_driver: bool,
    pub right_rows: Option<f32>,
    pub(crate) small: bool,
    pub prefer_merge: bool,
    pub ordered_extension: bool,
    pub ordered_scan:Option<(usize,sql_types::Oid)>,
}

pub struct JoinPlan {
    pub lookups:Option<Box<super::point::lookup::Lookups>>,
    pub sequence:Option<Box<super::sequence::Sequence>>,
    pub projected:Option<Box<super::projection::Projected>>,
    pub method: JoinStrategy,
    pub probe: Probe,
}

impl JoinPlan {
    /// Reversing a loop changes where each range is read. A lookup,
    /// prefix restriction or preserved row already fixes that layout.
    pub(crate) fn can_drive_right(&self, node: &LogicalOperator<'_>, demand: Demand<'_>) -> bool {
        use LogicalOperator::*;
        fn local(expr: &Expr) -> bool {
            match expr {
                Expr::Column(query::ColumnRef::Column(var)) => var.relation.0 < 2,
                Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Subquery { .. }
                | Expr::OuterOutput { .. } | Expr::OutputRef { .. } => false,
                _ => !expr.any_child(|child| !local(child)),
            }
        }
        let Join { left, right, kind: JoinKind::Inner, conditions, on_probes, lock: None, .. } = node else {
            return false;
        };
        matches!(&**left, Scan { lock: None, relation: query::RelationIndex(0), .. })
            && matches!(&**right, Scan { lock: None, relation: query::RelationIndex(1), .. }
                | Inline { lateral: false, .. })
            && !demand.correlated && demand.filters.is_empty() && on_probes.is_empty()
            && self.lookups.is_none() && self.sequence.is_none()
            && self.probe.coalesced.is_none()
            // An OR request without an actual lookup leaves both scans free.
            && !self.projected.as_ref().is_some_and(|plan| plan.prefix.is_some()
                || !matches!(plan.point, None | Some(super::point::Access::KeyAlternatives)))
            && conditions.iter().all(|test| test.is_immutable() && !test.any_child(|expr| !local(expr)))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Candidate {
    pub first_rows:Option<f32>,
    pub driver_floor:Option<f32>,
    /// Buffer the small scan only if an index join drives this product.
    pub buffer_after_lookup: bool,
    pub buffer_product: bool,
    /// The chain's access path binds a fresh key or produces a single driver row.
    pub reopen: bool,
    pub base: usize,
    pub split: usize,
    pub probe: Probe,
    pub driver: Side,
    pub inner: Rescan,
}

// Access paths for the whole chain can bind a different parameter on
// each invocation of a prefix. Resolve those requests before enumerating
// the children, while the candidate for each edge is still available.
pub(crate) fn apply_lookups(
    chain: &mut [Candidate],
    lookups: Option<&super::point::lookup::Lookups>,
    sequence: Option<&super::sequence::Sequence>,
) {
    use super::point::lookup::Inner;
    let member = matches!(sequence, Some(super::sequence::Sequence::Inherited(path))
        if path.member.is_some());
    for edge in chain {
        let indexed = match lookups.and_then(|plan| plan.inner.as_ref()) {
            Some(Inner::Tuples(keys)) => keys.get(edge.split - 1).is_some_and(Option::is_some),
            Some(Inner::Any(..)) => true,
            _ => false,
        };
        let single = edge.split == 1 && lookups.is_some_and(|plan| plan.unique_driver);
        edge.reopen = indexed || member && edge.split == 1 || single;
    }
}

// At most one row per invocation suffices to rule out repeated scans.
// This is independent of correlation and does not allow skipping evaluation.
fn at_most_one(mut node: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    loop {
        node = match node {
            OneRow => return true,
            Inline { input, .. } | Limit { input, .. } | Filter { input, .. } => input,
            Project { input, columns, .. }
                if columns.iter().all(|item| !item.expression.contains_set_returning_call()) => input,
            Join { left, right, kind: JoinKind::Inner | JoinKind::Left, .. }
                if at_most_one(left) => right,
            _ => return false,
        };
    }
}

// OFFSET 0 can keep a derived table intact without changing row counts.
fn projected_input<'a, 'sql>(node: &'a LogicalOperator<'sql>) -> Option<&'a LogicalOperator<'sql>> {
    use LogicalOperator::*;
    let Inline { input, lateral: false, .. } = node else { return None };
    let project = match input.as_ref() {
        Limit { input, limit } if limit.offset == 0 && limit.count.is_none() => input.as_ref(),
        input => input,
    };
    let Project { input, columns, .. } = project else { return None };
    columns.iter().all(|item| !item.expression.contains_set_returning_call()).then_some(input)
}

fn scalar_projection(node: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    let Inline { input, lateral: false, .. } = node else { return false };
    let Project { input, columns, .. } = input.as_ref() else { return false };
    let ScalarApply { outer, probes, .. } = input.as_ref() else { return false };
    matches!(outer.as_ref(), Scan { lock: None, .. })
        && matches!(probes.as_slice(), [(id, crate::ScalarProbe::Rows(row))]
            if matches!(columns.as_slice(), [item]
                if matches!(&item.expression, Expr::Subquery { index, .. } if index == id))
                && row.kind == query::SubqueryKind::Scalar && matches!(row.input, OneRow)
                && row.predicates.is_empty() && row.children.is_empty()
                && matches!(row.target.expression, Expr::OuterColumn { levels: 1, .. }))
}

fn rejects_all(predicates: &[Predicate]) -> bool {
    matches!(predicates, [Predicate::Truth(e)] if e.is_null_literal()
        || matches!(e, Expr::Boolean(false))
        || matches!(e, Expr::Call {function: query::Function::Cast, operands, ..}
            if matches!(operands.as_ref(), [Expr::Null])))
}

// Follow row-preserving projections through a derived table. A false
// match on an outer join never eliminates its preserved input.
fn empty_projection(node: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    match node {
        Filter { input, predicates } => matches!(**input, OneRow) && rejects_all(predicates),
        Inline { .. } => projected_input(node).is_some_and(empty_projection),
        Join { left, right, kind, conditions, on_probes, lock: None, .. }
            if on_probes.is_empty() => match kind {
                JoinKind::Inner => rejects_all(conditions)
                    && matches!(left.as_ref(), Scan { lock: None, .. })
                    && matches!(right.as_ref(), Scan { lock: None, .. }),
                // Even an empty preserved side can open the inner plan.
                // Only literal rows can be discarded without evaluating it.
                JoinKind::Left => matches!(conditions.as_slice(), [Predicate::Truth(Expr::Boolean(true))])
                    && matches!(right.as_ref(), Inline { lateral: false, input, .. }
                        if matches!(input.as_ref(), Project { input, columns, .. }
                            if matches!(input.as_ref(), OneRow)
                                && columns.iter().all(|item| super::memoize::literal(&item.expression))))
                    && empty_projection(left),
                _ => false,
            },
        _ => false,
    }
}

fn independent_join(mut node: &LogicalOperator<'_>, width: usize) -> bool {
    use LogicalOperator::*;
    if !matches!(node, Join { .. }) || super::reads_prefix(node, width) {
        return false;
    }
    while let Join { left, .. } = node {
        node = left;
    }
    !matches!(node, Inline { lateral: true, .. })
}

pub(crate) fn chain<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    base: usize,
) -> Result<Vec<Candidate>, C::Error> {
    use LogicalOperator::*;
    // Row marks address inputs by their position on the whole left spine.
    // A prefix has no lock of its own, but reversing it changes that mapping.
    let marks = match node {
        Join { lock: Some((targets, _)), .. } => targets.as_slice(),
        _ => &[],
    };
    let mut first = node;
    let mut operands = Vec::new();
    while let Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        ..
    } = first
    {
        operands.push((
            right.as_ref(),
            *kind,
            conditions.as_slice(),
            on_probes.is_empty(),
        ));
        first = left;
    }
    let mut filters = demand.filters.to_vec();
    let mut driver_filters = if let Filter { input, predicates } = first {
        first = input;
        super::placement::driver_filters(&mut filters, predicates.to_vec())
    } else {
        Vec::new()
    };
    // A derived or zero-column first input has no scan index from which
    // to infer its position. The enclosing join supplies the actual prefix.
    let binary = base == 0 && operands.len() == 1;
    let first_row = demand.startup;
    let methods = catalog.join_methods();
    let independent = !demand.correlated;
    let split = if binary && independent && !first_row && methods.hash {
        match (first, node) {
            (Scan{table:a,lock:None,..}, Join{right,kind:JoinKind::Inner,conditions,on_probes,..}) => {
                if let Scan{table:b,lock:None,..}=right.as_ref(){
                    super::super::subquery::semi::split(a,b,conditions,on_probes,&filters,catalog)?
                }else{None}
            }
            _=>None
        }
    }else{None};
    let cache = if independent && operands.len()==1 {
        super::memoize::select(catalog,node,first,base,&filters,first_row)?
    } else {None};
    let mut previous_append = false;
    let single_group_driver = if binary && independent && demand.grouped {
        match first {
            Scan {table,..} => catalog.estimated_rows(table)?.is_some_and(|n| n<=1.),
            _=>false,
        }
    }else{false};
    let repeated = !first_row && independent && !binary;
    let restricted_driver=base==0 && independent && !demand.grouped && !filters.is_empty()
        && filters.iter().all(|p|matches!(p,Predicate::NullTest{row_width:None,negated:true,operand:Expr::Column(query::ColumnRef::Column(v))}
            if v.relation.0==0))
        && operands.iter().all(|(input,kind,_,simple)|*kind==JoinKind::Inner && *simple && matches!(input,Scan{lock:None,..}));
    let first_rows = match first {
        Scan { table, .. }
            if (repeated || restricted_driver) && (base == 0 || !filters.is_empty()) =>
        {
            catalog.estimated_rows(table)?
        }
        Inline { .. } if repeated => super::hash::filtered_fanout(catalog, first)?,
        _ => None,
    };
    let driver_floor = match first {
        Scan { table, .. }
            if repeated
                && !demand.grouped
                && filters.is_empty()
                && methods.hash
                && catalog.seqscan_enabled()
                && operands
                    .iter()
                    .all(|(_, kind, _, simple)| *kind == JoinKind::Left && *simple) =>
        {
            if base == 0 {
                first_rows
            } else {
                catalog.estimated_rows(table)?
            }
        }
        _ => None,
    };
    let ordered_extension = base == 0
        && independent
        && !first_row
        && catalog.sort_enabled()
        && methods.merge
        && matches!(operands.first(),Some((right,JoinKind::Left,..)) if super::equality::forwards_join_key(right));
    let prefer_merge = independent
        && (base == 0 || filters.is_empty())
        && (super::equality::outer_merge(node, &filters, catalog, first_row)?
            || super::equality::prefix_merge(catalog, node, demand)?);
    let nullable = operands
        .iter()
        .any(|(_, kind, ..)| matches!(kind, JoinKind::Full | JoinKind::Right));
    let mut estimates = ProbeEstimate::new(first_rows, base);
    if let (true, Scan { table, .. }) = (restricted_driver, first) {
        estimates.driver_statistics(catalog, table, &filters)?;
    }
    let product=if base==0{super::inputs::product(catalog,first,&operands,&filters,demand)}else{None};
    let mut width = base + 1;
    let mut result = Vec::with_capacity(operands.len());
    let mut single_prefix = at_most_one(first);
    let edges = operands.len();
    for (index, (right, kind, conditions, simple)) in operands.into_iter().rev().enumerate() {
        let trailing = kind == JoinKind::Inner
            && width > 1
            && conditions.is_empty()
            && simple
            && matches!(right, Scan { .. });
        let prefix = JoinPrefix {
            width,
            kind,
            nullable,
        };
        let mut early = prefix.take_filters(&mut filters, trailing, restricted_driver);
        early.append(&mut driver_filters);
        estimates.filter(&early);
        let right_rows = match right {
            Scan { table, .. } if kind == JoinKind::Left => catalog.estimated_rows(table)?,
            _ => None,
        };
        let rows = match right {
            Scan { table, .. } if restricted_driver && repeated => catalog.estimated_rows(table)?,
            _ => right_rows,
        };
        let singleton = single_prefix && early.is_empty();
        // Independent joined inputs are drained into rows even for a
        // single probe. Only a direct scan can benefit from streaming.
        let scan_once = singleton && !matches!(right, Join { .. });
        let rescan = estimates.extend(rows, conditions) && !scan_once;
        let buffer_after_lookup = binary && !first_row && independent
            && kind == JoinKind::Inner && simple && !singleton
            && matches!(right, Scan { table, lock: None, .. } if table.sampling.is_none()
                && catalog.estimated_rows(table)?.is_some_and(cost::cheap_rescan));
        let small_self = match (first, right) {
            (
                Scan {
                    table: a,
                    lock: None,
                    ..
                },
                Scan {
                    table: b,
                    lock: None,
                    ..
                },
            ) if binary
                && independent
                && !first_row
                && kind == JoinKind::Inner
                && a.id == b.id
                && a.sampling.is_none()
                && b.sampling.is_none()
                && b.index_hints.is_none()
                && !methods.merge
                && !methods.hash
                && methods.nested_loop
                && catalog.seqscan_enabled() =>
            {
                catalog.estimated_rows(b)?.is_some_and(cost::cheap_rescan)
            }
            _ => false,
        };
        let small = small_self || right_rows.is_some_and(cost::cheap_rescan);
        let range = match (right, right_rows, conditions) {
            (
                Scan { table, .. },
                Some(rows),
                [
                    test @ Predicate::Compare {
                        operator,
                        left,
                        right,
                        ..
                    },
                ],
            ) if repeated
                && rescan
                && simple
                && test.is_immutable()
                && left.sql_type().is_some_and(|t| t.is_signed_integer())
                && right.sql_type().is_some_and(|t| t.is_signed_integer())
                && matches!(
                    access::key_comparison(*operator),
                    Some(
                        query::Comparison::Lt
                            | query::Comparison::Gt
                            | query::Comparison::Le
                            | query::Comparison::Ge
                    )
                ) =>
            {
                let payload = catalog.estimated_payload(table)?;
                let slots = catalog.scan_metadata(table)?.columns.len();
                Some(catalog.work_mem_bytes().is_some_and(|limit| {
                    cost::fits_buffer(rows, payload, slots, limit, catalog.join_buffer_bytes())
                }))
            }
            _ => None,
        };
        let cache_small = small && range.unwrap_or(true);
        let unconditional = kind == JoinKind::Left && simple
            && matches!(conditions, [Predicate::Truth(Expr::Boolean(true))]);
        let projected = projected_input(right);
        single_prefix = singleton && index + 1 < edges
            && matches!(kind, JoinKind::Inner | JoinKind::Left) && at_most_one(right);
        let empty = kind == JoinKind::Left && simple && rejects_all(conditions)
            || unconditional && projected.is_some_and(empty_projection);
        let local = rescan
            && repeated
            && cache_small
            && simple
            && matches!(right, Scan { .. })
            && !conditions.is_empty()
            && conditions
                .iter()
                .all(|p| super::hash::local_filter(p) == Some(width));
        let compound = binary
            && kind == JoinKind::Left
            && early.is_empty()
            && !methods.hash
            && !methods.merge
            && methods.nested_loop
            && simple
            && conditions.len() > 1
            && right_rows.is_some_and(|n| n > 1.);
        let constant =
            conditions.is_empty() || matches!(conditions, [Predicate::Truth(Expr::Boolean(true))]);
        let filtered = binary
            && kind == JoinKind::Left
            && !early.is_empty()
            && !first_row
            && independent
            && simple
            && cache_small;
        let buffer_pair = matches!((first, right),
            (
                Scan {
                    table: left,
                    lock: None,
                    ..
                },
                Scan {
                    table: right,
                    lock: None,
                    ..
                },
            ) if width == 1
                && !marks.iter().any(|target| target.0 < 2)
                && !first_row
                && independent
                && simple
                && kind == JoinKind::Inner
                && demand.filters.is_empty()
                && early.is_empty()
                && conditions.iter().all(|p| {
                    p.is_immutable() && access::join_keys(p, query::RelationIndex(1)).is_none()
                })
                && smaller_left(left, right, catalog)?
        );
        let driver = if buffer_pair && !demand.fixed_driver {
            Side::Right
        } else {
            Side::Left
        };
        let append = kind == JoinKind::Left && !first_row && independent && rescan
            && super::memoize::constant_append(right);
        let memoize = cache.or_else(|| {
            if width < 2 || !independent || !catalog.memoize_enabled()
                || !matches!(kind, JoinKind::Left | JoinKind::Inner)
                || simple && conditions.is_empty() && filters.iter().any(|p| prefix.lateral_filter(p, width)) {
                return None;
            }
            super::memoize::projection(right, base, width, previous_append && early.is_empty(), rescan)
        });
        previous_append = append;
        let sample_cache = match (first, right) {
            (Scan { table, .. }, Inline { input, lateral: true, .. })
                if binary && independent && !first_row && kind == JoinKind::Inner && catalog.memoize_enabled() =>
                super::memoize::sample_repeats(input, table, conditions, catalog)?,
            _ => false,
        };
        let push_right = kind == JoinKind::Left
            && independent
            && simple
            && !matches!(demand.projected.and_then(|plan|plan.point.as_ref()),Some(super::point::Access::NestedKey{..}))
            && super::restriction::push_filters(right, conditions, width, methods.hash);
        let edge = super::inputs::Inputs{right,kind,conditions,width,base,binary,small,simple,pushed:push_right}.select(catalog,demand);
        let reusable = rescan && independent && !first_row
            && !matches!(kind, JoinKind::Right | JoinKind::Full | JoinKind::Anti)
            && (independent_join(right, width)
                || kind == JoinKind::Left && constant && matches!(projected, Some(Join { .. }))
                || unconditional && (edge.projected_scan || scalar_projection(right)));
        let product_scan = demand.buffer_product && index + 1 == edges && !singleton
            && kind == JoinKind::Inner && simple && conditions.is_empty()
            && matches!(right, Scan { lock: None, .. })
            && !matches!(first, Scan { table, .. }
                if index == 0 && catalog.estimated_rows(table)?.is_some_and(|n| n <= 1.));
        let inner = if empty {
            Rescan::Empty
        } else if let Some(key) = memoize {
            Rescan::Memoize(key)
        } else if local {
            Rescan::Filtered
        } else if scan_once || trailing
            && matches!(early.as_slice(), [Predicate::NullTest { negated: false, .. }])
        {
            Rescan::Scan
        } else if buffer_pair || append || reusable || product_scan
            || matches!(right, Scan { .. })
                && (filtered
                    || cache_small && rescan
                    || !simple && !matches!(kind, JoinKind::Full | JoinKind::Right)
                    || demand.grouped && constant && kind != JoinKind::Anti && !nullable
                    || rescan
                        && independent
                        && !first_row
                        && !matches!(kind, JoinKind::Right | JoinKind::Full | JoinKind::Anti)
                        && (compound
                            || range == Some(true)
                            || constant && (repeated || kind == JoinKind::Left)))
        {
            Rescan::Materialize
        } else {
            Rescan::Scan
        };
        result.push(Candidate {
            first_rows,
            driver_floor,
            buffer_after_lookup,
            reopen: false,
            // The product's inner scan repeats even when the parent joins
            // on a nonconstant condition or picks a hash join.
            buffer_product: kind == JoinKind::Left && independent && !first_row
                && matches!(projected, Some(Join { .. })),
            base,
            split: width,
            probe: Probe {
                sample_cache,
                endpoint:if binary&&independent&&kind==JoinKind::Inner&&methods.hash&&!first_row&&!simple
                    && !demand.grouped&&catalog.index_scans_enabled(){
                    super::sequence::bitmap::endpoint(catalog,first,right,&early,&filters)?
                }else{None},
                // A coalesced index scan becomes a subquery, which cannot
                // supply a direct table handle for an inner row mark.
                coalesced:if independent && simple && kind==JoinKind::Inner && methods.nested_loop
                    && !marks.contains(&query::RelationIndex(width)) && catalog.index_scans_enabled(){
                    super::extension::coalesced(catalog,right,conditions,width)?
                }else{None},
                retained:if independent&&simple&&kind==JoinKind::Left&&width==1&&!first_row&&!demand.grouped{
                    super::extension::retained(catalog,right,conditions)?
                }else{None},
                single_group_driver,
                split,
                unmatched: None,
                push_right,
                repeated,
                product,
                edge,
                restricted_driver,
                right_rows,
                small,
                prefer_merge,
                ordered_extension,
                ordered_scan:if simple&&independent&&!first_row&&methods.merge&&catalog.index_scans_enabled(){
                    super::super::order::inner(catalog,right)?
                }else{None},
            },
            driver,
            inner,
        });
        fn ranges(input: &LogicalOperator<'_>) -> usize {
            match input {
                LogicalOperator::Join {
                    left,
                    kind: JoinKind::Anti,
                    ..
                } => ranges(left),
                LogicalOperator::Join { left, right, .. } => ranges(left) + ranges(right),
                LogicalOperator::Filter { input, .. } => ranges(input),
                _ => 1,
            }
        }
        if kind != JoinKind::Anti {
            width += ranges(right);
        }
    }
    Ok(result)
}

/// Estimate repeat scans for small left-join inputs. A single expected
/// probe costs less than buffering the inner scan. Keep unknown cardinality
/// distinct from a singleton; it can still justify materialization.
struct ProbeEstimate {
    rows: Option<f32>,
    distinct: Vec<Option<f32>>,
    nonnull: Vec<(u64, f32)>,
}

impl ProbeEstimate {
    fn new(rows: Option<f32>, base: usize) -> Self {
        // Predicates retain absolute range indexes in nested join trees.
        let mut distinct = vec![None; base];
        distinct.push(rows);
        Self {
            rows,
            distinct,
            nonnull: Vec::new(),
        }
    }

    // Keep the unfiltered distinct counts for join selectivity. A
    // restricted driver may only produce one row, so its inner scan
    // doesn't necessarily benefit from a reusable buffer.
    fn driver_statistics<C: Statistics>(
        &mut self,
        catalog: &C,
        table: &query::RelationRef<'_>,
        filters: &[Predicate],
    ) -> Result<(), C::Error> {
        for p in filters {
            let Predicate::NullTest {
                row_width: None,
                operand: Expr::Column(query::ColumnRef::Column(v)),
                negated: true,
            } = p
            else {
                continue;
            };
            if let Some(id) = v.catalog_id() {
                if let Some(fraction) = catalog.nonnull_fraction(table, id.0)? {
                    self.nonnull.push((id.0, fraction));
                }
            }
        }
        Ok(())
    }

    fn selectivity(&self, p: &Predicate) -> Option<f32> {
        use query::Comparison;
        if let Predicate::NullTest {
            row_width: None,
            operand: Expr::Column(query::ColumnRef::Column(v)),
            negated: true,
        } = p
        {
            let id = v.catalog_id()?.0;
            return self
                .nonnull
                .iter()
                .find(|(key, _)| *key == id && v.relation.0 == 0)
                .map(|(_, s)| *s);
        }
        let Predicate::Compare {
            left,
            operator,
            right,
            ..
        } = p
        else {
            return matches!(p, Predicate::Truth(Expr::Boolean(true))).then_some(1.);
        };
        let distinct = |e: &Expr| match e {
            Expr::Column(query::ColumnRef::Column(v)) => self
                .distinct
                .get(v.relation.0)
                .copied()
                .flatten()
                .map(|n| n.clamp(1., 200.)),
            _ => None,
        };
        let op = access::key_comparison(*operator)?;
        match op {
            Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge => Some(1. / 3.),
            Comparison::Eq | Comparison::Ne => {
                let n = distinct(left)
                    .into_iter()
                    .chain(distinct(right))
                    .reduce(f32::max)?;
                Some(if op == Comparison::Eq {
                    1. / n
                } else {
                    1. - 1. / n
                })
            }
            _ => None,
        }
    }

    fn filter(&mut self, filters: &[Predicate]) {
        let Some(rows) = self.rows else { return };
        if filters.is_empty() {
            return;
        }
        self.rows = filters
            .iter()
            .try_fold(rows, |n, p| Some(n * self.selectivity(p)?))
            .filter(|n| n.is_finite())
            .map(|n| n.round_ties_even().max(1.));
    }

    fn extend(&mut self, inner: Option<f32>, conditions: &[Predicate]) -> bool {
        let repeats = self.rows.is_none_or(|n| n > 1.);
        self.distinct.push(inner);
        let outer = self.rows;
        self.rows = outer.zip(inner).map(|(a, b)| a * b);
        self.filter(conditions);
        self.rows = self.rows.zip(outer).map(|(n, a)| n.max(a));
        repeats
    }
}

fn smaller_left<C: Statistics>(
    left: &query::RelationRef<'_>,
    right: &query::RelationRef<'_>,
    catalog: &C,
) -> Result<bool, C::Error> {
    if left.only != right.only
        || [left, right].iter().any(|t| {
            t.sampling.is_some()
                || t.snapshot.is_some()
                || t.partitions.is_some()
                || t.index_hints.is_some()
        })
    {
        return Ok(false);
    }
    // A singleton driver opens its partner once, so reversing the
    // product would pay for buffering without eliminating any rescans.
    Ok(
        matches!((catalog.product_rows(left)?, catalog.product_rows(right)?),
        (Some(a),Some(b)) if a > 1.0 && a < b),
    )
}
