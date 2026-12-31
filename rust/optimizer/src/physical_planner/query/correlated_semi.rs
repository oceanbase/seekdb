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

//! Positive IN used as a filter only needs TRUE matches. Grouping the
//! correlation columns with the selected key removes multiplicity before
//! joining, without changing NULL semantics of projected or negated IN.
use physical_plan::OperatorKind;
use super::{access, outer_node, Input, InputSlot, PlanCatalog, Unsupported};
use physical_plan::{
    AggregateExpr, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, SortKey,
};
use crate::{LogicalPlan, ScalarProbe, SubqueryTest};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};
use physical_expr::{PhysicalExpr, PhysicalExprKind};
use sql_types::{postgres::builtins::procedure, Oid, RowLayout};
use std::collections::BTreeMap;

pub(super) struct Keys(Vec<(u64, u64)>);

fn key(var: &Var, relation: RelationIndex) -> Option<u64> {
    if var.relation != relation || var.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some(var.catalog_id()?.0)
}

impl Keys {
    fn new(
        subject: &Expr,
        target: &Expr,
        filters: &[Predicate],
        relation: RelationIndex,
        tested: RelationIndex,
    ) -> Option<Self> {
        if filters.is_empty() {
            return None;
        }
        let mut pairs = Vec::new();
        for filter in filters {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = filter
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(Comparison::Eq) {
                return None;
            }
            let (outer, inner) = match (left, right) {
                (
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(a),
                    },
                    Expr::Column(ColumnRef::Column(b)),
                )
                | (
                    Expr::Column(ColumnRef::Column(b)),
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(a),
                    },
                ) => (a, b),
                _ => return None,
            };
            pairs.push((key(outer, relation)?, key(inner, RelationIndex(0))?));
        }
        let (Expr::Column(ColumnRef::Column(a)), Expr::Column(ColumnRef::Column(b))) =
            (subject, target)
        else {
            return None;
        };
        pairs.push((key(a, tested)?, key(b, RelationIndex(0))?));
        Some(Self(pairs))
    }

    /// In a positive WHERE test, (x,y) IN (SELECT k,k ...) implies
    /// x = y. Filter those rows first and group the build key only once.
    pub(super) fn repeated(
        test: &SubqueryTest,
        slots: &[u64],
    ) -> Option<(Self, std::sync::Arc<PhysicalExpr>)> {
        let SubqueryTest::Quantified {
            left: Expr::Row(lhs),
            right: Expr::Row(rhs),
            operator,
            any: true,
        } = test
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let columns = |fields: &[Expr]| {
            let [Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))] = fields
            else {
                return None;
            };
            Some((key(x, RelationIndex(0))?, key(y, RelationIndex(0))?))
        };
        let (a, b) = columns(rhs)?;
        let (x, y) = columns(lhs)?;
        if a != b || x == y {
            return None;
        }
        let input = |id| {
            Some(PhysicalExpr::input(
                slot(slots, id).ok()?,
                Oid::INT4.sql_type(),
            ))
        };
        let restriction = PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(Comparison::Eq, None, input(x)?, input(y)?),
            Oid::BOOL.sql_type(),
        )
        .ok()?;
        Some((Self(vec![(x, a)]), restriction))
    }

    pub(super) fn filter(test: &SubqueryTest, filters: &[Predicate]) -> Option<Self> {
        let SubqueryTest::Quantified {
            left,
            right,
            operator,
            any: true,
        } = test
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        Self::new(left, right, filters, RelationIndex(0), RelationIndex(0))
    }

    pub(super) fn join<T, I>(
        self,
        outer: Node<T, I>,
        slots: &[u64],
        inner: Input<T, I>,
    ) -> Result<Node<T, I>, Unsupported> {
        let inner = grouped(inner, self.0.iter().map(|k| k.1), None)?;
        self.join_unique(outer, slots, inner)
    }

    fn join_unique<T, I>(
        self,
        outer: Node<T, I>,
        slots: &[u64],
        inner: Inner<T, I>,
    ) -> Result<Node<T, I>, Unsupported> {
        let keys = self
            .0
            .iter()
            .enumerate()
            .map(|(i, (a, _))| Ok((slot(slots, *a)?, InputSlot(i))))
            .collect::<Result<Vec<_>, Unsupported>>()?;
        let join = hash(
            outer,
            inner,
            keys,
            (slots.len(), self.0.len()),
            HashJoin::Inner { build_left: false },
        )?;
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::Prefix(slots.len()),
        }))
    }
}

fn slot(slots: &[u64], id: u64) -> Result<InputSlot, Unsupported> {
    Ok(InputSlot(
        slots.iter().position(|s| *s == id).ok_or(Unsupported)?,
    ))
}

struct Extremum {
    column: u64,
    procedure: Oid,
    observe: Option<crate::physical_planner::TargetObserver>,
}

// The MIN index orders the value, not the correlation column. A missing
// group exhausts the index. Prefer a parameterized lookup only when both
// fields of the memo key estimate a single combination, so a miss is reused.
fn ordered_minimum<C: PlanCatalog>(
    catalog: &C,
    candidate: Option<&query::RelationRef<'_>>,
    source: &LogicalPlan<'_>,
    keys: &Keys,
) -> Result<Option<u64>, C::Error> {
    let (Some(candidate), LogicalPlan::Scan { table, .. }, [(group, foreign), (subject, value)]) =
        (candidate, source, keys.0.as_slice())
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled()
        || !catalog.memoize_enabled()
        || catalog.estimated_groups(candidate, *group)? != Some(1.0)
        || catalog.estimated_groups(candidate, *subject)? != Some(1.0)
    {
        return Ok(None);
    }
    let (Some(rows), Some(groups)) =
        (catalog.analyzed_rows(table)?, catalog.estimated_groups(table, *foreign)?)
    else {
        return Ok(None);
    };
    // One tree descent and, for uniformly distributed values, one index
    // entry per group on average before the first match.
    let rows = f64::from(rows).max(1.0);
    let visits = rows.log2() + f64::from(groups).max(1.0);
    Ok((visits * catalog.random_page_cost().max(1.0) < rows).then_some(*value))
}

// Keep the parameterized probe for small candidate sets. A grouped build
// cannot spill, so require a cardinality estimate for the correlation key.
fn prefer_grouped_extremum<C: PlanCatalog>(
    catalog: &C,
    candidates: Option<f32>,
    source: &LogicalPlan<'_>,
    keys: &Keys,
) -> Result<bool, C::Error> {
    let (LogicalPlan::Scan { table, .. }, [(_, group), _]) = (source, keys.0.as_slice()) else {
        return Ok(false);
    };
    if !catalog.eager_aggregate_enabled()
        || !catalog.hash_aggregation_enabled()
        || catalog.locks_rows()
        || candidates.is_none_or(super::scan_cost::cheap_rescan)
        || !catalog.can_reorder_scan(table)
        || table.snapshot.is_some()
        || table.index_hints.is_some()
        || table.partitions.is_some()
    {
        return Ok(false);
    }
    let Some(groups) = catalog.estimated_groups(table, *group)? else {
        return Ok(false);
    };
    // Include both transition states, key storage and the hash table resize.
    let state = size_of::<sql_function::AggregateState>() + 2 * size_of::<values::ScalarValue>();
    let slots = 4 * (size_of::<usize>() + 3 * size_of::<Vec<u8>>());
    let per_group = 2 * state + 2 * size_of::<values::ScalarValue>() + slots;
    let bytes = f64::from(groups) * per_group as f64 + catalog.single_key_build_bytes(groups as usize);
    Ok(bytes <= catalog.work_mem_bytes().unwrap_or_default() as f64)
}

fn grouped<T, I>(
    inner: Input<T, I>,
    ids: impl Iterator<Item = u64>,
    extremum: Option<Extremum>,
) -> Result<Inner<T, I>, Unsupported> {
    let mut layout = Vec::new();
    inner.append_columns(&mut layout)?;
    let mut output = Vec::new();
    let mut group = Vec::new();
    let mut expressions = Vec::new();
    for id in ids {
        let i = slot(&inner.slots, id)?;
        output.push(layout.get(i.0).ok_or(Unsupported)?.clone());
        group.push(SortKey {
            slot: i,
            descending: false,
            nulls_first: false,
            comparison: Default::default(),
        });
        expressions.push(AggregateExpr::GroupKey(i));
    }
    let input_layout = RowLayout::new(layout).into();
    if let Some(extremum) = extremum {
        let field = slot(&inner.slots, extremum.column)?;
        if let Some(observe) = extremum.observe {
            observe(
                &input_layout,
                InputSlot(expressions.len()),
                extremum.procedure,
                crate::physical_planner::TargetOrigin::Aggregate {
                    filter: None,
                    star: false,
                    order: Some(Vec::new()),
                },
            );
        }
        output.push(sql_types::ColumnDesc::new(Oid::INT4.sql_type(), true));
        expressions.push(AggregateExpr::Extremum {
            slot: field,
            maximum: extremum.procedure == procedure::MAX_INT4,
            phase: physical_plan::TransitionPhase::Serial,
        });
    }
    let root = Node::draft(OperatorKind::Aggregate {
        hashed: true,
        input: Box::new(outer_node(inner.source)),
        input_layout,
        keys: group,
        sets: Vec::new(),
        expressions,
    });
    Ok(Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(output),
    })))
}

#[derive(Clone, Copy)]
enum HashJoin {
    Inner { build_left: bool },
    PreserveRight,
}

fn hash<T, I>(
    outer: Node<T, I>,
    inner: Inner<T, I>,
    keys: Vec<(InputSlot, InputSlot)>,
    widths: (usize, usize),
    kind: HashJoin,
) -> Result<Node<T, I>, Unsupported> {
    // Bucket hashes can collide. Recheck every equality on the compact
    // aggregate tuple, not the original heap offsets.
    let input = |slot| PhysicalExpr::input(slot, Oid::INT4.sql_type());
    let predicates = keys
        .iter()
        .map(|&(l, r)| {
            PhysicalExpr::try_new(
                PhysicalExprKind::NativeCompare(
                    Comparison::Eq,
                    None,
                    input(l),
                    input(InputSlot(widths.0 + r.0)),
                ),
                Oid::BOOL.sql_type(),
            )
            .map_err(|_| Unsupported)
        })
        .collect::<Result<_, _>>()?;
    Ok(Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner,
        method: JoinMethod::HashPairs {
            keys,
            build_left: matches!(kind, HashJoin::Inner { build_left: true }),
            widths,
        },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: Vec::new(),
            lateral: false,
            parent_width: 0,
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
            output: JoinOutput::Matches,
            left_nulls: matches!(kind, HashJoin::PreserveRight).then_some(widths.0),
        },
    }))
}

fn on_keys(
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    relation: RelationIndex,
    tested: RelationIndex,
) -> Option<(Keys, Option<Oid>)> {
    let [Predicate::Truth(Expr::Call {
        function: query::Function::ArrayMember,
        operands,
        ..
    })] = conditions
    else {
        return None;
    };
    let [Expr::Subquery { index, .. }, subject] = operands.as_ref() else {
        return None;
    };
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return None;
    };
    if id != index
        || !probe.children.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(probe.input, LogicalPlan::Scan { lock: None, .. })
    {
        return None;
    }
    let (target, extremum) = match &probe.target.expression {
        Expr::Aggregate(agg)
            if relation == tested
                && probe.kind == query::SubqueryKind::Array
                && matches!(&probe.input, LogicalPlan::Scan { table, .. } if table.sampling.is_none())
                && matches!(agg.function?.oid, procedure::MIN_INT4 | procedure::MAX_INT4)
                && agg.ordered_alias.is_none()
                && !agg.distinct
                && agg.filter.is_none()
                && agg.order.is_empty()
                && probe.predicates.len() == 1 =>
        {
            let [e] = agg.arguments.as_slice() else {
                return None;
            };
            (e, Some(agg.function?.oid))
        }
        e => (e, None),
    };
    Some((
        Keys::new(subject, target, &probe.predicates, relation, tested)?,
        extremum,
    ))
}

/// Restrict the nullable input of a left join by a right-only EXISTS.
/// Preserve the join equality as ON, including its residual recheck.
/// A parameter gate applies before opening the membership scan and is
/// rebound for each execution of a prepared statement.
fn existence(
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    relation: RelationIndex,
) -> Option<(usize, usize)> {
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return None;
    };
    if probe.kind != query::SubqueryKind::Set
        || !probe.children.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(&probe.input,LogicalPlan::Scan {table, lock:None,..} if table.sampling.is_none())
        || !matches!(
            probe.target.expression,
            Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Boolean(_)
                | Expr::Column(_)
                | Expr::Null
        )
        || conditions.len() != 2
    {
        return None;
    }
    let index = conditions.iter().position(|p| {
        matches!(p, Predicate::Exists {query:Expr::Subquery{index,..},negated:false}
        | Predicate::Truth(Expr::Subquery{index,..}) if index==id)
    })?;
    access::hash_equality(&conditions[1 - index], relation)?;
    let mut key = None;
    for (i, p) in probe.predicates.iter().enumerate() {
        match p {
            Predicate::Compare {
                left,
                right,
                operator,
                ..
            } if access::key_comparison(*operator) == Some(Comparison::Eq) => {
                let (outer, inner) = match (left, right) {
                    (
                        Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(v),
                        },
                        Expr::Column(ColumnRef::Column(w)),
                    )
                    | (
                        Expr::Column(ColumnRef::Column(w)),
                        Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(v),
                        },
                    ) => (v, w),
                    _ => return None,
                };
                if key.is_some()
                    || outer.relation != relation
                    || inner.relation.0 != 0
                    || !outer.column_type.sql_type.is_signed_integer()
                    || !inner.column_type.sql_type.is_signed_integer()
                {
                    return None;
                }
                key = Some(i);
            }
            Predicate::Truth(Expr::Parameter(_) | Expr::Boolean(_) | Expr::Null) => (),
            _ => return None,
        }
    }
    Some((index, key?))
}

/// For LEFT JOIN, only the null-extended input may be restricted this way.
/// Keys::new checks both the tested column and every correlated reference.
pub(super) fn restrict_right<C: PlanCatalog>(
    mut input: Input<C::Table, C::Index>,
    relation: RelationIndex,
    candidates: Option<f32>,
    candidate_table: Option<&query::RelationRef<'_>>,
    conditions: &mut Vec<Predicate>,
    probes: &mut Vec<(usize, ScalarProbe<'_>)>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, sql_types::SqlType>,
) -> Result<(Input<C::Table, C::Index>, bool), C::Error> {
    if !matches!(input.source, Inner::Table(_)) {
        return Ok((input, false));
    }
    if let Some((index, key)) = existence(conditions, probes, relation) {
        let Some((_, ScalarProbe::Rows(mut probe))) = probes.pop() else {
            return Err(Unsupported.into());
        };
        let inner = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
        let mut columns = Vec::new();
        input.append_columns(&mut columns)?;
        let mut slots = vec![&[][..]; relation.0];
        slots.push(input.slots.as_slice());
        let mut bindings = super::PhysicalExprBuilder::join(slots);
        let equality = probe.predicates.remove(key);
        let mut outer = outer_node(input.source);
        if !probe.predicates.is_empty() {
            let gates = probe
                .predicates
                .iter()
                .map(|p| bindings.predicate(p))
                .collect::<Result<Vec<_>, _>>()?;
            outer = Node::draft(OperatorKind::Filter {
                input: Box::new(outer),
                predicates: physical_expr::ExpressionGroup::predicates(gates),
            });
        }
        let (predicates, test) = bindings.subquery(
            &inner.slots,
            &[equality],
            &SubqueryTest::Exists { negated: false },
        )?;
        parameters.extend(bindings.parameter_types());
        input.source = Inner::Query(Box::new(PhysicalPlan {
            root: Node::subquery_filter(Box::new(outer), inner.source, predicates, test),
            output: RowLayout::new(columns),
        }));
        conditions.remove(index);
        return Ok((input, true));
    }
    let Some((keys, extremum)) = on_keys(conditions, probes, relation, relation) else {
        return Ok((input, false));
    };
    let Some((_, ScalarProbe::Rows(probe))) = probes.pop() else {
        return Err(Unsupported.into());
    };
    let preaggregate = extremum.is_some()
        && prefer_grouped_extremum(catalog, candidates, &probe.input, &keys)?;
    // Check logical statistics before input() consumes the scan's binding.
    let ordered = if preaggregate && extremum == Some(procedure::MIN_INT4) {
        ordered_minimum(catalog, candidate_table, &probe.input, &keys)?
    } else {
        None
    };
    let inner = super::input(probe.input, &[], &[], &[], catalog, parameters)?;
    let prefer_ordered = match (&inner.source, ordered) {
        (Inner::Table(scan), Some(value)) =>
            catalog.positive_key_index(scan, slot(&inner.slots, value)?.0)?.is_some(),
        _ => false,
    };
    let mut columns = Vec::new();
    input.append_columns(&mut columns)?;
    let root = match extremum {
        Some(procedure) if preaggregate && !prefer_ordered
            && matches!(&inner.source, Inner::Table(table) if catalog.can_prefilter_scan(table)?) =>
        {
            // A positive membership test needs only TRUE. Missing groups,
            // NULL keys and all-NULL extrema cannot pass either equality.
            // One aggregate tuple per key preserves duplicate candidate rows.
            let [(_, group), (_, value)] = keys.0.as_slice() else {
                return Err(Unsupported.into());
            };
            let aggregate = Extremum {
                column: *value,
                procedure,
                observe: catalog.target_observer(),
            };
            let unique = grouped(inner, std::iter::once(*group), Some(aggregate))?;
            keys.join_unique(outer_node(input.source), &input.slots, unique)?
        }
        Some(_) => extremum_join(
            outer_node(input.source),
            &input.slots,
            inner,
            keys,
            probe.target,
            probe.predicates,
            relation,
            catalog,
        )?,
        None => keys.join(outer_node(input.source), &input.slots, inner)?,
    };
    input.source = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(columns),
    }));
    conditions.clear();
    Ok((input, true))
}

pub(super) struct Split {
    first_key: u64,
    second_key: u64,
    group: [u64; 2],
    finish: HashJoin,
}

/// An inner join may test a column of A against C correlated only to B.
/// Join A to distinct (correlation, selected) tuples first. The second
/// equality restores B; each (A,B) pair then has at most one match.
pub(super) fn split<C: PlanCatalog>(
    left: &query::RelationRef<'_>,
    right: &query::RelationRef<'_>,
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    filters: &[Predicate],
    catalog: &C,
) -> Result<Option<Split>, C::Error> {
    let Some((keys, None)) = on_keys(conditions, probes, RelationIndex(1), RelationIndex(0))
    else {
        return Ok(None);
    };
    let [(correlated, x), (subject, y)] = keys.0.as_slice() else {
        return Ok(None);
    };
    let ScalarProbe::Rows(probe) = &probes[0].1 else {
        return Ok(None);
    };
    let LogicalPlan::Scan { table, .. } = &probe.input else {
        return Ok(None);
    };
    let rows = catalog.estimated_rows(table)?.unwrap_or(1000.).max(1.);
    let estimate = |n: Option<f32>| n.unwrap_or(200.).clamp(1., rows);
    let distinct = estimate(catalog.estimated_groups(table, *y)?);
    let pairs = match catalog.estimated_groups(table, *x)? {
        Some(n) => (n * distinct).min(rows),
        None => 200f32.min(rows),
    };
    let selectivity = if filters.iter().any(|p| access::prefix_filter(p, 1)) {
        1. / 3.
    } else {
        1.
    };
    let matched = catalog.estimated_rows(left)?.unwrap_or(1000.) * selectivity * pairs / distinct;
    let build_left = matched < catalog.estimated_rows(right)?.unwrap_or(1000.);
    Ok(Some(Split {
        first_key: *subject,
        second_key: *correlated,
        group: [*x, *y],
        finish: HashJoin::Inner { build_left },
    }))
}

/// The two equalities in a positive ON test can use either side as
/// the subject. Normalize them to B = group[1], A = group[0].
/// Stream B joined to the distinct pairs into a right join preserving A.
/// Building A avoids retaining a potentially large expansion of B.
pub(super) fn split_left<C: PlanCatalog>(
    left: &query::RelationRef<'_>,
    right: &query::RelationRef<'_>,
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    catalog: &C,
) -> Result<Option<Split>, C::Error> {
    let [(_, ScalarProbe::Rows(probe))] = probes else {
        return Ok(None);
    };
    let LogicalPlan::Scan {
        table,
        relation: RelationIndex(0),
        lock: None,
    } = &probe.input
    else {
        return Ok(None);
    };
    if probe.kind != query::SubqueryKind::Array
        || probe.independent
        || !matches!(probe.predicates.as_slice(), [Predicate::Compare {
            operator, comparison_type: query::ComparisonType::Value, ..
        }] if operator.is_immutable())
        || !catalog.hash_aggregation_enabled()
        || !catalog.join_methods().materialize
        || catalog.locks_rows()
        || catalog.join_search().is_none()
        || [left, right, table].into_iter().any(|source| {
            source.returning_image
                || source.sampling.is_some()
                || source.snapshot.is_some()
                || source.index_hints.is_some()
                || source.partitions.is_some()
                || !catalog.can_reorder_scan(source)
        })
    {
        return Ok(None);
    }
    // on_keys accepts only direct int4 columns and built-in equalities.
    // An immutable cast or expression could still fail on an unmatched row.
    let keys = |outer, tested| {
        let (keys, None) = on_keys(
            conditions,
            probes,
            RelationIndex(outer),
            RelationIndex(tested),
        )?
        else {
            return None;
        };
        let [correlation, subject] = keys.0.as_slice() else {
            return None;
        };
        Some((*correlation, *subject))
    };
    let Some(((first_key, first), (second_key, second))) =
        keys(1, 0).or_else(|| keys(0, 1).map(|(a, b)| (b, a)))
    else {
        return Ok(None);
    };
    let (Some(rows), Some(candidates), Some(pairs), Some(work_mem)) = (
        catalog.analyzed_rows(left)?,
        catalog.analyzed_rows(right)?,
        catalog.analyzed_rows(table)?,
        catalog.work_mem_bytes(),
    ) else {
        return Ok(None);
    };
    const MAX_CHECK_ROWS: f32 = 16_384.0;
    let (rows, pairs) = (rows.ceil(), pairs.ceil());
    if super::scan_cost::cheap_rescan(rows * candidates)
        || rows > MAX_CHECK_ROWS
        || pairs > MAX_CHECK_ROWS
    {
        return Ok(None);
    }
    // The right join keeps all slots of A, including hidden columns.
    // An analyzed average cannot bound a variable-size value after UPDATE.
    let Some(layout) = catalog.scan_layout(left) else {
        return Ok(None);
    };
    let width = layout.len();
    let mut payload = 0;
    for column in layout {
        let bytes = match column.sql_type.builtin() {
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID | Oid::XID) => {
                i64::from(column.sql_type.oid().len_bytes())
            }
            // Charge even a non-inline name and its shared allocation header.
            Some(Oid::NAME) => i64::from(Oid::NAME.len_bytes()) + 2 * size_of::<usize>() as i64,
            _ => return Ok(None),
        };
        payload += bytes;
    }
    // Budget one distinct pair per input row, regardless of duplicates.
    if !super::scan_cost::fits_buffer(rows, payload, width, work_mem)
        || !super::scan_cost::fits_buffer(pairs, 8, 2, work_mem)
    {
        return Ok(None);
    }
    let scalar = size_of::<values::ScalarValue>();
    let state = size_of::<sql_function::AggregateState>() + 2 * scalar;
    let slots = 4 * (size_of::<usize>() + 3 * size_of::<Vec<u8>>());
    let materialized = 2 * size_of::<Vec<values::ScalarValue>>() + 2 * scalar;
    let group_bytes = slots + 2 * state + 2 * scalar + materialized;
    let grouped = f64::from(pairs) * group_bytes as f64;
    let pair_hash = catalog.single_key_build_bytes(pairs as usize)
        + f64::from(pairs) * (materialized + scalar) as f64;
    let retained = catalog.single_key_build_bytes(rows as usize)
        + f64::from(rows) * (width.saturating_sub(1) as f64 * scalar as f64 + payload as f64);
    let limit = InnerReuse::buffer_limit(sql_function::DEFAULT_MEMORY_BUDGET_BYTES) as f64;
    if grouped > limit || pair_hash + retained > limit {
        return Ok(None);
    }
    Ok(Some(Split {
        first_key,
        second_key,
        group: [second, first],
        finish: HashJoin::PreserveRight,
    }))
}

impl Split {
    /// Recheck each physical range before consuming the last handle.
    /// References to one table can have different row policies via views.
    pub(super) fn can_bind<C: PlanCatalog>(
        &self,
        catalog: &C,
        left: &Node<C::Table, C::Index>,
        right: &Inner<C::Table, C::Index>,
        probes: &[(usize, ScalarProbe<'_>)],
    ) -> Result<bool, C::Error> {
        use physical_plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
        if matches!(self.finish, HashJoin::Inner { .. }) {
            return Ok(true);
        }
        let Node { kind: OperatorKind::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        }, .. } = left
        else {
            return Ok(false);
        };
        let (Inner::Table(candidate), [(_, ScalarProbe::Rows(probe))]) = (right, probes) else {
            return Ok(false);
        };
        Ok(catalog.can_prefilter_scan(table)?
            && catalog.can_prefilter_scan(candidate)?
            && matches!(&probe.input, LogicalPlan::Scan { table, .. } if catalog.can_reorder_scan(table)))
    }

    pub(super) fn join<T, I>(
        &self,
        left: Node<T, I>,
        a: &[u64],
        right: Inner<T, I>,
        b: &[u64],
        keys: Input<T, I>,
    ) -> Result<Node<T, I>, Unsupported> {
        let (outer, outer_slots, inner, inner_slots) = match self.finish {
            HashJoin::Inner { .. } => (left, a, right, b),
            HashJoin::PreserveRight => {
                let Node { kind: OperatorKind::Scan { table, .. }, .. } = left else {
                    return Err(Unsupported);
                };
                (outer_node(right), b, Inner::Table(table), a)
            }
        };
        let first = hash(
            outer,
            grouped(keys, self.group.into_iter(), None)?,
            vec![(slot(outer_slots, self.first_key)?, InputSlot(1))],
            (outer_slots.len(), 2),
            HashJoin::Inner { build_left: false },
        )?;
        let width = outer_slots.len() + 2;
        let joined = hash(
            first,
            inner,
            vec![(
                InputSlot(outer_slots.len()),
                slot(inner_slots, self.second_key)?,
            )],
            (width, inner_slots.len()),
            self.finish,
        )?;
        let (left_start, right_start) = match self.finish {
            HashJoin::Inner { .. } => (0, width),
            HashJoin::PreserveRight => (width, 0),
        };
        let items = (left_start..left_start + a.len())
            .chain(right_start..right_start + b.len())
            .map(|i| physical_plan::ProjectionItem::Forward(InputSlot(i)))
            .collect();
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(joined),
            expressions: Projection::from_items(items, 0),
        }))
    }
}

/// Evaluate the aggregate for a right-hand candidate, before null extension.
/// The ordered path stops at the first qualifying non-null value. An empty
/// scan yields SQL NULL, just as the ordinary aggregate does.
fn extremum_join<C: PlanCatalog>(
    outer: Node<C::Table, C::Index>,
    slots: &[u64],
    inner: Input<C::Table, C::Index>,
    keys: Keys,
    target: query::TargetEntry<'_>,
    predicates: Vec<Predicate>,
    relation: RelationIndex,
    catalog: &C,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    use super::{builder, PhysicalExprBuilder, ProjectionSpec};
    use physical_plan::{IndexSearch, ProjectionItem, ScanAccess};
    let [(group, foreign), (subject, value)] = keys.0.as_slice() else {
        return Err(Unsupported.into());
    };
    let group = slot(slots, *group)?;
    let subject = slot(slots, *subject)?;
    let field = slot(&inner.slots, *value)?;
    let foreign = slot(&inner.slots, *foreign)?;
    let Inner::Table(table) = inner.source else {
        return Err(Unsupported.into());
    };
    let ty = Oid::INT4.sql_type();
    let eq = |local, outer| {
        let param = PhysicalExpr::try_new(PhysicalExprKind::OuterInput(outer), ty.clone())
            .map_err(|_| Unsupported)?;
        PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(
                Comparison::Eq,
                None,
                PhysicalExpr::input(local, ty.clone()),
                param,
            ),
            Oid::BOOL.sql_type(),
        )
        .map_err(|_| Unsupported)
    };
    let minimum = matches!(&target.expression, Expr::Aggregate(agg)
        if agg.function.is_some_and(|proc| proc.oid == procedure::MIN_INT4));
    let index = if minimum && catalog.index_scans_enabled() {
        catalog.positive_key_index(&table, field.0)?
    } else {
        None
    };
    let result = if let Some(index) = index {
        let scan = Node::draft(OperatorKind::Scan {
            table,
            access: ScanAccess::Secondary {
                index,
                key: IndexSearch::SignedRange {
                    lower: i32::MIN.into(),
                    upper: i32::MAX.into(),
                },
            },
        });
        let matched = Node::draft(OperatorKind::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![eq(foreign, group)?]),
        });
        let project = Node::draft(OperatorKind::Projection {
            input: Box::new(matched),
            expressions: Projection::from_items(vec![ProjectionItem::Forward(field)], 0),
        });
        Node::draft(OperatorKind::ScalarSubquery {
            replaces_minmax: true,
            input: Box::new(Node::draft(OperatorKind::Limit {
                input: Box::new(project),
                count: 1,
                offset: 0,
            })),
            result_type: ty.clone(),
        })
    } else {
        let mut scope = vec![Vec::new(); relation.0];
        scope.push(slots.to_vec());
        let mut spec = ProjectionSpec {
            projection: vec![target],
            filter: predicates,
            ..Default::default()
        };
        spec.resolve_aggregates(catalog)?;
        let bindings = PhysicalExprBuilder::correlated(&[&scope], std::slice::from_ref(&inner.slots));
        let scan = Node::draft(OperatorKind::BindOuter {
            input: Box::new(outer_node(Inner::Table(table))),
        });
        builder::project_query(spec, bindings, scan, Default::default())?
            .plan
            .root
    };
    let root = Node::draft(OperatorKind::Filter {
        input: Box::new(result),
        predicates: physical_expr::ExpressionGroup::predicates(vec![eq(InputSlot(0), subject)?]),
    });
    let output = RowLayout::new(vec![sql_types::ColumnDesc::new(ty, true)]);
    let reuse = if catalog.memoize_enabled() {
        InnerReuse::MemoizePair {
            slots: [subject, group],
        }
    } else {
        InnerReuse::Scan
    };
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan { root, output })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse,
            on_probes: vec![],
            lateral: true,
            parent_width: 0,
            predicates: Default::default(),
            output: JoinOutput::Matches,
            left_nulls: None,
        },
    });
    // A scalar aggregate returns at most one match. Drop its result
    // column before this input participates in outer null extension.
    Ok(Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::Prefix(slots.len()),
    }))
}

/// With a loop semi join the inner side needs just the comparison key.
/// Evaluate local NULL restrictions before projecting and buffering it.
pub(super) struct FilteredKey {
    column: InputSlot,
    tests: Vec<std::sync::Arc<PhysicalExpr>>,
    equality: std::sync::Arc<PhysicalExpr>,
}

impl FilteredKey {
    // If grouping removes enough repeated candidates, pay the one-time
    // hash build instead of repeatedly comparing the same inner keys.
    pub(super) fn prefer_groups<C: PlanCatalog>(
        catalog: &C,
        inner: &LogicalPlan<'_>,
        test: &SubqueryTest,
    ) -> Result<bool, C::Error> {
        let (
            LogicalPlan::Scan { table, .. },
            SubqueryTest::Quantified {
                right: Expr::Column(ColumnRef::Column(key)),
                any: true,
                ..
            },
        ) = (inner, test)
        else {
            return Ok(false);
        };
        let Some(id) = key.catalog_id() else {
            return Ok(false);
        };
        if !catalog.hash_aggregation_enabled() {
            return Ok(false);
        }
        Ok(
            matches!((catalog.estimated_groups(table,id.0)?,catalog.estimated_rows(table)?),
            (Some(groups),Some(rows)) if groups*2.0<=rows),
        )
    }

    pub(super) fn choose(
        width: usize,
        test: &SubqueryTest,
        physical: &physical_plan::SubqueryTest,
        filters: &[std::sync::Arc<PhysicalExpr>],
    ) -> Option<Self> {
        let SubqueryTest::Quantified {
            operator,
            left,
            right,
            any: true,
        } = test
        else {
            return None;
        };
        if filters.is_empty()
            || access::key_comparison(*operator) != Some(Comparison::Eq)
            || ![left, right]
                .iter()
                .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
        {
            return None;
        }
        let physical_plan::SubqueryTest::Quantified { comparison, .. } = physical else {
            return None;
        };
        let mut column = None;
        comparison.visit_inputs(&mut |i| {
            if i.0 >= width {
                column = Some(i)
            }
        });
        let column = column?;
        if !matches!(left, Expr::Column(ColumnRef::Column(_)))
            || !matches!(right, Expr::Column(ColumnRef::Column(_)))
        {
            return None;
        }
        let tests = filters
            .iter()
            .map(|p| {
                let PhysicalExprKind::IsNotNull(x) = p.kind() else {
                    return None;
                };
                x.input_slot()?;
                super::lateral_join::remap(p, &|i| i.checked_sub(width))
            })
            .collect::<Option<Vec<_>>>()?;
        let equality = super::lateral_join::remap(comparison, &|i| {
            if i < width {
                Some(i)
            } else {
                (i == column.0).then_some(width)
            }
        })?;
        Some(Self {
            column: InputSlot(column.0 - width),
            tests,
            equality,
        })
    }

    pub(super) fn join<T, I>(
        self,
        outer: Node<T, I>,
        source: Inner<T, I>,
        layout: Vec<sql_types::ColumnDesc>,
        group: bool,
        width: usize,
    ) -> Result<Node<T, I>, Unsupported> {
        let output = RowLayout::new(vec![layout.get(self.column.0).ok_or(Unsupported)?.clone()]);
        let filtered = Node::draft(OperatorKind::Filter {
            input: Box::new(outer_node(source)),
            predicates: physical_expr::ExpressionGroup::predicates(self.tests),
        });
        let root = if group {
            Node::draft(OperatorKind::Aggregate {
                hashed: true,
                input: Box::new(filtered),
                input_layout: RowLayout::new(layout).into(),
                keys: vec![SortKey {
                    slot: self.column,
                    descending: false,
                    nulls_first: false,
                    comparison: Default::default(),
                }],
                sets: Vec::new(),
                expressions: vec![AggregateExpr::GroupKey(self.column)],
            })
        } else {
            Node::draft(OperatorKind::Projection {
                input: Box::new(filtered),
                expressions: Projection::from_items(vec![physical_plan::ProjectionItem::Forward(self.column)], 0),
            })
        };
        let join = Node::draft(OperatorKind::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan { root, output })),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                output: if group {
                    JoinOutput::Matches
                } else {
                    JoinOutput::Semi
                },
                reuse: InnerReuse::Materialize,
                predicates: physical_expr::ExpressionGroup::predicates(vec![self.equality]),
                on_probes: vec![],
                left_nulls: None,
                lateral: false,
                parent_width: 0,
            },
        });
        Ok(if group {
            Node::draft(OperatorKind::Projection {
                input: Box::new(join),
                expressions: Projection::Prefix(width),
            })
        } else {
            join
        })
    }
}
